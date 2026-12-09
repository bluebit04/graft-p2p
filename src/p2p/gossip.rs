//! Split from the former monolithic `p2p.rs`.
use super::*;

impl Node {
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

}
