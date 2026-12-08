//! Playback leases over `/graft/lease/1`.
//!
//! A viewer that wants to play an encrypted video asks the escrow holders named
//! in the creator-signed [`KeyCapsule`] for their share. Each holder:
//!
//! 1. refuses unless the video is `Active` in its moderation state,
//! 2. encrypts its Feldman share to the viewer's ephemeral ristretto key
//!    (ECDH + XChaCha20-Poly1305), so the share is useless to anyone else, and
//! 3. signs a short-lived grant over everything above with its endpoint key.
//!
//! The viewer accepts a grant only if the signer is exactly the capsule holder
//! for that share index, the grant is fresh, the share decrypts, and the share
//! verifies against the capsule's Feldman commitments. With `threshold` such
//! shares it reconstructs the content key — locally, in memory. The key is
//! never serialized, stored, or sent anywhere.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use curve25519_dalek::{
    RistrettoPoint, Scalar, constants::RISTRETTO_BASEPOINT_POINT, ristretto::CompressedRistretto,
    traits::IsIdentity,
};
use iroh::{
    Endpoint, EndpointAddr, PublicKey, SecretKey, Signature,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::sync::MutexExt;
use crate::{
    escrow::{self, EscrowShare},
    manifest::{KeyCapsule, now_ms},
    pow::{read_msg, write_msg},
    vanguard::{HeldShare, SharedVanguard},
};

pub const LEASE_ALPN: &[u8] = b"/graft/lease/1";

/// Lifetime of a grant (and therefore of a cached content key).
pub const LEASE_TTL_MS: u64 = 60_000;
/// Tolerated clock difference between holder and viewer.
pub const LEASE_CLOCK_SKEW_MS: u64 = 30_000;

const RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseRequest {
    pub video_id: String,
    /// Viewer's ephemeral ristretto public key (compressed).
    pub viewer_pub: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LeaseReply {
    Grant(LeaseGrant),
    Denied(String),
}

/// One holder's signed, viewer-bound share delivery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseGrant {
    pub video_id: String,
    /// Moderation sequence the holder observed when granting.
    pub seq: u64,
    pub exp_ms: u64,
    /// Endpoint id of the signing holder.
    pub holder: [u8; 32],
    /// Share index (1-based) the holder is delivering.
    pub index: u8,
    pub viewer_pub: [u8; 32],
    /// Holder's ephemeral ristretto public key (compressed).
    pub holder_pub: [u8; 32],
    pub nonce: [u8; 24],
    /// `index || y` encrypted to the viewer.
    pub sealed_share: Vec<u8>,
    /// Holder's ed25519 signature over the grant.
    pub sig: Vec<u8>,
}

/// The viewer's ephemeral key pair for one lease round.
pub struct ViewerSession {
    secret: Scalar,
    public: [u8; 32],
}

impl std::fmt::Debug for ViewerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerSession").finish_non_exhaustive()
    }
}

impl ViewerSession {
    pub fn new() -> Self {
        let mut rng = rand::rng();
        let secret = Scalar::random(&mut rng);
        let public = (RISTRETTO_BASEPOINT_POINT * secret).compress().to_bytes();
        Self { secret, public }
    }

    pub fn public(&self) -> [u8; 32] {
        self.public
    }

    pub fn request(&self, video_id: &str) -> LeaseRequest {
        LeaseRequest {
            video_id: video_id.to_string(),
            viewer_pub: self.public,
        }
    }
}

impl Default for ViewerSession {
    fn default() -> Self {
        Self::new()
    }
}

fn decompress(bytes: &[u8; 32], what: &str) -> Result<RistrettoPoint> {
    let p = CompressedRistretto(*bytes)
        .decompress()
        .ok_or_else(|| anyhow!("invalid {what} point"))?;
    if p.is_identity() {
        bail!("{what} point is the identity");
    }
    Ok(p)
}

