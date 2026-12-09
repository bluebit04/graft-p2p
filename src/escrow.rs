//! Feldman verifiable secret sharing for per-video content keys.
//!
//! A video's content key is derived from a random ristretto255 scalar `s`. The
//! scalar is split with Feldman VSS (`vsss-rs`) into `n` shares with threshold
//! `t`. The creator publishes the Feldman commitments in the signed
//! [`crate::manifest::KeyCapsule`]; every holder and every viewer can therefore
//! check a share against the capsule *before* using it, so a malicious holder
//! cannot silently poison reconstruction.
//!
//! The commitment vector is `[G, C_0, .., C_{t-1}]` where `G` is the fixed
//! ristretto255 basepoint and `C_j = a_j * G` for the polynomial
//! `f(x) = a_0 + a_1 x + ..` with `a_0 = s`.
//!
//! Feldman commitments reveal `s * G` (`C_0`). That is acceptable here because
//! `s` is a uniformly random 252-bit scalar, so `C_0` gives no usable
//! information about the content key derived from it.

use anyhow::{Result, anyhow, bail};
use curve25519_dalek::{
    RistrettoPoint, Scalar,
    constants::{RISTRETTO_BASEPOINT_COMPRESSED, RISTRETTO_BASEPOINT_POINT},
    ristretto::CompressedRistretto,
};
use serde::{Deserialize, Serialize};
use vsss_rs::{
    DefaultShare, FeldmanVerifierSet, IdentifierPrimeField, ReadableShareSet, Share,
    ShareVerifierGroup, ValueGroup, feldman,
};

/// Highest share count (indices are one byte, 0 is reserved for the secret).
pub const MAX_SHARES: usize = 255;

/// Default quorum size and threshold.
pub const DEFAULT_VANGUARD_N: usize = 5;
pub const DEFAULT_THRESHOLD: usize = 3;

type VShare = DefaultShare<IdentifierPrimeField<Scalar>, IdentifierPrimeField<Scalar>>;
type VVerifier = ShareVerifierGroup<RistrettoPoint>;

/// One Feldman share: evaluation of the dealing polynomial at `index`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscrowShare {
    /// x-coordinate, 1..=255. Share `i` is held by `KeyCapsule::holders[i - 1]`.
    pub index: u8,
    /// Canonical little-endian scalar bytes of `f(index)`.
    pub y: [u8; 32],
}

impl std::fmt::Debug for EscrowShare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print share material.
        f.debug_struct("EscrowShare")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

/// Output of [`deal`].
pub struct Dealing {
    /// 32-byte symmetric key derived from the shared secret.
    pub content_key: [u8; 32],
    /// `n` shares, `shares[i].index == i + 1`.
    pub shares: Vec<EscrowShare>,
    /// `[G, C_0, .., C_{t-1}]`, compressed ristretto points.
    pub commitments: Vec<[u8; 32]>,
}

impl std::fmt::Debug for Dealing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dealing")
            .field("shares", &self.shares.len())
            .field("commitments", &self.commitments.len())
            .finish_non_exhaustive()
    }
}

fn derive_content_key(secret: &Scalar) -> [u8; 32] {
    blake3::derive_key("graft 2026 video content key v1", secret.as_bytes())
}

fn canonical_scalar(bytes: &[u8; 32]) -> Result<Scalar> {
    Option::<Scalar>::from(Scalar::from_canonical_bytes(*bytes))
        .ok_or_else(|| anyhow!("non-canonical scalar"))
}

fn to_vsss_share(share: &EscrowShare) -> Result<VShare> {
    if share.index == 0 {
        bail!("share index 0 is reserved");
    }
    let y = canonical_scalar(&share.y)?;
    Ok(VShare::with_identifier_and_value(
        IdentifierPrimeField(Scalar::from(u64::from(share.index))),
        IdentifierPrimeField(y),
    ))
}

fn verifier_set(commitments: &[[u8; 32]]) -> Result<Vec<VVerifier>> {
    if commitments.len() < 2 || commitments.len() > MAX_SHARES + 1 {
        bail!("bad commitment vector length {}", commitments.len());
    }
    if commitments[0] != RISTRETTO_BASEPOINT_COMPRESSED.to_bytes() {
        bail!("commitments use a non-standard generator");
    }
    commitments
        .iter()
        .map(|c| {
            CompressedRistretto(*c)
                .decompress()
                .map(ValueGroup)
                .ok_or_else(|| anyhow!("invalid commitment point"))
        })
        .collect()
}

/// Threshold implied by a commitment vector (`len - 1`).
pub fn threshold_of(commitments: &[[u8; 32]]) -> usize {
    commitments.len().saturating_sub(1)
}

