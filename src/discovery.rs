//! Peer discovery and background maintenance: relay/bootstrap join, PEX mesh growth and
//! periodic proof-of-storage audits. Production code; the simulation workload lives in
//! `sim_driver` behind the `sim` feature.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use tracing::{info, warn};

use crate::p2p::{Node, PeerTicketInfo, parse_peer_addr};
use crate::pex;
#[cfg(feature = "sim")]
use crate::storage::PinInfo;

/// Configuration for the background discovery task.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub bootstrap_http: Option<String>,
    /// Dedicated external relay HTTP base (optional).
    pub relay_http: Option<String>,
    /// Seconds between autonomous PoS audits (0 = disabled).
    pub auto_audit_secs: u64,
    /// Grow mesh via PEX until this many known peers (0 = no PEX loop).
    pub target_peers: usize,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BootstrapStatus {
    pub(crate) ticket: String,
    #[serde(default)]
    pub(crate) peer_tickets: Vec<PeerTicketInfo>,
    #[cfg(feature = "sim")]
    #[serde(default)]
    pub(crate) pins: Vec<PinInfo>,
    #[serde(default)]
    pub(crate) relay_ticket: Option<String>,
    #[serde(default)]
    pub(crate) nat: Option<String>,
    #[serde(default)]
    pub(crate) vanguard: bool,
    #[serde(default)]
    pub(crate) vanguard_tickets: Vec<String>,
}

/// Spawn bootstrap / relay discovery, the PEX loop and periodic audits.
pub fn spawn(node: Arc<Node>, cfg: DiscoveryConfig) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(err) = run(node, cfg).await {
            warn!("discovery exited: {err:#}");
        }
    })
}

