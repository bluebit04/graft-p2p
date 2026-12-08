//! Peer Exchange (`/graft/pex/1`) — bounded gossip of EndpointTickets.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use iroh::{
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
    Endpoint, EndpointAddr, EndpointId,
};
use iroh_tickets::endpoint::EndpointTicket;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::pow::{read_msg, write_msg};
use crate::p2p::PeerTicketInfo;
use crate::reciprocity::ReciprocityLedger;

pub const PEX_ALPN: &[u8] = b"/graft/pex/1";

/// Max tickets returned in one PEX reply (keeps residential links happy).
pub const PEX_REPLY_LIMIT: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PexRequest {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PexReply {
    pub peers: Vec<PeerTicketInfo>,
}

/// Sample up to `limit` peer tickets excluding requester / throttled / suspects.
pub fn sample_pex_peers(
    peer_addrs: &HashMap<EndpointId, EndpointAddr>,
    peer_nats: &HashMap<EndpointId, bool>,
    peer_regions: &HashMap<EndpointId, String>,
    ledger: &ReciprocityLedger,
    priority_audit: &HashSet<EndpointId>,
    exclude: EndpointId,
    self_id: EndpointId,
    local_nat: &str,
    limit: usize,
) -> Vec<PeerTicketInfo> {
    let _ = local_nat;
    let mut candidates: Vec<(EndpointId, EndpointAddr)> = peer_addrs
        .iter()
        .filter(|(id, _)| **id != exclude && **id != self_id)
        .filter(|(id, _)| !priority_audit.contains(*id))
        .filter(|(id, _)| !ledger.is_throttled(&id.to_string()).unwrap_or(true))
        .map(|(id, addr)| (*id, addr.clone()))
        .collect();
    {
        let mut rng = rand::rng();
        candidates.shuffle(&mut rng);
    }
    candidates
        .into_iter()
        .take(limit)
        .map(|(id, addr)| {
            let nat = if peer_nats.get(&id).copied().unwrap_or(false) {
                "cgnat"
            } else {
                "public"
            };
            let region = peer_regions
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "unknown".into());
            PeerTicketInfo {
                node_id: id.to_string(),
                ticket: EndpointTicket::new(addr).to_string(),
                nat: nat.into(),
                region,
            }
        })
        .collect()
}

/// Accept PEX requests and return a bounded peer sample.
#[derive(Debug, Clone)]
pub struct PexProtocol {
    ledger: Arc<ReciprocityLedger>,
    peer_addrs: Arc<Mutex<HashMap<EndpointId, EndpointAddr>>>,
    peer_nats: Arc<Mutex<HashMap<EndpointId, bool>>>,
    peer_regions: Arc<Mutex<HashMap<EndpointId, String>>>,
    priority_audit: Arc<Mutex<HashSet<EndpointId>>>,
    self_id: EndpointId,
    local_nat: String,
}

impl PexProtocol {
    pub fn new(
        ledger: Arc<ReciprocityLedger>,
        peer_addrs: Arc<Mutex<HashMap<EndpointId, EndpointAddr>>>,
        peer_nats: Arc<Mutex<HashMap<EndpointId, bool>>>,
        peer_regions: Arc<Mutex<HashMap<EndpointId, String>>>,
        priority_audit: Arc<Mutex<HashSet<EndpointId>>>,
        self_id: EndpointId,
        local_nat: String,
    ) -> Self {
        Self {
            ledger,
            peer_addrs,
            peer_nats,
            peer_regions,
            priority_audit,
            self_id,
            local_nat,
        }
    }
}

impl ProtocolHandler for PexProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let requester = connection.remote_id();
        let (mut send, mut recv) = connection.accept_bi().await?;
        let _req: PexRequest = match read_msg(&mut recv).await {
            Ok(r) => r,
            Err(err) => {
                warn!("pex decode fail from {requester}: {err:#}");
                connection.closed().await;
                return Ok(());
            }
        };
        let peers = {
            let addrs = self.peer_addrs.lock().expect("peer_addrs lock");
            let nats = self.peer_nats.lock().expect("peer_nats lock");
            let regions = self.peer_regions.lock().expect("peer_regions lock");
            let priority = self.priority_audit.lock().expect("priority_audit lock");
            sample_pex_peers(
                &addrs,
                &nats,
                &regions,
                &self.ledger,
                &priority,
                requester,
                self.self_id,
                &self.local_nat,
                PEX_REPLY_LIMIT,
            )
        };
        if let Err(err) = write_msg(&mut send, &PexReply { peers }).await {
            warn!("pex reply fail to {requester}: {err:#}");
        }
        let _ = send.finish();
        connection.closed().await;
        Ok(())
    }
}

/// Dial a peer and request a PEX sample.
pub async fn pex_rpc(endpoint: &Endpoint, peer: EndpointAddr) -> Result<PexReply> {
    let conn = endpoint
        .connect(peer, PEX_ALPN)
        .await
        .context("connect PEX_ALPN")?;
    let (mut send, mut recv) = conn.open_bi().await.context("open pex bi")?;
    write_msg(&mut send, &PexRequest {}).await?;
    send.finish()?;
    let reply: PexReply = read_msg(&mut recv).await.context("decode PexReply")?;
    Ok(reply)
}
