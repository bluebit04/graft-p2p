//! Proof-of-Storage challenges over a custom iroh ALPN.

use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result, bail};
use iroh::{
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_blobs::Hash;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::storage::{BlobStorage, RangeError};
use crate::sync::MutexExt;

/// ALPN for graft storage audits.
/// Version 2: `AuditResponse` carries an explicit [`AuditReason`].
pub const AUDIT_ALPN: &[u8] = b"/graft/audit/2";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditChallenge {
    pub hash: [u8; 32],
    pub offset: u64,
    pub length: u32,
    pub nonce: [u8; 32],
}

/// Why a responder could not (or would not) answer a challenge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditReason {
    /// The responder answered with a digest.
    Ok,
    /// The responder does not have the blob.
    NotFound,
    /// The blob exists but is shorter than the challenged range.
    ShortRead,
    /// The blob exists but could not be read (I/O or store error).
    ReadError,
    /// The responder declined to answer audits.
    Refused,
    /// The challenge itself could not be decoded or served.
    BadRequest,
}

impl AuditReason {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditReason::Ok => "ok",
            AuditReason::NotFound => "not_found",
            AuditReason::ShortRead => "short_read",
            AuditReason::ReadError => "read_error",
            AuditReason::Refused => "refused",
            AuditReason::BadRequest => "bad_request",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditResponse {
    pub ok: bool,
    pub digest: [u8; 32],
    pub reason: AuditReason,
}

impl AuditResponse {
    fn failure(reason: AuditReason) -> Self {
        Self {
            ok: false,
            digest: [0u8; 32],
            reason,
        }
    }
}

/// What the challenger concluded from one challenge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditOutcome {
    /// The digest matched.
    Pass,
    /// The peer answered with a digest that does not match the data.
    Mismatch,
    /// The peer says it does not hold the blob (or not that range of it).
    MissingBlob,
    /// The peer holds the blob but could not read it.
    Unreadable,
    /// The peer explicitly declined to be audited.
    Refused,
    /// The peer could not be dialled or the stream could not be opened.
    Offline,
    /// The stream broke or timed out after connecting; nothing can be concluded.
    Indeterminate,
}

impl AuditOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditOutcome::Pass => "pass",
            AuditOutcome::Mismatch => "mismatch",
            AuditOutcome::MissingBlob => "missing_blob",
            AuditOutcome::Unreadable => "unreadable",
            AuditOutcome::Refused => "refused",
            AuditOutcome::Offline => "offline",
            AuditOutcome::Indeterminate => "indeterminate",
        }
    }

    /// The peer neither proved nor failed to hold the data; worth asking again.
    pub fn is_inconclusive(self) -> bool {
        matches!(
            self,
            AuditOutcome::Unreadable | AuditOutcome::Refused | AuditOutcome::Indeterminate
        )
    }

    pub fn is_pass(self) -> bool {
        self == AuditOutcome::Pass
    }

    /// Classify a response against the digest the challenger expects.
    pub fn from_response(response: &AuditResponse, expected: &[u8; 32]) -> Self {
        if response.ok {
            if &response.digest == expected {
                AuditOutcome::Pass
            } else {
                AuditOutcome::Mismatch
            }
        } else {
            match response.reason {
                AuditReason::NotFound | AuditReason::ShortRead => AuditOutcome::MissingBlob,
                AuditReason::ReadError => AuditOutcome::Unreadable,
                AuditReason::Refused => AuditOutcome::Refused,
                // `ok == false` with reason Ok cannot come from a correct responder.
                AuditReason::BadRequest | AuditReason::Ok => AuditOutcome::Indeterminate,
            }
        }
    }
}

/// Process-wide named counters (audit outcomes, onboarding results, responder reasons).
#[derive(Debug, Default)]
pub struct Counters {
    inner: std::sync::Mutex<BTreeMap<String, u64>>,
}

impl Counters {
    pub fn inc(&self, key: impl Into<String>) {
        *self.inner.lock_safe().entry(key.into()).or_insert(0) += 1;
    }

    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        self.inner.lock_safe().clone()
    }
}

/// Accepts audit connections and answers byte-range PoS challenges.
#[derive(Debug, Clone)]
pub struct AuditProtocol {
    storage: Arc<BlobStorage>,
    /// Simulation-only: a sybil-leech refuses to answer PoS challenges.
    adversary: crate::adversary::Adversary,
    counters: Arc<Counters>,
}

impl AuditProtocol {
    pub fn new(
        storage: Arc<BlobStorage>,
        adversary: crate::adversary::Adversary,
        counters: Arc<Counters>,
    ) -> Self {
        Self {
            storage,
            adversary,
            counters,
        }
    }
}

