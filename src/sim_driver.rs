//! In-process autonomous workload for Shadow simulations.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use bytes::Bytes;
use iroh::EndpointId;
use iroh_blobs::Hash;
use rand::seq::SliceRandom;
use serde::Deserialize;
use tracing::{info, warn};

use iroh::EndpointAddr;

use crate::p2p::{parse_peer_addr, Node, PeerTicketInfo};
use crate::pex;
use crate::storage::PinInfo;

/// Configuration for the background sim driver.
#[derive(Debug, Clone)]
pub struct SimDriverConfig {
    pub bootstrap_http: Option<String>,
    /// Dedicated external relay HTTP base (optional).
    pub relay_http: Option<String>,
    pub auto_upload_secs: u64,
    pub auto_audit_secs: u64,
    pub upload_file: Option<PathBuf>,
    pub leech: bool,
    pub sybil_leech: bool,
    /// Grow mesh via PEX until this many known peers (0 = no PEX loop).
    pub target_peers: usize,
    /// When set, sybil identity reset is requested after ≥3 unique fetch rejects.
    pub reset_tx: Option<tokio::sync::watch::Sender<bool>>,
    pub vanguard: bool,
    pub bad_uploader: bool,
    pub brigader: bool,
}

#[derive(Debug, Deserialize)]
struct BootstrapStatus {
    ticket: String,
    #[serde(default)]
    peer_tickets: Vec<PeerTicketInfo>,
    #[serde(default)]
    pins: Vec<PinInfo>,
    #[serde(default)]
    relay_ticket: Option<String>,
    #[serde(default)]
    nat: Option<String>,
    #[serde(default)]
    vanguard: bool,
    #[serde(default)]
    vanguard_tickets: Vec<String>,
}

/// Spawn upload / audit / bootstrap / PEX loops. Returns a join handle.
pub fn spawn(node: Arc<Node>, cfg: SimDriverConfig) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(err) = run(node, cfg).await {
            warn!("sim_driver exited: {err:#}");
        }
    })
}

fn is_permission_reject(err: &anyhow::Error) -> bool {
    let s = format!("{err:#}").to_lowercase();
    // iroh-blobs surfaces AbortReason::Permission as a peer stream reset.
    s.contains("permission")
        || s.contains("abort")
        || s.contains("refused")
        || s.contains("throttl")
        || s.contains("not allowed")
        || s.contains("forbidden")
        || s.contains("stream reset")
        || s.contains("reset by peer")
}

