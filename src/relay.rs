//! Application-layer circuit relay (`/graft/relay/1`) for CGNAT↔CGNAT paths.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::sync::MutexExt;
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_blobs::Hash;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::pow::{read_msg, write_msg};
use crate::reciprocity::ReciprocityLedger;
use crate::storage::BlobStorage;

pub const RELAY_ALPN: &[u8] = b"/graft/relay/1";

/// Max concurrent circuits per remote peer.
pub const MAX_CIRCUITS_PER_PEER: usize = 4;
/// Per-tunnel byte rate cap (~50 Mbit/s).
pub const RELAY_RATE_BYTES_PER_SEC: u64 = 50_000_000 / 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayKind {
    BlobProxy,
    RpcPipe,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayOpen {
    pub target: [u8; 32],
    pub ticket: String,
    pub kind: RelayKind,
    /// Present for BlobProxy.
    #[serde(default)]
    pub hash: Option<[u8; 32]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayOpenOk {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayOpenErr {
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayFrame {
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayBlobChunk {
    pub data: Vec<u8>,
    pub eof: bool,
}

/// Accept relay circuits on public / relay-server nodes.
#[derive(Debug, Clone)]
pub struct RelayProtocol {
    endpoint: Endpoint,
    storage: Arc<BlobStorage>,
    ledger: Arc<ReciprocityLedger>,
    max_debt_bytes: u64,
    /// Always accept (relay-server-only skips barter gate for Open).
    relay_server_only: bool,
    circuits: Arc<Mutex<HashMap<EndpointId, AtomicUsize>>>,
}

impl RelayProtocol {
    pub fn new(
        endpoint: Endpoint,
        storage: Arc<BlobStorage>,
        ledger: Arc<ReciprocityLedger>,
        max_debt_bytes: u64,
        relay_server_only: bool,
    ) -> Self {
        Self {
            endpoint,
            storage,
            ledger,
            max_debt_bytes,
            relay_server_only,
            circuits: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn try_acquire(&self, peer: EndpointId) -> bool {
        let mut map = self.circuits.lock_safe();
        let counter = map.entry(peer).or_insert_with(|| AtomicUsize::new(0));
        let cur = counter.load(Ordering::Relaxed);
        if cur >= MAX_CIRCUITS_PER_PEER {
            return false;
        }
        counter.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn release(&self, peer: EndpointId) {
        let map = self.circuits.lock_safe();
        if let Some(counter) = map.get(&peer) {
            let cur = counter.load(Ordering::Relaxed);
            counter.store(cur.saturating_sub(1), Ordering::Relaxed);
        }
    }
}

impl ProtocolHandler for RelayProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let initiator = connection.remote_id();
        let (mut send, mut recv) = connection.accept_bi().await?;
        let open: RelayOpen = match read_msg(&mut recv).await {
            Ok(o) => o,
            Err(err) => {
                sim_warn!("sim_event relay_reject peer={initiator} reason=decode err={err:#}");
                connection.closed().await;
                return Ok(());
            }
        };

        let initiator_str = initiator.to_string();
        if !self.relay_server_only {
            // Relay is infrastructure-like: cold-start debt (work_first=false) so CGNAT
            // peers can open without a prior onboard to this exact host. Still rejects
            // throttled / over-debt; forwarded bytes credit the initiator via record_served.
            let allowed = self
                .ledger
                .allow_serve(&initiator_str, self.max_debt_bytes, false)
                .unwrap_or(false);
            if !allowed {
                let _ = write_msg(
                    &mut send,
                    &RelayOpenErr {
                        reason: "reciprocity_or_onboard".into(),
                    },
                )
                .await;
                let _ = send.finish();
                sim_warn!("sim_event relay_reject peer={initiator} reason=reciprocity_or_onboard");
                connection.closed().await;
                return Ok(());
            }
        }

        if !self.try_acquire(initiator) {
            let _ = write_msg(
                &mut send,
                &RelayOpenErr {
                    reason: "concurrency".into(),
                },
            )
            .await;
            let _ = send.finish();
            sim_warn!("sim_event relay_reject peer={initiator} reason=concurrency");
            connection.closed().await;
            return Ok(());
        }

        let target_id = match EndpointId::from_bytes(&open.target) {
            Ok(id) => id,
            Err(_) => {
                self.release(initiator);
                let _ = write_msg(
                    &mut send,
                    &RelayOpenErr {
                        reason: "bad_target".into(),
                    },
                )
                .await;
                let _ = send.finish();
                sim_warn!("sim_event relay_reject peer={initiator} reason=bad_target");
                connection.closed().await;
                return Ok(());
            }
        };
        let target_addr = match crate::p2p::parse_peer_addr(&open.ticket) {
            Ok(a) => a,
            Err(err) => {
                self.release(initiator);
                let _ = write_msg(
                    &mut send,
                    &RelayOpenErr {
                        reason: format!("bad_ticket:{err:#}"),
                    },
                )
                .await;
                let _ = send.finish();
                sim_warn!("sim_event relay_reject peer={initiator} reason=bad_ticket");
                connection.closed().await;
                return Ok(());
            }
        };

        sim_info!(
            "sim_event relay_open initiator={initiator} target={target_id} kind={:?}",
            open.kind
        );
        if let Err(err) = write_msg(&mut send, &RelayOpenOk {}).await {
            self.release(initiator);
            warn!("relay OpenOk fail: {err:#}");
            connection.closed().await;
            return Ok(());
        }

        let result = match open.kind {
            RelayKind::BlobProxy => {
                let hash_bytes = open.hash.unwrap_or([0u8; 32]);
                let hash = Hash::from_bytes(hash_bytes);
                serve_blob_proxy(
                    &self.endpoint,
                    &self.storage,
                    &self.ledger,
                    &mut send,
                    target_addr,
                    hash,
                    &initiator_str,
                )
                .await
            }
            RelayKind::RpcPipe => {
                serve_rpc_pipe(&self.endpoint, &mut send, &mut recv, target_addr).await
            }
        };

        match result {
            Ok(n) => {
                sim_info!("sim_event relay_bytes n={n} peer={initiator} target={target_id}");
                if n > 0 {
                    let _ = self.ledger.record_served(&initiator_str, n);
                }
            }
            Err(err) => warn!("relay circuit err initiator={initiator}: {err:#}"),
        }

        self.release(initiator);
        let _ = send.finish();
        connection.closed().await;
        Ok(())
    }
}

async fn serve_blob_proxy(
    endpoint: &Endpoint,
    storage: &BlobStorage,
    _ledger: &ReciprocityLedger,
    send: &mut SendStream,
    target: EndpointAddr,
    hash: Hash,
    _initiator: &str,
) -> Result<u64> {
    // Fetch from target into local store (public→cgnat dial is allowed), then stream.
    let conn = endpoint
        .connect(target, iroh_blobs::ALPN)
        .await
        .context("relay blob connect target")?;
    let _stats = storage
        .store()
        .remote()
        .fetch(conn, hash)
        .await
        .map_err(|e| anyhow::anyhow!("relay blob fetch: {e}"))?;
    let bytes = storage.get_bytes(hash).await?;
    let total = bytes.len() as u64;

    // Rate-limited chunked send.
    let mut sent = 0usize;
    let chunk = 64 * 1024;
    while sent < bytes.len() {
        let end = (sent + chunk).min(bytes.len());
        let piece = bytes.slice(sent..end);
        let eof = end == bytes.len();
        write_msg(
            send,
            &RelayBlobChunk {
                data: piece.to_vec(),
                eof,
            },
        )
        .await?;
        sent = end;
        // Crude pacing toward RELAY_RATE_BYTES_PER_SEC.
        let sleep_ns =
            (piece.len() as u64).saturating_mul(1_000_000_000) / RELAY_RATE_BYTES_PER_SEC.max(1);
        if sleep_ns > 0 {
            tokio::time::sleep(Duration::from_nanos(sleep_ns.min(50_000_000))).await;
        }
    }
    if total == 0 {
        write_msg(
            send,
            &RelayBlobChunk {
                data: Vec::new(),
                eof: true,
            },
        )
        .await?;
    }
    Ok(total)
}

async fn serve_rpc_pipe(
    endpoint: &Endpoint,
    client_send: &mut SendStream,
    client_recv: &mut RecvStream,
    target: EndpointAddr,
) -> Result<u64> {
    let conn = endpoint
        .connect(target, RELAY_ALPN)
        .await
        .context("relay rpc pipe connect target")?;
    let (mut t_send, mut t_recv) = conn.open_bi().await.context("relay rpc open_bi")?;
    // Signal target side we are an incoming pipe hop (reuse Open with empty ticket + RpcPipe).
    // Target nodes that are CGNAT accept inbound from public; they speak Frame on this stream.
    // For simplicity: bidirectional frame copy between client and target after a tiny hello.
    write_msg(
        &mut t_send,
        &RelayOpen {
            target: [0u8; 32],
            ticket: String::new(),
            kind: RelayKind::RpcPipe,
            hash: None,
        },
    )
    .await?;
    // Ignore OpenOk/Err from target if any — drain one message optionally.
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        read_msg::<RelayOpenOk>(&mut t_recv),
    )
    .await;

    let mut bytes = 0u64;
    loop {
        tokio::select! {
            msg = read_msg::<RelayFrame>(client_recv) => {
                match msg {
                    Ok(frame) => {
                        bytes += frame.data.len() as u64;
                        write_msg(&mut t_send, &frame).await?;
                    }
                    Err(_) => break,
                }
            }
            msg = read_msg::<RelayFrame>(&mut t_recv) => {
                match msg {
                    Ok(frame) => {
                        bytes += frame.data.len() as u64;
                        write_msg(client_send, &frame).await?;
                    }
                    Err(_) => break,
                }
            }
        }
    }
    Ok(bytes)
}

/// Client: open a blob-proxy circuit through `relay` toward `target`.
pub async fn blob_proxy_fetch(
    endpoint: &Endpoint,
    relay: EndpointAddr,
    target: EndpointAddr,
    hash: Hash,
) -> Result<Bytes> {
    let conn = endpoint
        .connect(relay, RELAY_ALPN)
        .await
        .context("connect relay for blob proxy")?;
    let (mut send, mut recv) = conn.open_bi().await.context("relay open_bi")?;
    let ticket = iroh_tickets::endpoint::EndpointTicket::new(target.clone()).to_string();
    write_msg(
        &mut send,
        &RelayOpen {
            target: *target.id.as_bytes(),
            ticket,
            kind: RelayKind::BlobProxy,
            hash: Some(*hash.as_bytes()),
        },
    )
    .await?;

    // Discriminate OpenOk vs OpenErr via postcard try-decode of the first framed msg.
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 64 * 1024 {
        bail!("relay open reply too large: {len}");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    if let Ok(err) = postcard::from_bytes::<RelayOpenErr>(&buf) {
        let _ = send.finish();
        bail!("relay open rejected: {}", err.reason);
    }
    if postcard::from_bytes::<RelayOpenOk>(&buf).is_err() {
        let _ = send.finish();
        bail!("relay open: expected OpenOk");
    }
    let _ = send.finish();

    let mut out = Vec::new();
    loop {
        let chunk: RelayBlobChunk = read_msg(&mut recv).await.context("relay blob chunk")?;
        out.extend_from_slice(&chunk.data);
        if chunk.eof {
            break;
        }
    }
    Ok(Bytes::from(out))
}

/// Whether `local` and `peer` are both CGNAT (direct dial forbidden).
pub fn needs_relay(local_cgnat: bool, peer_cgnat: bool) -> bool {
    local_cgnat && peer_cgnat
}
