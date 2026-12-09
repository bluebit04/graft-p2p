//! Split from the former monolithic `p2p.rs`.
use super::*;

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
            // A dead ticket must not hold startup; the desktop window is waiting on this.
            node.remember_vanguard(addr.clone());
            node.remember_peer(addr.clone());
            match tokio::time::timeout(std::time::Duration::from_secs(2), node.connect_peer(addr)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => warn!("initial peer connect failed: {err:#}"),
                Err(_) => warn!("initial peer connect timed out"),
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

    pub(crate) fn remember_peer(&self, addr: EndpointAddr) {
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

    pub(crate) fn record_rtt_ms(&self, id: EndpointId, sample_ms: f64) {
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
    pub(crate) fn sort_addrs_by_rtt(&self, mut addrs: Vec<EndpointAddr>) -> Vec<EndpointAddr> {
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

    pub(crate) fn peer_addr_for_id_str(&self, id: &str) -> Option<EndpointAddr> {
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
