//! iroh Endpoint + iroh-blobs protocol setup, peer management, and audits.

#![allow(dead_code)]

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::sync::MutexExt;
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey,
    TransportAddr,
    address_lookup::memory::MemoryLookup,
    endpoint::{PortmapperConfig, presets},
    protocol::Router,
};
use iroh_blobs::{
    BlobsProtocol, Hash,
    provider::events::{
        AbortReason, ConnectMode, EventMask, EventSender, ProviderMessage, RequestMode,
        RequestUpdate,
    },
    store::fs::FsStore,
};
use iroh_tickets::endpoint::EndpointTicket;
use tracing::{info, warn};

use crate::{
    audit::{self, AUDIT_ALPN, AuditOutcome, AuditProtocol, Counters},
    comments::{COMMENTS_ALPN, CommentStore, CommentsProtocol},
    compute::{self, COMPUTE_ALPN, ComputeMsg, ComputeProtocol, ComputeReply},
    lease::{self, HolderDirectory, LEASE_ALPN, LeaseProtocol},
    moderation::{self, SharedFlags},
    pex::{self, PEX_ALPN, PexProtocol},
    pow::{self, ID_ALPN, IdentityProtocol, PowConfig, PowHasher},
    reciprocity::{PeerLedgerStatus, ReciprocityLedger},
    relay::{self, RELAY_ALPN, RelayProtocol},
    reputation::{FlowReport, MAX_REPORTS, ReputationView},
    storage::{BlobStorage, PinInfo},
    vanguard::{self, DEFAULT_THRESHOLD, SharedVanguard},
    whisper::{self, WHISPER_ALPN, WhisperProtocol},
};

/// Local / peer NAT class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatKind {
    Public,
    Cgnat,
}

impl NatKind {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "cgnat" => Self::Cgnat,
            _ => Self::Public,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Cgnat => "cgnat",
        }
    }

    pub fn is_cgnat(self) -> bool {
        matches!(self, Self::Cgnat)
    }
}

/// How CGNAT↔CGNAT traffic is relayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraftRelayMode {
    External,
    Swarm,
}

impl GraftRelayMode {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "external" => Self::External,
            _ => Self::Swarm,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::External => "external",
            Self::Swarm => "swarm",
        }
    }
}

/// How many distinct peer holders we want for HLS artifacts (excluding origin pin).
pub const REPLICATION_FACTOR: usize = 2;
/// Peers a fresh content announce is pushed to directly.
const ANNOUNCE_FANOUT: usize = 64;
/// Extra attempts an inconclusive audit gets before the peer is contained.
const AUDIT_REVERIFY: u32 = 2;
const ANNOUNCE_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Runtime configuration for a graft node.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub port: u16,
    pub http_port: u16,
    /// Socket bind IP for QUIC and HTTP (default 0.0.0.0).
    pub bind: IpAddr,
    /// IP advertised in EndpointTickets / status (default 127.0.0.1).
    pub advertise: IpAddr,
    /// Keep traffic on direct dials only (no public relays / portmapper).
    pub no_relay: bool,
    /// Optional self-hosted iroh relay base URL (e.g. https://relay.example:443).
    pub iroh_relay_url: Option<String>,
    pub data_dir: PathBuf,
    pub quota_mb: u64,
    pub max_debt_bytes: u64,
    pub peers: Vec<String>,
    /// Simulation-only adversarial roles (zero-sized unless built with `sim`).
    pub adversary: crate::adversary::Adversary,
    /// Require push+audit onboarding before serving brand-new peers.
    pub work_first: bool,
    /// Static PoW leading-zero bits (BLAKE3(NodeId)).
    pub pow_c1: u32,
    /// Dynamic PoW leading-zero bits (BLAKE3(NodeId||nonce)).
    pub pow_c2: u32,
    /// Dynamic PoW hasher name (`blake3` or `argon2id`).
    pub pow_hasher: String,
    pub nat: NatKind,
    pub relay_mode: GraftRelayMode,
    /// Dedicated external relay HTTP base (discover ticket from /status).
    pub relay_http: Option<String>,
    /// This process only serves /graft/relay/1 (external relay0).
    pub relay_server_only: bool,
    /// Hold Vanguard quorum shares and issue leases / moderation.
    pub vanguard: bool,
    pub vanguard_threshold: usize,
    pub flag_threshold: f64,
    /// Geographic region label (na-east, …).
    pub region: String,
    pub http_listen: String,
}

/// Peer ticket entry exposed for bootstrap gossip.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PeerTicketInfo {
    pub node_id: String,
    pub ticket: String,
    #[serde(default = "default_nat_public")]
    pub nat: String,
    #[serde(default = "default_region_unknown")]
    pub region: String,
}

fn default_nat_public() -> String {
    "public".into()
}

fn default_region_unknown() -> String {
    "unknown".into()
}

/// Snapshot returned by status endpoints / CLI logging.
#[derive(Debug, Clone, serde::Serialize)]
pub struct NodeStatus {
    pub node_id: String,
    pub ticket: String,
    pub quic_addr: String,
    pub http_port: u16,
    pub peers: Vec<String>,
    pub peer_tickets: Vec<PeerTicketInfo>,
    pub used_bytes: u64,
    pub quota_bytes: u64,
    pub max_debt_bytes: u64,
    pub ledger: Vec<PeerLedgerStatus>,
    pub pins: Vec<PinInfo>,
    pub nat: String,
    pub relay_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_ticket: Option<String>,
    pub vanguard: bool,
    #[serde(default)]
    pub vanguard_tickets: Vec<String>,
    #[serde(default)]
    pub region: String,
    /// Named event counters (audit outcomes, onboarding results, responder reasons).
    #[serde(default)]
    pub counters: std::collections::BTreeMap<String, u64>,
}

/// Playable library entry for the gateway catalog.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CatalogItem {
    #[serde(rename = "type")]
    pub kind: String,
    pub manifest_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_count: Option<usize>,
    pub blocked: bool,
}