fn share_key(shared: &RistrettoPoint, viewer_pub: &[u8; 32], holder_pub: &[u8; 32]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("graft 2026 lease share key v1");
    h.update(shared.compress().as_bytes());
    h.update(viewer_pub);
    h.update(holder_pub);
    *h.finalize().as_bytes()
}

fn share_aad(video_id: &str, index: u8, viewer_pub: &[u8; 32], holder_pub: &[u8; 32]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(video_id.len() + 66);
    aad.extend_from_slice(video_id.as_bytes());
    aad.push(index);
    aad.extend_from_slice(viewer_pub);
    aad.extend_from_slice(holder_pub);
    aad
}

fn grant_payload(g: &LeaseGrant) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("graft 2026 lease grant v1");
    h.update(&(g.video_id.len() as u64).to_le_bytes());
    h.update(g.video_id.as_bytes());
    h.update(&g.seq.to_le_bytes());
    h.update(&g.exp_ms.to_le_bytes());
    h.update(&g.holder);
    h.update(&[g.index]);
    h.update(&g.viewer_pub);
    h.update(&g.holder_pub);
    h.update(&g.nonce);
    h.update(blake3::hash(&g.sealed_share).as_bytes());
    *h.finalize().as_bytes()
}

/// Build a grant delivering `held` to the viewer identified by `viewer_pub`.
///
/// The caller is responsible for the moderation check; see
/// [`grant_for_request`].
pub fn issue_grant(
    holder: &SecretKey,
    held: &HeldShare,
    seq: u64,
    video_id: &str,
    viewer_pub: &[u8; 32],
    now: u64,
) -> Result<LeaseGrant> {
    let viewer_point = decompress(viewer_pub, "viewer")?;
    let mut rng = rand::rng();
    let h = Scalar::random(&mut rng);
    let holder_pub = (RISTRETTO_BASEPOINT_POINT * h).compress().to_bytes();
    let key = share_key(&(viewer_point * h), viewer_pub, &holder_pub);

    let index = held.share.index;
    let mut plain = Vec::with_capacity(33);
    plain.push(index);
    plain.extend_from_slice(&held.share.y);

    let nonce: [u8; 24] = rand::random();
    let aad = share_aad(video_id, index, viewer_pub, &holder_pub);
    let sealed_share = XChaCha20Poly1305::new((&key).into())
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: &plain,
                aad: &aad,
            },
        )
        .map_err(|e| anyhow!("seal share: {e}"))?;

    let mut grant = LeaseGrant {
        video_id: video_id.to_string(),
        seq,
        exp_ms: now.saturating_add(LEASE_TTL_MS),
        holder: *holder.public().as_bytes(),
        index,
        viewer_pub: *viewer_pub,
        holder_pub,
        nonce,
        sealed_share,
        sig: Vec::new(),
    };
    grant.sig = holder.sign(&grant_payload(&grant)).to_bytes().to_vec();
    Ok(grant)
}

/// Holder side: decide whether to serve `req` from local state and, if so,
/// produce a grant. Paused or revoked videos and videos without a share are
/// refused.
pub fn grant_for_request(
    holder: &SecretKey,
    vanguard: &SharedVanguard,
    req: &LeaseRequest,
) -> Result<LeaseGrant> {
    let (state, held) = {
        let vg = vanguard.lock_safe();
        (
            vg.state(&req.video_id),
            vg.get_share(&req.video_id).cloned(),
        )
    };
    if !state.allows_playback() {
        bail!("playback not allowed (paused or revoked)");
    }
    let held = held.context("no escrow share held for this video")?;
    if held.capsule.video_id != req.video_id {
        bail!("held capsule does not match video");
    }
    issue_grant(
        holder,
        &held,
        state.seq(),
        &req.video_id,
        &req.viewer_pub,
        now_ms(),
    )
}