/// Deal a fresh content key into `n` shares with threshold `t`.
pub fn deal(n: usize, t: usize) -> Result<Dealing> {
    if t == 0 || t > n || n > MAX_SHARES {
        bail!("invalid escrow parameters n={n} t={t}");
    }
    let mut rng = rand::rng();
    let scalar = Scalar::random(&mut rng);
    if t == 1 {
        // vsss-rs requires a threshold of at least 2. Threshold 1 is "no
        // secret sharing": the polynomial is the constant `s`, every holder's
        // share is `s`, and the single commitment `s * G` still lets viewers
        // check it. Only used when a node escrows to itself alone.
        let c0 = (RISTRETTO_BASEPOINT_POINT * scalar).compress().to_bytes();
        return Ok(Dealing {
            content_key: derive_content_key(&scalar),
            shares: (1..=n as u8)
                .map(|index| EscrowShare {
                    index,
                    y: scalar.to_bytes(),
                })
                .collect(),
            commitments: vec![RISTRETTO_BASEPOINT_COMPRESSED.to_bytes(), c0],
        });
    }
    let secret = IdentifierPrimeField(scalar);
    let (shares, verifier) =
        feldman::split_secret::<VShare, VVerifier>(t, n, &secret, None, &mut rng)
            .map_err(|e| anyhow!("feldman split failed: {e:?}"))?;
    let commitments: Vec<[u8; 32]> = verifier.iter().map(|v| v.0.compress().to_bytes()).collect();
    let mut out = Vec::with_capacity(n);
    for sh in &shares {
        let id = sh.identifier().0.to_bytes();
        if id[1..].iter().any(|b| *b != 0) || id[0] == 0 {
            bail!("unexpected share identifier from vsss-rs");
        }
        out.push(EscrowShare {
            index: id[0],
            y: sh.value().0.to_bytes(),
        });
    }
    out.sort_by_key(|s| s.index);
    Ok(Dealing {
        content_key: derive_content_key(&scalar),
        shares: out,
        commitments,
    })
}

/// Check `share` against the Feldman `commitments` from the signed capsule.
pub fn verify_share(share: &EscrowShare, commitments: &[[u8; 32]]) -> Result<()> {
    let set = verifier_set(commitments)?;
    let vs = to_vsss_share(share)?;
    if threshold_of(commitments) == 1 {
        return verify_constant_share(share, &set);
    }
    set.verify_share(&vs)
        .map_err(|_| anyhow!("share {} fails Feldman verification", share.index))
}

/// Threshold-1 dealings: the share *is* the secret, so check `y * G == C_0`.
fn verify_constant_share(share: &EscrowShare, set: &[VVerifier]) -> Result<()> {
    let y = canonical_scalar(&share.y)?;
    if RISTRETTO_BASEPOINT_POINT * y == set[1].0 {
        Ok(())
    } else {
        bail!("share {} fails commitment check", share.index)
    }
}