/// Feed card for the media SPA.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FeedItem {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub manifest_hash: String,
    pub title: String,
    pub description: String,
    pub creator_pubkey: String,
    pub peer_count: usize,
    pub moderation_state: String,
    pub pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CommentNode {
    pub msg_hash: String,
    pub parent_msg_hash: String,
    pub author_pubkey: String,
    pub body: String,
    pub ts_ms: u64,
    pub upvotes: f64,
    pub hidden: bool,
    pub replies: Vec<CommentNode>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ItemDetail {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub manifest_hash: String,
    pub title: String,
    pub description: String,
    pub tags: Vec<String>,
    pub creator_pubkey: String,
    pub moderation_state: String,
    pub pinned: bool,
    pub playback_allowed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    pub created_at_ms: u64,
    pub segment_count: usize,
    pub comments: Vec<CommentNode>,
    pub is_vanguard: bool,
    pub is_creator: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct NodeApiStatus {
    pub peer_id: String,
    pub region: String,
    pub nat_mode: String,
    pub relay_mode: String,
    pub peers: Vec<PeerRtt>,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub ratio: f64,
    pub vanguard: bool,
    pub peer_count: usize,
    pub seeding_paused: bool,
    pub used_bytes: u64,
    pub quota_bytes: u64,
}

/// Library row for desktop Library & Pins.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LibraryItem {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub manifest_hash: String,
    pub size_bytes: u64,
    pub storage_pinned: bool,
    pub feed_pinned: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LibrarySnapshot {
    pub used_bytes: u64,
    pub quota_bytes: u64,
    pub items: Vec<LibraryItem>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct StoragePinResult {
    pub id: String,
    pub storage_pinned: bool,
    pub pinned_hashes: usize,
    pub used_bytes: u64,
    pub quota_bytes: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PeerRtt {
    pub peer_id: String,
    pub region: String,
    pub rtt_ms: Option<f64>,
}

/// Result of a verified peer blob fetch.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FetchResult {
    pub hash: String,
    pub size: u64,
    pub verified: bool,
    pub pinned: bool,
}

/// Result of a Proof-of-Storage audit.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AuditResult {
    pub passed: bool,
    /// `AuditOutcome::as_str()`: `pass | mismatch | missing_blob | unreadable | refused |
    /// offline | indeterminate`.
    pub outcome: String,
    /// The responder's stated reason, when it answered at all.
    pub reason: Option<String>,
    pub peer_id: String,
    pub hash: String,
    pub offset: u64,
    pub length: u32,
    pub trust_score: u64,
    pub throttled: bool,
    pub audits_passed: u64,
    pub audits_failed: u64,
    pub audits_timeout: u64,
}

/// Result of upload + HLS transcode + replication.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TranscodeUploadResult {
    pub raw_hash: String,
    pub manifest_hash: String,
    pub worker: String,
    pub segments: Vec<SegmentInfoJson>,
    #[serde(default)]
    pub video_id: Option<String>,
    #[serde(default)]
    pub capsule_hash: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SegmentInfoJson {
    pub name: String,
    pub hash: String,
    pub size: u64,
}

/// Running P2P node: endpoint, blobs router, quota store, and peer book.
#[derive(Debug)]
pub struct Node {
    router: Router,
    storage: Arc<BlobStorage>,
    ledger: Arc<ReciprocityLedger>,
    memory_lookup: MemoryLookup,
    known_peers: Arc<Mutex<BTreeSet<EndpointId>>>,
    peer_addrs: Arc<Mutex<HashMap<EndpointId, EndpointAddr>>>,
    priority_audit: Arc<Mutex<HashSet<EndpointId>>>,
    recent_timeout: Arc<Mutex<HashSet<EndpointId>>>,
    pow: Arc<PowConfig>,
    work_dir: PathBuf,
    data_dir: PathBuf,
    advertise: IpAddr,
    http_port: u16,
    quic_port: u16,
    max_debt_bytes: u64,
    adversary: crate::adversary::Adversary,
    counters: Arc<Counters>,
    work_first: bool,
    onboard_inflight: Arc<Mutex<HashSet<EndpointId>>>,
    onboard_tx: tokio::sync::mpsc::UnboundedSender<EndpointId>,
    nat: NatKind,
    relay_mode: GraftRelayMode,
    relay_server_only: bool,
    peer_nats: Arc<Mutex<HashMap<EndpointId, bool>>>,
    /// Cached external / discovered relay endpoint.
    external_relay: Arc<Mutex<Option<EndpointAddr>>>,
    vanguard: SharedVanguard,
    flags: SharedFlags,
    comments: Arc<CommentStore>,
    is_vanguard: bool,
    /// Known vanguard endpoint tickets for escrow / lease.
    vanguard_tickets: Arc<Mutex<Vec<EndpointAddr>>>,
    region: String,
    peer_regions: Arc<Mutex<HashMap<EndpointId, String>>>,
    peer_rtt_ms: Arc<Mutex<HashMap<EndpointId, f64>>>,
    /// Content announces from local publish + whisper gossip.
    content_announces: crate::whisper::SharedAnnounces,
    /// Explicitly unpinned content ids (still may exist on disk until GC).
    unpinned: Arc<Mutex<HashSet<String>>>,
    /// When true, refuse outbound blob GETs (tray Pause Seeding).
    seeding_paused: Arc<AtomicBool>,
    /// In-memory content keys keyed by video id, valid until the lease expiry
    /// (ms since epoch). Never persisted.
    key_cache: Arc<Mutex<HashMap<String, ([u8; 32], u64)>>>,
    /// Serializes lease acquisition so a burst of segment requests asks the
    /// holders once.
    key_fetch: tokio::sync::Mutex<()>,
    /// Subjective BarterCast graph (local ledger + gossip).
    reputation: Arc<Mutex<ReputationView>>,
}

impl Node {
    /// Boot endpoint, FsStore, blobs protocol, audit/compute ALPN, and register peers.
    pub async fn start(config: NodeConfig) -> Result<Self> {
        std::fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("create data dir {}", config.data_dir.display()))?;
        let work_dir = config.data_dir.join("compute");
        std::fs::create_dir_all(&work_dir)?;

        let hasher = PowHasher::parse(&config.pow_hasher).unwrap_or(PowHasher::Blake3);
        let (secret_key, pow) =
            PowConfig::load(&config.data_dir, config.pow_c1, config.pow_c2, hasher)?;
        let storage = Arc::new(BlobStorage::open(&config.data_dir, config.quota_mb).await?);
        let ledger = Arc::new(ReciprocityLedger::open(&config.data_dir)?);
        let known_peers = Arc::new(Mutex::new(BTreeSet::new()));
        let peer_addrs = Arc::new(Mutex::new(HashMap::new()));
        let priority_audit = Arc::new(Mutex::new(HashSet::new()));
        let recent_timeout = Arc::new(Mutex::new(HashSet::new()));
        let onboard_inflight = Arc::new(Mutex::new(HashSet::new()));
        let peer_nats: Arc<Mutex<HashMap<EndpointId, bool>>> = Arc::new(Mutex::new(HashMap::new()));
        let peer_regions: Arc<Mutex<HashMap<EndpointId, String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let peer_rtt_ms: Arc<Mutex<HashMap<EndpointId, f64>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let external_relay: Arc<Mutex<Option<EndpointAddr>>> = Arc::new(Mutex::new(None));
        let vanguard = vanguard::new_shared(config.vanguard, config.vanguard_threshold);
        let flags = moderation::new_shared(config.flag_threshold);
        let comments = Arc::new(CommentStore::open(&config.data_dir)?);
        let vanguard_tickets: Arc<Mutex<Vec<EndpointAddr>>> = Arc::new(Mutex::new(Vec::new()));
        let refuse_serve = config.adversary.leech() || config.relay_server_only;
        let seeding_paused = Arc::new(AtomicBool::new(false));
        let local_cgnat = config.nat.is_cgnat();
        let offer_relay = config.relay_server_only
            || (!local_cgnat
                && matches!(
                    config.relay_mode,
                    GraftRelayMode::Swarm | GraftRelayMode::External
                ));
        // External mode: only relay_server_only accepts circuits.
        let accept_relay = config.relay_server_only
            || (!local_cgnat && matches!(config.relay_mode, GraftRelayMode::Swarm));

        let mut peer_addrs_vec = Vec::new();
        for peer in &config.peers {
            let addr = parse_peer_addr(peer)?;
            peer_addrs_vec.push(addr);
        }
        let memory_lookup = MemoryLookup::from_endpoint_info(peer_addrs_vec.clone());

        let bind_addr = SocketAddr::new(config.bind, config.port);
        let (iroh_relay_mode, portmapper) = if config.no_relay {
            // Shadow and private-mesh runs: no n0 relays, no portmapper.
            (RelayMode::Disabled, PortmapperConfig::Disabled)
        } else if let Some(url) = config.iroh_relay_url.as_deref() {
            let relay_url: RelayUrl = url
                .parse()
                .map_err(|e| anyhow::anyhow!("bad --iroh-relay-url {url}: {e}"))?;
            (
                RelayMode::Custom(RelayMap::from(relay_url)),
                PortmapperConfig::default(),
            )
        } else {
            // Production default: n0 relay fleet + portmapper for NAT traversal.
            (RelayMode::Default, PortmapperConfig::default())
        };
        info!(
            "iroh transport: relay={} portmapper={} custom_url={:?}",
            if config.no_relay {
                "disabled"
            } else if config.iroh_relay_url.is_some() {
                "custom"
            } else {
                "default"
            },
            if config.no_relay { "off" } else { "on" },
            config.iroh_relay_url,
        );
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(secret_key)
            .relay_mode(iroh_relay_mode)
            .portmapper_config(portmapper)
            .clear_ip_transports()
            .bind_addr(bind_addr)?
            .address_lookup(memory_lookup.clone())
            .bind()
            .await
            .context("bind iroh endpoint")?;

        let local_id = endpoint.id();
        info!(
            "graft node online: EndpointId={local_id} pow_c1={} pow_c2={} nat={} relay_mode={}",
            pow.c1,
            pow.c2,
            config.nat.as_str(),
            config.relay_mode.as_str()
        );

        let (onboard_tx, mut onboard_rx) = tokio::sync::mpsc::unbounded_channel::<EndpointId>();
        let events = spawn_provider_gate(
            ledger.clone(),
            config.max_debt_bytes,
            refuse_serve,
            seeding_paused.clone(),
            config.work_first,
            onboard_tx.clone(),
            onboard_inflight.clone(),
        );
        let blobs = BlobsProtocol::new(storage.store(), Some(events));
        let counters = Arc::new(Counters::default());
        let audit = AuditProtocol::new(storage.clone(), config.adversary, counters.clone());
        let compute = ComputeProtocol::new(
            storage.clone(),
            ledger.clone(),
            endpoint.clone(),
            memory_lookup.clone(),
            work_dir.clone(),
            refuse_serve,
        );
        let local_quic_addr = format!("{}:{}", config.advertise, config.port);
        let identity = IdentityProtocol::new(
            pow.nonce,
            pow.c1,
            pow.c2,
            pow.hasher,
            local_cgnat,
            config.region.clone(),
            local_quic_addr.clone(),
            known_peers.clone(),
            peer_addrs.clone(),
            peer_nats.clone(),
            peer_regions.clone(),
            memory_lookup.clone(),
        );
        let content_announces: crate::whisper::SharedAnnounces =
            Arc::new(Mutex::new(HashMap::new()));
        let reputation: crate::whisper::SharedReputation =
            Arc::new(Mutex::new(ReputationView::new()));
        let whisper = WhisperProtocol::new(
            ledger.clone(),
            priority_audit.clone(),
            vanguard.clone(),
            flags.clone(),
            config.max_debt_bytes,
            content_announces.clone(),
            reputation.clone(),
            *local_id.as_bytes(),
        );
        let lease_proto = LeaseProtocol::new(endpoint.secret_key().clone(), vanguard.clone());
        let comments_proto = CommentsProtocol::new(comments.clone(), ledger.clone(), pow.clone());
        let pex = PexProtocol::new(
            ledger.clone(),
            peer_addrs.clone(),
            peer_nats.clone(),
            peer_regions.clone(),
            priority_audit.clone(),
            local_id,
            config.nat.as_str().to_string(),
        );
        let endpoint_for_relay = endpoint.clone();
        let mut router_builder = Router::builder(endpoint)
            .accept(iroh_blobs::ALPN, blobs)
            .accept(AUDIT_ALPN, audit)
            .accept(COMPUTE_ALPN, compute)
            .accept(ID_ALPN, identity)
            .accept(WHISPER_ALPN, whisper)
            .accept(PEX_ALPN, pex)
            .accept(LEASE_ALPN, lease_proto)
            .accept(COMMENTS_ALPN, comments_proto);
        if accept_relay {
            let relay_proto = RelayProtocol::new(
                endpoint_for_relay,
                storage.clone(),
                ledger.clone(),
                config.max_debt_bytes,
                config.relay_server_only,
            );
            router_builder = router_builder.accept(RELAY_ALPN, relay_proto);
            info!("accepting {RELAY_ALPN:?} (relay server)");
        }
        let _ = offer_relay;
        let router = router_builder.spawn();

        let node = Self {
            router,
            storage,
            ledger,
            memory_lookup,
            known_peers,
            peer_addrs,
            priority_audit,
            recent_timeout,
            pow,
            work_dir,
            data_dir: config.data_dir.clone(),
            advertise: config.advertise,
            http_port: config.http_port,
            quic_port: config.port,
            max_debt_bytes: config.max_debt_bytes,
            adversary: config.adversary,
            counters,
            work_first: config.work_first,
            onboard_inflight,
            onboard_tx: onboard_tx.clone(),
            nat: config.nat,
            relay_mode: config.relay_mode,
            relay_server_only: config.relay_server_only,
            peer_nats,
            external_relay,
            vanguard,
            flags,
            comments,
            is_vanguard: config.vanguard,
            vanguard_tickets,
            region: config.region.clone(),
            peer_regions,
            peer_rtt_ms,
            content_announces,
            unpinned: Arc::new(Mutex::new(HashSet::new())),
            seeding_paused,
            key_cache: Arc::new(Mutex::new(HashMap::new())),
            key_fetch: tokio::sync::Mutex::new(()),
            reputation,
        };

        // Background work-first onboarding worker.
        {
            let endpoint = node.endpoint().clone();
            let storage = node.storage.clone();
            let ledger = node.ledger.clone();
            let peer_addrs = node.peer_addrs.clone();
            let inflight = node.onboard_inflight.clone();
            let counters = node.counters.clone();
            let ticket = node.ticket().to_string();
            tokio::spawn(async move {
                // Peers that keep failing onboarding (leeches, dead links) are retried
                // with exponential backoff instead of on every blocked GET.
                let mut cooling: HashMap<EndpointId, (std::time::Instant, u32)> = HashMap::new();
                while let Some(peer_id) = onboard_rx.recv().await {
                    if let Some((until, _)) = cooling.get(&peer_id)
                        && std::time::Instant::now() < *until
                    {
                        counters.inc("onboard.backoff");
                        inflight.lock_safe().remove(&peer_id);
                        continue;
                    }
                    let result = run_onboard_peer(
                        &endpoint,
                        &storage,
                        &ledger,
                        &peer_addrs,
                        &inflight,
                        &counters,
                        &ticket,
                        peer_id,
                    )
                    .await;
                    match result {
                        Ok(OnboardOutcome::Onboarded | OnboardOutcome::NothingToPush) => {
                            cooling.remove(&peer_id);
                        }
                        Ok(OnboardOutcome::Failed) => {
                            let fails = cooling.get(&peer_id).map_or(0, |(_, n)| *n) + 1;
                            cooling.insert(
                                peer_id,
                                (std::time::Instant::now() + onboard_backoff(fails), fails),
                            );
                        }
                        Err(err) => {
                            inflight.lock_safe().remove(&peer_id);
                            warn!("onboard_peer {peer_id} err={err:#}");
                        }
                    }
                }
            });
        }

        for addr in peer_addrs_vec {
            // CLI --peer is also the bootstrap/Vanguard seed when HTTP bootstrap is loopback-only.
            node.remember_vanguard(addr.clone());
            node.remember_peer(addr.clone());
            if let Err(err) = node.connect_peer(addr).await {
                warn!("initial peer connect failed: {err:#}");
            }
        }

        #[cfg(feature = "sim")]
        if node.adversary.corruptor() {
            spawn_corruptor(node.storage.clone(), node.data_dir.clone());
        }

        info!(
            "node ticket={} quic={}:{} http={}:{} work_first={}",
            node.ticket(),
            node.advertise,
            node.quic_port,
            node.advertise,
            node.http_port,
            node.work_first
        );

        Ok(node)
    }

    pub fn is_leech(&self) -> bool {
        self.adversary.leech()
    }

    pub fn is_sybil_leech(&self) -> bool {
        self.adversary.sybil_leech()
    }

    pub fn is_corruptor(&self) -> bool {
        self.adversary.corruptor()
    }

    pub fn work_first(&self) -> bool {
        self.work_first
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn endpoint(&self) -> &Endpoint {
        self.router.endpoint()
    }

    pub fn storage(&self) -> &BlobStorage {
        &self.storage
    }

    pub fn store(&self) -> &FsStore {
        self.storage.store()
    }

    pub fn ledger(&self) -> &ReciprocityLedger {
        &self.ledger
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint().id()
    }

    pub fn max_debt_bytes(&self) -> u64 {
        self.max_debt_bytes
    }

    pub fn ticket(&self) -> EndpointTicket {
        EndpointTicket::new(self.local_addr())
    }

    pub fn local_addr(&self) -> EndpointAddr {
        let mut addr = self.endpoint().addr();
        addr.addrs.insert(TransportAddr::Ip(SocketAddr::new(
            self.advertise,
            self.quic_port,
        )));
        addr
    }

    pub fn advertise_ip(&self) -> IpAddr {
        self.advertise
    }

    fn remember_peer(&self, addr: EndpointAddr) {
        let id = addr.id;
        self.memory_lookup.add_endpoint_info(addr.clone());
        self.known_peers.lock_safe().insert(id);
        self.peer_addrs.lock_safe().insert(id, addr);
        let _ = self.ledger.ensure_peer(&id.to_string());
    }

    pub fn remember_peer_nat(&self, id: EndpointId, cgnat: bool) {
        self.peer_nats.lock_safe().insert(id, cgnat);
    }

    pub fn remember_peer_nat_public(&self, id: EndpointId) {
        self.remember_peer_nat(id, false);
    }

    pub fn peer_is_cgnat(&self, id: EndpointId) -> bool {
        self.peer_nats
            .lock_safe()
            .get(&id)
            .copied()
            .unwrap_or(false)
    }

    pub fn set_external_relay(&self, addr: EndpointAddr) {
        *self.external_relay.lock_safe() = Some(addr);
    }

    pub fn nat(&self) -> NatKind {
        self.nat
    }

    pub fn relay_mode(&self) -> GraftRelayMode {
        self.relay_mode
    }

    pub fn is_relay_server_only(&self) -> bool {
        self.relay_server_only
    }

    /// Pick a public relay peer for CGNAT↔CGNAT traffic.
    pub fn pick_relay_addr(&self) -> Option<EndpointAddr> {
        self.pick_relay_addrs(1).into_iter().next()
    }

    /// Up to `n` distinct public relay candidates (external mode returns at most one).
    pub fn pick_relay_addrs(&self, n: usize) -> Vec<EndpointAddr> {
        if let Some(addr) = self.external_relay.lock_safe().clone() {
            return vec![addr];
        }
        if !matches!(self.relay_mode, GraftRelayMode::Swarm) || n == 0 {
            return Vec::new();
        }
        let addrs = self.peer_addrs.lock_safe();
        let nats = self.peer_nats.lock_safe();
        let publics: Vec<EndpointAddr> = addrs
            .iter()
            .filter(|(id, _)| **id != self.endpoint_id())
            .filter(|(id, _)| !nats.get(*id).copied().unwrap_or(false))
            .map(|(_, a)| a.clone())
            .collect();
        drop(addrs);
        drop(nats);
        if publics.is_empty() {
            return Vec::new();
        }
        let mut ranked = self.sort_addrs_by_rtt(publics);
        ranked.truncate(n.min(ranked.len()));
        ranked
    }

    pub fn status(&self) -> Result<NodeStatus> {
        let peers: Vec<String> = self
            .known_peers
            .lock_safe()
            .iter()
            .map(|id| id.to_string())
            .collect();
        let nats = self.peer_nats.lock_safe();
        let peer_tickets = self
            .peer_addrs
            .lock_safe()
            .iter()
            .map(|(id, addr)| {
                let nat = if nats.get(id).copied().unwrap_or(false) {
                    "cgnat"
                } else {
                    "public"
                };
                let region = self
                    .peer_regions
                    .lock_safe()
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "unknown".into());
                PeerTicketInfo {
                    node_id: id.to_string(),
                    ticket: EndpointTicket::new(addr.clone()).to_string(),
                    nat: nat.into(),
                    region,
                }
            })
            .collect();
        // Only advertise a relay ticket for the dedicated external relay host,
        // or when we have learned the external relay (seeds re-export it).
        let relay_ticket = if self.relay_server_only {
            Some(self.ticket().to_string())
        } else if matches!(self.relay_mode, GraftRelayMode::External) {
            self.external_relay
                .lock_safe()
                .as_ref()
                .map(|a| EndpointTicket::new(a.clone()).to_string())
        } else {
            None
        };
        Ok(NodeStatus {
            node_id: self.endpoint_id().to_string(),
            ticket: self.ticket().to_string(),
            quic_addr: format!("{}:{}", self.advertise, self.quic_port),
            http_port: self.http_port,
            peers,
            peer_tickets,
            used_bytes: self.storage.used_bytes()?,
            quota_bytes: self.storage.quota_bytes(),
            max_debt_bytes: self.max_debt_bytes,
            ledger: self.ledger.list_peers()?,
            pins: self.storage.list_pins()?,
            nat: self.nat.as_str().into(),
            relay_mode: self.relay_mode.as_str().into(),
            relay_ticket,
            vanguard: self.is_vanguard,
            vanguard_tickets: {
                let mut out = Vec::new();
                if self.is_vanguard {
                    out.push(self.ticket().to_string());
                }
                for a in self.vanguard_tickets.lock_safe().iter() {
                    out.push(EndpointTicket::new(a.clone()).to_string());
                }
                out.sort();
                out.dedup();
                out
            },
            region: self.region.clone(),
            counters: self.counters.snapshot(),
        })
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    /// Scan local pins for playable video manifests (gateway library).
    pub async fn catalog(&self) -> Result<Vec<CatalogItem>> {
        use crate::manifest::{ContentKind, HlsManifest};
        let pins = self.storage.list_pins()?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for pin in pins {
            let Ok(hash) = pin.hash.parse::<Hash>() else {
                continue;
            };
            if !seen.insert(pin.hash.clone()) {
                continue;
            }
            let Ok(bytes) = self.storage.get_bytes(hash).await else {
                continue;
            };
            if bytes.len() > 256 * 1024 || bytes.is_empty() || bytes[0] != b'{' {
                continue;
            }
            if let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes)
                && (!m.segments.is_empty() || matches!(m.kind, ContentKind::VideoHls))
            {
                let vid = if m.video_id.is_empty() {
                    None
                } else {
                    Some(m.video_id.clone())
                };
                let blocked = vid
                    .as_ref()
                    .map(|id| !self.vanguard.lock_safe().state(id).allows_playback())
                    .unwrap_or(false);
                let title = if !m.title.is_empty() {
                    m.title.clone()
                } else {
                    vid.as_deref()
                        .map(|id| format!("Video {}", short_id(id)))
                        .unwrap_or_else(|| format!("Video {}", short_id(&pin.hash)))
                };
                out.push(CatalogItem {
                    kind: "video".into(),
                    manifest_hash: pin.hash.clone(),
                    video_id: vid,
                    content_id: None,
                    title: Some(title),
                    segment_count: Some(m.segments.len()),
                    file_count: None,
                    blocked,
                });
            }
        }
        // Stable order by hash.
        out.sort_by(|a, b| {
            a.kind
                .cmp(&b.kind)
                .reverse()
                .then_with(|| a.manifest_hash.cmp(&b.manifest_hash))
        });
        Ok(out)
    }

    fn moderation_label(&self, id: &str) -> String {
        let st = self.vanguard.lock_safe().state(id);
        if st.is_revoked() {
            "revoked".into()
        } else if st.is_paused() {
            "paused".into()
        } else {
            "active".into()
        }
    }

    pub fn is_pinned_id(&self, id: &str) -> bool {
        !self.unpinned.lock_safe().contains(id)
    }

    pub fn set_pinned(&self, id: &str, pinned: bool) {
        let mut set = self.unpinned.lock_safe();
        if pinned {
            set.remove(id);
        } else {
            set.insert(id.to_string());
        }
    }

    /// Media feed: local pins ∪ remembered announces.
    pub async fn feed(&self, q: &str, kind: &str) -> Result<Vec<FeedItem>> {
        use crate::manifest::{ContentKind, HlsManifest};
        let q = q.trim().to_ascii_lowercase();
        let mut by_id: HashMap<String, FeedItem> = HashMap::new();
        let peer_count = self.known_peers.lock_safe().len().max(1);

        let pins = self.storage.list_pins()?;
        for pin in pins {
            let Ok(hash) = pin.hash.parse::<Hash>() else {
                continue;
            };
            let Ok(bytes) = self.storage.get_bytes(hash).await else {
                continue;
            };
            if bytes.len() > 256 * 1024 || bytes.is_empty() || bytes[0] != b'{' {
                continue;
            }
            if let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes) {
                if m.segments.is_empty() && !matches!(m.kind, ContentKind::VideoHls) {
                    continue;
                }
                if m.video_id.is_empty() {
                    continue;
                }
                let title = if m.title.is_empty() {
                    format!("Video {}", short_id(&m.video_id))
                } else {
                    m.title.clone()
                };
                by_id.insert(
                    m.video_id.clone(),
                    FeedItem {
                        id: m.video_id.clone(),
                        kind: "video".into(),
                        manifest_hash: pin.hash.clone(),
                        title,
                        description: m.description.clone(),
                        creator_pubkey: m.creator_pubkey.clone(),
                        peer_count,
                        moderation_state: self.moderation_label(&m.video_id),
                        pinned: self.is_pinned_id(&m.video_id),
                        thumbnail_hash: m.thumbnail_hash.clone(),
                        duration_secs: m.duration_secs,
                        created_at_ms: m.created_at_ms,
                    },
                );
            }
        }

        let announces: Vec<_> = self
            .content_announces
            .lock_safe()
            .values()
            .cloned()
            .collect();
        for ann in announces {
            by_id.entry(ann.content_id.clone()).or_insert(FeedItem {
                id: ann.content_id.clone(),
                kind: ann.kind.clone(),
                manifest_hash: ann.manifest_hash.clone(),
                title: ann.title.clone(),
                description: String::new(),
                creator_pubkey: ann.creator_pubkey.clone(),
                peer_count,
                moderation_state: self.moderation_label(&ann.content_id),
                pinned: self.is_pinned_id(&ann.content_id),
                thumbnail_hash: None,
                duration_secs: None,
                created_at_ms: ann.created_at_ms,
            });
        }

        let mut out: Vec<FeedItem> = by_id.into_values().collect();
        out.retain(|item| {
            let kind_ok = match kind {
                "video" => item.kind == "video",
                "pinned" => item.pinned,
                _ => true,
            };
            if !kind_ok {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            item.title.to_ascii_lowercase().contains(&q)
                || item.id.to_ascii_lowercase().contains(&q)
                || item.description.to_ascii_lowercase().contains(&q)
                || item.creator_pubkey.to_ascii_lowercase().contains(&q)
        });
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
        Ok(out)
    }

    pub async fn find_hls_manifest(
        &self,
        video_id: &str,
    ) -> Result<Option<(String, crate::manifest::HlsManifest)>> {
        use crate::manifest::{ContentKind, HlsManifest};
        let pins = self.storage.list_pins()?;
        for pin in pins {
            let Ok(hash) = pin.hash.parse::<Hash>() else {
                continue;
            };
            let Ok(bytes) = self.storage.get_bytes(hash).await else {
                continue;
            };
            if bytes.len() > 256 * 1024 || bytes.is_empty() || bytes[0] != b'{' {
                continue;
            }
            let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes) else {
                continue;
            };
            if (matches!(m.kind, ContentKind::VideoHls) || !m.segments.is_empty())
                && (m.video_id == video_id || pin.hash == video_id)
            {
                return Ok(Some((pin.hash, m)));
            }
        }
        // Try as manifest hash directly (local).
        if let Ok(hash) = video_id.parse::<Hash>()
            && let Ok(bytes) = self.storage.get_bytes(hash).await
            && let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes)
        {
            return Ok(Some((video_id.to_string(), m)));
        }
        // Swarm: resolve via content announce + fetch manifest blob (relay-aware).
        let announced = self
            .content_announces
            .lock_safe()
            .get(video_id)
            .map(|a| a.manifest_hash.clone());
        if let Some(mh) = announced
            && let Ok(hash) = mh.parse::<Hash>()
            && let Ok(bytes) = self.get_or_fetch_blob(hash).await
            && let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes)
            && (m.video_id == video_id
                || matches!(m.kind, ContentKind::VideoHls)
                || !m.segments.is_empty())
        {
            return Ok(Some((mh, m)));
        }
        Ok(None)
    }

    /// Decrypt HLS segment for local gateway playback.
    pub async fn serve_video_segment(
        &self,
        video_id: &str,
        segment_name: &str,
    ) -> Result<(Bytes, &'static str)> {
        use crate::manifest::{decrypt_segment, parse_hash_hex, segment_nonce};
        if !self.playback_allowed(video_id) {
            bail!("playback paused or revoked");
        }
        let (_mh, manifest) = self
            .find_hls_manifest(video_id)
            .await?
            .context("video manifest not found")?;
        let (idx, seg) = manifest
            .segments
            .iter()
            .enumerate()
            .find(|(_, s)| s.name == segment_name || s.hash == segment_name)
            .map(|(i, s)| (i, s.clone()))
            .context("segment not in manifest")?;

        if !manifest.encrypted {
            let hash = Hash::from_bytes(parse_hash_hex(&seg.hash)?);
            let bytes = self.get_or_fetch_blob(hash).await?;
            return Ok((bytes, "video/mp2t"));
        }

        let capsule = self.load_capsule(&manifest).await?;
        let key = self.content_key(&capsule).await?;
        let hash = Hash::from_bytes(parse_hash_hex(&seg.hash)?);
        let cipher = self.get_or_fetch_blob(hash).await?;
        let nonce = if idx < capsule.segment_nonces.len() {
            capsule.segment_nonces[idx]
        } else {
            segment_nonce(&capsule.nonce_seed, idx as u32)
        };
        let plain = decrypt_segment(&key, &nonce, &cipher)?;
        Ok((Bytes::from(plain), "video/mp2t"))
    }

    pub async fn serve_video_playlist(&self, video_id: &str) -> Result<String> {
        if !self.playback_allowed(video_id) {
            bail!("playback paused or revoked");
        }
        let (_mh, manifest) = self
            .find_hls_manifest(video_id)
            .await?
            .context("video manifest not found")?;
        let target = manifest
            .segments
            .iter()
            .filter_map(|s| s.duration)
            .fold(manifest.segment_duration, f64::max)
            .ceil()
            .max(1.0) as u32;
        let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-INDEPENDENT-SEGMENTS\n");
        out.push_str(&format!(
            "#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n"
        ));
        for seg in &manifest.segments {
            let dur = seg.duration.unwrap_or(manifest.segment_duration);
            out.push_str(&format!(
                "#EXTINF:{dur:.3},\n/graft/{video_id}/{}\n",
                seg.name
            ));
        }
        out.push_str("#EXT-X-ENDLIST\n");
        Ok(out)
    }

    pub async fn serve_thumbnail(&self, video_id: &str) -> Result<(Bytes, &'static str)> {
        use crate::manifest::{decrypt_segment, parse_hash_hex, segment_nonce};
        if !self.playback_allowed(video_id) {
            bail!("playback paused or revoked");
        }
        let (_mh, manifest) = self
            .find_hls_manifest(video_id)
            .await?
            .context("video not found")?;
        let th = manifest.thumbnail_hash.as_deref().context("no thumbnail")?;
        let hash = Hash::from_bytes(parse_hash_hex(th)?);
        let bytes = self.get_or_fetch_blob(hash).await?;
        if !manifest.encrypted {
            return Ok((bytes, "image/jpeg"));
        }
        let capsule = self.load_capsule(&manifest).await?;
        let key = self.content_key(&capsule).await?;
        let idx = manifest.segments.len();
        let nonce = if idx < capsule.segment_nonces.len() {
            capsule.segment_nonces[idx]
        } else {
            segment_nonce(&capsule.nonce_seed, idx as u32)
        };
        let plain = decrypt_segment(&key, &nonce, &bytes)?;
        Ok((Bytes::from(plain), "image/jpeg"))
    }

    pub async fn item_detail(&self, id: &str, show_hidden: bool) -> Result<ItemDetail> {
        let local_pk = hex::encode(self.endpoint().secret_key().public().as_bytes());

        if let Some((mh, m)) = self.find_hls_manifest(id).await? {
            let (comments, _hides) = self.comments.list_for_video(&m.video_id)?;
            let tree = build_comment_tree(&self.comments, &comments, show_hidden);
            let title = if m.title.is_empty() {
                format!("Video {}", short_id(&m.video_id))
            } else {
                m.title.clone()
            };
            return Ok(ItemDetail {
                id: m.video_id.clone(),
                kind: "video".into(),
                manifest_hash: mh,
                title,
                description: m.description.clone(),
                tags: m.tags.clone(),
                creator_pubkey: m.creator_pubkey.clone(),
                moderation_state: self.moderation_label(&m.video_id),
                pinned: self.is_pinned_id(&m.video_id),
                playback_allowed: self.playback_allowed(&m.video_id),
                thumbnail_hash: m.thumbnail_hash.clone(),
                duration_secs: m.duration_secs,
                created_at_ms: m.created_at_ms,
                segment_count: m.segments.len(),
                comments: tree,
                is_vanguard: self.is_vanguard,
                is_creator: !m.creator_pubkey.is_empty() && m.creator_pubkey == local_pk,
            });
        }

        // Announced-only stub.
        if let Some(ann) = self.content_announces.lock_safe().get(id).cloned() {
            return Ok(ItemDetail {
                id: ann.content_id.clone(),
                kind: ann.kind,
                manifest_hash: ann.manifest_hash,
                title: ann.title,
                description: String::new(),
                tags: vec![],
                creator_pubkey: ann.creator_pubkey,
                moderation_state: self.moderation_label(id),
                pinned: self.is_pinned_id(id),
                playback_allowed: self.playback_allowed(id),
                thumbnail_hash: None,
                duration_secs: None,
                created_at_ms: ann.created_at_ms,
                segment_count: 0,
                comments: vec![],
                is_vanguard: self.is_vanguard,
                is_creator: false,
            });
        }
        bail!("item not found: {id}");
    }

    pub async fn post_comment(
        &self,
        video_id: &str,
        body: String,
        parent_msg_hash: Option<[u8; 32]>,
    ) -> Result<String> {
        use crate::comments::{Comment, CommentMsg, comment_hash, sign_comment};
        let secret = self.endpoint().secret_key().clone();
        let c = sign_comment(
            &secret,
            Comment {
                video_id: video_id.to_string(),
                parent_msg_hash: parent_msg_hash.unwrap_or([0u8; 32]),
                ts_ms: crate::manifest::now_ms(),
                author_pubkey: [0u8; 32],
                body,
                sig: Vec::new(),
            },
        );
        let hash = self.comments.insert_comment(&c)?;
        let peers: Vec<_> = self
            .peer_addrs
            .lock_safe()
            .values()
            .take(5)
            .cloned()
            .collect();
        for peer in peers {
            let _ =
                crate::comments::send_comment(self.endpoint(), peer, CommentMsg::Post(c.clone()))
                    .await;
        }
        let _ = comment_hash(&c);
        Ok(hex::encode(hash))
    }

    pub async fn hide_comment(&self, video_id: &str, msg_hash_hex: &str) -> Result<()> {
        use crate::comments::{CommentMsg, sign_hide};
        let detail = self.item_detail(video_id, true).await?;
        let local_pk = hex::encode(self.endpoint().secret_key().public().as_bytes());
        if !detail.is_creator && detail.creator_pubkey != local_pk {
            bail!("only creator can hide comments");
        }
        let bytes = crate::util::parse_hex32(msg_hash_hex).context("bad msg_hash")?;
        let t = sign_hide(self.endpoint().secret_key(), bytes);
        self.comments.hide(&t)?;
        let peers: Vec<_> = self
            .peer_addrs
            .lock_safe()
            .values()
            .take(5)
            .cloned()
            .collect();
        for peer in peers {
            let _ =
                crate::comments::send_comment(self.endpoint(), peer, CommentMsg::Hide(t.clone()))
                    .await;
        }
        Ok(())
    }

    pub async fn vote_comment(&self, msg_hash_hex: &str, action: &str) -> Result<()> {
        use crate::comments::{CommentMsg, sign_spam, sign_upvote};
        let hash = crate::util::parse_hex32(msg_hash_hex).context("bad msg_hash")?;
        let secret = self.endpoint().secret_key().clone();
        let weight = self
            .ledger
            .flag_weight(&self.endpoint_id().to_string(), self.max_debt_bytes)
            .unwrap_or(0.5)
            .max(0.1);
        let ts = crate::manifest::now_ms();
        let peers: Vec<_> = self
            .peer_addrs
            .lock_safe()
            .values()
            .take(5)
            .cloned()
            .collect();
        match action {
            "upvote" => {
                let u = sign_upvote(&secret, hash, weight, ts);
                self.comments.record_upvote(&u)?;
                for peer in peers {
                    let _ = crate::comments::send_comment(
                        self.endpoint(),
                        peer,
                        CommentMsg::Vote(u.clone()),
                    )
                    .await;
                }
            }
            "flag_spam" => {
                let s = sign_spam(&secret, hash, weight, ts);
                self.comments.record_spam(&s)?;
                for peer in peers {
                    let _ = crate::comments::send_comment(
                        self.endpoint(),
                        peer,
                        CommentMsg::Spam(s.clone()),
                    )
                    .await;
                }
            }
            _ => bail!("action must be upvote or flag_spam"),
        }
        Ok(())
    }

    pub async fn cast_vanguard(&self, video_id: &str, action: &str) -> Result<()> {
        if !self.is_vanguard {
            bail!("node is not a vanguard");
        }
        let kind = match action {
            "pause" => crate::whisper::ModKindWire::Pause,
            "unpause" => crate::whisper::ModKindWire::Unpause,
            "revoke" => crate::whisper::ModKindWire::Revoke,
            _ => bail!("action must be pause|unpause|revoke"),
        };
        let seq = self
            .vanguard
            .lock_safe()
            .state(video_id)
            .seq()
            .saturating_add(1);
        let (signer, sig) = crate::whisper::sign_moderation(
            self.endpoint().secret_key(),
            kind,
            video_id.into(),
            seq,
        );
        let receipt = crate::whisper::ModerationReceipt {
            kind,
            video_id: video_id.to_string(),
            seq,
            signer_ids: vec![signer],
            sigs: vec![sig],
        };
        self.fanout_moderation(receipt).await
    }

    pub fn api_node_status(&self) -> Result<NodeApiStatus> {
        let status = self.status()?;
        let mut bytes_in = 0u64;
        let mut bytes_out = 0u64;
        for row in &status.ledger {
            bytes_in = bytes_in.saturating_add(row.bytes_received);
            bytes_out = bytes_out.saturating_add(row.bytes_served);
        }
        // Finite only: serde_json turns INFINITY into null and breaks the desktop UI.
        let ratio = if bytes_in == 0 {
            if bytes_out == 0 {
                1.0
            } else {
                (bytes_out as f64).min(999.0)
            }
        } else {
            bytes_out as f64 / bytes_in as f64
        };
        let rtts = self.peer_rtt_ms.lock_safe().clone();
        let regions = self.peer_regions.lock_safe().clone();
        let peers: Vec<PeerRtt> = status
            .peers
            .iter()
            .map(|p| {
                let id = p.parse::<EndpointId>().ok();
                PeerRtt {
                    peer_id: p.clone(),
                    region: id
                        .and_then(|i| regions.get(&i).cloned())
                        .unwrap_or_else(|| "unknown".into()),
                    rtt_ms: id.and_then(|i| rtts.get(&i).copied()),
                }
            })
            .collect();
        let peer_count = peers.len();
        Ok(NodeApiStatus {
            peer_id: status.node_id,
            region: status.region,
            nat_mode: status.nat,
            relay_mode: status.relay_mode,
            peers,
            bytes_in,
            bytes_out,
            ratio,
            vanguard: self.is_vanguard,
            peer_count,
            seeding_paused: self.seeding_paused.load(Ordering::Relaxed),
            used_bytes: status.used_bytes,
            quota_bytes: status.quota_bytes,
        })
    }

    pub fn set_seeding_paused(&self, paused: bool) {
        self.seeding_paused.store(paused, Ordering::Relaxed);
        info!("seeding_paused={paused}");
    }

    pub fn seeding_paused(&self) -> bool {
        self.seeding_paused.load(Ordering::Relaxed)
    }

    /// Resolve content id → blob hashes that belong to the item (manifest + media).
    fn parse_blob_hash(hex: &str) -> Option<Hash> {
        use crate::manifest::parse_hash_hex;
        hex.parse::<Hash>()
            .ok()
            .or_else(|| parse_hash_hex(hex).ok().map(Hash::from_bytes))
    }

    async fn resolve_hash_size(&self, hex: &str, fetch: bool) -> Option<(Hash, u64)> {
        let h = Self::parse_blob_hash(hex)?;
        if let Ok(Some(sz)) = self.storage.pinned_size(h) {
            return Some((h, sz));
        }
        if let Ok(bytes) = self.storage.get_bytes(h).await {
            return Some((h, bytes.len() as u64));
        }
        if fetch && let Ok(bytes) = self.get_or_fetch_blob(h).await {
            let sz = bytes.len() as u64;
            let _ = self.storage.pin(h, sz);
            return Some((h, sz));
        }
        None
    }

    async fn content_blob_hashes(&self, id: &str, fetch: bool) -> Result<Vec<(Hash, u64)>> {
        use crate::manifest::HlsManifest;
        let mut out: Vec<(Hash, u64)> = Vec::new();
        let push = |out: &mut Vec<(Hash, u64)>, pair: Option<(Hash, u64)>| {
            if let Some(p) = pair
                && !out.iter().any(|(h, _)| *h == p.0)
            {
                out.push(p);
            }
        };

        if let Ok(Some((mh, m))) = self.find_hls_manifest(id).await {
            push(&mut out, self.resolve_hash_size(&mh, fetch).await);
            if let Some(th) = m.thumbnail_hash.as_deref() {
                push(&mut out, self.resolve_hash_size(th, fetch).await);
            }
            if let Some(cap) = m.key_capsule_hash.as_deref() {
                push(&mut out, self.resolve_hash_size(cap, fetch).await);
            }
            for seg in &m.segments {
                push(&mut out, self.resolve_hash_size(&seg.hash, fetch).await);
            }
            if !out.is_empty() {
                return Ok(out);
            }
        }

        let mh = self
            .content_announces
            .lock_safe()
            .get(id)
            .map(|a| a.manifest_hash.clone());
        if let Some(mh) = mh
            && let Some((hash, sz)) = self.resolve_hash_size(&mh, fetch).await
        {
            out.push((hash, sz));
            if let Ok(bytes) = self.storage.get_bytes(hash).await
                && let Ok(m) = serde_json::from_slice::<HlsManifest>(&bytes)
            {
                if let Some(th) = m.thumbnail_hash.as_deref() {
                    push(&mut out, self.resolve_hash_size(th, fetch).await);
                }
                if let Some(cap) = m.key_capsule_hash.as_deref() {
                    push(&mut out, self.resolve_hash_size(cap, fetch).await);
                }
                for seg in &m.segments {
                    push(&mut out, self.resolve_hash_size(&seg.hash, fetch).await);
                }
            }
        }
        Ok(out)
    }

    /// Pin content blobs into the FsStore quota ledger (fetch missing as needed).
    pub async fn storage_pin_content(&self, id: &str) -> Result<StoragePinResult> {
        let hashes = self.content_blob_hashes(id, true).await?;
        if hashes.is_empty() {
            bail!("no local/remote blobs resolved for content {id}");
        }
        let mut n = 0usize;
        for (h, sz) in &hashes {
            self.storage.pin(*h, *sz)?;
            n += 1;
        }
        self.set_pinned(id, true);
        Ok(StoragePinResult {
            id: id.to_string(),
            storage_pinned: true,
            pinned_hashes: n,
            used_bytes: self.storage.used_bytes()?,
            quota_bytes: self.storage.quota_bytes(),
        })
    }

    /// Unpin content blobs from the FsStore quota ledger.
    pub async fn storage_unpin_content(&self, id: &str) -> Result<StoragePinResult> {
        let hashes = self.content_blob_hashes(id, false).await?;
        let mut n = 0usize;
        for (h, _) in &hashes {
            self.storage.unpin(*h)?;
            n += 1;
        }
        self.set_pinned(id, false);
        Ok(StoragePinResult {
            id: id.to_string(),
            storage_pinned: false,
            pinned_hashes: n,
            used_bytes: self.storage.used_bytes()?,
            quota_bytes: self.storage.quota_bytes(),
        })
    }

    pub async fn library_snapshot(&self) -> Result<LibrarySnapshot> {
        let feed = self.feed("", "all").await?;
        let mut items = Vec::new();
        for it in feed {
            let hashes = self
                .content_blob_hashes(&it.id, false)
                .await
                .unwrap_or_default();
            let size: u64 = hashes.iter().map(|(_, s)| *s).sum();
            let storage_pinned = if let Ok(h) = it.manifest_hash.parse::<Hash>() {
                self.storage.is_pinned(h).unwrap_or(false)
            } else {
                !hashes.is_empty()
                    && hashes
                        .iter()
                        .all(|(h, _)| self.storage.is_pinned(*h).unwrap_or(false))
            };
            items.push(LibraryItem {
                id: it.id.clone(),
                kind: it.kind.clone(),
                title: it.title.clone(),
                manifest_hash: it.manifest_hash.clone(),
                size_bytes: size,
                storage_pinned,
                feed_pinned: it.pinned,
            });
        }
        items.sort_by(|a, b| a.title.cmp(&b.title));
        Ok(LibrarySnapshot {
            used_bytes: self.storage.used_bytes()?,
            quota_bytes: self.storage.quota_bytes(),
            items,
        })
    }

    pub fn remember_peer_region(&self, id: EndpointId, region: String) {
        if region.is_empty() || region == "unknown" {
            return;
        }
        self.peer_regions.lock_safe().insert(id, region);
    }

    pub fn peer_region(&self, id: EndpointId) -> String {
        self.peer_regions
            .lock_safe()
            .get(&id)
            .cloned()
            .unwrap_or_else(|| "unknown".into())
    }

    fn record_rtt_ms(&self, id: EndpointId, sample_ms: f64) {
        if !(sample_ms.is_finite() && sample_ms >= 0.0) {
            return;
        }
        let mut map = self.peer_rtt_ms.lock_safe();
        let entry = map.entry(id).or_insert(sample_ms);
        *entry = 0.3 * sample_ms + 0.7 * *entry;
        if rand::random::<u32>().is_multiple_of(20) {
            sim_info!("sim_event peer_rtt peer={id} ms={:.1}", *entry);
        }
    }

    /// Sort peers by EMA RTT (unknowns last). With p=0.2, shuffle for cross-region diversity.
    fn sort_addrs_by_rtt(&self, mut addrs: Vec<EndpointAddr>) -> Vec<EndpointAddr> {
        if addrs.len() <= 1 {
            return addrs;
        }
        if rand::random::<f64>() < 0.2 {
            use rand::seq::SliceRandom;
            addrs.shuffle(&mut rand::rng());
            return addrs;
        }
        let rtts = self.peer_rtt_ms.lock_safe().clone();
        addrs.sort_by(|a, b| {
            let ra = rtts.get(&a.id).copied().unwrap_or(f64::MAX);
            let rb = rtts.get(&b.id).copied().unwrap_or(f64::MAX);
            ra.partial_cmp(&rb).unwrap_or(std::cmp::Ordering::Equal)
        });
        addrs
    }

    pub fn is_vanguard(&self) -> bool {
        self.is_vanguard
    }

    /// Bootstrap a genesis vanguard registry from the current vanguard ticket
    /// set (plus ourselves when we are a vanguard). Requires enough local
    /// signing keys — for a single-node bootstrap the node signs alone with
    /// threshold 1; multi-node genesis is assembled off-band and gossiped.
    pub fn bootstrap_vanguard_registry(&self) -> Result<()> {
        use crate::vanguard_registry::{SignedRegistry, ShareRefreshPlan};
        if !self.is_vanguard {
            bail!("only a vanguard can bootstrap the registry");
        }
        let mut members = Vec::new();
        members.push(*self.endpoint().id().as_bytes());
        for addr in self.vanguard_tickets.lock_safe().iter() {
            members.push(*addr.id.as_bytes());
        }
        members.sort();
        members.dedup();
        let threshold = self.vanguard.lock_safe().threshold.min(members.len()).max(1);
        let secret = self.endpoint().secret_key().clone();
        let reg = SignedRegistry::genesis(members, threshold, &[secret])?;
        let advanced = self.vanguard.lock_safe().apply_registry(reg.clone())?;
        if advanced {
            let plan = ShareRefreshPlan::from_registry(&reg);
            self.vanguard.lock_safe().mark_refreshed(plan.epoch);
            sim_info!(
                "sim_event vanguard_registry_genesis epoch={} members={}",
                plan.epoch,
                plan.holders.len()
            );
        }
        Ok(())
    }

    pub async fn gossip_vanguard_registry(&self) -> Result<()> {
        let Some(reg) = self.vanguard.lock_safe().registry.clone() else {
            return Ok(());
        };
        let env = crate::whisper::WhisperEnvelope::VanguardRegistry(reg);
        let peers: Vec<_> = self.peer_addrs.lock_safe().values().cloned().collect();
        for addr in peers.into_iter().take(16) {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                crate::whisper::send_envelope(self.endpoint(), addr, env.clone()),
            )
            .await;
        }
        Ok(())
    }

    /// If the accepted registry advanced past our last refresh, re-point the
    /// escrow holder list used for *new* publishes. Existing videos keep their
    /// capsules (holders are bound at publish time); a full re-deal of every
    /// active video is left to an operator-triggered path to avoid mass
    /// re-encrypt storms.
    pub fn maybe_note_share_refresh(&self) {
        use crate::vanguard_registry::ShareRefreshPlan;
        let mut vg = self.vanguard.lock_safe();
        if !vg.needs_share_refresh() {
            return;
        }
        if let Some(reg) = vg.registry.clone() {
            let plan = ShareRefreshPlan::from_registry(&reg);
            vg.set_vanguard_ids(plan.holders.clone());
            vg.mark_refreshed(plan.epoch);
            sim_info!(
                "sim_event vanguard_share_refresh epoch={} holders={}",
                plan.epoch,
                plan.holders.len()
            );
        }
    }

    /// Admit a candidate into a proposed next epoch when their effective trust
    /// clears the floor. Returns the signed registry for gossip when we hold
    /// enough co-signers locally (single-signer bootstrap / lab use).
    pub fn propose_vanguard_admission(&self, candidate: [u8; 32], effective_trust: u64) -> Result<()> {
        use crate::vanguard_registry::{self, propose_next};
        if !vanguard_registry::eligible_for_vanguard(effective_trust) {
            bail!(
                "candidate trust {effective_trust} below vanguard floor {}",
                vanguard_registry::MIN_VANGUARD_TRUST
            );
        }
        let (prior, secrets) = {
            let vg = self.vanguard.lock_safe();
            let Some(reg) = vg.registry.clone() else {
                bail!("no registry to extend; bootstrap first");
            };
            (reg.epoch, vec![self.endpoint().secret_key().clone()])
        };
        let mut members = prior.members.clone();
        if !members.contains(&candidate) {
            members.push(candidate);
        }
        let next = propose_next(&prior, members, &secrets)?;
        let advanced = self.vanguard.lock_safe().apply_registry(next)?;
        if advanced {
            self.maybe_note_share_refresh();
        }
        Ok(())
    }

    pub fn is_bad_uploader(&self) -> bool {
        self.adversary.bad_uploader()
    }

    pub fn is_brigader(&self) -> bool {
        self.adversary.brigader()
    }

    pub fn vanguard_state(&self) -> SharedVanguard {
        self.vanguard.clone()
    }

    pub fn flags(&self) -> SharedFlags {
        self.flags.clone()
    }

    pub fn comments(&self) -> Arc<CommentStore> {
        self.comments.clone()
    }

    pub fn remember_vanguard(&self, addr: EndpointAddr) {
        let mut list = self.vanguard_tickets.lock_safe();
        if !list.iter().any(|a| a.id == addr.id) {
            list.push(addr);
        }
        let ids: Vec<[u8; 32]> = list.iter().map(|a| *a.id.as_bytes()).collect();
        self.vanguard.lock_safe().set_vanguard_ids(ids);
    }

    /// Playback allowed if Active and (optionally) lease verifies.
    pub fn playback_allowed(&self, video_id: &str) -> bool {
        let st = self.vanguard.lock_safe().state(video_id);
        if !st.allows_playback() {
            sim_info!("sim_event pause_playback_blocked video={video_id}");
            return false;
        }
        true
    }

    /// Fetch, verify and bind-check the key capsule named by `manifest`.
    async fn load_capsule(
        &self,
        manifest: &crate::manifest::HlsManifest,
    ) -> Result<crate::manifest::KeyCapsule> {
        use crate::manifest::{KeyCapsule, parse_hash_hex, verify_capsule};
        let capsule_hex = manifest
            .key_capsule_hash
            .as_deref()
            .context("missing key capsule")?;
        let capsule_hash = Hash::from_bytes(parse_hash_hex(capsule_hex)?);
        let capsule_bytes = self.get_or_fetch_blob(capsule_hash).await?;
        let capsule: KeyCapsule =
            serde_json::from_slice(&capsule_bytes).context("decode KeyCapsule")?;
        verify_capsule(&capsule)?;
        if capsule.video_id != manifest.video_id {
            bail!("capsule belongs to a different video");
        }
        let creator_hex = hex::encode(capsule.creator_pubkey);
        if !manifest.creator_pubkey.is_empty() && manifest.creator_pubkey != creator_hex {
            bail!("manifest creator does not match capsule creator");
        }
        Ok(capsule)
    }

    /// Content key for `capsule`: from the in-memory lease cache while the
    /// lease is valid, otherwise reconstructed from escrow holders' shares.
    async fn content_key(&self, capsule: &crate::manifest::KeyCapsule) -> Result<[u8; 32]> {
        let cached = |this: &Self| {
            let now = crate::manifest::now_ms();
            this.key_cache
                .lock_safe()
                .get(&capsule.video_id)
                .filter(|(_, exp)| *exp > now)
                .map(|(k, _)| *k)
        };
        if let Some(key) = cached(self) {
            return Ok(key);
        }
        let _guard = self.key_fetch.lock().await;
        if let Some(key) = cached(self) {
            return Ok(key);
        }
        let directory = Arc::new(PeerDirectory {
            peer_addrs: self.peer_addrs.clone(),
            tickets: self.vanguard_tickets.clone(),
        });
        let (key, exp) =
            lease::acquire_content_key(self.endpoint(), &self.vanguard, directory, capsule).await?;
        let mut cache = self.key_cache.lock_safe();
        let now = crate::manifest::now_ms();
        cache.retain(|_, (_, e)| *e > now);
        cache.insert(capsule.video_id.clone(), (key, exp));
        Ok(key)
    }

    pub fn heal_allowed_for_hash(&self, hash: &[u8; 32]) -> bool {
        let vg = self.vanguard.lock_safe();
        if let Some(vid) = vg.video_for_hash(hash) {
            return vg.state(&vid).allows_heal();
        }
        true
    }

    /// Choose escrow holders for a new video: known vanguard peers (and this
    /// node, if it is a vanguard), threshold `max(configured, 3)`.
    ///
    /// With fewer holders than the threshold the node degrades honestly: it
    /// includes itself and requires *all* holders, so the key is never
    /// reachable without cooperation — but a lone node can still play its own
    /// video.
    fn plan_escrow(&self) -> EscrowPlan {
        let me = self.endpoint_id();
        let mut holders: Vec<EndpointAddr> = Vec::new();
        for addr in self.vanguard_tickets.lock_safe().iter() {
            if addr.id != me && !holders.iter().any(|h| h.id == addr.id) {
                holders.push(addr.clone());
            }
        }
        holders.truncate(vanguard::MAX_HOLDERS);
        let want_threshold = self.vanguard.lock_safe().threshold.max(DEFAULT_THRESHOLD);
        if self.is_vanguard && holders.len() < vanguard::MAX_HOLDERS {
            holders.push(EndpointAddr::new(me));
        }
        if holders.len() >= want_threshold {
            let threshold = want_threshold;
            return EscrowPlan { holders, threshold };
        }
        if !holders.iter().any(|h| h.id == me) {
            holders.push(EndpointAddr::new(me));
        }
        warn!(
            "only {} escrow holder(s) available (< threshold {want_threshold}); \
             requiring all of them for playback",
            holders.len()
        );
        let threshold = holders.len();
        EscrowPlan { holders, threshold }
    }

    /// Deliver each holder its share (ours is stored locally). Fails unless at
    /// least `threshold` holders confirm receipt, since the video would
    /// otherwise be unplayable.
    pub async fn escrow_shares(
        &self,
        capsule: &crate::manifest::KeyCapsule,
        shares: Vec<crate::escrow::EscrowShare>,
        ciphertext_hashes: Vec<[u8; 32]>,
    ) -> Result<()> {
        let secret = self.endpoint().secret_key();
        let me = self.endpoint_id();
        let mut delivered = 0usize;
        for (share, holder_id) in shares.into_iter().zip(capsule.holders.iter()) {
            if holder_id == me.as_bytes() {
                self.vanguard.lock_safe().store_share(
                    capsule.video_id.clone(),
                    share,
                    capsule.clone(),
                );
                delivered += 1;
                continue;
            }
            let Some(addr) = self.holder_addr(holder_id) else {
                warn!(
                    "no address for escrow holder {}",
                    crate::util::hex_prefix(holder_id)
                );
                continue;
            };
            let msg = whisper::make_share_escrow(
                secret,
                capsule.clone(),
                share,
                ciphertext_hashes.clone(),
            );
            let mut sent = false;
            for attempt in 0..3u64 {
                if attempt > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(500 * attempt)).await;
                }
                match whisper::send_envelope(
                    self.endpoint(),
                    addr.clone(),
                    whisper::WhisperEnvelope::ShareEscrow(msg.clone()),
                )
                .await
                {
                    Ok(()) => {
                        sent = true;
                        break;
                    }
                    Err(err) => warn!(
                        "share escrow to {} failed (attempt {}): {err:#}",
                        addr.id,
                        attempt + 1
                    ),
                }
            }
            if sent {
                delivered += 1;
            }
        }
        let threshold = capsule.threshold();
        if delivered < threshold {
            bail!(
                "escrow reached only {delivered} of the {threshold} holders needed; \
                 video {} would be unplayable",
                capsule.video_id
            );
        }
        Ok(())
    }

    /// Address for a holder id: a known peer, a known vanguard, or the bare id
    /// (resolved through discovery).
    fn holder_addr(&self, holder: &[u8; 32]) -> Option<EndpointAddr> {
        PeerDirectory {
            peer_addrs: self.peer_addrs.clone(),
            tickets: self.vanguard_tickets.clone(),
        }
        .addr_of(holder)
    }

    pub async fn fanout_moderation(&self, receipt: whisper::ModerationReceipt) -> Result<()> {
        let peers: Vec<EndpointAddr> = self.peer_addrs.lock_safe().values().cloned().collect();
        for peer in peers.into_iter().take(8) {
            let _ = whisper::send_envelope(
                self.endpoint(),
                peer,
                whisper::WhisperEnvelope::Moderation(receipt.clone()),
            )
            .await;
        }
        // Apply locally too.
        self.vanguard.lock_safe().apply_moderation(
            receipt.kind.into(),
            &receipt.video_id,
            receipt.seq,
        );
        Ok(())
    }

    pub async fn cast_flag(&self, video_id: &str) -> Result<()> {
        let secret = self.endpoint().secret_key();
        let weight = self
            .ledger
            .flag_weight(&self.endpoint_id().to_string(), self.max_debt_bytes)
            .unwrap_or(0.0);
        let flag = moderation::make_flag(
            secret,
            video_id.to_string(),
            crate::manifest::now_ms(),
            weight,
        );
        let crossed = {
            let mut f = self.flags.lock_safe();
            f.cast(&flag, weight)
        };
        let peers: Vec<EndpointAddr> = self
            .peer_addrs
            .lock_safe()
            .values()
            .take(5)
            .cloned()
            .collect();
        for peer in peers {
            let _ = whisper::send_envelope(
                self.endpoint(),
                peer,
                whisper::WhisperEnvelope::Flag(flag.clone()),
            )
            .await;
        }
        if crossed {
            let mut vg = self.vanguard.lock_safe();
            let seq = vg.state(video_id).seq().saturating_add(1);
            vg.apply_moderation(vanguard::ModerationKind::Pause, video_id, seq);
        }
        Ok(())
    }

    /// GC ciphertext after revoke.
    pub async fn gc_revoked(&self, video_id: &str) -> Result<()> {
        let hashes = self.vanguard.lock_safe().ciphertext_hashes(video_id);
        for h in hashes {
            let _ = self.storage.delete_blob(Hash::from_bytes(h)).await;
        }
        Ok(())
    }

    /// Dial peers listed in a bootstrap `/status` response (ignore self).
    pub async fn ingest_peer_tickets(&self, tickets: &[PeerTicketInfo]) -> Result<usize> {
        let mut joined = 0usize;
        for info in tickets {
            if info.node_id == self.endpoint_id().to_string() {
                continue;
            }
            let peer_cgnat = info.nat.eq_ignore_ascii_case("cgnat");
            match parse_peer_addr(&info.ticket) {
                Ok(addr) => {
                    self.remember_peer_nat(addr.id, peer_cgnat);
                    self.remember_peer_region(addr.id, info.region.clone());
                    if let Err(err) = self.connect_peer(addr).await {
                        warn!("bootstrap peer connect {} failed: {err:#}", info.node_id);
                    } else {
                        joined += 1;
                    }
                }
                Err(err) => warn!("bad bootstrap peer ticket {}: {err:#}", info.node_id),
            }
        }
        Ok(joined)
    }

    /// Number of known peers (mesh degree, excluding self).
    pub fn peer_count(&self) -> usize {
        self.known_peers.lock_safe().len()
    }

    pub fn knows_peer_id(&self, node_id: &str) -> bool {
        self.known_peers
            .lock_safe()
            .iter()
            .any(|id| id.to_string() == node_id)
    }

    /// Sample tickets for a PEX reply (or local diagnostics).
    pub fn sample_pex_peers(&self, exclude: EndpointId, limit: usize) -> Vec<PeerTicketInfo> {
        let addrs = self.peer_addrs.lock_safe();
        let nats = self.peer_nats.lock_safe();
        let regions = self.peer_regions.lock_safe();
        let priority = self.priority_audit.lock_safe();
        pex::sample_pex_peers(
            &addrs,
            &nats,
            &regions,
            &self.ledger,
            &priority,
            exclude,
            self.endpoint_id(),
            self.nat.as_str(),
            limit,
        )
    }

    /// Random known peer address, if any.
    pub fn random_peer_addr(&self) -> Option<EndpointAddr> {
        let map = self.peer_addrs.lock_safe();
        let mut peers: Vec<_> = map
            .iter()
            .filter(|(id, _)| **id != self.endpoint_id())
            .map(|(_, addr)| addr.clone())
            .collect();
        if peers.is_empty() {
            return None;
        }
        let idx = (rand::random::<u32>() as usize) % peers.len();
        Some(peers.swap_remove(idx))
    }

    /// Audit target: skip throttled peers; prefer priority-audit, then least-audited.
    pub fn random_audit_peer(&self) -> Option<EndpointAddr> {
        let map = self.peer_addrs.lock_safe().clone();
        let priority = self.priority_audit.lock_safe().clone();
        let self_id = self.endpoint_id();

        // Only peers that confirmed pinning something for us can be audited.
        let assigned: HashSet<String> = self
            .ledger
            .assigned_peers()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let mut pool: Vec<(EndpointId, EndpointAddr)> = map
            .into_iter()
            .filter(|(id, _)| *id != self_id)
            .filter(|(id, _)| assigned.contains(&id.to_string()))
            .filter(|(id, _)| self.is_reputable_peer(id))
            .collect();

        let priority_pool: Vec<_> = pool
            .iter()
            .filter(|(id, _)| priority.contains(id))
            .cloned()
            .collect();
        if !priority_pool.is_empty() {
            pool = priority_pool;
        }

        let mut best_score = u64::MAX;
        let mut candidates: Vec<EndpointAddr> = Vec::new();
        for (id, addr) in pool {
            let snap = self.ledger.peer_snapshot(&id.to_string()).ok();
            let score = snap
                .map(|s| s.audits_passed + s.audits_failed + s.audits_timeout)
                .unwrap_or(0);
            if score < best_score {
                best_score = score;
                candidates.clear();
                candidates.push(addr);
            } else if score == best_score {
                candidates.push(addr);
            }
        }
        if candidates.is_empty() {
            return None;
        }
        let idx = (rand::random::<u32>() as usize) % candidates.len();
        Some(candidates.swap_remove(idx))
    }

    /// A blob `peer` confirmed it pinned for us; the only kind it may be audited on.
    pub fn random_assigned_hash(&self, peer: EndpointId) -> Result<Option<Hash>> {
        self.ledger
            .random_assignment(&peer.to_string())?
            .map(|h| {
                h.parse()
                    .map_err(|e| anyhow::anyhow!("parse assigned hash: {e}"))
            })
            .transpose()
    }

    /// Random pinned hash, if any.
    pub fn random_pin_hash(&self) -> Result<Option<Hash>> {
        let pins = self.storage.list_pins()?;
        if pins.is_empty() {
            return Ok(None);
        }
        let idx = (rand::random::<u32>() as usize) % pins.len();
        let hash = pins[idx]
            .hash
            .parse()
            .map_err(|e| anyhow::anyhow!("parse pin hash: {e}"))?;
        Ok(Some(hash))
    }

    /// PoW identity handshake, then remember peer addressing.
    /// Blocks direct dial when both peers are CGNAT (must use relay for data plane).
    pub async fn connect_peer(&self, addr: EndpointAddr) -> Result<()> {
        let peer_id = addr.id;
        if peer_id == self.endpoint_id() {
            return Ok(());
        }

        let peer_cgnat = self.peer_is_cgnat(peer_id);
        if relay::needs_relay(self.nat.is_cgnat(), peer_cgnat) {
            // Remember without direct dial; data plane will use /graft/relay/1.
            self.remember_peer(addr);
            sim_info!("sim_event dial_block_cgnat peer={peer_id} (remembered, no direct dial)");
            sim_info!("sim_event peer_degree n={}", self.peer_count());
            return Ok(());
        }

        let t0 = std::time::Instant::now();
        let local_quic = format!("{}:{}", self.advertise, self.quic_port);
        let (peer_cgnat, peer_region) = pow::handshake_outbound(
            self.endpoint(),
            addr.clone(),
            &self.pow.nonce,
            self.pow.c1,
            self.pow.c2,
            self.pow.hasher,
            self.nat.is_cgnat(),
            &self.region,
            &local_quic,
        )
        .await
        .with_context(|| format!("PoW identity handshake with {peer_id}"))?;
        let rtt = t0.elapsed().as_secs_f64() * 1000.0;
        self.record_rtt_ms(peer_id, rtt);

        self.remember_peer_nat(peer_id, peer_cgnat);
        self.remember_peer_region(peer_id, peer_region);
        self.remember_peer(addr);
        let degree = self.peer_count();
        let scope = if self.peer_region(peer_id) == self.region {
            "intra"
        } else {
            "cross"
        };
        info!(
            "connected to peer EndpointId={peer_id} (pow ok) peer_cgnat={peer_cgnat} region_scope={scope} rtt_ms={rtt:.1}"
        );
        sim_info!("sim_event peer_degree n={degree}");
        self.maybe_enqueue_onboard(peer_id);
        Ok(())
    }

    /// Queue work-first onboarding for a peer if needed (deduped).
    fn maybe_enqueue_onboard(&self, peer_id: EndpointId) {
        if !self.work_first || self.adversary.leech() || self.relay_server_only {
            return;
        }
        let peer_str = peer_id.to_string();
        if self.ledger.is_onboarded(&peer_str).unwrap_or(true) {
            return;
        }
        let mut inflight = self.onboard_inflight.lock_safe();
        if inflight.insert(peer_id) {
            let _ = self.onboard_tx.send(peer_id);
        }
    }

    pub async fn import_path(&self, path: &Path) -> Result<Hash> {
        let hash = self.storage.import_path(path).await?;
        info!("imported path {} -> {hash}", path.display());
        Ok(hash)
    }

    pub async fn import_bytes(&self, data: Bytes) -> Result<Hash> {
        let hash = self.storage.import_bytes(&data).await?;
        info!("imported {} bytes -> {hash}", data.len());
        Ok(hash)
    }

    /// Download a blob from `peer` by BLAKE3 hash, verify, and pin locally.
    pub async fn fetch_blob(&self, hash: Hash, peer: EndpointAddr) -> Result<FetchResult> {
        let provider = peer.id;
        self.remember_peer(peer.clone());

        info!("fetching {hash} from peer {provider}");
        let t0 = std::time::Instant::now();

        let peer_cgnat = self.peer_is_cgnat(provider);
        let bytes = if relay::needs_relay(self.nat.is_cgnat(), peer_cgnat) {
            let candidates = self.pick_relay_addrs(4);
            if candidates.is_empty() {
                bail!("cgnat-cgnat fetch requires a public relay (none known)");
            }
            let mut last_err = None;
            let mut fetched = None;
            for relay_addr in candidates {
                sim_info!(
                    "sim_event relay_fetch hash={hash} target={provider} via={}",
                    relay_addr.id
                );
                let via = relay_addr.id;
                match relay::blob_proxy_fetch(self.endpoint(), relay_addr, peer.clone(), hash).await
                {
                    Ok(b) => {
                        fetched = Some(b);
                        break;
                    }
                    Err(err) => {
                        warn!("relay fetch via {via} failed: {err:#}");
                        last_err = Some(err);
                    }
                }
            }
            fetched
                .ok_or_else(|| last_err.unwrap_or_else(|| anyhow::anyhow!("relay fetch failed")))
                .context("relay blob proxy fetch")?
        } else {
            let conn = self
                .endpoint()
                .connect(peer, iroh_blobs::ALPN)
                .await
                .with_context(|| format!("connect to provider {provider} for fetch"))?;

            let _stats = self
                .store()
                .remote()
                .fetch(conn, hash)
                .await
                .map_err(|e| anyhow::anyhow!("iroh-blobs fetch failed: {e}"))?;
            self.storage.get_bytes(hash).await?
        };

        // Ensure bytes live in our store (relay path returns raw Bytes).
        if self.storage.get_bytes(hash).await.is_err() {
            let _ = self.storage.import_bytes(&bytes).await?;
        }

        let size = bytes.len() as u64;
        let local_hash = Hash::new(&bytes);
        if local_hash != hash {
            bail!("BLAKE3 mismatch after fetch: expected {hash}, got {local_hash}");
        }

        let crate_hash = blake3::hash(&bytes);
        if crate_hash.as_bytes() != hash.as_bytes() {
            bail!("blake3 crate verification failed for {hash}");
        }

        self.storage.pin(hash, size)?;
        self.ledger
            .record_received(&provider.to_string(), size)
            .context("record bytes_received")?;

        let rtt = t0.elapsed().as_secs_f64() * 1000.0;
        self.record_rtt_ms(provider, rtt);
        let scope = if self.peer_region(provider) == self.region
            && self.peer_region(provider) != "unknown"
        {
            "intra"
        } else {
            "cross"
        };
        info!(
            "fetched and pinned {hash} ({size} bytes) from {provider} region_scope={scope} rtt_ms={rtt:.1}"
        );
        Ok(FetchResult {
            hash: hash.to_hex(),
            size,
            verified: true,
            pinned: true,
        })
    }

    /// Challenge `peer` to prove it still holds `hash`.
    pub async fn audit_peer(&self, peer: EndpointAddr, hash: Hash) -> Result<AuditResult> {
        let peer_id = peer.id;
        self.remember_peer(peer.clone());

        let size = match self.storage.pinned_size(hash)? {
            Some(s) => s,
            None => {
                let bytes = self.storage.get_bytes(hash).await?;
                bytes.len() as u64
            }
        };
        let (offset, length) = audit::pick_challenge_range(size)?;
        let expected = self
            .storage
            .read_range(hash, offset, length as u64)
            .await
            .context("read local challenge slice")?;

        // Our own copy is the reference; if it has rotted we must not blame the peer.
        if !self.storage.verify_local(hash).await? {
            self.counters.inc("audit.skip_local_damaged");
            bail!("local copy of {hash} failed verification; not auditing {peer_id} with it");
        }

        info!("auditing peer {peer_id} hash={hash} offset={offset} length={length}");

        // Inconclusive answers (unreadable, refused, garbled) are re-verified a couple of
        // times before they are held against the peer; definitive ones are never retried.
        let (mut outcome, mut reason) =
            audit::challenge_peer(self.endpoint(), peer.clone(), hash, &expected, offset).await;
        for attempt in 1..=AUDIT_REVERIFY {
            if !outcome.is_inconclusive() {
                break;
            }
            self.counters.inc("audit.reverify");
            tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
            (outcome, reason) =
                audit::challenge_peer(self.endpoint(), peer.clone(), hash, &expected, offset).await;
        }
        let reason_str = reason.map(|r| r.as_str()).unwrap_or("none");
        self.counters.inc(format!("audit.{}", outcome.as_str()));
        sim_info!(
            "sim_event audit_outcome peer={peer_id} hash={hash} outcome={} reason={reason_str}",
            outcome.as_str()
        );

        let snap = match outcome {
            AuditOutcome::Pass => {
                sim_info!("sim_event audit_pass peer={peer_id} hash={hash}");
                self.priority_audit.lock_safe().remove(&peer_id);
                self.recent_timeout.lock_safe().remove(&peer_id);
                self.ledger.record_audit_pass(&peer_id.to_string())?
            }
            // Definitive failures: the peer answered and the data was wrong or gone.
            AuditOutcome::Mismatch | AuditOutcome::MissingBlob => {
                let s = self.ledger.record_audit_mismatch(&peer_id.to_string())?;
                sim_info!(
                    "sim_event audit_mismatch peer={peer_id} hash={hash} throttled=true trust={}",
                    s.trust_score
                );
                if let Err(err) = self.whisper_mismatch(peer_id, hash).await {
                    warn!("whisper_mismatch failed: {err:#}");
                }
                if let Err(err) = self.heal_replicate(hash, peer_id).await {
                    warn!("heal_replicate after mismatch failed: {err:#}");
                }
                s
            }
            // Still inconclusive after re-verification: contain the peer; repeated
            // containment escalates to a failure.
            AuditOutcome::Unreadable | AuditOutcome::Refused | AuditOutcome::Indeterminate => {
                let (s, escalated) = self.ledger.record_audit_contained(&peer_id.to_string())?;
                self.counters.inc("audit.contained");
                sim_info!(
                    "sim_event audit_contained peer={peer_id} hash={hash} escalated={escalated} throttled={}",
                    s.throttled
                );
                if escalated {
                    self.counters.inc("audit.contained_escalated");
                    if let Err(err) = self.whisper_mismatch(peer_id, hash).await {
                        warn!("whisper_mismatch failed: {err:#}");
                    }
                    if let Err(err) = self.heal_replicate(hash, peer_id).await {
                        warn!("heal_replicate after escalation failed: {err:#}");
                    }
                }
                s
            }
            // An unreachable peer says nothing about the data it holds.
            AuditOutcome::Offline => {
                let s = self.ledger.record_audit_timeout(&peer_id.to_string())?;
                self.recent_timeout.lock_safe().insert(peer_id);
                sim_info!(
                    "sim_event audit_timeout peer={peer_id} hash={hash} throttled={}",
                    s.throttled
                );
                s
            }
        };

        let passed = outcome.is_pass();
        info!(
            "audit vs {peer_id}: outcome={} trust={} throttled={}",
            outcome.as_str(),
            snap.trust_score,
            snap.throttled
        );

        Ok(AuditResult {
            passed,
            outcome: outcome.as_str().to_string(),
            reason: reason.map(|r| r.as_str().to_string()),
            peer_id: peer_id.to_string(),
            hash: hash.to_hex(),
            offset,
            length,
            trust_score: snap.trust_score,
            throttled: snap.throttled,
            audits_passed: snap.audits_passed,
            audits_failed: snap.audits_failed,
            audits_timeout: snap.audits_timeout,
        })
    }

    /// Whisper a signed mismatch receipt to up to 5 positive-balance peers (TTL 1).
    pub async fn whisper_mismatch(&self, suspect: EndpointId, hash: Hash) -> Result<()> {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let receipt = whisper::make_receipt(self.endpoint().secret_key(), suspect, hash, ts_ms);

        let candidates = self.peer_addrs.lock_safe().clone();
        let self_id = self.endpoint_id();
        let mut recipients: Vec<(EndpointId, EndpointAddr)> = Vec::new();
        for (id, addr) in candidates {
            if id == self_id || id == suspect {
                continue;
            }
            let snap = match self.ledger.peer_snapshot(&id.to_string()) {
                Ok(s) => s,
                Err(_) => continue,
            };
            if snap.throttled {
                continue;
            }
            // Positive ledger balance: peer has contributed more than taken.
            if snap.bytes_received <= snap.bytes_served {
                continue;
            }
            recipients.push((id, addr));
        }
        {
            use rand::seq::SliceRandom;
            let mut rng = rand::rng();
            recipients.shuffle(&mut rng);
        }
        recipients.truncate(5);

        for (peer_id, addr) in recipients {
            match whisper::send_whisper(self.endpoint(), addr, &receipt).await {
                Ok(()) => {
                    sim_info!(
                        "sim_event whisper_sent peer={peer_id} suspect={suspect} hash={hash}"
                    );
                }
                Err(err) => {
                    warn!("whisper_sent fail peer={peer_id}: {err:#}");
                }
            }
        }
        Ok(())
    }

    /// Pull `hash` onto a healthy peer (exclude throttled / whispered / timed-out); up to 3 tries.
    pub async fn heal_replicate(&self, hash: Hash, exclude: EndpointId) -> Result<()> {
        if !self.heal_allowed_for_hash(hash.as_bytes()) {
            sim_warn!("sim_event heal_pull fail hash={hash} reason=revoked");
            return Ok(());
        }
        let candidates = self.peer_addrs.lock_safe().clone();
        let priority = self.priority_audit.lock_safe().clone();
        let timed_out = self.recent_timeout.lock_safe().clone();
        let self_id = self.endpoint_id();
        let targets: Vec<(EndpointId, EndpointAddr)> = candidates
            .into_iter()
            .filter(|(id, _)| *id != self_id && *id != exclude)
            .filter(|(id, _)| !priority.contains(id))
            .filter(|(id, _)| !timed_out.contains(id))
            .filter(|(id, _)| self.is_reputable_peer(id))
            .collect();
        if targets.is_empty() {
            sim_warn!("sim_event heal_pull fail hash={hash} reason=no_healthy_peer");
            return Ok(());
        }
        let ranked = self.sort_addrs_by_rtt(targets.into_iter().map(|(_, a)| a).collect());
        let targets: Vec<(EndpointId, EndpointAddr)> =
            ranked.into_iter().map(|a| (a.id, a)).collect();

        let mut last_err = String::from("no attempts");
        for (peer_id, addr) in targets.into_iter().take(3) {
            let peer_str = peer_id.to_string();
            let reply = compute::rpc(
                self.endpoint(),
                addr,
                ComputeMsg::Pull {
                    hashes: vec![*hash.as_bytes()],
                    provider_ticket: self.ticket().to_string(),
                },
            )
            .await;
            match reply {
                Ok(ComputeReply { ok: true, .. }) => {
                    self.ledger.record_assignment(&peer_str, &hash.to_hex())?;
                    sim_info!("sim_event heal_pull ok peer={peer_str} hash={hash}");
                    return Ok(());
                }
                Ok(ComputeReply {
                    ok: false, error, ..
                }) => {
                    last_err = error.unwrap_or_else(|| "unknown".into());
                    warn!("heal_pull attempt fail peer={peer_str} hash={hash} err={last_err}");
                }
                Err(err) => {
                    last_err = format!("{err:#}");
                    warn!("heal_pull attempt fail peer={peer_str} hash={hash} err={last_err}");
                }
            }
        }
        sim_warn!("sim_event heal_pull fail hash={hash} err={last_err}");
        Ok(())
    }

    /// Import a video, encrypt+HLS locally, pin, escrow shares, and replicate.
    pub async fn upload_and_transcode(&self, data: Bytes) -> Result<TranscodeUploadResult> {
        self.publish_video(data, compute::PublishMeta::default())
            .await
    }

    /// Publish video with human metadata + content announce.
    pub async fn publish_video(
        &self,
        data: Bytes,
        meta: compute::PublishMeta,
    ) -> Result<TranscodeUploadResult> {
        let raw_hash = self.import_bytes(data).await?;
        info!("transcoding {raw_hash} (encrypted)");
        let secret = self.endpoint().secret_key().clone();
        let plan = self.plan_escrow();
        let holder_ids: Vec<[u8; 32]> = plan.holders.iter().map(|h| *h.id.as_bytes()).collect();
        let threshold = plan.threshold;
        let local = compute::transcode_local_encrypted(
            &self.storage,
            &self.work_dir,
            raw_hash,
            &secret,
            &holder_ids,
            threshold,
            meta.clone(),
        )
        .await;
        let enc = match local {
            Ok(enc) => enc,
            // Heavy job on a node with no NVENC/VAAPI: offload, never run software.
            Err(err) if err.downcast_ref::<compute::HeavyNeedsHw>().is_some() => {
                info!("{err:#}; offloading to a compute peer");
                self.transcode_via_peer(raw_hash, &secret, &holder_ids, threshold, meta, err)
                    .await?
            }
            Err(err) => return Err(err),
        };
        let hashes: Vec<[u8; 32]> = enc.segments.iter().map(|s| s.hash).collect();
        self.vanguard.lock_safe().register_video(
            enc.video_id.clone(),
            *secret.public().as_bytes(),
            hashes.clone(),
            0,
        );
        if self.adversary.bad_uploader() {
            self.flags.lock_safe().mark_bad(&enc.video_id);
        }
        let capsule = enc
            .capsule
            .as_ref()
            .context("encrypted publish produced no capsule")?;
        self.escrow_shares(capsule, enc.shares.clone(), hashes.clone())
            .await
            .context("escrow key shares")?;

        let mut all_hashes = hashes;
        all_hashes.push(enc.manifest_hash);
        if enc.capsule_hash != [0u8; 32] {
            all_hashes.push(enc.capsule_hash);
        }
        if let Some(ref th) = enc.thumbnail_hash
            && let Ok(h) = th.parse::<Hash>()
        {
            all_hashes.push(*h.as_bytes());
        }
        let worker_id = self.endpoint_id().to_string();
        self.replicate_hashes(&all_hashes, &worker_id).await?;

        let creator = hex::encode(secret.public().as_bytes());
        let ann = crate::whisper::ContentAnnounce {
            content_id: enc.video_id.clone(),
            manifest_hash: Hash::from_bytes(enc.manifest_hash).to_hex(),
            kind: "video".into(),
            title: enc.title.clone(),
            creator_pubkey: creator,
            created_at_ms: crate::manifest::now_ms(),
        };
        self.remember_announce(ann.clone());
        let _ = self.fanout_announce(ann).await;
        self.unpinned.lock_safe().remove(&enc.video_id);

        info!(
            "upload_and_transcode done raw={raw_hash} manifest={} worker={worker_id} bytes={} video={}",
            Hash::from_bytes(enc.manifest_hash),
            enc.total_bytes,
            enc.video_id
        );

        Ok(TranscodeUploadResult {
            raw_hash: raw_hash.to_hex(),
            manifest_hash: Hash::from_bytes(enc.manifest_hash).to_hex(),
            worker: worker_id,
            segments: enc
                .segments
                .into_iter()
                .map(|s| SegmentInfoJson {
                    name: s.name,
                    hash: Hash::from_bytes(s.hash).to_hex(),
                    size: s.size,
                })
                .collect(),
            video_id: Some(enc.video_id),
            capsule_hash: Some(Hash::from_bytes(enc.capsule_hash).to_hex()),
        })
    }

    pub fn remember_announce(&self, ann: crate::whisper::ContentAnnounce) {
        self.content_announces
            .lock_safe()
            .insert(ann.content_id.clone(), ann);
    }

    pub async fn fanout_announce(&self, ann: crate::whisper::ContentAnnounce) -> Result<()> {
        use rand::seq::SliceRandom;
        let mut peers: Vec<_> = self.peer_addrs.lock_safe().values().cloned().collect();
        // Sample uniformly instead of taking whichever peers the map yields
        // first, so a swarm larger than the cap does not systematically
        // starve the same peers.
        peers.shuffle(&mut rand::rng());
        peers.truncate(ANNOUNCE_FANOUT);
        let mut sends = tokio::task::JoinSet::new();
        for peer in peers {
            let endpoint = self.endpoint().clone();
            let ann = ann.clone();
            sends.spawn(async move {
                let target = peer.id;
                let sent = tokio::time::timeout(
                    ANNOUNCE_SEND_TIMEOUT,
                    crate::whisper::send_envelope(
                        &endpoint,
                        peer,
                        crate::whisper::WhisperEnvelope::ContentAnnounce(ann),
                    ),
                )
                .await;
                (target, sent)
            });
        }
        let (mut delivered, mut failed) = (0usize, 0usize);
        while let Some(joined) = sends.join_next().await {
            match joined {
                Ok((_, Ok(Ok(())))) => delivered += 1,
                Ok((target, Ok(Err(err)))) => {
                    failed += 1;
                    warn!("content announce to {target} failed: {err:#}");
                }
                Ok((target, Err(_))) => {
                    failed += 1;
                    warn!("content announce to {target} timed out");
                }
                Err(err) => {
                    failed += 1;
                    warn!("content announce task failed: {err}");
                }
            }
        }
        for _ in 0..delivered {
            self.counters.inc("announce.delivered");
        }
        for _ in 0..failed {
            self.counters.inc("announce.failed");
        }
        // Piggy-back BarterCast edge gossip on the same fanout.
        let _ = self.gossip_reputation().await;
        Ok(())
    }

    /// Refresh the subjective reputation graph from the local ledger and return
    /// a gossip payload of the strongest edges.
    pub fn reputation_gossip(&self) -> Vec<FlowReport> {
        let self_id = *self.endpoint().id().as_bytes();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut view = self.reputation.lock_safe();
        if let Ok(rows) = self.ledger.list_peers() {
            for row in rows {
                let Ok(bytes) = hex::decode(&row.node_id) else {
                    continue;
                };
                if bytes.len() != 32 {
                    continue;
                }
                let mut peer = [0u8; 32];
                peer.copy_from_slice(&bytes);
                if row.bytes_served > 0 {
                    view.observe(self_id, peer, row.bytes_served, now);
                }
                if row.bytes_received > 0 {
                    view.observe(peer, self_id, row.bytes_received, now);
                }
            }
        }
        view.gossip_payload(&self_id, MAX_REPORTS)
    }

    /// Blend BarterCast score into the peer's trust for gating decisions.
    /// A cold-start leech (negative flow) is treated as lower-trust; a transitive
    /// contributor can clear the soft threshold even with a default ledger score.
    pub fn effective_trust(&self, peer_id: &iroh::EndpointId) -> u64 {
        let ledger = self
            .ledger
            .peer_snapshot(&peer_id.to_string())
            .map(|s| s.trust_score)
            .unwrap_or(50);
        let self_id = *self.endpoint().id().as_bytes();
        let peer = *peer_id.as_bytes();
        let rep = self.reputation.lock_safe().trust_units(&self_id, &peer);
        // 70% ledger, 30% BarterCast — keeps audit-driven trust primary.
        ((ledger * 7) + (rep * 3)) / 10
    }

    pub fn ingest_flow_reports(&self, reports: &[FlowReport]) {
        self.reputation.lock_safe().ingest_reports(reports);
    }

    /// True when the peer is not throttled and has non-trivial effective trust.
    fn is_reputable_peer(&self, id: &EndpointId) -> bool {
        if self.ledger.is_throttled(&id.to_string()).unwrap_or(true) {
            return false;
        }
        self.effective_trust(id) >= 25
    }

    /// Push a bounded set of flow reports to currently connected peers.
    pub async fn gossip_reputation(&self) -> Result<()> {
        let reports = self.reputation_gossip();
        if reports.is_empty() {
            return Ok(());
        }
        let peers: Vec<_> = self.peer_addrs.lock_safe().values().cloned().collect();
        let env = crate::whisper::WhisperEnvelope::FlowReports(reports);
        for addr in peers.into_iter().take(16) {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                crate::whisper::send_envelope(self.endpoint(), addr, env.clone()),
            )
            .await;
        }
        self.counters.inc("reputation.gossip");
        Ok(())
    }

    /// Ensure at least `REPLICATION_FACTOR` holders among peers via Pull jobs.
    pub async fn replicate_hashes(&self, hashes: &[[u8; 32]], worker_id: &str) -> Result<()> {
        let mut holders: BTreeSet<String> = BTreeSet::new();
        if worker_id != self.endpoint_id().to_string() {
            holders.insert(worker_id.to_string());
        }

        // Prefer the worker as the provider when it holds the artifacts.
        let provider_ticket = if let Some(addr) = self.peer_addr_for_id_str(worker_id) {
            EndpointTicket::new(addr).to_string()
        } else {
            self.ticket().to_string()
        };

        let candidates = self.peer_addrs.lock_safe().clone();
        for (peer_id, addr) in candidates {
            if holders.len() >= REPLICATION_FACTOR {
                break;
            }
            let peer_str = peer_id.to_string();
            if peer_str == worker_id || peer_id == self.endpoint_id() {
                continue;
            }
            // Still replicate onto throttled peers so the swarm keeps copies.
            info!(
                "replicating {} hashes to peer {peer_str} (holders={}/{})",
                hashes.len(),
                holders.len(),
                REPLICATION_FACTOR
            );
            let reply = compute::rpc(
                self.endpoint(),
                addr,
                ComputeMsg::Pull {
                    hashes: hashes.to_vec(),
                    provider_ticket: provider_ticket.clone(),
                },
            )
            .await;
            match reply {
                Ok(ComputeReply { ok: true, .. }) => {
                    for h in hashes {
                        self.ledger
                            .record_assignment(&peer_str, &Hash::from_bytes(*h).to_hex())?;
                    }
                    holders.insert(peer_str);
                }
                Ok(ComputeReply {
                    ok: false, error, ..
                }) => {
                    warn!(
                        "Pull to {peer_str} failed: {}",
                        error.unwrap_or_else(|| "unknown".into())
                    );
                }
                Err(err) => warn!("Pull RPC to {peer_str} error: {err:#}"),
            }
        }
        Ok(())
    }

    /// Local blob or fetch from known peers (skipping dead ones).
    ///
    /// If the local FsStore entry was poisoned (e.g. on-disk `.data` deleted while
    /// the process is running), falls back to downloading into a fresh temp store
    /// and re-importing via `add_bytes`, which recovers over a poisoned entry.
    pub async fn get_or_fetch_blob(&self, hash: Hash) -> Result<Bytes> {
        if let Ok(bytes) = self.storage.get_bytes(hash).await {
            return Ok(bytes);
        }

        let peers: Vec<EndpointAddr> = self.peer_addrs.lock_safe().values().cloned().collect();
        let peers = self.sort_addrs_by_rtt(peers);

        for peer in peers {
            let peer_id = peer.id;
            let t0 = std::time::Instant::now();
            let scope = if self.peer_region(peer_id) == self.region
                && self.peer_region(peer_id) != "unknown"
            {
                "intra"
            } else {
                "cross"
            };
            // Use fetch_blob so CGNAT↔CGNAT goes through the public swarm relay.
            let fut = self.fetch_blob(hash, peer.clone());
            match tokio::time::timeout(Duration::from_secs(30), fut).await {
                Ok(Ok(_)) => match self.storage.get_bytes(hash).await {
                    Ok(bytes) => {
                        let rtt = t0.elapsed().as_secs_f64() * 1000.0;
                        self.record_rtt_ms(peer_id, rtt);
                        info!(
                            "get_or_fetch {hash} recovered from {peer_id} region_scope={scope} rtt_ms={rtt:.1}"
                        );
                        return Ok(bytes);
                    }
                    Err(err) => {
                        warn!("get_or_fetch {hash} pinned but unread from {peer_id}: {err:#}");
                    }
                },
                Ok(Err(err)) => {
                    warn!("get_or_fetch {hash} from {peer_id} failed: {err:#}");
                }
                Err(_) => {
                    warn!("get_or_fetch {hash} from {peer_id} timed out");
                }
            }
        }
        bail!("blob {hash} not found locally or on any known peer")
    }

    /// Non-throttled peers that may accept a transcode job, in stable id order.
    /// Capability is not advertised: a CPU-only peer refuses heavy jobs itself.
    fn transcode_worker_candidates(&self) -> Vec<(EndpointId, EndpointAddr)> {
        let addrs = self.peer_addrs.lock_safe().clone();
        let mut ids: Vec<EndpointId> = addrs.keys().copied().collect();
        ids.sort();
        ids.into_iter()
            .filter(|id| *id != self.endpoint_id())
            .filter(|id| self.is_reputable_peer(id))
            .filter_map(|id| addrs.get(&id).map(|a| (id, a.clone())))
            .collect()
    }

    /// Offload a heavy transcode: ask peers in turn until one with HW encodes it,
    /// then pull the plaintext segments and seal them locally.
    async fn transcode_via_peer(
        &self,
        raw_hash: Hash,
        secret: &SecretKey,
        holders: &[[u8; 32]],
        threshold: usize,
        meta: compute::PublishMeta,
        local_err: anyhow::Error,
    ) -> Result<compute::EncryptedHlsResult> {
        const MAX_WORKER_TRIES: usize = 4;
        let candidates = self.transcode_worker_candidates();
        if candidates.is_empty() {
            bail!("{local_err:#}; no compute peer available to offload to");
        }
        let provider_ticket = self.ticket().to_string();
        let mut failures: Vec<String> = Vec::new();
        for (peer_id, addr) in candidates.into_iter().take(MAX_WORKER_TRIES) {
            let reply = compute::rpc(
                self.endpoint(),
                addr.clone(),
                ComputeMsg::Transcode {
                    video_hash: *raw_hash.as_bytes(),
                    provider_ticket: provider_ticket.clone(),
                },
            )
            .await;
            let reply = match reply {
                Ok(r) if r.ok => r,
                Ok(r) => {
                    let why = r.error.unwrap_or_else(|| "unknown".into());
                    warn!("transcode worker {peer_id} refused: {why}");
                    failures.push(format!("{peer_id}: {why}"));
                    continue;
                }
                Err(err) => {
                    warn!("transcode RPC to {peer_id} failed: {err:#}");
                    failures.push(format!("{peer_id}: {err:#}"));
                    continue;
                }
            };
            match compute::fetch_remote_transcode(self.endpoint(), addr, &reply).await {
                Ok(remote) => {
                    info!(
                        "transcode offloaded to {peer_id}: {} segments",
                        remote.segments.len()
                    );
                    return compute::seal_remote_transcode(
                        &self.storage,
                        &self.work_dir,
                        raw_hash,
                        remote,
                        secret,
                        holders,
                        threshold,
                        meta,
                    )
                    .await;
                }
                Err(err) => {
                    warn!("fetching transcode output from {peer_id} failed: {err:#}");
                    failures.push(format!("{peer_id}: {err:#}"));
                }
            }
        }
        bail!(
            "{local_err:#}; no compute peer could encode it ({})",
            failures.join("; ")
        )
    }

    fn peer_addr_for_id_str(&self, id: &str) -> Option<EndpointAddr> {
        let map = self.peer_addrs.lock_safe();
        map.iter()
            .find(|(k, _)| k.to_string() == id)
            .map(|(_, v)| v.clone())
    }

    pub async fn shutdown(self) -> Result<()> {
        self.router
            .shutdown()
            .await
            .map_err(|e| anyhow::anyhow!("router shutdown: {e}"))?;
        Ok(())
    }
}