/// Viewer side: authenticate and decrypt one grant against the capsule.
///
/// Returns the share only if every check passes. The share is additionally
/// verified against the capsule's Feldman commitments.
pub fn open_grant(
    session: &ViewerSession,
    capsule: &KeyCapsule,
    grant: &LeaseGrant,
    now: u64,
) -> Result<EscrowShare> {
    if grant.video_id != capsule.video_id {
        bail!("grant is for a different video");
    }
    if grant.viewer_pub != session.public {
        bail!("grant is bound to a different viewer");
    }
    let slot = (grant.index as usize)
        .checked_sub(1)
        .filter(|s| *s < capsule.holders.len())
        .ok_or_else(|| anyhow!("grant share index {} out of range", grant.index))?;
    if grant.holder != capsule.holders[slot] {
        bail!(
            "grant signer is not the capsule holder for share {}",
            grant.index
        );
    }
    if grant.exp_ms.saturating_add(LEASE_CLOCK_SKEW_MS) < now {
        bail!("grant expired");
    }
    if grant.exp_ms > now.saturating_add(LEASE_TTL_MS + LEASE_CLOCK_SKEW_MS) {
        bail!("grant lifetime too long");
    }
    if grant.sig.len() != 64 {
        bail!("grant signature length");
    }
    let mut sig = [0u8; 64];
    sig.copy_from_slice(&grant.sig);
    PublicKey::from_bytes(&grant.holder)
        .map_err(|e| anyhow!("bad holder key: {e}"))?
        .verify(&grant_payload(grant), &Signature::from_bytes(&sig))
        .map_err(|_| anyhow!("grant signature invalid"))?;

    let holder_point = decompress(&grant.holder_pub, "holder")?;
    let key = share_key(
        &(holder_point * session.secret),
        &grant.viewer_pub,
        &grant.holder_pub,
    );
    let aad = share_aad(
        &grant.video_id,
        grant.index,
        &grant.viewer_pub,
        &grant.holder_pub,
    );
    let plain = XChaCha20Poly1305::new((&key).into())
        .decrypt(
            &XNonce::from(grant.nonce),
            Payload {
                msg: &grant.sealed_share,
                aad: &aad,
            },
        )
        .map_err(|_| anyhow!("share does not decrypt"))?;
    if plain.len() != 33 || plain[0] != grant.index {
        bail!("sealed share has the wrong shape");
    }
    let mut y = [0u8; 32];
    y.copy_from_slice(&plain[1..]);
    let share = EscrowShare {
        index: grant.index,
        y,
    };
    escrow::verify_share(&share, &capsule.escrow_commitments)?;
    Ok(share)
}

/// Open every grant and reconstruct the content key from the valid ones.
///
/// Invalid grants are skipped (and reported through `warn`), so a minority of
/// misbehaving holders cannot block playback. Fewer than `threshold` valid,
/// distinct shares is an error.
pub fn combine_grants(
    session: &ViewerSession,
    capsule: &KeyCapsule,
    grants: &[LeaseGrant],
    now: u64,
) -> Result<[u8; 32]> {
    let mut shares: Vec<EscrowShare> = Vec::new();
    let mut seen = HashSet::new();
    for grant in grants {
        match open_grant(session, capsule, grant, now) {
            Ok(share) => {
                if seen.insert(share.index) {
                    shares.push(share);
                }
            }
            Err(err) => warn!(
                "rejected lease grant from {}: {err:#}",
                crate::util::hex_prefix(&grant.holder)
            ),
        }
    }
    escrow::combine(&shares, &capsule.escrow_commitments)
}

