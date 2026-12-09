//! Graft — reciprocal P2P storage & compute node (CLI).

// Without `sim` there is no identity-cycling restart, so the run loop executes once.
#![cfg_attr(
    not(feature = "sim"),
    allow(clippy::never_loop, clippy::useless_vec, unused_mut)
)]

use std::{net::IpAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[cfg(feature = "sim")]
use graft::sim_driver::{self, SimDriverConfig};
use graft::{
    adversary::Adversary,
    discovery::{self, DiscoveryConfig},
    gateway,
    p2p::{GraftRelayMode, NatKind, Node, NodeConfig},
};

#[derive(Debug, Parser)]
#[command(
    name = "graft",
    about = "Decentralized reciprocal storage/compute node"
)]
struct Cli {
    /// QUIC / iroh bind port.
    #[arg(long, default_value_t = 4101, global = true)]
    port: u16,

    /// HTTP control gateway port.
    #[arg(long, default_value_t = 5101, global = true)]
    http_port: u16,

    /// IP to bind QUIC and HTTP sockets.
    #[arg(long, default_value = "0.0.0.0", global = true)]
    bind: IpAddr,

    /// IP advertised in EndpointTickets / status (use Shadow host IP in sim).
    #[arg(long, default_value = "127.0.0.1", global = true)]
    advertise: IpAddr,

    /// Disable iroh relays and portmapper (required for Shadow / private mesh).
    /// Production deploys should leave this off so iroh can hole-punch via relays.
    #[arg(long, default_value_t = false, global = true)]
    no_relay: bool,

    /// Self-hosted iroh-relay URL (https://host:443). When set, used instead of the
    /// public n0 relay fleet. Ignored when --no-relay is set.
    #[arg(long, global = true)]
    iroh_relay_url: Option<String>,

    /// Persistent data directory (secret key, blobs, sqlite).
    #[arg(long, default_value = "./data", global = true)]
    data_dir: PathBuf,

    /// Maximum pinned blob storage in megabytes.
    #[arg(long, default_value_t = 1024, global = true)]
    quota_mb: u64,

    /// Max reciprocity debt before refusing to serve a peer (bytes).
    #[arg(long, default_value_t = 1024 * 1024, global = true)]
    max_debt_bytes: u64,

    /// Peer EndpointTicket (repeatable).
    #[arg(long = "peer", global = true)]
    peers: Vec<String>,

    /// Bootstrap node HTTP base URL for peer discovery (e.g. http://11.0.0.1:5101).
    #[arg(long, global = true)]
    bootstrap_http: Option<String>,

    /// Sim only: seconds between autonomous upload+transcode jobs (0 = disabled).
    #[cfg(feature = "sim")]
    #[arg(long, default_value_t = 0)]
    auto_upload_secs: u64,

    /// Seconds between autonomous PoS audits (0 = disabled).
    #[arg(long, default_value_t = 0)]
    auto_audit_secs: u64,

    /// Sim only: file used by --auto-upload-secs uploads.
    #[cfg(feature = "sim")]
    #[arg(long)]
    upload_file: Option<PathBuf>,

    /// Sim only: enable sim driver defaults (upload=20s, audit=15s) when intervals are 0.
    #[cfg(feature = "sim")]
    #[arg(long, default_value_t = false)]
    sim_driver: bool,

    /// Sim only, adversarial: refuse blob GET and compute jobs; fetch aggressively.
    #[cfg(feature = "sim")]
    #[arg(long, default_value_t = false, conflicts_with_all = ["corruptor", "sybil_leech"])]
    leech: bool,

    /// Sim only, adversarial: periodically zero pinned blob `.data` files.
    #[cfg(feature = "sim")]
    #[arg(long, default_value_t = false, conflicts_with = "sybil_leech")]
    corruptor: bool,

    /// Sim only: leech + refuse audits; cycle PoW identity after >=3 unique rejects.
    #[cfg(feature = "sim")]
    #[arg(long, default_value_t = false)]
    sybil_leech: bool,

    /// Require push+audit onboarding before serving brand-new peers (default true).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    work_first: bool,

    /// Static PoW difficulty (leading zero bits of BLAKE3(NodeId)). Shadow-friendly default 8; production ~16.
    #[arg(long, default_value_t = 8, global = true)]
    pow_c1: u32,

    /// Dynamic PoW difficulty (leading zero bits of BLAKE3(NodeId||nonce)). Shadow-friendly default 8; production ~16.
    #[arg(long, default_value_t = 8, global = true)]
    pow_c2: u32,

    /// Dynamic PoW hasher: `blake3` (fast, for sims) or `argon2id` (memory-hard, production).
    #[arg(long, default_value = "blake3", global = true)]
    pow_hasher: String,

