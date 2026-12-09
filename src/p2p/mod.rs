//! iroh Endpoint + iroh-blobs protocol setup, peer management, and audits.
//!
//! Split by role after the Phase 3 CI safety net:
//! - [`session`] — identity, tickets, peer book, status
//! - [`onboarding`] — work-first onboard, fetch, audit entrypoints
//! - [`publish`] — upload/transcode, escrow, announce, replication
//! - [`playback`] — HLS serve paths, library, comments UI data
//! - [`gossip`] — whisper fanout, flags, vanguard registry gossip
//! - [`support`] — provider gate, onboard worker, address parsing

#![allow(dead_code)]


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


mod gossip;
mod onboarding;
mod playback;
mod publish;
mod session;
mod support;
mod types;

pub use support::parse_peer_addr;
pub(crate) use support::{
    EscrowPlan, OnboardOutcome, PeerDirectory, build_comment_tree, onboard_backoff, run_onboard_peer,
    short_id, spawn_provider_gate,
};
#[cfg(feature = "sim")]
pub(crate) use support::spawn_corruptor;
pub use types::*;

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

