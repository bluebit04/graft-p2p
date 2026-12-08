//! Proof-of-Storage challenges over a custom iroh ALPN.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use iroh::{
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_blobs::Hash;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::storage::BlobStorage;

/// ALPN for graft storage audits.
pub const AUDIT_ALPN: &[u8] = b"/graft/audit/1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditChallenge {
    pub hash: [u8; 32],
    pub offset: u64,
    pub length: u32,
    pub nonce: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditResponse {
    pub ok: bool,
    pub digest: [u8; 32],
}

/// Accepts audit connections and answers byte-range PoS challenges.
#[derive(Debug, Clone)]
pub struct AuditProtocol {
    storage: Arc<BlobStorage>,
    /// Simulation-only: a sybil-leech refuses to answer PoS challenges.
    adversary: crate::adversary::Adversary,
}

impl AuditProtocol {
    pub fn new(storage: Arc<BlobStorage>, adversary: crate::adversary::Adversary) -> Self {
        Self { storage, adversary }
    }
}

impl ProtocolHandler for AuditProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer = connection.remote_id();
        let (mut send, mut recv) = connection.accept_bi().await?;
        if self.adversary.sybil_leech() {
            sim_warn!("sim_event sybil_refuse_audit peer={peer}");
            let resp = AuditResponse {
                ok: false,
                digest: [0u8; 32],
            };
            let _ = write_msg(&mut send, &resp).await;
            let _ = send.finish();
            connection.closed().await;
            return Ok(());
        }
        if let Err(err) = answer_challenge(&self.storage, &mut send, &mut recv).await {
            warn!("audit responder error for {peer}: {err:#}");
            let resp = AuditResponse {
                ok: false,
                digest: [0u8; 32],
            };
            let _ = write_msg(&mut send, &resp).await;
            let _ = send.finish();
        } else {
            info!("answered audit challenge from {peer}");
        }
        // Keep the connection open until the challenger finishes reading.
        connection.closed().await;
        Ok(())
    }
}

async fn answer_challenge(
    storage: &BlobStorage,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<()> {
    let challenge: AuditChallenge = read_msg(recv).await.context("decode audit challenge")?;
    let hash = Hash::from_bytes(challenge.hash);
    let length = challenge.length as u64;
    let response = match storage.read_range(hash, challenge.offset, length).await {
        Ok(slice) if slice.len() as u64 == length => {
            let digest = digest_nonce_slice(&challenge.nonce, &slice);
            AuditResponse { ok: true, digest }
        }
        _ => AuditResponse {
            ok: false,
            digest: [0u8; 32],
        },
    };
    write_msg(send, &response).await?;
    send.finish()?;
    Ok(())
}

/// Issue a PoS challenge to `connection` for `hash` using a local expected slice.
pub async fn run_challenge(
    mut send: SendStream,
    mut recv: RecvStream,
    hash: Hash,
    expected_slice: &[u8],
    offset: u64,
) -> Result<(bool, u64, u32)> {
    let length = expected_slice.len() as u32;
    let mut nonce = [0u8; 32];
    rand::rng().fill_bytes(&mut nonce);

    let challenge = AuditChallenge {
        hash: *hash.as_bytes(),
        offset,
        length,
        nonce,
    };
    write_msg(&mut send, &challenge).await?;
    send.finish()?;

    let response: AuditResponse = read_msg(&mut recv).await.context("decode audit response")?;
    let expected = digest_nonce_slice(&nonce, expected_slice);
    let passed = response.ok && response.digest == expected;
    Ok((passed, offset, length))
}

/// Pick a random in-bounds challenge range for a blob of `size` bytes.
pub fn pick_challenge_range(size: u64) -> Result<(u64, u32)> {
    if size == 0 {
        bail!("cannot audit empty blob");
    }
    let max_len = std::cmp::min(4096, size) as u32;
    let length = if max_len == 1 {
        1
    } else {
        1 + (rand::rng().next_u32() % max_len)
    };
    let max_offset = size.saturating_sub(length as u64);
    let offset = if max_offset == 0 {
        0
    } else {
        rand::rng().next_u64() % (max_offset + 1)
    };
    Ok((offset, length))
}

pub fn digest_nonce_slice(nonce: &[u8; 32], slice: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(nonce);
    hasher.update(slice);
    *hasher.finalize().as_bytes()
}

async fn write_msg<T: Serialize>(send: &mut SendStream, msg: &T) -> Result<()> {
    let bytes = postcard::to_allocvec(msg).context("postcard encode")?;
    let len = u32::try_from(bytes.len()).context("message too large")?;
    send.write_all(&len.to_be_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

async fn read_msg<T: for<'de> Deserialize<'de>>(recv: &mut RecvStream) -> Result<T> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 1024 * 1024 {
        bail!("audit message too large: {len}");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    postcard::from_bytes(&buf).context("postcard decode")
}
