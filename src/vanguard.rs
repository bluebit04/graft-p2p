//! Vanguard quorum: Shamir key escrow, moderation state, lease issuance.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::manifest::{
    build_unsigned_lease, sign_lease_part, PlaybackLease,
};

/// Default quorum size and threshold.
pub const DEFAULT_VANGUARD_N: usize = 5;
pub const DEFAULT_THRESHOLD: usize = 3;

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

/// One Shamir share: (x, y-bytes for each secret byte).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShamirShare {
    pub index: u8,
    /// 32 y-values, one per secret byte, evaluated at `index`.
    pub ys: [u8; 32],
}

/// In-memory Vanguard / node moderation registry.
#[derive(Debug, Default)]
pub struct VanguardState {
    pub is_vanguard: bool,
    pub threshold: usize,
    pub vanguard_ids: Vec<[u8; 32]>,
    /// video_id → moderation
    videos: HashMap<String, VideoModerationState>,
    /// video_id → our Shamir share (vanguard only)
    shares: HashMap<String, ShamirShare>,
    /// video_id → ciphertext segment hashes (for GC / heal gate)
    ciphertext_hashes: HashMap<String, Vec<[u8; 32]>>,
    /// video_id → creator pubkey
    creators: HashMap<String, [u8; 32]>,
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

    pub fn store_share(&mut self, video_id: String, share: ShamirShare) {
        self.shares.insert(video_id, share);
    }

    pub fn get_share(&self, video_id: &str) -> Option<&ShamirShare> {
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
                info!("sim_event video_pause video={video_id} seq={seq}");
            }
            ModerationKind::Unpause => {
                info!("sim_event video_unpause video={video_id} seq={seq}");
            }
            ModerationKind::Revoke => {
                info!("sim_event video_revoke video={video_id} seq={seq}");
            }
        }
    }

    /// Reconstruct secret from ≥threshold shares and build a partially-signed lease.
    pub fn issue_lease_unsigned(
        &self,
        video_id: &str,
        collected: &[ShamirShare],
    ) -> Result<PlaybackLease> {
        let st = self.state(video_id);
        if !st.allows_playback() {
            bail!("playback not allowed (paused or revoked)");
        }
        if collected.len() < self.threshold {
            bail!("need {} shares, have {}", self.threshold, collected.len());
        }
        let key = combine_shares(collected)?;
        Ok(build_unsigned_lease(
            video_id.to_string(),
            st.seq(),
            key,
        ))
    }
}

pub type SharedVanguard = std::sync::Arc<Mutex<VanguardState>>;

pub fn new_shared(is_vanguard: bool, threshold: usize) -> SharedVanguard {
    std::sync::Arc::new(Mutex::new(VanguardState::new(is_vanguard, threshold)))
}

// --- GF(256) Shamir ---------------------------------------------------------

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1b; // AES poly
        }
        b >>= 1;
    }
    p
}

fn gf_inv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    // a^(2^8-2) = a^254
    let mut r = a;
    for _ in 0..6 {
        r = gf_mul(r, r);
        r = gf_mul(r, a);
    }
    r = gf_mul(r, r);
    r
}

fn eval_poly(coeffs: &[u8], x: u8) -> u8 {
    let mut y = 0u8;
    for c in coeffs.iter().rev() {
        y = gf_mul(y, x) ^ *c;
    }
    y
}

/// Split a 32-byte secret into `n` shares with threshold `t`.
pub fn split_secret(secret: &[u8; 32], n: usize, t: usize) -> Result<Vec<ShamirShare>> {
    if t == 0 || n < t || n > 255 {
        bail!("invalid shamir params n={n} t={t}");
    }
    let mut shares = vec![
        ShamirShare {
            index: 0,
            ys: [0u8; 32],
        };
        n
    ];
    for (i, share) in shares.iter_mut().enumerate() {
        share.index = (i + 1) as u8;
    }
    for (byte_i, &s) in secret.iter().enumerate() {
        let mut coeffs = vec![0u8; t];
        coeffs[0] = s;
        for c in coeffs.iter_mut().skip(1) {
            *c = rand::random::<u8>();
            if *c == 0 {
                *c = 1;
            }
        }
        for share in shares.iter_mut() {
            share.ys[byte_i] = eval_poly(&coeffs, share.index);
        }
    }
    Ok(shares)
}

/// Combine ≥t shares back into the 32-byte secret.
pub fn combine_shares(shares: &[ShamirShare]) -> Result<[u8; 32]> {
    if shares.is_empty() {
        bail!("no shares");
    }
    // Index 0 is the secret's own x-coordinate and duplicate indices make the
    // Lagrange denominator zero; reject both instead of returning garbage.
    for (i, si) in shares.iter().enumerate() {
        if si.index == 0 {
            bail!("invalid share index 0");
        }
        if shares[..i].iter().any(|sj| sj.index == si.index) {
            bail!("duplicate share index {}", si.index);
        }
    }
    let mut secret = [0u8; 32];
    for byte_i in 0..32 {
        let mut acc = 0u8;
        for (i, si) in shares.iter().enumerate() {
            let mut num = 1u8;
            let mut den = 1u8;
            for (j, sj) in shares.iter().enumerate() {
                if i == j {
                    continue;
                }
                num = gf_mul(num, sj.index);
                den = gf_mul(den, si.index ^ sj.index);
            }
            let lag = gf_mul(num, gf_inv(den));
            acc ^= gf_mul(si.ys[byte_i], lag);
        }
        secret[byte_i] = acc;
    }
    Ok(secret)
}