impl ProtocolHandler for AuditProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer = connection.remote_id();
        let (mut send, mut recv) = connection.accept_bi().await?;
        if self.adversary.sybil_leech() {
            sim_warn!("sim_event sybil_refuse_audit peer={peer}");
            self.counters.inc("audit_responder.refused");
            let resp = AuditResponse::failure(AuditReason::Refused);
            let _ = write_msg(&mut send, &resp).await;
            let _ = send.finish();
            connection.closed().await;
            return Ok(());
        }
        match answer_challenge(&self.storage, &mut send, &mut recv).await {
            Ok(reason) => {
                self.counters
                    .inc(format!("audit_responder.{}", reason.as_str()));
                if reason == AuditReason::Ok {
                    info!("answered audit challenge from {peer}");
                } else {
                    warn!(
                        "audit challenge from {peer} not answerable: {}",
                        reason.as_str()
                    );
                }
            }
            Err(err) => {
                warn!("audit responder error for {peer}: {err:#}");
                self.counters.inc("audit_responder.bad_request");
                let resp = AuditResponse::failure(AuditReason::BadRequest);
                let _ = write_msg(&mut send, &resp).await;
                let _ = send.finish();
            }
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
) -> Result<AuditReason> {
    let challenge: AuditChallenge = read_msg(recv).await.context("decode audit challenge")?;
    let hash = Hash::from_bytes(challenge.hash);
    let length = challenge.length as u64;
    let response = match storage
        .read_range_classified(hash, challenge.offset, length)
        .await
    {
        Ok(slice) if slice.len() as u64 == length => {
            let digest = digest_nonce_slice(&challenge.nonce, &slice);
            AuditResponse {
                ok: true,
                digest,
                reason: AuditReason::Ok,
            }
        }
        Ok(_) => AuditResponse::failure(AuditReason::ShortRead),
        Err(RangeError::NotFound) => AuditResponse::failure(AuditReason::NotFound),
        Err(RangeError::ShortRead) => AuditResponse::failure(AuditReason::ShortRead),
        Err(RangeError::Io(err)) => {
            warn!("audit read_range {hash}: {err:#}");
            AuditResponse::failure(AuditReason::ReadError)
        }
    };
    let reason = response.reason;
    write_msg(send, &response).await?;
    send.finish()?;
    Ok(reason)
}

/// Issue a PoS challenge to `connection` for `hash` using a local expected slice.
pub async fn run_challenge(
    mut send: SendStream,
    mut recv: RecvStream,
    hash: Hash,
    expected_slice: &[u8],
    offset: u64,
) -> Result<(AuditOutcome, AuditReason)> {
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
    Ok((
        AuditOutcome::from_response(&response, &expected),
        response.reason,
    ))
}

/// Dial `addr` and run one challenge, mapping every failure to an [`AuditOutcome`].
///
/// Dial and stream-open failures are [`AuditOutcome::Offline`]; a stream that breaks after
/// the challenge was sent is [`AuditOutcome::Indeterminate`]. Neither says anything about
/// whether the peer still holds the data.
pub async fn challenge_peer(
    endpoint: &iroh::Endpoint,
    addr: iroh::EndpointAddr,
    hash: Hash,
    expected_slice: &[u8],
    offset: u64,
) -> (AuditOutcome, Option<AuditReason>) {
    let peer = addr.id;
    let conn = match endpoint.connect(addr, AUDIT_ALPN).await {
        Ok(c) => c,
        Err(err) => {
            warn!("audit connect failed vs {peer}: {err:#}");
            return (AuditOutcome::Offline, None);
        }
    };
    let (send, recv) = match conn.open_bi().await {
        Ok(s) => s,
        Err(err) => {
            warn!("audit open_bi failed vs {peer}: {err:#}");
            return (AuditOutcome::Offline, None);
        }
    };
    match run_challenge(send, recv, hash, expected_slice, offset).await {
        Ok((outcome, reason)) => (outcome, Some(reason)),
        Err(err) => {
            warn!("audit framing/transport failure vs {peer}: {err:#}");
            (AuditOutcome::Indeterminate, None)
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(ok: bool, digest: [u8; 32], reason: AuditReason) -> AuditResponse {
        AuditResponse { ok, digest, reason }
    }

    #[test]
    fn only_unproven_answers_are_worth_reverifying() {
        use AuditOutcome::*;
        for o in [Unreadable, Refused, Indeterminate] {
            assert!(o.is_inconclusive(), "{o:?}");
        }
        for o in [Pass, Mismatch, MissingBlob, Offline] {
            assert!(!o.is_inconclusive(), "{o:?}");
        }
    }

    #[test]
    fn classifies_every_answer() {
        let want = [1u8; 32];
        let cases = [
            (resp(true, want, AuditReason::Ok), AuditOutcome::Pass),
            (
                resp(true, [2u8; 32], AuditReason::Ok),
                AuditOutcome::Mismatch,
            ),
            (
                resp(false, [0; 32], AuditReason::NotFound),
                AuditOutcome::MissingBlob,
            ),
            (
                resp(false, [0; 32], AuditReason::ShortRead),
                AuditOutcome::MissingBlob,
            ),
            (
                resp(false, [0; 32], AuditReason::ReadError),
                AuditOutcome::Unreadable,
            ),
            (
                resp(false, [0; 32], AuditReason::Refused),
                AuditOutcome::Refused,
            ),
            (
                resp(false, [0; 32], AuditReason::BadRequest),
                AuditOutcome::Indeterminate,
            ),
        ];
        for (response, outcome) in cases {
            assert_eq!(AuditOutcome::from_response(&response, &want), outcome);
        }
    }

    #[test]
    fn only_pass_is_pass() {
        for o in [
            AuditOutcome::Mismatch,
            AuditOutcome::MissingBlob,
            AuditOutcome::Unreadable,
            AuditOutcome::Refused,
            AuditOutcome::Offline,
            AuditOutcome::Indeterminate,
        ] {
            assert!(!o.is_pass());
        }
        assert!(AuditOutcome::Pass.is_pass());
    }

    #[test]
    fn counters_accumulate() {
        let c = Counters::default();
        c.inc("a");
        c.inc("a");
        c.inc(String::from("b"));
        let snap = c.snapshot();
        assert_eq!(snap["a"], 2);
        assert_eq!(snap["b"], 1);
    }
}
