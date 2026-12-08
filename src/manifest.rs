//! Encrypted video manifests, key capsules, and playback leases.

use anyhow::{bail, Context, Result};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use iroh::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

pub const CIPHER_XCHACHA: &str = "xchacha20poly1305";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    VideoHls,
}

/// JSON HLS manifest stored as a BLAKE3 blob (may reference encrypted segments).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HlsManifest {
    pub version: u32,
    pub segment_duration: f64,
    pub segments: Vec<ManifestSegment>,
    #[serde(default)]
    pub video_id: String,
    #[serde(default)]
    pub key_capsule_hash: Option<String>,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default = "default_video_kind")]
    pub kind: ContentKind,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub thumbnail_hash: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<f64>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub creator_pubkey: String,
    /// Local gateway decrypt key (sim / lease stand-in). Only after pause/revoke check.
    #[serde(default)]
    pub lease_key: Option<[u8; 32]>,
}

fn default_video_kind() -> ContentKind {
    ContentKind::VideoHls
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestSegment {
    pub name: String,
    pub hash: String,
    pub size: u64,
    /// Actual media duration in seconds (for accurate HLS EXTINF).
    #[serde(default)]
    pub duration: Option<f64>,
}

/// Creator-signed key capsule bound to a video.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyCapsule {
    pub video_id: String,
    pub creator_pubkey: [u8; 32],
    pub seq: u64,
    pub cipher: String,
    pub nonce_seed: [u8; 24],
    /// Per-segment 24-byte nonces (XChaCha).
    pub segment_nonces: Vec<[u8; 24]>,
    /// BLAKE3 commitment over concatenated Shamir share commitments.
    pub escrow_commitment: [u8; 32],
    pub creator_sig: Vec<u8>,
}

/// Short-lived Vanguard-cosigned playback lease carrying the reconstructed key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackLease {
    pub video_id: String,
    pub seq: u64,
    pub exp_ms: u64,
    pub key: [u8; 32],
    pub signer_ids: Vec<[u8; 32]>,
    pub sigs: Vec<Vec<u8>>,
}

fn capsule_sign_payload(c: &KeyCapsule) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(c.video_id.as_bytes());
    h.update(&c.creator_pubkey);
    h.update(&c.seq.to_le_bytes());
    h.update(c.cipher.as_bytes());
    h.update(&c.nonce_seed);
    for n in &c.segment_nonces {
        h.update(n);
    }
    h.update(&c.escrow_commitment);
    *h.finalize().as_bytes()
}

pub fn sign_capsule(secret: &SecretKey, mut capsule: KeyCapsule) -> KeyCapsule {
    let payload = capsule_sign_payload(&capsule);
    capsule.creator_sig = secret.sign(&payload).to_bytes().to_vec();
    capsule
}

pub fn verify_capsule(capsule: &KeyCapsule) -> Result<()> {
    if capsule.creator_sig.len() != 64 {
        bail!("capsule sig length");
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&capsule.creator_sig);
    let pk = PublicKey::from_bytes(&capsule.creator_pubkey)
        .map_err(|e| anyhow::anyhow!("bad creator key: {e}"))?;
    let payload = capsule_sign_payload(capsule);
    pk.verify(&payload, &Signature::from_bytes(&sig_arr))
        .map_err(|_| anyhow::anyhow!("capsule signature invalid"))?;
    Ok(())
}

fn lease_sign_payload(lease: &PlaybackLease) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(lease.video_id.as_bytes());
    h.update(&lease.seq.to_le_bytes());
    h.update(&lease.exp_ms.to_le_bytes());
    h.update(&lease.key);
    for id in &lease.signer_ids {
        h.update(id);
    }
    *h.finalize().as_bytes()
}

pub fn sign_lease_part(secret: &SecretKey, lease: &PlaybackLease) -> Vec<u8> {
    secret.sign(&lease_sign_payload(lease)).to_bytes().to_vec()
}