/// Sign a lease as this vanguard node.
pub fn cosign_lease(secret: &SecretKey, lease: &PlaybackLease) -> ([u8; 32], Vec<u8>) {
    let id = *secret.public().as_bytes();
    (id, sign_lease_part(secret, lease))
}

pub fn parse_endpoint_id_hex(s: &str) -> Result<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        bail!("endpoint id hex length {}", s.len());
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).context("endpoint hex")?;
    }
    Ok(out)
}

pub fn endpoint_id_bytes(id: EndpointId) -> [u8; 32] {
    *id.as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random_secret() -> [u8; 32] {
        rand::random()
    }

    #[test]
    fn gf256_matches_aes_reference_and_inverts() {
        // FIPS-197 worked example: {57} * {83} = {c1}.
        assert_eq!(gf_mul(0x57, 0x83), 0xc1);
        assert_eq!(gf_mul(0, 0xff), 0);
        assert_eq!(gf_mul(1, 0xab), 0xab);
        for a in 1..=255u8 {
            assert_eq!(gf_mul(a, gf_inv(a)), 1, "inverse failed for {a:#04x}");
        }
    }

    #[test]
    fn every_threshold_subset_reconstructs_the_secret() {
        let secret = random_secret();
        let (n, t) = (DEFAULT_VANGUARD_N, DEFAULT_THRESHOLD);
        let shares = split_secret(&secret, n, t).unwrap();
        assert_eq!(shares.len(), n);
        let indices: Vec<u8> = shares.iter().map(|s| s.index).collect();
        assert_eq!(indices, vec![1, 2, 3, 4, 5]);

        let mut subsets = 0;
        for a in 0..n {
            for b in (a + 1)..n {
                for c in (b + 1)..n {
                    let picked = [shares[a].clone(), shares[b].clone(), shares[c].clone()];
                    assert_eq!(combine_shares(&picked).unwrap(), secret, "subset {a},{b},{c}");
                    subsets += 1;
                }
            }
        }
        assert_eq!(subsets, 10);
    }

    #[test]
    fn more_than_threshold_and_any_order_still_reconstruct() {
        let secret = random_secret();
        let shares = split_secret(&secret, 5, 3).unwrap();
        assert_eq!(combine_shares(&shares).unwrap(), secret);
        assert_eq!(combine_shares(&shares[..4]).unwrap(), secret);
        let reversed: Vec<_> = shares.iter().rev().cloned().collect();
        assert_eq!(combine_shares(&reversed).unwrap(), secret);
    }

    #[test]
    fn fewer_than_threshold_shares_do_not_reveal_the_secret() {
        let secret = random_secret();
        let shares = split_secret(&secret, 5, 3).unwrap();
        // 2 of a degree-2 polynomial: interpolation yields a different value
        // (equal only with probability 2^-256).
        assert_ne!(combine_shares(&shares[..2]).unwrap(), secret);
        assert_ne!(combine_shares(&shares[..1]).unwrap(), secret);
    }

    #[test]
    fn corrupted_share_breaks_reconstruction() {
        let secret = random_secret();
        let mut shares = split_secret(&secret, 5, 3).unwrap();
        shares[0].ys[7] ^= 0x01;
        assert_ne!(combine_shares(&shares[..3]).unwrap(), secret);
    }

    #[test]
    fn mixing_shares_from_different_splits_does_not_reconstruct() {
        let secret = random_secret();
        let a = split_secret(&secret, 5, 3).unwrap();
        let b = split_secret(&secret, 5, 3).unwrap();
        let mixed = [a[0].clone(), a[1].clone(), b[2].clone()];
        assert_ne!(combine_shares(&mixed).unwrap(), secret);
    }

    #[test]
    fn threshold_one_gives_each_share_the_secret() {
        let secret = random_secret();
        let shares = split_secret(&secret, 3, 1).unwrap();
        for s in &shares {
            assert_eq!(combine_shares(std::slice::from_ref(s)).unwrap(), secret);
        }
    }

    #[test]
    fn invalid_parameters_are_rejected() {
        let secret = random_secret();
        assert!(split_secret(&secret, 5, 0).is_err());
        assert!(split_secret(&secret, 2, 3).is_err());
        assert!(split_secret(&secret, 256, 3).is_err());
        assert!(combine_shares(&[]).is_err());
    }

    #[test]
    fn duplicate_or_zero_indices_are_rejected_not_silently_wrong() {
        let secret = random_secret();
        let shares = split_secret(&secret, 5, 3).unwrap();
        let dup = [shares[0].clone(), shares[0].clone(), shares[1].clone()];
        assert!(combine_shares(&dup).is_err());
        let mut zero = shares[0].clone();
        zero.index = 0;
        assert!(combine_shares(&[zero, shares[1].clone(), shares[2].clone()]).is_err());
    }
}