async fn run(node: Arc<Node>, cfg: DiscoveryConfig) -> Result<()> {
    if cfg.bootstrap_http.is_none()
        && cfg.relay_http.is_none()
        && cfg.auto_audit_secs == 0
        && cfg.target_peers == 0
    {
        return Ok(());
    }

    if let Some(ref url) = cfg.relay_http
        && let Err(err) = discover_relay(&node, url).await
    {
        sim_warn!("sim_event relay_discover fail err={err:#}");
    }

    if let Some(ref url) = cfg.bootstrap_http
        && let Err(err) = join_bootstrap(&node, url).await
    {
        sim_warn!("sim_event bootstrap_join fail err={err:#}");
    }

    let mut audit_tick = (cfg.auto_audit_secs > 0)
        .then(|| tokio::time::interval(Duration::from_secs(cfg.auto_audit_secs)));
    let pex_enabled = cfg.target_peers > 0;
    if let Some(t) = audit_tick.as_mut() {
        t.tick().await;
    }

    loop {
        tokio::select! {
            _ = async {
                if let Some(t) = audit_tick.as_mut() {
                    t.tick().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Err(err) = do_audit(&node).await {
                    sim_warn!("sim_event audit fail err={err:#}");
                }
            }
            _ = async {
                if pex_enabled {
                    let jitter_ms = 5000 + (rand::random::<u64>() % 5000);
                    tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Err(err) = do_pex(&node, cfg.target_peers).await {
                    sim_warn!("sim_event pex fail err={err:#}");
                }
            }
        }
    }
}

async fn discover_relay(node: &Node, relay_http: &str) -> Result<()> {
    let base = relay_http.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let mut last_err = None;
    for attempt in 1..=60 {
        match client.get(format!("{base}/status")).send().await {
            Ok(resp) if resp.status().is_success() => match resp.json::<BootstrapStatus>().await {
                Ok(s) => {
                    let ticket = s.relay_ticket.clone().unwrap_or_else(|| s.ticket.clone());
                    let addr = parse_peer_addr(&ticket)?;
                    node.set_external_relay(addr.clone());
                    node.remember_peer_nat_public(addr.id);
                    sim_info!(
                        "sim_event relay_discover ok ticket={} id={}",
                        ticket,
                        addr.id
                    );
                    return Ok(());
                }
                Err(err) => last_err = Some(err.to_string()),
            },
            Ok(resp) => last_err = Some(format!("HTTP {}", resp.status())),
            Err(err) => last_err = Some(err.to_string()),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        if attempt % 10 == 0 {
            info!("waiting for relay {base} (attempt {attempt})");
        }
    }
    anyhow::bail!(
        "relay {base} not ready: {}",
        last_err.unwrap_or_else(|| "unknown".into())
    )
}

async fn join_bootstrap(node: &Node, bootstrap_http: &str) -> Result<()> {
    let base = bootstrap_http.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let mut last_err = None;
    let status = {
        let mut found = None;
        for attempt in 1..=60 {
            match client.get(format!("{base}/status")).send().await {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<BootstrapStatus>().await {
                        Ok(s) => {
                            found = Some(s);
                            break;
                        }
                        Err(err) => last_err = Some(err.to_string()),
                    }
                }
                Ok(resp) => last_err = Some(format!("HTTP {}", resp.status())),
                Err(err) => last_err = Some(err.to_string()),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            if attempt % 10 == 0 {
                info!("waiting for bootstrap {base} (attempt {attempt})");
            }
        }
        found.context(format!(
            "bootstrap {base} not ready: {}",
            last_err.unwrap_or_else(|| "unknown".into())
        ))?
    };

    if let Some(ref rt) = status.relay_ticket
        && matches!(node.relay_mode(), crate::p2p::GraftRelayMode::External)
        && let Ok(addr) = parse_peer_addr(rt)
    {
        node.set_external_relay(addr.clone());
        node.remember_peer_nat_public(addr.id);
        sim_info!("sim_event relay_discover ok via_bootstrap ticket={rt}");
    }

    for vt in &status.vanguard_tickets {
        if let Ok(addr) = parse_peer_addr(vt) {
            node.remember_vanguard(addr);
        }
    }
    if status.vanguard
        && let Ok(addr) = parse_peer_addr(&status.ticket)
    {
        node.remember_vanguard(addr);
    }

    let bootstrap_addr = parse_peer_addr(&status.ticket)?;
    if let Some(ref nat) = status.nat {
        node.remember_peer_nat(bootstrap_addr.id, nat.eq_ignore_ascii_case("cgnat"));
    }
    node.connect_peer(bootstrap_addr)
        .await
        .context("connect bootstrap peer")?;

    let body = serde_json::json!({ "peer": node.ticket().to_string() });
    let _ = client
        .post(format!("{base}/connect"))
        .json(&body)
        .send()
        .await
        .context("POST bootstrap /connect")?;

    // One-shot: seed + at most 2 additional tickets (≈2–3 peers total).
    let take = status.peer_tickets.len().min(2);
    let n = node
        .ingest_peer_tickets(&status.peer_tickets[..take])
        .await?;
    sim_info!(
        "sim_event bootstrap_join ok peers_connected={n} bootstrap={}",
        status.ticket
    );
    sim_info!("sim_event peer_degree n={}", node.peer_count());
    Ok(())
}

/// Grow the mesh via PEX until `target_peers` known peers.
async fn do_pex(node: &Node, target_peers: usize) -> Result<()> {
    if node.peer_count() >= target_peers {
        return Ok(());
    }
    let Some(peer) = node.random_peer_addr() else {
        sim_info!("sim_event pex skip reason=no_peers");
        return Ok(());
    };
    let reply = pex::pex_rpc(node.endpoint(), peer)
        .await
        .context("pex_rpc")?;
    for info in reply.peers {
        if node.peer_count() >= target_peers {
            break;
        }
        if info.node_id == node.endpoint_id().to_string() {
            continue;
        }
        if node.knows_peer_id(&info.node_id) {
            continue;
        }
        match parse_peer_addr(&info.ticket) {
            Ok(addr) => {
                node.remember_peer_nat(addr.id, info.nat.eq_ignore_ascii_case("cgnat"));
                node.remember_peer_region(addr.id, info.region.clone());
                match node.connect_peer(addr).await {
                    Ok(()) => {
                        sim_info!(
                            "sim_event pex_join ok peer={} degree={}",
                            info.node_id,
                            node.peer_count()
                        );
                    }
                    Err(err) => {
                        warn!("pex_join fail peer={} err={err:#}", info.node_id);
                    }
                }
            }
            Err(err) => warn!("pex bad ticket {}: {err:#}", info.node_id),
        }
    }
    Ok(())
}

async fn do_audit(node: &Node) -> Result<()> {
    let Some(peer) = node.random_audit_peer() else {
        sim_info!("sim_event audit skip reason=no_auditable_peers");
        return Ok(());
    };
    let Some(hash) = node.random_assigned_hash(peer.id)? else {
        sim_info!("sim_event audit skip reason=no_assignments");
        return Ok(());
    };
    let _result = node.audit_peer(peer, hash).await?;
    Ok(())
}