pub fn verify_lease(lease: &PlaybackLease, threshold: usize, now_ms: u64) -> Result<()> {
    if lease.exp_ms < now_ms {
        bail!("lease expired");
    }
    if lease.signer_ids.len() != lease.sigs.len() {
        bail!("lease signer/sig mismatch");
    }
    if lease.signer_ids.len() < threshold {
        bail!("lease below quorum threshold");
    }
    let payload = lease_sign_payload(lease);
    for (id, sig_bytes) in lease.signer_ids.iter().zip(lease.sigs.iter()) {
        if sig_bytes.len() != 64 {
            bail!("lease sig length");
        }
        let mut sig_arr = [0u8; 64];
        sig_arr.copy_from_slice(sig_bytes);
        let pk = PublicKey::from_bytes(id).map_err(|e| anyhow::anyhow!("bad signer: {e}"))?;
        pk.verify(&payload, &Signature::from_bytes(&sig_arr))
            .map_err(|_| anyhow::anyhow!("lease signature invalid"))?;
    }
    Ok(())
}

/// Derive a deterministic per-segment nonce from seed + index.
pub fn segment_nonce(seed: &[u8; 24], index: u32) -> [u8; 24] {
    let mut h = blake3::Hasher::new();
    h.update(seed);
    h.update(&index.to_le_bytes());
    let out = h.finalize();
    let mut n = [0u8; 24];
    n.copy_from_slice(&out.as_bytes()[..24]);
    n
}

pub fn encrypt_segment(key: &[u8; 32], nonce: &[u8; 24], plaintext: &[u8]) -> Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce = XNonce::from(*nonce);
    cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| anyhow::anyhow!("encrypt: {e}"))
}

pub fn decrypt_segment(key: &[u8; 32], nonce: &[u8; 24], ciphertext: &[u8]) -> Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce = XNonce::from(*nonce);
    cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|e| anyhow::anyhow!("decrypt: {e}"))
}

pub fn random_video_key() -> [u8; 32] {
    rand::random()
}

pub fn random_nonce_seed() -> [u8; 24] {
    rand::random()
}

pub fn video_id_from_key(key: &[u8; 32]) -> String {
    let h = blake3::hash(key);
    hex::encode(&h.as_bytes()[..16])
}

/// Hex helpers without pulling a hex crate if unavailable — use blake3 Display-like.
mod hex {
    pub fn encode(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}

pub fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn lease_ttl_ms() -> u64 {
    60_000
}

impl PlaybackLease {
    pub fn with_signers(mut self, parts: Vec<([u8; 32], Vec<u8>)>) -> Self {
        self.signer_ids = parts.iter().map(|(id, _)| *id).collect();
        self.sigs = parts.into_iter().map(|(_, s)| s).collect();
        self
    }
}

pub fn build_unsigned_lease(video_id: String, seq: u64, key: [u8; 32]) -> PlaybackLease {
    PlaybackLease {
        video_id,
        seq,
        exp_ms: now_ms().saturating_add(lease_ttl_ms()),
        key,
        signer_ids: Vec::new(),
        sigs: Vec::new(),
    }
}

pub fn escrow_commitment(share_blobs: &[&[u8]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    for s in share_blobs {
        h.update(blake3::hash(s).as_bytes());
    }
    *h.finalize().as_bytes()
}

pub fn parse_hash_hex(s: &str) -> Result<[u8; 32]> {
    if s.len() != 64 {
        bail!("hash hex length {}", s.len());
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).context("hash hex")?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_encryption_round_trips_and_authenticates() {
        let key = random_video_key();
        let seed = random_nonce_seed();
        let nonce = segment_nonce(&seed, 3);
        let plaintext = b"graft segment payload";

        let ct = encrypt_segment(&key, &nonce, plaintext).unwrap();
        assert_ne!(&ct[..plaintext.len()], plaintext);
        assert_eq!(decrypt_segment(&key, &nonce, &ct).unwrap(), plaintext);

        // Wrong key, wrong nonce (different segment index) and flipped bits all fail.
        assert!(decrypt_segment(&random_video_key(), &nonce, &ct).is_err());
        assert!(decrypt_segment(&key, &segment_nonce(&seed, 4), &ct).is_err());
        let mut tampered = ct.clone();
        tampered[0] ^= 1;
        assert!(decrypt_segment(&key, &nonce, &tampered).is_err());
    }

    #[test]
    fn segment_nonces_are_unique_per_index_and_seed() {
        let seed = random_nonce_seed();
        assert_eq!(segment_nonce(&seed, 1), segment_nonce(&seed, 1));
        assert_ne!(segment_nonce(&seed, 1), segment_nonce(&seed, 2));
        assert_ne!(segment_nonce(&seed, 1), segment_nonce(&random_nonce_seed(), 1));
    }
}
