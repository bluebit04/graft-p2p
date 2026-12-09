//! Split from the former monolithic `p2p.rs`.
use super::*;

impl Node {
    /// Choose escrow holders for a new video: known vanguard peers (and this
    /// node, if it is a vanguard), threshold `max(configured, 3)`.
    ///
    /// With fewer holders than the threshold the node degrades honestly: it
    /// includes itself and requires *all* holders, so the key is never
    /// reachable without cooperation — but a lone node can still play its own
    /// video.
    pub(crate) fn plan_escrow(&self) -> EscrowPlan {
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
    pub(crate) fn holder_addr(&self, holder: &[u8; 32]) -> Option<EndpointAddr> {
        PeerDirectory {
            peer_addrs: self.peer_addrs.clone(),
            tickets: self.vanguard_tickets.clone(),
        }
        .addr_of(holder)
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
    pub(crate) fn is_reputable_peer(&self, id: &EndpointId) -> bool {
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

    /// Non-throttled peers that may accept a transcode job, in stable id order.
    /// Capability is not advertised: a CPU-only peer refuses heavy jobs itself.
    pub(crate) fn transcode_worker_candidates(&self) -> Vec<(EndpointId, EndpointAddr)> {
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
    pub(crate) async fn transcode_via_peer(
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

}