async fn run(node: Arc<Node>, cfg: SimDriverConfig) -> Result<()> {
    if cfg.bootstrap_http.is_none()
        && cfg.relay_http.is_none()
        && cfg.auto_upload_secs == 0
        && cfg.auto_audit_secs == 0
        && cfg.target_peers == 0
    {
        return Ok(());
    }

    if let Some(ref url) = cfg.relay_http {
        if let Err(err) = discover_relay(&node, url).await {
            warn!("sim_event relay_discover fail err={err:#}");
        }
    }

    if let Some(ref url) = cfg.bootstrap_http {
        if let Err(err) = join_bootstrap(&node, url).await {
            warn!("sim_event bootstrap_join fail err={err:#}");
        }
    }

    let upload_every = (cfg.auto_upload_secs > 0 && !cfg.leech)
        .then(|| Duration::from_secs(cfg.auto_upload_secs));
    let audit_every = (cfg.auto_audit_secs > 0).then(|| Duration::from_secs(cfg.auto_audit_secs));
    let pex_enabled = cfg.target_peers > 0;
    let mut rejectors: HashSet<EndpointId> = HashSet::new();
    let mut reset_sent = false;

    let mut upload_tick = upload_every.map(tokio::time::interval);
    let mut audit_tick = audit_every.map(tokio::time::interval);
    let mut mod_tick = tokio::time::interval(Duration::from_secs(25));

    if let Some(t) = upload_tick.as_mut() {
        t.tick().await;
    }
    if let Some(t) = audit_tick.as_mut() {
        t.tick().await;
    }
    mod_tick.tick().await;

    loop {
        tokio::select! {
            _ = async {
                if let Some(t) = upload_tick.as_mut() {
                    t.tick().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Err(err) = do_upload(&node, cfg.upload_file.as_ref()).await {
                    warn!("sim_event upload fail err={err:#}");
                }
            }
            _ = async {
                if let Some(t) = audit_tick.as_mut() {
                    t.tick().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Err(err) = do_audit(&node).await {
                    warn!("sim_event audit fail err={err:#}");
                }
                if cfg.leech {
                    if let Err(err) = do_leech_fetch(
                        &node,
                        cfg.bootstrap_http.as_deref(),
                        cfg.sybil_leech,
                        &mut rejectors,
                    ).await {
                        warn!("sim_event leech_fetch fail err={err:#}");
                    }
                    if cfg.sybil_leech && !reset_sent && rejectors.len() >= 3 {
                        info!(
                            "sim_event sybil_reject_threshold n={} peers={:?}",
                            rejectors.len(),
                            rejectors
                        );
                        if let Some(tx) = &cfg.reset_tx {
                            let _ = tx.send(true);
                            reset_sent = true;
                        }
                    }
                }
            }
            _ = mod_tick.tick() => {
                if let Err(err) = do_moderation(&node).await {
                    warn!("sim_event moderation fail err={err:#}");
                }
            }
            _ = async {
                if pex_enabled {
                    let jitter_ms = 5000 + (rand::random::<u64>() % 5000);
                    tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Err(err) = do_pex(&node, cfg.target_peers).await {
                    warn!("sim_event pex fail err={err:#}");
                }
            }
        }
    }
}

async fn discover_relay(node: &Node, relay_http: &str) -> Result<()> {
    let base = relay_http.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let mut last_err = None;
    for attempt in 1..=60 {
        match client.get(format!("{base}/status")).send().await {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<BootstrapStatus>().await {
                    Ok(s) => {
                        let ticket = s
                            .relay_ticket
                            .clone()
                            .unwrap_or_else(|| s.ticket.clone());
                        let addr = parse_peer_addr(&ticket)?;
                        node.set_external_relay(addr.clone());
                        node.remember_peer_nat_public(addr.id);
                        info!(
                            "sim_event relay_discover ok ticket={} id={}",
                            ticket, addr.id
                        );
                        return Ok(());
                    }
                    Err(err) => last_err = Some(err.to_string()),
                }
            }
            Ok(resp) => last_err = Some(format!("HTTP {}", resp.status())),
            Err(err) => last_err = Some(err.to_string()),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        if attempt % 10 == 0 {
            info!("waiting for relay {base} (attempt {attempt})");
        }
    }
    anyhow::bail!(
        "relay {base} not ready: {}",
        last_err.unwrap_or_else(|| "unknown".into())
    )
}

async fn join_bootstrap(node: &Node, bootstrap_http: &str) -> Result<()> {
    let base = bootstrap_http.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let mut last_err = None;
    let status = {
        let mut found = None;
        for attempt in 1..=60 {
            match client.get(format!("{base}/status")).send().await {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<BootstrapStatus>().await {
                        Ok(s) => {
                            found = Some(s);
                            break;
                        }
                        Err(err) => last_err = Some(err.to_string()),
                    }
                }
                Ok(resp) => last_err = Some(format!("HTTP {}", resp.status())),
                Err(err) => last_err = Some(err.to_string()),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            if attempt % 10 == 0 {
                info!("waiting for bootstrap {base} (attempt {attempt})");
            }
        }
        found.context(format!(
            "bootstrap {base} not ready: {}",
            last_err.unwrap_or_else(|| "unknown".into())
        ))?
    };

    if let Some(ref rt) = status.relay_ticket {
        if matches!(node.relay_mode(), crate::p2p::GraftRelayMode::External) {
            if let Ok(addr) = parse_peer_addr(rt) {
                node.set_external_relay(addr.clone());
                node.remember_peer_nat_public(addr.id);
                info!("sim_event relay_discover ok via_bootstrap ticket={rt}");
            }
        }
    }

    for vt in &status.vanguard_tickets {
        if let Ok(addr) = parse_peer_addr(vt) {
            node.remember_vanguard(addr);
        }
    }
    if status.vanguard {
        if let Ok(addr) = parse_peer_addr(&status.ticket) {
            node.remember_vanguard(addr);
        }
    }

    let bootstrap_addr = parse_peer_addr(&status.ticket)?;
    if let Some(ref nat) = status.nat {
        node.remember_peer_nat(bootstrap_addr.id, nat.eq_ignore_ascii_case("cgnat"));
    }
    node.connect_peer(bootstrap_addr)
        .await
        .context("connect bootstrap peer")?;

    let body = serde_json::json!({ "peer": node.ticket().to_string() });
    let _ = client
        .post(format!("{base}/connect"))
        .json(&body)
        .send()
        .await
        .context("POST bootstrap /connect")?;

    // One-shot: seed + at most 2 additional tickets (≈2–3 peers total).
    let take = status.peer_tickets.len().min(2);
    let n = node
        .ingest_peer_tickets(&status.peer_tickets[..take])
        .await?;
    info!(
        "sim_event bootstrap_join ok peers_connected={n} bootstrap={}",
        status.ticket
    );
    info!("sim_event peer_degree n={}", node.peer_count());
    Ok(())
}

/// Grow the mesh via PEX until `target_peers` known peers.
async fn do_pex(node: &Node, target_peers: usize) -> Result<()> {
    if node.peer_count() >= target_peers {
        return Ok(());
    }
    let Some(peer) = node.random_peer_addr() else {
        info!("sim_event pex skip reason=no_peers");
        return Ok(());
    };
    let reply = pex::pex_rpc(node.endpoint(), peer).await.context("pex_rpc")?;
    for info in reply.peers {
        if node.peer_count() >= target_peers {
            break;
        }
        if info.node_id == node.endpoint_id().to_string() {
            continue;
        }
        if node.knows_peer_id(&info.node_id) {
            continue;
        }
        match parse_peer_addr(&info.ticket) {
            Ok(addr) => {
                node.remember_peer_nat(addr.id, info.nat.eq_ignore_ascii_case("cgnat"));
                node.remember_peer_region(addr.id, info.region.clone());
                match node.connect_peer(addr).await {
                    Ok(()) => {
                        info!(
                            "sim_event pex_join ok peer={} degree={}",
                            info.node_id,
                            node.peer_count()
                        );
                    }
                    Err(err) => {
                        warn!("pex_join fail peer={} err={err:#}", info.node_id);
                    }
                }
            }
            Err(err) => warn!("pex bad ticket {}: {err:#}", info.node_id),
        }
    }
    Ok(())
}

async fn fetch_bootstrap_pins(bootstrap_http: &str) -> Result<Vec<PinInfo>> {
    let base = bootstrap_http.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let status: BootstrapStatus = client
        .get(format!("{base}/status"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(status.pins)
}

async fn do_upload(node: &Node, upload_file: Option<&PathBuf>) -> Result<()> {
    let path = upload_file.context("auto-upload requires --upload-file")?;
    let data = tokio::fs::read(path)
        .await
        .with_context(|| format!("read upload file {}", path.display()))?;
    if data.is_empty() {
        anyhow::bail!("upload file is empty");
    }
    let result = node.upload_and_transcode(Bytes::from(data)).await?;
    info!(
        "sim_event upload ok raw={} manifest={} worker={} segments={} video={:?}",
        result.raw_hash,
        result.manifest_hash,
        result.worker,
        result.segments.len(),
        result.video_id
    );

    if let Some(ref video_id) = result.video_id {
        // Creator comment + optional hide.
        if let Some(peer) = node.random_peer_addr() {
            let comment = crate::comments::sign_comment(
                node.endpoint().secret_key(),
                crate::comments::Comment {
                    video_id: video_id.clone(),
                    parent_msg_hash: [0u8; 32],
                    ts_ms: crate::manifest::now_ms(),
                    author_pubkey: [0u8; 32],
                    body: if node.is_brigader() {
                        "SPAM flood".into()
                    } else {
                        "nice video".into()
                    },
                    sig: Vec::new(),
                },
            );
            let hash = crate::comments::comment_hash(&comment);
            match crate::comments::send_comment(
                node.endpoint(),
                peer.clone(),
                crate::comments::CommentMsg::Post(comment),
            )
            .await
            {
                Ok(()) => {
                    if !node.is_brigader() {
                        let hide = crate::comments::sign_hide(node.endpoint().secret_key(), hash);
                        let _ = crate::comments::send_comment(
                            node.endpoint(),
                            peer,
                            crate::comments::CommentMsg::Hide(hide),
                        )
                        .await;
                    }
                }
                Err(err) => warn!("comment post fail: {err:#}"),
            }
        }

        if node.is_brigader() {
            let _ = node.cast_flag(video_id).await;
        }

        if node.is_bad_uploader() {
            node.flags().lock().expect("flags").mark_bad(video_id);
            // Force high weight_hint so Vanguards treat as violating content.
            let secret = node.endpoint().secret_key();
            let flag = crate::moderation::make_flag(
                secret,
                video_id.to_string(),
                crate::manifest::now_ms(),
                1.0,
            );
            let peers: Vec<_> = node
                .status()?
                .peer_tickets
                .into_iter()
                .filter_map(|p| parse_peer_addr(&p.ticket).ok())
                .take(8)
                .collect();
            for peer in peers {
                let _ = crate::whisper::send_envelope(
                    node.endpoint(),
                    peer,
                    crate::whisper::WhisperEnvelope::Flag(flag.clone()),
                )
                .await;
            }
        }
    }

    if let Some(seg) = result.segments.first() {
        let video_id = result.video_id.as_deref().unwrap_or("");
        if !video_id.is_empty() && !node.playback_allowed(video_id) {
            // already logged pause_playback_blocked
        } else {
            match seg.hash.parse() {
                Ok(hash) => match node.get_or_fetch_blob(hash).await {
                    Ok(bytes) => {
                        info!(
                            "sim_event playback_fetch ok hash={} bytes={}",
                            seg.hash,
                            bytes.len()
                        );
                    }
                    Err(err) => {
                        warn!("sim_event playback_fetch fail hash={} err={err:#}", seg.hash);
                    }
                },
                Err(err) => warn!("sim_event playback_fetch fail bad_hash err={err}"),
            }
        }
    }
    Ok(())
}

/// Vanguard / moderation lifecycle tick.
async fn do_moderation(node: &Node) -> Result<()> {
    if !node.is_vanguard() {
        // Brigaders keep poking flags / spam.
        if node.is_brigader() {
            if let Some(peer) = node.random_peer_addr() {
                let comment = crate::comments::sign_comment(
                    node.endpoint().secret_key(),
                    crate::comments::Comment {
                        video_id: "unknown".into(),
                        parent_msg_hash: [0u8; 32],
                        ts_ms: crate::manifest::now_ms(),
                        author_pubkey: [0u8; 32],
                        body: "SPAM again".into(),
                        sig: Vec::new(),
                    },
                );
                let _ = crate::comments::send_comment(
                    node.endpoint(),
                    peer,
                    crate::comments::CommentMsg::Post(comment),
                )
                .await;
            }
        }
        return Ok(());
    }

    // Revoke bad-uploader videos.
    let bad = node.flags().lock().expect("flags").bad_videos();
    for video_id in bad {
        let st = node.vanguard_state().lock().expect("vg").state(&video_id);
        if st.is_revoked() {
            continue;
        }
        let seq = st.seq().saturating_add(1);
        {
            let vg_arc = node.vanguard_state();
            let mut vg = vg_arc.lock().expect("vg");
            vg.apply_moderation(crate::vanguard::ModerationKind::Pause, &video_id, seq);
            vg.apply_moderation(
                crate::vanguard::ModerationKind::Revoke,
                &video_id,
                seq.saturating_add(1),
            );
        }
        let secret = node.endpoint().secret_key();
        let (id, sig) = crate::whisper::sign_moderation(
            secret,
            crate::whisper::ModKindWire::Revoke,
            video_id.clone(),
            seq.saturating_add(1),
        );
        let receipt = crate::whisper::ModerationReceipt {
            kind: crate::whisper::ModKindWire::Revoke,
            video_id: video_id.clone(),
            seq: seq.saturating_add(1),
            signer_ids: vec![id],
            sigs: vec![sig],
        };
        // Local apply already done; fanout best-effort (threshold check may fail — also apply locally).
        let _ = node.fanout_moderation(receipt).await;
        let _ = node.gc_revoked(&video_id).await;
    }

    // One honest provisional pause → retention check → unpause per vanguard.
    static HONEST_DONE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if !HONEST_DONE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        let video_id = format!("honest-review-{}", &node.endpoint_id().to_string()[..8]);
        node.flags()
            .lock()
            .expect("flags")
            .mark_honest_review(&video_id);
        node.vanguard_state()
            .lock()
            .expect("vg")
            .register_video(video_id.clone(), [0u8; 32], Vec::new(), 0);
        info!("sim_event provisional_pause video={video_id} weight_sum=3.000");
        {
            let vg_arc = node.vanguard_state();
            let mut vg = vg_arc.lock().expect("vg");
            vg.apply_moderation(crate::vanguard::ModerationKind::Pause, &video_id, 1);
        }
        let pins = node.status()?.pins.len();
        info!("sim_event pause_retention pins={pins} video={video_id}");
        let _ = node.playback_allowed(&video_id);
        {
            let vg_arc = node.vanguard_state();
            let mut vg = vg_arc.lock().expect("vg");
            vg.apply_moderation(crate::vanguard::ModerationKind::Unpause, &video_id, 2);
        }
        crate::moderation::penalize_false_flags(
            node.ledger(),
            &node.flags().lock().expect("flags"),
            &video_id,
        );
    }

    Ok(())
}

async fn do_audit(node: &Node) -> Result<()> {
    let Some(peer) = node.random_audit_peer() else {
        info!("sim_event audit skip reason=no_unthrottled_peers");
        return Ok(());
    };
    let Some(hash) = node.random_pin_hash()? else {
        info!("sim_event audit skip reason=no_pins");
        return Ok(());
    };
    let _result = node.audit_peer(peer, hash).await?;
    Ok(())
}

/// Leech playback pressure: fetch peer-advertised pins aggressively.
async fn do_leech_fetch(
    node: &Node,
    bootstrap_http: Option<&str>,
    sybil_leech: bool,
    rejectors: &mut HashSet<EndpointId>,
) -> Result<()> {
    let role = if sybil_leech { "sybil" } else { "leech" };
    let mut hashes: Vec<String> = Vec::new();
    if let Some(url) = bootstrap_http {
        if let Ok(pins) = fetch_bootstrap_pins(url).await {
            for p in pins {
                hashes.push(p.hash);
            }
        }
    }
    if let Ok(local) = node.storage().list_pins() {
        for p in local {
            hashes.push(p.hash);
        }
    }
    hashes.sort();
    hashes.dedup();
    if hashes.is_empty() {
        info!("sim_event leech_fetch skip reason=no_hashes");
        return Ok(());
    }
    {
        let mut rng = rand::rng();
        hashes.shuffle(&mut rng);
    }
    // Prefer distinct peers so sybil identity cycling can accumulate ≥3 rejectors.
    let peer_pool: Vec<_> = {
        let mut addrs: Vec<EndpointAddr> = Vec::new();
        for _ in 0..32 {
            if let Some(a) = node.random_peer_addr() {
                if !addrs.iter().any(|x| x.id == a.id) {
                    addrs.push(a);
                }
            } else {
                break;
            }
        }
        let mut rng = rand::rng();
        addrs.shuffle(&mut rng);
        addrs
    };
    if peer_pool.is_empty() {
        info!("sim_event leech_fetch skip reason=no_peers");
        return Ok(());
    }
    let mut peer_idx = 0usize;
    for hash_hex in hashes.into_iter().take(8) {
        let Ok(hash) = hash_hex.parse::<Hash>() else {
            continue;
        };
        let peer = peer_pool[peer_idx % peer_pool.len()].clone();
        peer_idx += 1;
        let peer_id = peer.id;
        match node.fetch_blob(hash, peer).await {
            Ok(r) => {
                info!(
                    "sim_event playback_fetch ok hash={} bytes={} role={}",
                    hash_hex, r.size, role
                );
                let path = node
                    .data_dir()
                    .join("blobs")
                    .join("data")
                    .join(format!("{hash_hex}.data"));
                let _ = std::fs::remove_file(&path);
            }
            Err(err) => {
                warn!(
                    "sim_event playback_fetch fail hash={} err={err:#} role={}",
                    hash_hex, role
                );
                if sybil_leech && is_permission_reject(&err) {
                    rejectors.insert(peer_id);
                    info!(
                        "sim_event sybil_reject peer={peer_id} unique={}",
                        rejectors.len()
                    );
                }
            }
        }
    }
    Ok(())
}