/// Ask one remote holder for a grant.
pub async fn request_grant(
    endpoint: &Endpoint,
    peer: EndpointAddr,
    req: &LeaseRequest,
) -> Result<LeaseGrant> {
    let exchange = async {
        let conn = endpoint
            .connect(peer, LEASE_ALPN)
            .await
            .context("connect lease")?;
        let (mut send, mut recv) = conn.open_bi().await.context("open lease stream")?;
        write_msg(&mut send, req).await?;
        let _ = send.finish();
        let reply: LeaseReply = read_msg(&mut recv).await.context("read lease reply")?;
        conn.close(0u32.into(), b"done");
        Ok::<_, anyhow::Error>(reply)
    };
    match tokio::time::timeout(RPC_TIMEOUT, exchange)
        .await
        .map_err(|_| anyhow!("lease request timed out"))??
    {
        LeaseReply::Grant(g) => Ok(g),
        LeaseReply::Denied(why) => bail!("holder refused: {why}"),
    }
}

/// How `acquire_content_key` should reach a holder.
pub trait HolderDirectory: Send + Sync + 'static {
    fn addr_of(&self, holder: &[u8; 32]) -> Option<EndpointAddr>;
}

/// Gather grants from the capsule's holders and reconstruct the content key.
///
/// Our own share (if we are a holder) is served locally through the same
/// grant/open path; everything else goes over `/graft/lease/1` concurrently.
/// Returns the key and the time until which it may be cached.
pub async fn acquire_content_key(
    endpoint: &Endpoint,
    vanguard: &SharedVanguard,
    directory: Arc<dyn HolderDirectory>,
    capsule: &KeyCapsule,
) -> Result<([u8; 32], u64)> {
    let session = ViewerSession::new();
    let req = session.request(&capsule.video_id);
    let threshold = capsule.threshold();
    let me = *endpoint.secret_key().public().as_bytes();

    let mut grants: Vec<LeaseGrant> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    let mut tasks = tokio::task::JoinSet::new();

    for holder in &capsule.holders {
        if *holder == me {
            match grant_for_request(endpoint.secret_key(), vanguard, &req) {
                Ok(g) => grants.push(g),
                Err(err) => failures.push(format!("{}: {err:#}", crate::util::hex_prefix(holder))),
            }
            continue;
        }
        let endpoint = endpoint.clone();
        let Some(peer) = directory.addr_of(holder) else {
            failures.push(format!(
                "{}: unresolvable holder id",
                crate::util::hex_prefix(holder)
            ));
            continue;
        };
        let req = req.clone();
        let holder = *holder;
        tasks.spawn(async move { (holder, request_grant(&endpoint, peer, &req).await) });
    }

    let mut now = now_ms();
    let mut key = None;
    // Local grants may already satisfy the threshold.
    let try_combine = |grants: &[LeaseGrant], now: u64| -> Option<[u8; 32]> {
        if grants.len() < threshold {
            return None;
        }
        combine_grants(&session, capsule, grants, now).ok()
    };
    if let Some(k) = try_combine(&grants, now) {
        key = Some(k);
        tasks.abort_all();
    }
    while key.is_none() {
        let Some(joined) = tasks.join_next().await else {
            break;
        };
        match joined {
            Ok((_, Ok(grant))) => grants.push(grant),
            Ok((holder, Err(err))) => {
                failures.push(format!("{}: {err:#}", crate::util::hex_prefix(&holder)))
            }
            Err(err) => failures.push(format!("lease task failed: {err}")),
        }
        now = now_ms();
        if let Some(k) = try_combine(&grants, now) {
            key = Some(k);
            tasks.abort_all();
        }
    }
    let key = key.ok_or_else(|| {
        anyhow!(
            "could not assemble {threshold} valid key shares for {} ({})",
            capsule.video_id,
            failures.join("; ")
        )
    })?;
    // The cache lifetime is the earliest expiry among the grants that count.
    let exp = grants
        .iter()
        .map(|g| g.exp_ms)
        .min()
        .unwrap_or(now)
        .min(now.saturating_add(LEASE_TTL_MS));
    info!(
        "lease acquired video={} valid_for_ms={}",
        capsule.video_id,
        exp.saturating_sub(now)
    );
    Ok((key, exp))
}