    /// Target known-peer degree; PEX grows the mesh until this count (0 = disable PEX loop).
    #[arg(long, default_value_t = 16)]
    target_peers: usize,

    /// NAT class: public (direct dials OK) or cgnat (cannot dial other cgnat peers directly).
    #[arg(long, default_value = "public")]
    nat: String,

    /// CGNAT↔CGNAT relay strategy: swarm (public peers) or external (dedicated relay0).
    #[arg(long, default_value = "swarm")]
    relay_mode: String,

    /// HTTP base of the dedicated external relay (discovers relay_ticket from /status).
    #[arg(long)]
    relay_http: Option<String>,

    /// This process is a dedicated non-bartering relay server.
    #[arg(long, default_value_t = false)]
    relay_server_only: bool,

    /// Hold Vanguard quorum key shares and co-sign leases / moderation.
    #[arg(long, default_value_t = false)]
    vanguard: bool,

    /// Quorum threshold for leases and moderation receipts (default 3).
    #[arg(long, default_value_t = 3)]
    vanguard_threshold: usize,

    /// Weighted flag sum that triggers provisional pause.
    #[arg(long, default_value_t = 3.0)]
    flag_threshold: f64,

    /// Sim only: publishes a violating video for pause->revoke.
    #[cfg(feature = "sim")]
    #[arg(long, default_value_t = false)]
    bad_uploader: bool,

    /// Sim only: low-reciprocity mass-flag / comment spam.
    #[cfg(feature = "sim")]
    #[arg(long, default_value_t = false)]
    brigader: bool,

    /// Geographic region label (na-east, na-west, eu, apac).
    #[arg(long, default_value = "unknown", global = true)]
    region: String,

    /// Bind address for the token-protected control plane (SPA/API/playback). Loopback only
    /// unless GRAFT_CONTROL_ALLOW_REMOTE=1; token lives in <data-dir>/control.token.
    #[arg(long, default_value = "127.0.0.1:7101")]
    http_listen: String,
}

#[cfg(feature = "sim")]
fn wipe_identity(data_dir: &std::path::Path) {
    for name in ["secret.key", "pow.nonce"] {
        let path = data_dir.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => info!("wiped identity file {}", path.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => warn!("failed to wipe {}: {err}", path.display()),
        }
    }
}

/// Simulation roles from the CLI (only exists in `sim` builds).
#[cfg(feature = "sim")]
fn adversary_from(cli: &Cli) -> Adversary {
    let corruptor = cli.corruptor && !cli.relay_server_only;
    let sybil_leech = cli.sybil_leech && !cli.relay_server_only;
    let leech = (cli.leech || sybil_leech) && !corruptor && !cli.relay_server_only;
    Adversary {
        leech: leech && !sybil_leech,
        corruptor,
        sybil_leech,
        bad_uploader: cli.bad_uploader && !cli.relay_server_only,
        brigader: cli.brigader && !cli.relay_server_only,
    }
}

#[cfg(not(feature = "sim"))]
fn adversary_from(_cli: &Cli) -> Adversary {
    Adversary::default()
}

