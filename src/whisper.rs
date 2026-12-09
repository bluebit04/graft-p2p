//! Whisper ALPN `/graft/whisper/1`: audit mismatch + moderation + flags + escrow.

use crate::sync::MutexExt;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, PublicKey, SecretKey, Signature,
    endpoint::{Connection, RecvStream},
    protocol::{AcceptError, ProtocolHandler},
};
use iroh_blobs::Hash;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::escrow::{self, EscrowShare};
use crate::manifest::{KeyCapsule, verify_capsule};
use crate::moderation::{FlagReceipt, SharedFlags, verify_flag};
use crate::pow::{read_msg, read_msg_max, write_msg};
use crate::reciprocity::ReciprocityLedger;
use crate::reputation::{FlowReport, ReputationView};
use crate::vanguard_registry::SignedRegistry;
use crate::vanguard::{ModerationKind, SharedVanguard};

pub const WHISPER_ALPN: &[u8] = b"/graft/whisper/1";

const MIN_TRUST_FOR_WHISPER: u64 = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhisperReceipt {
    pub suspect: [u8; 32],
    pub hash: [u8; 32],
    pub ts_ms: u64,
    pub sig: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum ModKindWire {
    Pause,
    Unpause,
    Revoke,
}

impl From<ModKindWire> for ModerationKind {
    fn from(k: ModKindWire) -> Self {
        match k {
            ModKindWire::Pause => ModerationKind::Pause,
            ModKindWire::Unpause => ModerationKind::Unpause,
            ModKindWire::Revoke => ModerationKind::Revoke,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModerationReceipt {
    pub kind: ModKindWire,
    pub video_id: String,
    pub seq: u64,
    /// Parallel vanguard ids + signatures over (kind, video_id, seq).
    pub signer_ids: Vec<[u8; 32]>,
    pub sigs: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareEscrowMsg {
    pub video_id: String,
    /// The share for the receiving holder (`capsule.holders[share.index - 1]`).
    pub share: EscrowShare,
    /// Creator-signed capsule: carries the Feldman commitments and holder set.
    pub capsule: KeyCapsule,
    pub ciphertext_hashes: Vec<[u8; 32]>,
    /// Creator signature binding `ciphertext_hashes` to this capsule and holder.
    pub creator_sig: Vec<u8>,
}

/// Largest whisper message we read (capsules grow with video length).
const MAX_WHISPER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentAnnounce {
    pub content_id: String,
    pub manifest_hash: String,
    pub kind: String,
    pub title: String,
    pub creator_pubkey: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WhisperEnvelope {
    AuditMismatch(WhisperReceipt),
    Moderation(ModerationReceipt),
    Flag(FlagReceipt),
    ShareEscrow(ShareEscrowMsg),
    ContentAnnounce(ContentAnnounce),
    /// Bounded BarterCast edge gossip.
    FlowReports(Vec<FlowReport>),
    VanguardRegistry(SignedRegistry),
}

fn sign_payload(suspect: &[u8; 32], hash: &[u8; 32], ts_ms: u64) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(suspect);
    hasher.update(hash);
    hasher.update(&ts_ms.to_le_bytes());
    *hasher.finalize().as_bytes()
}

pub fn make_receipt(
    secret: &SecretKey,
    suspect: EndpointId,
    hash: Hash,
    ts_ms: u64,
) -> WhisperReceipt {
    let suspect_b = *suspect.as_bytes();
    let hash_b = *hash.as_bytes();
    let payload = sign_payload(&suspect_b, &hash_b, ts_ms);
    let sig = secret.sign(&payload);
    WhisperReceipt {
        suspect: suspect_b,
        hash: hash_b,
        ts_ms,
        sig: sig.to_bytes().to_vec(),
    }
}

pub fn verify_receipt(sender: EndpointId, receipt: &WhisperReceipt) -> Result<()> {
    if receipt.sig.len() != 64 {
        bail!("whisper sig length {}", receipt.sig.len());
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&receipt.sig);
    let pk = PublicKey::from_bytes(sender.as_bytes())
        .map_err(|e| anyhow::anyhow!("bad sender key: {e}"))?;
    let payload = sign_payload(&receipt.suspect, &receipt.hash, receipt.ts_ms);
    let sig = Signature::from_bytes(&sig_arr);
    pk.verify(&payload, &sig)
        .map_err(|_| anyhow::anyhow!("whisper signature invalid"))?;
    Ok(())
}

fn mod_payload(kind: ModKindWire, video_id: &str, seq: u64) -> [u8; 32] {
    let k = match kind {
        ModKindWire::Pause => 1u8,
        ModKindWire::Unpause => 2u8,
        ModKindWire::Revoke => 3u8,
    };
    let mut h = blake3::Hasher::new();
    h.update(&[k]);
    h.update(video_id.as_bytes());
    h.update(&seq.to_le_bytes());
    *h.finalize().as_bytes()
}

pub fn sign_moderation(
    secret: &SecretKey,
    kind: ModKindWire,
    video_id: String,
    seq: u64,
) -> ([u8; 32], Vec<u8>) {
    let id = *secret.public().as_bytes();
    let sig = secret
        .sign(&mod_payload(kind, &video_id, seq))
        .to_bytes()
        .to_vec();
    (id, sig)
}

pub fn verify_moderation(receipt: &ModerationReceipt, threshold: usize) -> Result<()> {
    if receipt.signer_ids.len() != receipt.sigs.len() {
        bail!("mod signer/sig mismatch");
    }
    if receipt.signer_ids.len() < threshold {
        bail!("mod below threshold");
    }
    let payload = mod_payload(receipt.kind, &receipt.video_id, receipt.seq);
    for (id, sig_bytes) in receipt.signer_ids.iter().zip(receipt.sigs.iter()) {
        if sig_bytes.len() != 64 {
            bail!("mod sig len");
        }
        let mut sig_arr = [0u8; 64];
        sig_arr.copy_from_slice(sig_bytes);
        let pk = PublicKey::from_bytes(id).map_err(|e| anyhow::anyhow!("bad mod signer: {e}"))?;
        pk.verify(&payload, &Signature::from_bytes(&sig_arr))
            .map_err(|_| anyhow::anyhow!("mod signature invalid"))?;
    }
    Ok(())
}

fn escrow_payload(msg: &ShareEscrowMsg) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("graft 2026 share escrow v2");
    h.update(&(msg.video_id.len() as u64).to_le_bytes());
    h.update(msg.video_id.as_bytes());
    h.update(&msg.capsule.creator_sig);
    h.update(&[msg.share.index]);
    h.update(&(msg.ciphertext_hashes.len() as u64).to_le_bytes());
    for ch in &msg.ciphertext_hashes {
        h.update(ch);
    }
    *h.finalize().as_bytes()
}

pub fn make_share_escrow(
    secret: &SecretKey,
    capsule: KeyCapsule,
    share: EscrowShare,
    ciphertext_hashes: Vec<[u8; 32]>,
) -> ShareEscrowMsg {
    let mut msg = ShareEscrowMsg {
        video_id: capsule.video_id.clone(),
        share,
        capsule,
        ciphertext_hashes,
        creator_sig: Vec::new(),
    };
    msg.creator_sig = secret.sign(&escrow_payload(&msg)).to_bytes().to_vec();
    msg
}

/// Check an escrow delivery as holder `self_id`: valid creator-signed capsule,
/// we are the holder for this share index, and the share matches the capsule's
/// Feldman commitments.
pub fn verify_share_escrow(msg: &ShareEscrowMsg, self_id: &[u8; 32]) -> Result<()> {
    verify_capsule(&msg.capsule)?;
    if msg.capsule.video_id != msg.video_id {
        bail!("escrow video id does not match capsule");
    }
    if msg.creator_sig.len() != 64 {
        bail!("escrow sig len");
    }
    let slot = (msg.share.index as usize)
        .checked_sub(1)
        .filter(|s| *s < msg.capsule.holders.len())
        .ok_or_else(|| anyhow::anyhow!("escrow share index out of range"))?;
    if &msg.capsule.holders[slot] != self_id {
        bail!(
            "capsule does not name us as holder of share {}",
            msg.share.index
        );
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&msg.creator_sig);
    let pk = PublicKey::from_bytes(&msg.capsule.creator_pubkey)
        .map_err(|e| anyhow::anyhow!("bad creator: {e}"))?;
    pk.verify(&escrow_payload(msg), &Signature::from_bytes(&sig_arr))
        .map_err(|_| anyhow::anyhow!("escrow sig invalid"))?;
    escrow::verify_share(&msg.share, &msg.capsule.escrow_commitments)?;
    Ok(())
}

pub type SharedAnnounces = Arc<Mutex<std::collections::HashMap<String, ContentAnnounce>>>;
pub type SharedReputation = Arc<Mutex<ReputationView>>;

#[derive(Debug, Clone)]
pub struct WhisperProtocol {
    ledger: Arc<ReciprocityLedger>,
    priority_audit: Arc<Mutex<std::collections::HashSet<EndpointId>>>,
    vanguard: SharedVanguard,
    flags: SharedFlags,
    max_debt_bytes: u64,
    announces: SharedAnnounces,
    reputation: SharedReputation,
    self_id: [u8; 32],
}

impl WhisperProtocol {
    pub fn new(
        ledger: Arc<ReciprocityLedger>,
        priority_audit: Arc<Mutex<std::collections::HashSet<EndpointId>>>,
        vanguard: SharedVanguard,
        flags: SharedFlags,
        max_debt_bytes: u64,
        announces: SharedAnnounces,
        reputation: SharedReputation,
        self_id: [u8; 32],
    ) -> Self {
        Self {
            ledger,
            priority_audit,
            vanguard,
            flags,
            max_debt_bytes,
            announces,
            reputation,
            self_id,
        }
    }
}

impl ProtocolHandler for WhisperProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let sender = connection.remote_id();
        let (mut send, mut recv) = connection.accept_bi().await?;
        let ack = match handle_whisper(self, sender, &mut recv).await {
            Ok(()) => 1u8,
            Err(err) => {
                warn!("whisper reject from {sender}: {err:#}");
                0u8
            }
        };
        let _ = write_msg(&mut send, &ack).await;
        let _ = send.finish();
        connection.closed().await;
        Ok(())
    }
}

async fn handle_whisper(
    proto: &WhisperProtocol,
    sender: EndpointId,
    recv: &mut RecvStream,
) -> Result<()> {
    let sender_str = sender.to_string();
    let _ = proto.ledger.ensure_peer(&sender_str);
    if proto.ledger.is_throttled(&sender_str).unwrap_or(true) {
        bail!("whisper from throttled peer {sender}");
    }
    let trust = proto
        .ledger
        .peer_snapshot(&sender_str)
        .map(|s| s.trust_score)
        .unwrap_or(0);
    if trust < MIN_TRUST_FOR_WHISPER {
        bail!("whisper from low-trust peer {sender} trust={trust}");
    }

    let env: WhisperEnvelope = read_msg_max(recv, MAX_WHISPER_BYTES)
        .await
        .context("decode whisper")?;
    match env {
        WhisperEnvelope::AuditMismatch(receipt) => {
            verify_receipt(sender, &receipt)?;
            let suspect = EndpointId::from_bytes(&receipt.suspect)
                .map_err(|e| anyhow::anyhow!("bad suspect: {e}"))?;
            proto.priority_audit.lock_safe().insert(suspect);
            sim_info!(
                "sim_event whisper_acted sender={sender} suspect={suspect} hash={}",
                Hash::from_bytes(receipt.hash)
            );
        }
        WhisperEnvelope::Moderation(receipt) => {
            // Accept if signatures verify; require at least one valid signer.
            // Full quorum is enforced at issuance time by Vanguard nodes.
            verify_moderation(&receipt, 1)?;
            proto.vanguard.lock_safe().apply_moderation(
                receipt.kind.into(),
                &receipt.video_id,
                receipt.seq,
            );
        }
        WhisperEnvelope::Flag(flag) => {
            if !verify_flag(&flag) {
                bail!("bad flag");
            }
            // High weight_hint marks violating content for Vanguard revoke path.
            if flag.weight_hint >= 0.9 {
                proto.flags.lock_safe().mark_bad(&flag.video_id);
            }
            let weight = proto
                .ledger
                .flag_weight(&sender_str, proto.max_debt_bytes)
                .unwrap_or(0.0)
                .max(flag.weight_hint);
            let crossed = proto.flags.lock_safe().cast(&flag, weight);
            if crossed {
                let mut vg = proto.vanguard.lock_safe();
                let seq = vg.state(&flag.video_id).seq().saturating_add(1);
                vg.apply_moderation(ModerationKind::Pause, &flag.video_id, seq);
            }
            if proto.vanguard.lock_safe().is_vanguard
                && proto.flags.lock_safe().is_bad(&flag.video_id)
            {
                let mut vg = proto.vanguard.lock_safe();
                let seq = vg.state(&flag.video_id).seq().saturating_add(1);
                vg.apply_moderation(ModerationKind::Pause, &flag.video_id, seq);
                vg.apply_moderation(
                    ModerationKind::Revoke,
                    &flag.video_id,
                    seq.saturating_add(1),
                );
            }
        }
        WhisperEnvelope::ShareEscrow(msg) => {
            verify_share_escrow(&msg, &proto.self_id)?;
            // Only the creator can place ciphertext hashes (and thus shape the
            // heal gate) for their own video.
            if sender.as_bytes() != &msg.capsule.creator_pubkey {
                bail!("escrow must come from the capsule creator");
            }
            let mut vg = proto.vanguard.lock_safe();
            // Refuse (rather than silently drop) so the creator learns this
            // holder did not take the share.
            if !vg.is_vanguard {
                bail!("not a vanguard; cannot hold escrow shares");
            }
            // First writer wins per video id; the id is bound to the creator,
            // so a different creator can never collide.
            if vg
                .creator_of(&msg.video_id)
                .is_some_and(|c| c != msg.capsule.creator_pubkey)
            {
                bail!("video already registered by another creator");
            }
            vg.register_video(
                msg.video_id.clone(),
                msg.capsule.creator_pubkey,
                msg.ciphertext_hashes,
                0,
            );
            vg.store_share(msg.video_id, msg.share, msg.capsule);
        }
        WhisperEnvelope::VanguardRegistry(reg) => {
            let epoch = reg.epoch.epoch;
            match proto.vanguard.lock_safe().apply_registry(reg) {
                Ok(true) => {
                    tracing::info!("sim_event vanguard_registry_applied epoch={epoch}");
                }
                Ok(false) => {}
                Err(err) => bail!("vanguard registry rejected: {err:#}"),
            }
        }
        WhisperEnvelope::FlowReports(reports) => {
            // Soft ingest: reports are unsigned observations from a peer we already
            // trust enough to accept whispers from. Sybil islands without a path to
            // us still score zero under max-flow.
            let n = reports.len();
            proto.reputation.lock_safe().ingest_reports(&reports);
            tracing::info!("sim_event flow_reports_ingest from={sender} n={n}");
        }
        WhisperEnvelope::ContentAnnounce(ann) => {
            sim_info!(
                "sim_event content_announce id={} kind={} title={}",
                ann.content_id,
                ann.kind,
                ann.title
            );
            proto
                .announces
                .lock_safe()
                .insert(ann.content_id.clone(), ann);
        }
    }
    Ok(())
}

/// Send a signed mismatch whisper to one peer (TTL 1).
pub async fn send_whisper(
    endpoint: &Endpoint,
    peer: EndpointAddr,
    receipt: &WhisperReceipt,
) -> Result<()> {
    send_envelope(
        endpoint,
        peer,
        WhisperEnvelope::AuditMismatch(receipt.clone()),
    )
    .await
}

pub async fn send_envelope(
    endpoint: &Endpoint,
    peer: EndpointAddr,
    env: WhisperEnvelope,
) -> Result<()> {
    let conn = endpoint
        .connect(peer, WHISPER_ALPN)
        .await
        .context("connect whisper")?;
    let (mut send, mut recv) = conn.open_bi().await.context("open whisper bi")?;
    write_msg(&mut send, &env).await?;
    let _ = send.finish();
    let ack: u8 = read_msg(&mut recv).await.context("whisper ack")?;
    if ack != 1 {
        bail!("peer rejected whisper");
    }
    Ok(())
}
