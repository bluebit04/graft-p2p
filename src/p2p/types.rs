//! Shared wire/API types for the node.
use super::*;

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
pub(crate) const ANNOUNCE_FANOUT: usize = 64;
/// Extra attempts an inconclusive audit gets before the peer is contained.
pub(crate) const AUDIT_REVERIFY: u32 = 2;
pub(crate) const ANNOUNCE_SEND_TIMEOUT: Duration = Duration::from_secs(5);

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

pub(crate) fn default_nat_public() -> String {
    "public".into()
}

pub(crate) fn default_region_unknown() -> String {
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