/// Download `hash` into a throwaway FsStore, then re-import into `storage`.
/// Used when the primary store has a poisoned entry for `hash`.
async fn fetch_via_temp_store(
    endpoint: &Endpoint,
    storage: &BlobStorage,
    hash: Hash,
    peer: EndpointAddr,
) -> Result<Bytes> {
    let tmp = std::env::temp_dir().join(format!(
        "graft-fetch-{}-{}",
        hash.to_hex(),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).context("create temp FsStore dir")?;
    let tmp_store = FsStore::load(&tmp).await.context("open temp FsStore")?;
    let conn = endpoint
        .connect(peer, iroh_blobs::ALPN)
        .await
        .context("connect peer for temp-store fetch")?;
    tmp_store
        .remote()
        .fetch(conn, hash)
        .await
        .map_err(|e| anyhow::anyhow!("temp-store fetch {hash}: {e}"))?;
    let bytes = tmp_store
        .blobs()
        .get_bytes(hash)
        .await
        .map_err(|e| anyhow::anyhow!("temp-store get_bytes {hash}: {e}"))?;
    let size = bytes.len() as u64;
    // add_bytes recovers over a poisoned primary entry (iroh-blobs FsStore behavior).
    let tag = storage
        .store()
        .blobs()
        .add_bytes(bytes.clone())
        .await
        .map_err(|e| anyhow::anyhow!("re-import after poison bypass: {e}"))?;
    if tag.hash != hash {
        bail!("re-import hash mismatch: expected {hash}, got {}", tag.hash);
    }
    storage.pin(hash, size)?;
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(bytes)
}

#[cfg(feature = "sim")]
fn spawn_corruptor(storage: Arc<BlobStorage>, data_dir: PathBuf) {
    tokio::spawn(async move {
        let mut logged: BTreeSet<String> = BTreeSet::new();
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        loop {
            tick.tick().await;
            let pins = match storage.list_pins() {
                Ok(p) => p,
                Err(err) => {
                    warn!("corruptor list_pins: {err:#}");
                    continue;
                }
            };
            for pin in pins {
                let path = data_dir
                    .join("blobs")
                    .join("data")
                    .join(format!("{}.data", pin.hash));
                // Whatever the store does with the payload, this node's ranged reads (and
                // so its audit answers) now return zeros.
                if let Ok(hash) = pin.hash.parse::<Hash>() {
                    storage.sim_corrupt(hash);
                }
                if !path.exists() {
                    if logged.insert(pin.hash.clone()) {
                        sim_info!("sim_event corruptor_zero hash={} inline=true", pin.hash);
                    }
                    continue;
                }
                let size = pin
                    .size
                    .max(std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0));
                let zeros = vec![0u8; size as usize];
                if let Err(err) = std::fs::write(&path, &zeros) {
                    warn!("corruptor_zero fail hash={} err={err}", pin.hash);
                    continue;
                }
                if logged.insert(pin.hash.clone()) {
                    sim_info!("sim_event corruptor_zero hash={}", pin.hash);
                }
            }
        }
    });
}