fn build_config(cli: &Cli) -> NodeConfig {
    let nat = NatKind::parse(&cli.nat);
    let relay_mode = GraftRelayMode::parse(&cli.relay_mode);
    NodeConfig {
        port: cli.port,
        http_port: cli.http_port,
        bind: cli.bind,
        advertise: cli.advertise,
        no_relay: cli.no_relay,
        iroh_relay_url: cli.iroh_relay_url.clone(),
        data_dir: cli.data_dir.clone(),
        quota_mb: cli.quota_mb,
        max_debt_bytes: cli.max_debt_bytes,
        peers: cli.peers.clone(),
        adversary: adversary_from(cli),
        work_first: cli.work_first && !cli.relay_server_only,
        pow_c1: cli.pow_c1,
        pow_c2: cli.pow_c2,
        pow_hasher: cli.pow_hasher.clone(),
        nat,
        relay_mode,
        relay_http: cli.relay_http.clone(),
        relay_server_only: cli.relay_server_only,
        vanguard: cli.vanguard && !cli.relay_server_only,
        vanguard_threshold: cli.vanguard_threshold.max(1),
        flag_threshold: cli.flag_threshold,
        region: cli.region.clone(),
        http_listen: cli.http_listen.clone(),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    let mut auto_audit_secs = cli.auto_audit_secs;
    #[cfg(feature = "sim")]
    let mut auto_upload_secs = cli.auto_upload_secs;
    #[cfg(feature = "sim")]
    if cli.sim_driver {
        if auto_upload_secs == 0 {
            auto_upload_secs = 20;
        }
        if auto_audit_secs == 0 {
            auto_audit_secs = 15;
        }
    }

    let config = build_config(&cli);
    let sybil_leech = config.adversary.sybil_leech();

    // Dedicated relay servers do not run discovery audits or the sim workload.
    if cli.relay_server_only {
        #[cfg(feature = "sim")]
        {
            auto_upload_secs = 0;
        }
        auto_audit_secs = 0;
    }

    loop {
        let (reset_tx, mut reset_rx) = tokio::sync::watch::channel(false);
        // Keep a sender alive for non-sybil nodes so wait_for does not complete
        // on channel close and falsely trigger the restart loop.
        let _reset_tx_keep = reset_tx.clone();

        let node = Node::start(config.clone()).await?;
        let status = node.status()?;
        info!(
            "ready node_id={} ticket={} peers={:?} max_debt_bytes={} advertise={} work_first={} nat={} relay_mode={} region={}",
            status.node_id,
            status.ticket,
            status.peers,
            status.max_debt_bytes,
            config.advertise,
            config.work_first,
            config.nat.as_str(),
            config.relay_mode.as_str(),
            config.region
        );

        let node = Arc::new(node);
        let mut drivers = vec![discovery::spawn(
            node.clone(),
            DiscoveryConfig {
                bootstrap_http: cli.bootstrap_http.clone(),
                relay_http: cli.relay_http.clone(),
                auto_audit_secs,
                target_peers: if cli.relay_server_only {
                    0
                } else {
                    cli.target_peers
                },
            },
        )];
        #[cfg(feature = "sim")]
        drivers.push(sim_driver::spawn(
            node.clone(),
            SimDriverConfig {
                bootstrap_http: cli.bootstrap_http.clone(),
                auto_upload_secs,
                auto_audit_secs,
                upload_file: cli.upload_file.clone(),
                leech: config.adversary.leech(),
                sybil_leech,
                reset_tx: sybil_leech.then_some(reset_tx),
            },
        ));
        #[cfg(not(feature = "sim"))]
        drop(reset_tx);

        let mut http = tokio::spawn(gateway::serve(node.clone(), config.bind, config.http_port));

        // Always bind the unified SPA+API router on --http-listen (default 127.0.0.1:7101).
        let mut gateway_http = Some(tokio::spawn(gateway::serve_listen(
            node.clone(),
            config.http_listen.clone(),
        )));

        let exit_reason = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("shutdown signal received");
                "ctrl_c"
            }
            res = &mut http => {
                match res {
                    Ok(Ok(())) => {
                        info!("http gateway exited");
                        "http"
                    }
                    Ok(Err(err)) => {
                        drivers.iter().for_each(|d| d.abort());
                        if let Some(h) = gateway_http.take() {
                            h.abort();
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if let Some(node) = Arc::into_inner(node) {
                            let _ = node.shutdown().await;
                        }
                        return Err(err);
                    }
                    Err(err) => {
                        drivers.iter().for_each(|d| d.abort());
                        if let Some(h) = gateway_http.take() {
                            h.abort();
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if let Some(node) = Arc::into_inner(node) {
                            let _ = node.shutdown().await;
                        }
                        return Err(err.into());
                    }
                }
            }
            res = async {
                if let Some(h) = gateway_http.as_mut() {
                    h.await
                } else {
                    std::future::pending().await
                }
            } => {
                match res {
                    Ok(Ok(())) => {
                        info!("gateway exited");
                        "gateway_http"
                    }
                    Ok(Err(err)) => {
                        drivers.iter().for_each(|d| d.abort());
                        http.abort();
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if let Some(node) = Arc::into_inner(node) {
                            let _ = node.shutdown().await;
                        }
                        return Err(err);
                    }
                    Err(err) => {
                        drivers.iter().for_each(|d| d.abort());
                        http.abort();
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if let Some(node) = Arc::into_inner(node) {
                            let _ = node.shutdown().await;
                        }
                        return Err(err.into());
                    }
                }
            }
            ok = reset_rx.wait_for(|v| *v), if sybil_leech => {
                if ok.is_ok() {
                    info!("sybil_reset requested by sim driver");
                    "sybil_reset"
                } else {
                    "ctrl_c"
                }
            }
        };

        http.abort();
        if let Some(h) = gateway_http.take() {
            h.abort();
        }
        drivers.iter().for_each(|d| d.abort());
        // Give aborting tasks a moment to drop Arc refs.
        tokio::time::sleep(Duration::from_millis(50)).await;
        match Arc::into_inner(node) {
            Some(node) => {
                if let Err(err) = node.shutdown().await {
                    warn!("node shutdown after {exit_reason}: {err:#}");
                }
            }
            None => warn!("node Arc still held after {exit_reason}; skipping clean shutdown"),
        }

        #[cfg(feature = "sim")]
        if exit_reason == "sybil_reset" {
            wipe_identity(&config.data_dir);
            continue;
        }
        break;
    }

    Ok(())
}
