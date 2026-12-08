//! Encrypted video manifests and creator-signed key capsules.
//!
//! Nothing in this module (or anything it serializes) holds content-key
//! material. Keys are only ever reconstructed on the viewer from escrow shares;
//! see [`crate::escrow`] and [`crate::lease`].

use anyhow::{Context, Result, bail};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit},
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
///
/// The capsule never contains key material. It carries the public Feldman
/// commitments needed to verify escrow shares, and names the escrow holders:
/// share `i` (1-based) is held by `holders[i - 1]`, so a viewer knows exactly
/// whom to ask and whose signatures to accept.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyCapsule {
    pub video_id: String,
    pub creator_pubkey: [u8; 32],
    pub seq: u64,
    pub cipher: String,
    pub nonce_seed: [u8; 24],
    /// Per-segment 24-byte nonces (XChaCha).
    pub segment_nonces: Vec<[u8; 24]>,
    /// Feldman commitments `[G, C_0, .., C_{t-1}]` (see [`crate::escrow`]).
    pub escrow_commitments: Vec<[u8; 32]>,
    /// Endpoint ids of the escrow holders, in share-index order.
    pub holders: Vec<[u8; 32]>,
    pub creator_sig: Vec<u8>,
}

impl KeyCapsule {
    /// Number of shares needed to reconstruct the content key.
    pub fn threshold(&self) -> usize {
        crate::escrow::threshold_of(&self.escrow_commitments)
    }
}

fn capsule_sign_payload(c: &KeyCapsule) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("graft 2026 key capsule v2");
    h.update(&(c.video_id.len() as u64).to_le_bytes());
    h.update(c.video_id.as_bytes());
    h.update(&c.creator_pubkey);
    h.update(&c.seq.to_le_bytes());
    h.update(&(c.cipher.len() as u64).to_le_bytes());
    h.update(c.cipher.as_bytes());
    h.update(&c.nonce_seed);
    h.update(&(c.segment_nonces.len() as u64).to_le_bytes());
    for n in &c.segment_nonces {
        h.update(n);
    }
    h.update(&(c.escrow_commitments.len() as u64).to_le_bytes());
    for e in &c.escrow_commitments {
        h.update(e);
    }
    h.update(&(c.holders.len() as u64).to_le_bytes());
    for holder in &c.holders {
        h.update(holder);
    }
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
    let t = capsule.threshold();
    if t == 0 || capsule.holders.len() < t || capsule.holders.len() > crate::escrow::MAX_SHARES {
        bail!(
            "capsule escrow shape invalid (threshold {t}, holders {})",
            capsule.holders.len()
        );
    }
    if capsule.video_id != video_id_for_escrow(&capsule.creator_pubkey, &capsule.escrow_commitments)
    {
        bail!("capsule video id is not bound to its creator and escrow commitments");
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

pub fn random_nonce_seed() -> [u8; 24] {
    rand::random()
}

/// Identifier for an unencrypted video: a hash of a random per-video value.
pub fn video_id_from_key(key: &[u8; 32]) -> String {
    let h = blake3::hash(key);
    hex::encode(&h.as_bytes()[..16])
}

/// Identifier for an encrypted video, derived from the creator and the first
/// Feldman commitment (`s * G`). Anyone can recompute it from the capsule, so
/// a holder cannot be tricked into filing another creator's capsule under a
/// video id that is not theirs.
pub fn video_id_for_escrow(creator_pubkey: &[u8; 32], commitments: &[[u8; 32]]) -> String {
    let mut h = blake3::Hasher::new_derive_key("graft 2026 video id v2");
    h.update(creator_pubkey);
    h.update(commitments.get(1).map(|c| &c[..]).unwrap_or(&[]));
    hex::encode(&h.finalize().as_bytes()[..16])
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

    fn rand_key() -> [u8; 32] {
        rand::random()
    }

    #[test]
    fn segment_encryption_round_trips_and_authenticates() {
        let key = rand_key();
        let seed = random_nonce_seed();
        let nonce = segment_nonce(&seed, 3);
        let plaintext = b"graft segment payload";

        let ct = encrypt_segment(&key, &nonce, plaintext).unwrap();
        assert_ne!(&ct[..plaintext.len()], plaintext);
        assert_eq!(decrypt_segment(&key, &nonce, &ct).unwrap(), plaintext);

        // Wrong key, wrong nonce (different segment index) and flipped bits all fail.
        assert!(decrypt_segment(&rand_key(), &nonce, &ct).is_err());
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
        assert_ne!(
            segment_nonce(&seed, 1),
            segment_nonce(&random_nonce_seed(), 1)
        );
    }

    fn sample_capsule(secret: &SecretKey) -> KeyCapsule {
        let dealing = crate::escrow::deal(5, 3).unwrap();
        let creator_pubkey = *secret.public().as_bytes();
        sign_capsule(
            secret,
            KeyCapsule {
                video_id: video_id_for_escrow(&creator_pubkey, &dealing.commitments),
                creator_pubkey,
                seq: 0,
                cipher: CIPHER_XCHACHA.into(),
                nonce_seed: random_nonce_seed(),
                segment_nonces: vec![[7u8; 24], [8u8; 24]],
                escrow_commitments: dealing.commitments,
                holders: (1..=5u8).map(|i| [i; 32]).collect(),
                creator_sig: Vec::new(),
            },
        )
    }

    #[test]
    fn capsule_signature_covers_every_field() {
        let secret = SecretKey::generate();
        let capsule = sample_capsule(&secret);
        verify_capsule(&capsule).unwrap();
        assert_eq!(capsule.threshold(), 3);

        let mut c = capsule.clone();
        c.holders[0] = [0xaa; 32];
        assert!(verify_capsule(&c).is_err(), "holders are signed");
        let mut c = capsule.clone();
        c.escrow_commitments[1] = crate::escrow::deal(2, 2).unwrap().commitments[1];
        assert!(verify_capsule(&c).is_err(), "commitments are signed");
        let mut c = capsule.clone();
        c.segment_nonces[0][0] ^= 1;
        assert!(verify_capsule(&c).is_err(), "nonces are signed");
        let mut c = capsule.clone();
        c.video_id.push('x');
        assert!(verify_capsule(&c).is_err(), "video id is signed");
        let mut c = capsule.clone();
        c.seq += 1;
        assert!(verify_capsule(&c).is_err(), "seq is signed");
    }

    #[test]
    fn capsule_with_too_few_holders_is_rejected_even_if_signed() {
        let secret = SecretKey::generate();
        let mut c = sample_capsule(&secret);
        c.holders.truncate(2);
        let c = sign_capsule(&secret, c);
        assert!(verify_capsule(&c).is_err());
    }

    #[test]
    fn capsule_json_contains_no_key_material() {
        let secret = SecretKey::generate();
        let capsule = sample_capsule(&secret);
        let json = serde_json::to_string(&capsule).unwrap();
        assert!(!json.contains("lease_key"));
        assert!(!json.contains("\"key\""));
    }
}