const ONBOARD_PIN_MAX_BYTES: u64 = 256 * 1024;

/// How an onboarding attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnboardOutcome {
    Onboarded,
    /// We hold nothing to push yet; not the peer's fault, retried once we do.
    NothingToPush,
    Failed,
}

/// Exponential retry delay after `fails` consecutive onboarding failures.
fn onboard_backoff(fails: u32) -> Duration {
    Duration::from_secs((1u64 << fails.min(6)).min(60))
}

/// Push a small pin to `peer_id`, audit it, and mark onboarded on pass.
async fn run_onboard_peer(
    endpoint: &Endpoint,
    storage: &BlobStorage,
    ledger: &ReciprocityLedger,
    peer_addrs: &Mutex<HashMap<EndpointId, EndpointAddr>>,
    inflight: &Mutex<HashSet<EndpointId>>,
    counters: &Counters,
    provider_ticket: &str,
    peer_id: EndpointId,
) -> Result<OnboardOutcome> {
    let peer_str = peer_id.to_string();
    let finish = || {
        inflight.lock_safe().remove(&peer_id);
    };

    if ledger.is_onboarded(&peer_str).unwrap_or(false) {
        finish();
        return Ok(OnboardOutcome::Onboarded);
    }

    // Prefer a remembered ticket addr; fall back to id-only (iroh may reuse
    // the path from the peer's recent inbound connection).
    let addr = {
        let map = peer_addrs.lock_safe();
        map.get(&peer_id)
            .cloned()
            .unwrap_or_else(|| EndpointAddr::new(peer_id))
    };

    let pins = storage.list_pins()?;
    if pins.is_empty() {
        counters.inc("onboard.defer.no_pins");
        sim_info!("sim_event onboard_defer peer={peer_str} reason=no_pins");
        finish();
        return Ok(OnboardOutcome::NothingToPush);
    }
    let pin = pins
        .iter()
        .filter(|p| p.size > 0 && p.size <= ONBOARD_PIN_MAX_BYTES)
        .min_by_key(|p| p.size)
        .or_else(|| pins.iter().filter(|p| p.size > 0).min_by_key(|p| p.size));
    let Some(pin) = pin else {
        counters.inc("onboard.defer.no_pins");
        sim_info!("sim_event onboard_defer peer={peer_str} reason=no_pins");
        finish();
        return Ok(OnboardOutcome::NothingToPush);
    };
    let hash: Hash = pin
        .hash
        .parse()
        .map_err(|e| anyhow::anyhow!("parse onboard pin hash: {e}"))?;

    let reply = compute::rpc(
        endpoint,
        addr.clone(),
        ComputeMsg::Pull {
            hashes: vec![*hash.as_bytes()],
            provider_ticket: provider_ticket.to_string(),
        },
    )
    .await;
    match reply {
        Ok(ComputeReply { ok: true, .. }) => {
            ledger.record_assignment(&peer_str, &hash.to_hex())?;
        }
        Ok(ComputeReply {
            ok: false, error, ..
        }) => {
            counters.inc("onboard.fail.pull_rejected");
            sim_warn!(
                "sim_event onboard_fail peer={peer_str} reason=pull_rejected err={}",
                error.unwrap_or_else(|| "unknown".into())
            );
            finish();
            return Ok(OnboardOutcome::Failed);
        }
        Err(err) => {
            counters.inc("onboard.fail.pull_transport");
            sim_warn!("sim_event onboard_fail peer={peer_str} reason=pull_transport err={err:#}");
            finish();
            return Ok(OnboardOutcome::Failed);
        }
    }

    let size = match storage.pinned_size(hash)? {
        Some(s) => s,
        None => storage.get_bytes(hash).await?.len() as u64,
    };
    if !storage.verify_local(hash).await? {
        counters.inc("onboard.skip_local_damaged");
        finish();
        return Ok(OnboardOutcome::NothingToPush);
    }
    let (offset, length) = audit::pick_challenge_range(size)?;
    let expected = storage
        .read_range(hash, offset, length as u64)
        .await
        .context("onboard audit read local slice")?;

    let (outcome, reason) = audit::challenge_peer(endpoint, addr, hash, &expected, offset).await;
    counters.inc(format!("onboard.audit.{}", outcome.as_str()));
    let result = if outcome.is_pass() {
        ledger.mark_onboarded(&peer_str)?;
        counters.inc("onboard.pass");
        sim_info!("sim_event onboard_pass peer={peer_str} hash={hash}");
        OnboardOutcome::Onboarded
    } else {
        counters.inc(format!("onboard.fail.audit_{}", outcome.as_str()));
        sim_warn!(
            "sim_event onboard_fail peer={peer_str} reason=audit_{} responder={}",
            outcome.as_str(),
            reason.map(|r| r.as_str()).unwrap_or("none")
        );
        OnboardOutcome::Failed
    };
    finish();
    Ok(result)
}