/// Verify `shares` against `commitments`, then reconstruct the content key.
///
/// Fails if any provided share is invalid, indices repeat, or fewer than the
/// threshold (`commitments.len() - 1`) distinct valid shares are supplied.
pub fn combine(shares: &[EscrowShare], commitments: &[[u8; 32]]) -> Result<[u8; 32]> {
    let t = threshold_of(commitments);
    let set = verifier_set(commitments)?;
    let mut seen = [false; 256];
    let mut vshares = Vec::with_capacity(shares.len());
    for share in shares {
        if seen[share.index as usize] {
            bail!("duplicate share index {}", share.index);
        }
        seen[share.index as usize] = true;
        let vs = to_vsss_share(share)?;
        if t == 1 {
            verify_constant_share(share, &set)?;
        } else {
            set.verify_share(&vs)
                .map_err(|_| anyhow!("share {} fails Feldman verification", share.index))?;
        }
        vshares.push(vs);
    }
    if vshares.len() < t {
        bail!("need {t} shares, have {}", vshares.len());
    }
    if t == 1 {
        return Ok(derive_content_key(&canonical_scalar(&shares[0].y)?));
    }
    vshares.truncate(t);
    let secret = vshares
        .combine()
        .map_err(|e| anyhow!("share combination failed: {e:?}"))?;
    let scalar = secret.0;
    // Belt and braces: the reconstructed secret must open C_0.
    if (RISTRETTO_BASEPOINT_POINT * scalar).compress().to_bytes() != commitments[1] {
        bail!("reconstructed secret does not match commitment");
    }
    Ok(derive_content_key(&scalar))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_threshold_subset_reconstructs_the_same_key() {
        let (n, t) = (DEFAULT_VANGUARD_N, DEFAULT_THRESHOLD);
        let d = deal(n, t).unwrap();
        assert_eq!(d.shares.len(), n);
        assert_eq!(d.commitments.len(), t + 1);
        assert_eq!(
            d.shares.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        let mut subsets = 0;
        for a in 0..n {
            for b in (a + 1)..n {
                for c in (b + 1)..n {
                    let picked = [
                        d.shares[a].clone(),
                        d.shares[b].clone(),
                        d.shares[c].clone(),
                    ];
                    assert_eq!(combine(&picked, &d.commitments).unwrap(), d.content_key);
                    subsets += 1;
                }
            }
        }
        assert_eq!(subsets, 10);
        // Extra shares and any order are fine.
        let rev: Vec<_> = d.shares.iter().rev().cloned().collect();
        assert_eq!(combine(&rev, &d.commitments).unwrap(), d.content_key);
    }

    #[test]
    fn fewer_than_threshold_shares_cannot_reconstruct() {
        let d = deal(5, 3).unwrap();
        assert!(combine(&d.shares[..2], &d.commitments).is_err());
        assert!(combine(&d.shares[..1], &d.commitments).is_err());
        assert!(combine(&[], &d.commitments).is_err());
    }

    #[test]
    fn tampered_share_is_rejected_before_combining() {
        let d = deal(5, 3).unwrap();
        for i in 0..5 {
            verify_share(&d.shares[i], &d.commitments).unwrap();
        }
        let mut bad = d.shares[0].clone();
        bad.y = (canonical_scalar(&bad.y).unwrap() + Scalar::ONE).to_bytes();
        assert!(verify_share(&bad, &d.commitments).is_err());
        let picked = [bad, d.shares[1].clone(), d.shares[2].clone()];
        assert!(combine(&picked, &d.commitments).is_err());
        // Right value, wrong index.
        let mut moved = d.shares[0].clone();
        moved.index = 4;
        assert!(verify_share(&moved, &d.commitments).is_err());
    }

    #[test]
    fn shares_from_a_different_dealing_are_rejected() {
        let a = deal(5, 3).unwrap();
        let b = deal(5, 3).unwrap();
        assert!(verify_share(&b.shares[0], &a.commitments).is_err());
        let mixed = [
            a.shares[0].clone(),
            a.shares[1].clone(),
            b.shares[2].clone(),
        ];
        assert!(combine(&mixed, &a.commitments).is_err());
    }

    #[test]
    fn tampered_or_foreign_commitments_are_rejected() {
        let d = deal(5, 3).unwrap();
        // Replace the generator.
        let mut other_gen = d.commitments.clone();
        other_gen[0] = d.commitments[1];
        assert!(verify_share(&d.shares[0], &other_gen).is_err());
        // Swap a commitment for another valid point.
        let mut swapped = d.commitments.clone();
        swapped[2] = deal(2, 2).unwrap().commitments[1];
        assert!(combine(&d.shares[..3], &swapped).is_err());
        // Garbage point and bad lengths.
        let mut garbage = d.commitments.clone();
        garbage[1] = [0xff; 32];
        assert!(verify_share(&d.shares[0], &garbage).is_err());
        assert!(verify_share(&d.shares[0], &d.commitments[..1]).is_err());
        assert!(verify_share(&d.shares[0], &[]).is_err());
    }

    #[test]
    fn duplicate_zero_and_noncanonical_shares_are_rejected() {
        let d = deal(5, 3).unwrap();
        let dup = [
            d.shares[0].clone(),
            d.shares[0].clone(),
            d.shares[1].clone(),
        ];
        assert!(combine(&dup, &d.commitments).is_err());
        let mut zero = d.shares[0].clone();
        zero.index = 0;
        assert!(verify_share(&zero, &d.commitments).is_err());
        let mut noncanon = d.shares[0].clone();
        noncanon.y = [0xff; 32];
        assert!(verify_share(&noncanon, &d.commitments).is_err());
    }

    #[test]
    fn invalid_parameters_are_rejected() {
        assert!(deal(5, 0).is_err());
        assert!(deal(2, 3).is_err());
        assert!(deal(256, 3).is_err());
    }

    #[test]
    fn threshold_one_gives_each_share_the_key() {
        let d = deal(3, 1).unwrap();
        for s in &d.shares {
            assert_eq!(
                combine(std::slice::from_ref(s), &d.commitments).unwrap(),
                d.content_key
            );
        }
        let mut bad = d.shares[0].clone();
        bad.y = (canonical_scalar(&bad.y).unwrap() + Scalar::ONE).to_bytes();
        assert!(verify_share(&bad, &d.commitments).is_err());
        assert!(combine(&[bad], &d.commitments).is_err());
        let lone = deal(1, 1).unwrap();
        assert_eq!(
            combine(&lone.shares, &lone.commitments).unwrap(),
            lone.content_key
        );
    }

    #[test]
    fn dealings_are_independent() {
        let a = deal(5, 3).unwrap();
        let b = deal(5, 3).unwrap();
        assert_ne!(a.content_key, b.content_key);
        assert_ne!(a.commitments[1], b.commitments[1]);
    }

    #[test]
    fn debug_output_never_contains_share_bytes() {
        let d = deal(3, 2).unwrap();
        let rendered = format!("{:?} {:?}", d.shares[0], d);
        let needle = d.shares[0]
            .y
            .iter()
            .map(|b| format!("{b}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert!(!rendered.contains(&needle));
    }
}
