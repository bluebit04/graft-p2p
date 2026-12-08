//! In-process Graft node + loopback media gateway for libVLC.

use std::{
    net::{IpAddr, TcpListener},
    sync::Arc,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use graft::{
    gateway,
    p2p::{GraftRelayMode, NatKind, Node, NodeConfig},
};
use parking_lot::Mutex;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::settings::{node_data_dir, DesktopSettings};

const DESKTOP_QUIC_PORT: u16 = 4121;
const DESKTOP_HTTP_PORT: u16 = 5121;
const MEDIA_PORT_START: u16 = 7101;

struct Running {
    node: Arc<Node>,
    media_task: JoinHandle<Result<()>>,
}

pub struct NodeHandle {
    running: tokio::sync::Mutex<Option<Running>>,
    media_base: Mutex<String>,
    /// Control-plane bearer token (also the media `?token=`); never leaves
    /// this process except as part of loopback media URLs.
    media_token: Mutex<String>,
}

impl NodeHandle {
    pub fn new() -> Self {
        Self {
            running: tokio::sync::Mutex::new(None),
            media_base: Mutex::new("http://127.0.0.1:7101".into()),
            media_token: Mutex::new(String::new()),
        }
    }

    pub fn media_base(&self) -> String {
        self.media_base.lock().clone()
    }

    pub fn media_token(&self) -> String {
        self.media_token.lock().clone()
    }

    /// `{base}{path}?token=…` for loopback media (players cannot send headers).
    pub fn media_url(&self, path: &str) -> String {
        format!("{}{path}?token={}", self.media_base(), self.media_token())
    }

    pub async fn node(&self) -> Result<Arc<Node>> {
        self.running
            .lock()
            .await
            .as_ref()
            .map(|r| r.node.clone())
            .context("graft node not started")
    }

    pub async fn start(&self, settings: &DesktopSettings) -> Result<()> {
        self.stop().await;
        let media_port = pick_loopback_port(MEDIA_PORT_START)?;
        let listen = format!("127.0.0.1:{media_port}");
        let media_base = format!("http://{listen}");
        let config = config_from_settings(settings, &listen)?;

        let node = Node::start(config).await.context("Node::start")?;
        let node = Arc::new(node);
        let token = gateway::load_or_create_token(node.data_dir()).context("control token")?;
        let media_task = tokio::spawn(gateway::serve_listen(node.clone(), listen));
        // Give the listener a moment; fail fast if it already exited.
        tokio::time::sleep(Duration::from_millis(80)).await;
        if media_task.is_finished() {
            match media_task.await {
                Ok(Ok(())) => bail!("media gateway exited immediately"),
                Ok(Err(err)) => return Err(err).context("media gateway"),
                Err(err) => return Err(err).context("media gateway join"),
            }
        }

        *self.media_base.lock() = media_base.clone();
        *self.media_token.lock() = token;
        *self.running.lock().await = Some(Running { node, media_task });
        info!("in-process graft node ready media={media_base}");
        Ok(())
    }

    pub async fn stop(&self) {
        let Some(running) = self.running.lock().await.take() else {
            return;
        };
        running.media_task.abort();
        let _ = running.media_task.await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        match Arc::try_unwrap(running.node) {
            Ok(node) => {
                if let Err(err) = node.shutdown().await {
                    warn!("node shutdown: {err:#}");
                }
            }
            Err(arc) => {
                warn!(
                    "node Arc still held (strong={}); dropping without clean shutdown",
                    Arc::strong_count(&arc)
                );
            }
        }
        info!("in-process graft node stopped");
    }

    pub async fn restart(&self, settings: &DesktopSettings) -> Result<()> {
        self.start(settings).await
    }
}

fn config_from_settings(settings: &DesktopSettings, http_listen: &str) -> Result<NodeConfig> {
    let data_dir = node_data_dir()?;
    let advertise: IpAddr = settings
        .advertise
        .trim()
        .parse()
        .with_context(|| format!("advertise IP {}", settings.advertise))?;
    let peers = validate_bootstrap_peers(&settings.bootstrap_peers)?;
    Ok(NodeConfig {
        port: DESKTOP_QUIC_PORT,
        http_port: DESKTOP_HTTP_PORT,
        // QUIC must accept Tailscale/mesh dials; media HTTP stays loopback-only.
        bind: "0.0.0.0".parse().unwrap(),
        advertise,
        no_relay: true,
        data_dir,
        quota_mb: settings.quota_mb.max(64),
        max_debt_bytes: settings.max_debt_bytes.max(1024),
        peers,
        leech: false,
        corruptor: false,
        sybil_leech: false,
        work_first: settings.work_first,
        pow_c1: 8,
        pow_c2: 8,
        nat: NatKind::parse(&settings.nat),
        relay_mode: GraftRelayMode::parse("swarm"),
        relay_http: None,
        relay_server_only: false,
        vanguard: false,
        vanguard_threshold: 3,
        flag_threshold: 3.0,
        bad_uploader: false,
        brigader: false,
        region: settings.region.clone(),
        http_listen: http_listen.to_string(),
    })
}

/// Reject bare IPs; accept EndpointTicket / EndpointId@host:port forms.
pub fn validate_bootstrap_peers(peers: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in peers {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        if looks_like_bare_ip(s) {
            bail!(
                "bootstrap peer {s:?} looks like an IP address; paste a VPS EndpointTicket \
                 (from `./deploy/fetch-vps-ticket.sh vps`), not the host IP"
            );
        }
        if !(s.starts_with("endpoint") || s.contains('@')) {
            bail!(
                "bootstrap peer {s:?} is not a ticket; expected EndpointTicket \
                 (starts with \"endpoint\") or EndpointId@host:port"
            );
        }
        out.push(s.to_string());
    }
    Ok(out)
}

fn looks_like_bare_ip(s: &str) -> bool {
    s.parse::<IpAddr>().is_ok()
}

fn pick_loopback_port(start: u16) -> Result<u16> {
    for port in start..start.saturating_add(50) {
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
    bail!("no free loopback port near {start}")
}