fn spawn_provider_gate(
    ledger: Arc<ReciprocityLedger>,
    max_debt_bytes: u64,
    refuse_serve: bool,
    seeding_paused: Arc<AtomicBool>,
    work_first: bool,
    onboard_tx: tokio::sync::mpsc::UnboundedSender<EndpointId>,
    onboard_inflight: Arc<Mutex<HashSet<EndpointId>>>,
) -> EventSender {
    let mask = EventMask {
        connected: ConnectMode::Intercept,
        get: RequestMode::InterceptLog,
        get_many: RequestMode::Disabled,
        ..EventMask::DEFAULT
    };
    let (tx, mut rx) = EventSender::channel(64, mask);
    tokio::spawn(async move {
        let mut connections: HashMap<u64, EndpointId> = HashMap::new();
        while let Some(msg) = rx.recv().await {
            match msg {
                ProviderMessage::ClientConnected(msg) => {
                    let res: Result<(), AbortReason> = match msg.endpoint_id {
                        Some(endpoint_id) => {
                            connections.insert(msg.connection_id, endpoint_id);
                            let _ = ledger.ensure_peer(&endpoint_id.to_string());
                            Ok(())
                        }
                        None => Err(AbortReason::Permission),
                    };
                    msg.tx.send(res).await.ok();
                }
                ProviderMessage::ConnectionClosed(msg) => {
                    connections.remove(&msg.connection_id);
                }
                ProviderMessage::GetRequestReceived(msg) => {
                    let connection_id = msg.connection_id;
                    let peer = connections.get(&connection_id).copied();
                    let mut need_onboard: Option<EndpointId> = None;
                    let allowed = if refuse_serve || seeding_paused.load(Ordering::Relaxed) {
                        if seeding_paused.load(Ordering::Relaxed) {
                            sim_info!("sim_event seeding_paused_refuse_get peer={peer:?}");
                        } else {
                            sim_info!("sim_event leech_refuse_get peer={peer:?}");
                        }
                        false
                    } else {
                        match peer {
                            Some(peer_id) => {
                                let peer_str = peer_id.to_string();
                                // While we are pushing a pin for onboarding, allow
                                // the newbie's fetch of that pin through the gate.
                                let inflight_now = onboard_inflight.lock_safe().contains(&peer_id);
                                if inflight_now {
                                    true
                                } else {
                                    let allowed = ledger
                                        .allow_serve(&peer_str, max_debt_bytes, work_first)
                                        .unwrap_or(false);
                                    if !allowed
                                        && work_first
                                        && !ledger.is_onboarded(&peer_str).unwrap_or(true)
                                    {
                                        need_onboard = Some(peer_id);
                                    }
                                    allowed
                                }
                            }
                            None => false,
                        }
                    };
                    if let Some(peer_id) = need_onboard {
                        let mut inflight = onboard_inflight.lock_safe();
                        if inflight.insert(peer_id) {
                            let _ = onboard_tx.send(peer_id);
                        }
                    }
                    let res = if allowed {
                        Ok(())
                    } else {
                        warn!(
                            "rejecting blob GET from {:?} (throttled, reciprocity debt, or not onboarded)",
                            peer
                        );
                        Err(AbortReason::Permission)
                    };
                    msg.tx.send(res).await.ok();

                    if allowed && let Some(peer_id) = peer {
                        let ledger = ledger.clone();
                        let mut updates = msg.rx;
                        tokio::spawn(async move {
                            while let Ok(Some(update)) = updates.recv().await {
                                if let RequestUpdate::Completed(done) = update {
                                    let served = done.stats.payload_bytes_sent;
                                    if served > 0 {
                                        if let Err(err) =
                                            ledger.record_served(&peer_id.to_string(), served)
                                        {
                                            warn!(
                                                "failed to record bytes_served for {peer_id}: {err:#}"
                                            );
                                        } else {
                                            info!("recorded bytes_served={served} to {peer_id}");
                                        }
                                    }
                                }
                            }
                        });
                    }
                }
                _ => {}
            }
        }
    });
    tx
}

