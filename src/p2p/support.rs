//! Free helpers used by the node modules.
use super::*;

/// Download `hash` into a throwaway FsStore, then re-import into `storage`.
/// Used when the primary store has a poisoned entry for `hash`.
pub(crate) async fn fetch_via_temp_store(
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
pub(crate) fn spawn_corruptor(storage: Arc<BlobStorage>, data_dir: PathBuf) {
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

pub(crate) const ONBOARD_PIN_MAX_BYTES: u64 = 256 * 1024;

/// How an onboarding attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnboardOutcome {
    Onboarded,
    /// We hold nothing to push yet; not the peer's fault, retried once we do.
    NothingToPush,
    Failed,
}

/// Exponential retry delay after `fails` consecutive onboarding failures.
pub(crate) fn onboard_backoff(fails: u32) -> Duration {
    Duration::from_secs((1u64 << fails.min(6)).min(60))
}

/// Push a small pin to `peer_id`, audit it, and mark onboarded on pass.
pub(crate) async fn run_onboard_peer(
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

pub(crate) fn spawn_provider_gate(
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
pub(crate) fn short_id(s: &str) -> String {
    let t = s.trim();
    if t.len() <= 10 {
        t.to_string()
    } else {
        format!("{}…{}", &t[..6], &t[t.len().saturating_sub(4)..])
    }
}

pub(crate) fn build_comment_tree(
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

pub(crate) fn attach_reply(node: &mut CommentNode, parent: [u8; 32], child: CommentNode) -> bool {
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
pub(crate) struct EscrowPlan {
    pub(crate) holders: Vec<EndpointAddr>,
    pub(crate) threshold: usize,
}

/// Resolves escrow holder ids to dialable addresses from the peer book.
pub(crate) struct PeerDirectory {
    pub(crate) peer_addrs: Arc<Mutex<HashMap<EndpointId, EndpointAddr>>>,
    pub(crate) tickets: Arc<Mutex<Vec<EndpointAddr>>>,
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
