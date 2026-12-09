//! Vanguard quorum: escrow-share custody and per-video moderation state.
//!
//! A node that holds escrow shares never sees a content key: it holds one
//! Feldman share (see [`crate::escrow`]) plus the creator-signed capsule that
//! names all holders, and hands the share out — encrypted to the viewer — only
//! while the video is `Active` (see [`crate::lease`]).

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Context, Result};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::{
    escrow::EscrowShare,
    manifest::KeyCapsule,
    vanguard_registry::SignedRegistry,
};

pub use crate::escrow::{DEFAULT_THRESHOLD, DEFAULT_VANGUARD_N};

/// Most holders a single video is escrowed to.
pub const MAX_HOLDERS: usize = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModerationKind {
    Pause,
    Unpause,
    Revoke,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoModerationState {
    Active { seq: u64 },
    Paused { seq: u64 },
    Revoked { seq: u64 },
}

impl VideoModerationState {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Active { seq } | Self::Paused { seq } | Self::Revoked { seq } => *seq,
        }
    }

    pub fn is_paused(&self) -> bool {
        matches!(self, Self::Paused { .. })
    }

    pub fn is_revoked(&self) -> bool {
        matches!(self, Self::Revoked { .. })
    }

    pub fn allows_playback(&self) -> bool {
        matches!(self, Self::Active { .. })
    }

    pub fn allows_heal(&self) -> bool {
        !matches!(self, Self::Revoked { .. })
    }
}

/// One escrow share together with the signed capsule it was verified against.
#[derive(Debug, Clone)]
pub struct HeldShare {
    pub share: EscrowShare,
    pub capsule: KeyCapsule,
}

/// In-memory Vanguard / node moderation registry.
#[derive(Debug, Default)]
pub struct VanguardState {
    pub is_vanguard: bool,
    pub threshold: usize,
    pub vanguard_ids: Vec<[u8; 32]>,
    /// video_id → moderation
    videos: HashMap<String, VideoModerationState>,
    /// video_id → the share we hold (vanguard only)
    shares: HashMap<String, HeldShare>,
    /// video_id → ciphertext segment hashes (for GC / heal gate)
    ciphertext_hashes: HashMap<String, Vec<[u8; 32]>>,
    /// video_id → creator pubkey
    creators: HashMap<String, [u8; 32]>,
    /// Latest accepted signed membership registry (if any).
    pub registry: Option<SignedRegistry>,
    /// Epoch of the last share-refresh we performed.
    pub last_refresh_epoch: u64,
}

impl VanguardState {
    pub fn new(is_vanguard: bool, threshold: usize) -> Self {
        Self {
            is_vanguard,
            threshold: threshold.max(1),
            ..Default::default()
        }
    }

    pub fn set_vanguard_ids(&mut self, ids: Vec<[u8; 32]>) {
        self.vanguard_ids = ids;
    }

    /// Accept a registry signed by the prior set (or genesis). Updates
    /// `vanguard_ids` and returns true when the epoch is new (caller should
    /// refresh shares).
    pub fn apply_registry(&mut self, reg: SignedRegistry) -> Result<bool> {
        match &self.registry {
            None => {
                reg.verify_genesis()?;
            }
            Some(prev) => {
                if reg.epoch.epoch <= prev.epoch.epoch {
                    return Ok(false);
                }
                reg.verify_against_prior(&prev.epoch.members, prev.epoch.threshold)?;
            }
        }
        self.vanguard_ids = reg.epoch.members.clone();
        self.threshold = reg.epoch.threshold;
        let advanced = self
            .registry
            .as_ref()
            .map(|p| reg.epoch.epoch > p.epoch.epoch)
            .unwrap_or(true);
        self.registry = Some(reg);
        Ok(advanced)
    }

    pub fn needs_share_refresh(&self) -> bool {
        match &self.registry {
            Some(r) => r.epoch.epoch > self.last_refresh_epoch,
            None => false,
        }
    }

    pub fn mark_refreshed(&mut self, epoch: u64) {
        self.last_refresh_epoch = epoch;
    }

    pub fn register_video(
        &mut self,
        video_id: String,
        creator: [u8; 32],
        ciphertext_hashes: Vec<[u8; 32]>,
        seq: u64,
    ) {
        self.creators.insert(video_id.clone(), creator);
        self.ciphertext_hashes
            .insert(video_id.clone(), ciphertext_hashes);
        self.videos
            .entry(video_id)
            .or_insert(VideoModerationState::Active { seq });
    }

    pub fn creator_of(&self, video_id: &str) -> Option<[u8; 32]> {
        self.creators.get(video_id).copied()
    }

    /// Store a share that the caller already verified against `capsule`.
    pub fn store_share(&mut self, video_id: String, share: EscrowShare, capsule: KeyCapsule) {
        self.shares.insert(video_id, HeldShare { share, capsule });
    }

    pub fn get_share(&self, video_id: &str) -> Option<&HeldShare> {
        self.shares.get(video_id)
    }

    pub fn shred_share(&mut self, video_id: &str) {
        self.shares.remove(video_id);
    }

    pub fn state(&self, video_id: &str) -> VideoModerationState {
        self.videos
            .get(video_id)
            .cloned()
            .unwrap_or(VideoModerationState::Active { seq: 0 })
    }

    pub fn ciphertext_hashes(&self, video_id: &str) -> Vec<[u8; 32]> {
        self.ciphertext_hashes
            .get(video_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn video_for_hash(&self, hash: &[u8; 32]) -> Option<String> {
        for (vid, hashes) in &self.ciphertext_hashes {
            if hashes.iter().any(|h| h == hash) {
                return Some(vid.clone());
            }
        }
        None
    }

    pub fn apply_moderation(&mut self, kind: ModerationKind, video_id: &str, seq: u64) {
        let next = match kind {
            ModerationKind::Pause => VideoModerationState::Paused { seq },
            ModerationKind::Unpause => VideoModerationState::Active { seq },
            ModerationKind::Revoke => {
                self.shred_share(video_id);
                VideoModerationState::Revoked { seq }
            }
        };
        self.videos.insert(video_id.to_string(), next);
        match kind {
            ModerationKind::Pause => {
                sim_info!("sim_event video_pause video={video_id} seq={seq}");
            }
            ModerationKind::Unpause => {
                sim_info!("sim_event video_unpause video={video_id} seq={seq}");
            }
            ModerationKind::Revoke => {
                sim_info!("sim_event video_revoke video={video_id} seq={seq}");
            }
        }
    }
}

pub type SharedVanguard = std::sync::Arc<Mutex<VanguardState>>;

pub fn new_shared(is_vanguard: bool, threshold: usize) -> SharedVanguard {
    std::sync::Arc::new(Mutex::new(VanguardState::new(is_vanguard, threshold)))
}

pub fn parse_endpoint_id_hex(s: &str) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(s.trim(), &mut out).context("endpoint id hex")?;
    Ok(out)
}

pub fn endpoint_id_bytes(id: EndpointId) -> [u8; 32] {
    *id.as_bytes()
}