/// Parse an `EndpointTicket` string or raw `EndpointId@127.0.0.1:port` form.
fn short_id(s: &str) -> String {
    let t = s.trim();
    if t.len() <= 10 {
        t.to_string()
    } else {
        format!("{}…{}", &t[..6], &t[t.len().saturating_sub(4)..])
    }
}

fn build_comment_tree(
    store: &crate::comments::CommentStore,
    comments: &[crate::comments::Comment],
    show_hidden: bool,
) -> Vec<CommentNode> {
    use crate::comments::comment_hash;
    let mut nodes: HashMap<[u8; 32], CommentNode> = HashMap::new();
    let mut order: Vec<[u8; 32]> = Vec::new();
    for c in comments {
        let h = comment_hash(c);
        let hidden =
            store.is_hidden(&h) || store.spam_weight(&h) >= crate::comments::SPAM_WEIGHT_THRESHOLD;
        if hidden && !show_hidden {
            continue;
        }
        let parent = c.parent_msg_hash;
        nodes.insert(
            h,
            CommentNode {
                msg_hash: hex::encode(h),
                parent_msg_hash: hex::encode(parent),
                author_pubkey: hex::encode(c.author_pubkey),
                body: c.body.clone(),
                ts_ms: c.ts_ms,
                upvotes: store.upvote_sum(&h),
                hidden,
                replies: Vec::new(),
            },
        );
        order.push(h);
    }
    let mut roots = Vec::new();
    let zero = [0u8; 32];
    for h in &order {
        let parent = comments
            .iter()
            .find(|c| comment_hash(c) == *h)
            .map(|c| c.parent_msg_hash)
            .unwrap_or(zero);
        if (parent == zero || !nodes.contains_key(&parent))
            && let Some(n) = nodes.remove(h)
        {
            roots.push(n);
        }
    }
    // Attach remaining as replies to parents still in map or as roots.
    let leftover: Vec<_> = nodes.drain().collect();
    for (h, node) in leftover {
        let parent = crate::util::parse_hex32(&node.parent_msg_hash).unwrap_or(zero);
        let mut attached = false;
        for root in &mut roots {
            if attach_reply(root, parent, node.clone()) {
                attached = true;
                break;
            }
        }
        if !attached {
            let _ = h;
            roots.push(node);
        }
    }
    roots.sort_by_key(|a| a.ts_ms);
    roots
}

