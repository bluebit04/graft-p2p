//! Reciprocity-weighted community flagging and provisional pause.

use crate::sync::MutexExt;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use iroh::{EndpointId, PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::reciprocity::ReciprocityLedger;
use crate::vanguard::{ModerationKind, SharedVanguard};

pub const DEFAULT_FLAG_THRESHOLD: f64 = 3.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlagReceipt {
    pub video_id: String,
    pub reporter: [u8; 32],
    pub ts_ms: u64,
    pub weight_hint: f64,
    pub sig: Vec<u8>,
}

fn flag_payload(video_id: &str, reporter: &[u8; 32], ts_ms: u64) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(video_id.as_bytes());
    h.update(reporter);
    h.update(&ts_ms.to_le_bytes());
    *h.finalize().as_bytes()
}

pub fn make_flag(
    secret: &SecretKey,
    video_id: String,
    ts_ms: u64,
    weight_hint: f64,
) -> FlagReceipt {
    let reporter = *secret.public().as_bytes();
    let payload = flag_payload(&video_id, &reporter, ts_ms);
    let sig = secret.sign(&payload).to_bytes().to_vec();
    FlagReceipt {
        video_id,
        reporter,
        ts_ms,
        weight_hint,
        sig,
    }
}

pub fn verify_flag(flag: &FlagReceipt) -> bool {
    if flag.sig.len() != 64 {
        return false;
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&flag.sig);
    let Ok(pk) = PublicKey::from_bytes(&flag.reporter) else {
        return false;
    };
    let payload = flag_payload(&flag.video_id, &flag.reporter, flag.ts_ms);
    pk.verify(&payload, &Signature::from_bytes(&sig_arr))
        .is_ok()
}

#[derive(Debug, Default)]
struct VideoFlags {
    reporters: HashSet<[u8; 32]>,
    weights: HashMap<[u8; 32], f64>,
    provisional: bool,
    /// Marked violating (bad_uploader) — vanguard should revoke.
    bad: bool,
    /// Honest video under review — vanguard should unpause + penalize.
    honest_review: bool,
}

#[derive(Debug)]
pub struct FlagAggregator {
    threshold: f64,
    videos: HashMap<String, VideoFlags>,
}

impl FlagAggregator {
    pub fn new(threshold: f64) -> Self {
        Self {
            threshold: threshold.max(0.1),
            videos: HashMap::new(),
        }
    }

    pub fn mark_bad(&mut self, video_id: &str) {
        self.videos.entry(video_id.to_string()).or_default().bad = true;
    }

    pub fn mark_honest_review(&mut self, video_id: &str) {
        self.videos
            .entry(video_id.to_string())
            .or_default()
            .honest_review = true;
    }

    pub fn is_bad(&self, video_id: &str) -> bool {
        self.videos.get(video_id).map(|v| v.bad).unwrap_or(false)
    }

    pub fn is_honest_review(&self, video_id: &str) -> bool {
        self.videos
            .get(video_id)
            .map(|v| v.honest_review)
            .unwrap_or(false)
    }

    pub fn reporters(&self, video_id: &str) -> Vec<[u8; 32]> {
        self.videos
            .get(video_id)
            .map(|v| v.reporters.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Returns true if this cast crossed the provisional-pause threshold.
    pub fn cast(&mut self, flag: &FlagReceipt, weight: f64) -> bool {
        if !verify_flag(flag) {
            return false;
        }
        let entry = self.videos.entry(flag.video_id.clone()).or_default();
        if !entry.reporters.insert(flag.reporter) {
            return entry.provisional;
        }
        entry.weights.insert(flag.reporter, weight);
        info!(
            "sim_event flag_cast peer={} video={} weight={weight:.3}",
            EndpointId::from_bytes(&flag.reporter)
                .map(|e| e.to_string())
                .unwrap_or_else(|_| hex_id(&flag.reporter)),
            flag.video_id
        );
        let sum: f64 = entry.weights.values().sum();
        if !entry.provisional && sum >= self.threshold {
            entry.provisional = true;
            info!(
                "sim_event provisional_pause video={} weight_sum={sum:.3}",
                flag.video_id
            );
            return true;
        }
        entry.provisional
    }

    pub fn weight_sum(&self, video_id: &str) -> f64 {
        self.videos
            .get(video_id)
            .map(|v| v.weights.values().sum())
            .unwrap_or(0.0)
    }

    pub fn bad_videos(&self) -> Vec<String> {
        self.videos
            .iter()
            .filter(|(_, v)| v.bad)
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn honest_review_videos(&self) -> Vec<String> {
        self.videos
            .iter()
            .filter(|(_, v)| v.honest_review)
            .map(|(k, _)| k.clone())
            .collect()
    }
}

pub type SharedFlags = std::sync::Arc<Mutex<FlagAggregator>>;

pub fn new_shared(threshold: f64) -> SharedFlags {
    std::sync::Arc::new(Mutex::new(FlagAggregator::new(threshold)))
}

fn hex_id(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Apply false-flag penalties after an honest video is UNPAUSEd.
pub fn penalize_false_flags(ledger: &ReciprocityLedger, flags: &FlagAggregator, video_id: &str) {
    for reporter in flags.reporters(video_id) {
        let id = hex_id(&reporter);
        if let Err(err) = ledger.apply_false_flag_penalty(&id) {
            tracing::warn!("false_flag_penalty fail peer={id}: {err:#}");
            continue;
        }
        info!("sim_event false_flag_penalty peer={id} video={video_id}");
    }
}

/// Vanguard resolution helper used by sim_driver.
pub fn vanguard_resolve(
    vanguard: &SharedVanguard,
    flags: &SharedFlags,
    video_id: &str,
    ledger: &ReciprocityLedger,
) {
    let (bad, honest) = {
        let f = flags.lock_safe();
        (f.is_bad(video_id), f.is_honest_review(video_id))
    };
    let mut vg = vanguard.lock_safe();
    let seq = vg.state(video_id).seq().saturating_add(1);
    if bad {
        vg.apply_moderation(ModerationKind::Pause, video_id, seq);
        let seq2 = seq.saturating_add(1);
        vg.apply_moderation(ModerationKind::Revoke, video_id, seq2);
    } else if honest {
        vg.apply_moderation(ModerationKind::Unpause, video_id, seq);
        drop(vg);
        let f = flags.lock_safe();
        penalize_false_flags(ledger, &f, video_id);
    }
}