/// Serves `/graft/lease/1` for videos whose shares this node holds.
#[derive(Debug, Clone)]
pub struct LeaseProtocol {
    secret: SecretKey,
    vanguard: SharedVanguard,
}

impl LeaseProtocol {
    pub fn new(secret: SecretKey, vanguard: SharedVanguard) -> Self {
        Self { secret, vanguard }
    }
}

impl ProtocolHandler for LeaseProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let (mut send, mut recv) = connection.accept_bi().await?;
        let reply = match read_msg::<LeaseRequest>(&mut recv).await {
            Ok(req) => match grant_for_request(&self.secret, &self.vanguard, &req) {
                Ok(grant) => LeaseReply::Grant(grant),
                Err(err) => LeaseReply::Denied(format!("{err:#}")),
            },
            Err(err) => LeaseReply::Denied(format!("bad request: {err:#}")),
        };
        let _ = write_msg(&mut send, &reply).await;
        let _ = send.finish();
        connection.closed().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        escrow::deal,
        manifest::{CIPHER_XCHACHA, sign_capsule, video_id_for_escrow},
        vanguard::{ModerationKind, new_shared},
    };

    struct Fixture {
        key: [u8; 32],
        capsule: KeyCapsule,
        holder_keys: Vec<SecretKey>,
        shares: Vec<EscrowShare>,
    }

    fn fixture() -> Fixture {
        let creator = SecretKey::generate();
        let holder_keys: Vec<SecretKey> = (0..5).map(|_| SecretKey::generate()).collect();
        let dealing = deal(5, 3).unwrap();
        let creator_pubkey = *creator.public().as_bytes();
        let capsule = sign_capsule(
            &creator,
            KeyCapsule {
                video_id: video_id_for_escrow(&creator_pubkey, &dealing.commitments),
                creator_pubkey,
                seq: 0,
                cipher: CIPHER_XCHACHA.into(),
                nonce_seed: [3u8; 24],
                segment_nonces: Vec::new(),
                escrow_commitments: dealing.commitments.clone(),
                holders: holder_keys.iter().map(|k| *k.public().as_bytes()).collect(),
                creator_sig: Vec::new(),
            },
        );
        Fixture {
            key: dealing.content_key,
            capsule,
            holder_keys,
            shares: dealing.shares,
        }
    }

    fn held(f: &Fixture, i: usize) -> HeldShare {
        HeldShare {
            share: f.shares[i].clone(),
            capsule: f.capsule.clone(),
        }
    }

    fn grant(f: &Fixture, i: usize, session: &ViewerSession) -> LeaseGrant {
        issue_grant(
            &f.holder_keys[i],
            &held(f, i),
            0,
            &f.capsule.video_id,
            &session.public(),
            now_ms(),
        )
        .unwrap()
    }

    #[test]
    fn threshold_grants_reconstruct_the_key() {
        let f = fixture();
        let s = ViewerSession::new();
        let grants: Vec<_> = [4, 1, 2].iter().map(|i| grant(&f, *i, &s)).collect();
        assert_eq!(
            combine_grants(&s, &f.capsule, &grants, now_ms()).unwrap(),
            f.key
        );
    }

    #[test]
    fn below_threshold_grants_cannot_reconstruct() {
        let f = fixture();
        let s = ViewerSession::new();
        let grants: Vec<_> = [0, 3].iter().map(|i| grant(&f, *i, &s)).collect();
        assert!(combine_grants(&s, &f.capsule, &grants, now_ms()).is_err());
        assert!(combine_grants(&s, &f.capsule, &[], now_ms()).is_err());
    }

    #[test]
    fn duplicate_grants_do_not_count_twice() {
        let f = fixture();
        let s = ViewerSession::new();
        let g = grant(&f, 0, &s);
        let grants = vec![g.clone(), g.clone(), g, grant(&f, 1, &s)];
        assert!(combine_grants(&s, &f.capsule, &grants, now_ms()).is_err());
    }

    #[test]
    fn grants_are_bound_to_the_requesting_viewer() {
        let f = fixture();
        let alice = ViewerSession::new();
        let mallory = ViewerSession::new();
        let g = grant(&f, 0, &alice);
        open_grant(&alice, &f.capsule, &g, now_ms()).unwrap();
        assert!(open_grant(&mallory, &f.capsule, &g, now_ms()).is_err());
        // Even re-labelling the grant for mallory fails: the signature and the
        // ECDH key both cover the viewer key.
        let mut relabelled = g;
        relabelled.viewer_pub = mallory.public();
        assert!(open_grant(&mallory, &f.capsule, &relabelled, now_ms()).is_err());
    }

    #[test]
    fn tampered_grants_are_rejected() {
        let f = fixture();
        let s = ViewerSession::new();
        let good = grant(&f, 0, &s);
        let now = now_ms();

        let mut g = good.clone();
        g.sealed_share[0] ^= 1;
        assert!(open_grant(&s, &f.capsule, &g, now).is_err());
        let mut g = good.clone();
        g.exp_ms += 1;
        assert!(open_grant(&s, &f.capsule, &g, now).is_err());
        let mut g = good.clone();
        g.index = 2;
        assert!(open_grant(&s, &f.capsule, &g, now).is_err());
        let mut g = good.clone();
        g.seq += 1;
        assert!(open_grant(&s, &f.capsule, &g, now).is_err());
        let mut g = good.clone();
        g.video_id.push('x');
        assert!(open_grant(&s, &f.capsule, &g, now).is_err());
        open_grant(&s, &f.capsule, &good, now).unwrap();
    }

    #[test]
    fn expired_and_overlong_grants_are_rejected() {
        let f = fixture();
        let s = ViewerSession::new();
        let g = grant(&f, 0, &s);
        let way_later = g.exp_ms + LEASE_CLOCK_SKEW_MS + 1;
        assert!(open_grant(&s, &f.capsule, &g, way_later).is_err());
        let way_earlier = g
            .exp_ms
            .saturating_sub(LEASE_TTL_MS + LEASE_CLOCK_SKEW_MS + 1_000);
        assert!(open_grant(&s, &f.capsule, &g, way_earlier).is_err());
    }

    #[test]
    fn forged_quorum_from_non_holders_is_rejected() {
        let f = fixture();
        let s = ViewerSession::new();
        // The attacker controls 3 keys that are not capsule holders and even
        // possesses genuine shares (e.g. leaked), but signs as itself.
        let attackers: Vec<SecretKey> = (0..3).map(|_| SecretKey::generate()).collect();
        let grants: Vec<_> = attackers
            .iter()
            .enumerate()
            .map(|(i, k)| {
                issue_grant(
                    k,
                    &held(&f, i),
                    0,
                    &f.capsule.video_id,
                    &s.public(),
                    now_ms(),
                )
                .unwrap()
            })
            .collect();
        for g in &grants {
            assert!(open_grant(&s, &f.capsule, g, now_ms()).is_err());
        }
        assert!(combine_grants(&s, &f.capsule, &grants, now_ms()).is_err());
    }

    #[test]
    fn forged_quorum_with_made_up_shares_is_rejected() {
        let f = fixture();
        let s = ViewerSession::new();
        // Real holder keys, but shares from an unrelated dealing: the grant
        // signature is fine, the Feldman check is what stops it.
        let other = deal(5, 3).unwrap();
        let grants: Vec<_> = (0..3)
            .map(|i| {
                let bogus = HeldShare {
                    share: other.shares[i].clone(),
                    capsule: f.capsule.clone(),
                };
                issue_grant(
                    &f.holder_keys[i],
                    &bogus,
                    0,
                    &f.capsule.video_id,
                    &s.public(),
                    now_ms(),
                )
                .unwrap()
            })
            .collect();
        for g in &grants {
            assert!(open_grant(&s, &f.capsule, g, now_ms()).is_err());
        }
        assert!(combine_grants(&s, &f.capsule, &grants, now_ms()).is_err());
    }

    #[test]
    fn one_bad_holder_does_not_block_playback() {
        let f = fixture();
        let s = ViewerSession::new();
        let other = deal(5, 3).unwrap();
        let bad = HeldShare {
            share: other.shares[0].clone(),
            capsule: f.capsule.clone(),
        };
        let mut grants = vec![
            issue_grant(
                &f.holder_keys[0],
                &bad,
                0,
                &f.capsule.video_id,
                &s.public(),
                now_ms(),
            )
            .unwrap(),
        ];
        grants.extend([1, 2, 3].iter().map(|i| grant(&f, *i, &s)));
        assert_eq!(
            combine_grants(&s, &f.capsule, &grants, now_ms()).unwrap(),
            f.key
        );
    }

    #[test]
    fn grant_for_other_video_is_rejected() {
        let f = fixture();
        let g2 = fixture();
        let s = ViewerSession::new();
        let g = grant(&g2, 0, &s);
        assert!(open_grant(&s, &f.capsule, &g, now_ms()).is_err());
    }

    #[test]
    fn paused_and_revoked_videos_are_refused_by_holders() {
        let f = fixture();
        let s = ViewerSession::new();
        let vg = new_shared(true, 3);
        vg.lock().unwrap().store_share(
            f.capsule.video_id.clone(),
            f.shares[0].clone(),
            f.capsule.clone(),
        );
        let req = s.request(&f.capsule.video_id);

        // Active: granted, and the grant opens.
        let g = grant_for_request(&f.holder_keys[0], &vg, &req).unwrap();
        open_grant(&s, &f.capsule, &g, now_ms()).unwrap();

        // Paused: refused; unpaused: served again.
        vg.lock()
            .unwrap()
            .apply_moderation(ModerationKind::Pause, &f.capsule.video_id, 1);
        assert!(grant_for_request(&f.holder_keys[0], &vg, &req).is_err());
        vg.lock()
            .unwrap()
            .apply_moderation(ModerationKind::Unpause, &f.capsule.video_id, 2);
        let g = grant_for_request(&f.holder_keys[0], &vg, &req).unwrap();
        assert_eq!(g.seq, 2);

        // Revoked: refused forever, and the share is shredded.
        vg.lock()
            .unwrap()
            .apply_moderation(ModerationKind::Revoke, &f.capsule.video_id, 3);
        assert!(grant_for_request(&f.holder_keys[0], &vg, &req).is_err());
        assert!(vg.lock().unwrap().get_share(&f.capsule.video_id).is_none());
        vg.lock()
            .unwrap()
            .apply_moderation(ModerationKind::Unpause, &f.capsule.video_id, 4);
        assert!(
            grant_for_request(&f.holder_keys[0], &vg, &req).is_err(),
            "a shredded share cannot come back by unpausing"
        );
    }

    #[test]
    fn paused_quorum_majority_denies_the_key() {
        // n=5 t=3: if 3 holders have paused the video, only 2 shares remain.
        let f = fixture();
        let s = ViewerSession::new();
        let grants: Vec<_> = [0, 1].iter().map(|i| grant(&f, *i, &s)).collect();
        assert!(combine_grants(&s, &f.capsule, &grants, now_ms()).is_err());
    }

    #[test]
    fn grant_json_leaks_no_plaintext_share() {
        let f = fixture();
        let s = ViewerSession::new();
        let g = grant(&f, 0, &s);
        let blob = postcard::to_allocvec(&g).unwrap();
        assert!(!blob.windows(32).any(|w| w == f.shares[0].y));
        assert!(!blob.windows(32).any(|w| w == f.key));
    }
}