fn attach_reply(node: &mut CommentNode, parent: [u8; 32], child: CommentNode) -> bool {
    let mine = crate::util::parse_hex32(&node.msg_hash).unwrap_or([0u8; 32]);
    if mine == parent {
        node.replies.push(child);
        node.replies.sort_by_key(|a| a.ts_ms);
        return true;
    }
    for r in &mut node.replies {
        if attach_reply(r, parent, child.clone()) {
            return true;
        }
    }
    false
}

pub fn parse_peer_addr(s: &str) -> Result<EndpointAddr> {
    if let Ok(ticket) = s.parse::<EndpointTicket>() {
        return Ok(ticket.endpoint_addr().clone());
    }

    let Some((id_part, addr_part)) = s.split_once('@') else {
        bail!("peer must be an EndpointTicket or EndpointId@host:port, got {s}");
    };
    let id: EndpointId = id_part
        .parse()
        .with_context(|| format!("parse EndpointId from {id_part}"))?;
    let sock: SocketAddr = addr_part
        .parse()
        .with_context(|| format!("parse socket addr from {addr_part}"))?;
    Ok(EndpointAddr::from_parts(id, [TransportAddr::Ip(sock)]))
}

/// Chosen escrow holders and the reconstruction threshold.
struct EscrowPlan {
    holders: Vec<EndpointAddr>,
    threshold: usize,
}

/// Resolves escrow holder ids to dialable addresses from the peer book.
struct PeerDirectory {
    peer_addrs: Arc<Mutex<HashMap<EndpointId, EndpointAddr>>>,
    tickets: Arc<Mutex<Vec<EndpointAddr>>>,
}

impl HolderDirectory for PeerDirectory {
    fn addr_of(&self, holder: &[u8; 32]) -> Option<EndpointAddr> {
        let id = EndpointId::from_bytes(holder).ok()?;
        if let Some(addr) = self.peer_addrs.lock_safe().get(&id) {
            return Some(addr.clone());
        }
        if let Some(addr) = self.tickets.lock_safe().iter().find(|a| a.id == id) {
            return Some(addr.clone());
        }
        Some(EndpointAddr::new(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onboarding_backoff_doubles_up_to_a_minute() {
        let secs: Vec<u64> = (1..=9).map(|n| onboard_backoff(n).as_secs()).collect();
        assert_eq!(secs, vec![2, 4, 8, 16, 32, 60, 60, 60, 60]);
    }
}
