//! Split from the former monolithic `p2p.rs`.
use super::*;

impl Node {
    /// Queue work-first onboarding for a peer if needed (deduped).
    pub(crate) fn maybe_enqueue_onboard(&self, peer_id: EndpointId) {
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

}
