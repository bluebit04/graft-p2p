//! Signed vanguard membership registry.
//!
//! The registry is an append-only sequence of epochs. Each epoch lists the
//! endpoint ids that currently hold escrow shares and may cast moderation
//! votes. An epoch is valid when at least `threshold` members of the *previous*
//! epoch (or the genesis set) have signed it.
//!
//! Admission: a candidate must present an `effective_trust` at or above
//! [`MIN_VANGUARD_TRUST`] to the signing members. Rotation triggers a proactive
//! share refresh so old members stop holding material for new videos.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use iroh::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

/// Soft floor for joining the vanguard set (0..=100 trust units).
pub const MIN_VANGUARD_TRUST: u64 = 70;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VanguardEpoch {
    pub epoch: u64,
    /// Sorted unique endpoint ids (32-byte).
    pub members: Vec<[u8; 32]>,
    /// Quorum threshold for moderation / registry signatures in this epoch.
    pub threshold: usize,
    /// Wall-clock ms when proposed.
    pub ts_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SignedRegistry {
    pub epoch: VanguardEpoch,
    /// Parallel to signers: Ed25519 signatures over [`epoch_bytes`].
    pub signer_ids: Vec<[u8; 32]>,
    pub signatures: Vec<Vec<u8>>,
}

pub fn epoch_bytes(epoch: &VanguardEpoch) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"graft-vanguard-epoch-v1");
    h.update(&epoch.epoch.to_le_bytes());
    h.update(&epoch.threshold.to_le_bytes());
    h.update(&epoch.ts_ms.to_le_bytes());
    for m in &epoch.members {
        h.update(m);
    }
    *h.finalize().as_bytes()
}

impl VanguardEpoch {
    pub fn new(epoch: u64, mut members: Vec<[u8; 32]>, threshold: usize, ts_ms: u64) -> Self {
        members.sort();
        members.dedup();
        Self {
            epoch,
            members,
            threshold: threshold.max(1),
            ts_ms,
        }
    }

    pub fn contains(&self, id: &[u8; 32]) -> bool {
        self.members.binary_search(id).is_ok()
    }
}

impl SignedRegistry {
    /// Genesis: every listed member signs their own bootstrap set.
    pub fn genesis(members: Vec<[u8; 32]>, threshold: usize, secrets: &[SecretKey]) -> Result<Self> {
        let ts = now_ms();
        let epoch = VanguardEpoch::new(0, members, threshold, ts);
        sign_epoch(&epoch, secrets)
    }

    pub fn verify_against_prior(&self, prior_members: &[[u8; 32]], prior_threshold: usize) -> Result<()> {
        if self.signer_ids.len() != self.signatures.len() {
            bail!("registry signer/sig length mismatch");
        }
        if self.signer_ids.len() < prior_threshold {
            bail!(
                "registry epoch {} has {} signatures, need {prior_threshold}",
                self.epoch.epoch,
                self.signer_ids.len()
            );
        }
        let prior: BTreeSet<_> = prior_members.iter().copied().collect();
        let payload = epoch_bytes(&self.epoch);
        let mut seen = BTreeSet::new();
        for (id, sig_bytes) in self.signer_ids.iter().zip(self.signatures.iter()) {
            if !prior.contains(id) {
                bail!("registry signer {} not in prior epoch", hex::encode(id));
            }
            if !seen.insert(*id) {
                bail!("duplicate registry signer");
            }
            let pk = PublicKey::from_bytes(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let sig = Signature::from_bytes(
                sig_bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("bad signature length"))?,
            );
            pk.verify(&payload, &sig)
                .map_err(|_| anyhow::anyhow!("registry signature invalid"))?;
        }
        Ok(())
    }

    /// Verify genesis (signers ⊆ members, count ≥ threshold).
    pub fn verify_genesis(&self) -> Result<()> {
        self.verify_against_prior(&self.epoch.members, self.epoch.threshold)
    }
}

fn sign_epoch(epoch: &VanguardEpoch, secrets: &[SecretKey]) -> Result<SignedRegistry> {
    let payload = epoch_bytes(epoch);
    let mut signer_ids = Vec::new();
    let mut signatures = Vec::new();
    for sk in secrets {
        let id = *sk.public().as_bytes();
        if !epoch.contains(&id) {
            continue;
        }
        let sig = sk.sign(&payload);
        signer_ids.push(id);
        signatures.push(sig.to_bytes().to_vec());
    }
    if signer_ids.len() < epoch.threshold {
        bail!(
            "only {} members available to sign, need {}",
            signer_ids.len(),
            epoch.threshold
        );
    }
    Ok(SignedRegistry {
        epoch: epoch.clone(),
        signer_ids,
        signatures,
    })
}

/// Propose the next epoch, signed by `secrets` that are in `prior`.
pub fn propose_next(
    prior: &VanguardEpoch,
    new_members: Vec<[u8; 32]>,
    secrets: &[SecretKey],
) -> Result<SignedRegistry> {
    let epoch = VanguardEpoch::new(
        prior.epoch.saturating_add(1),
        new_members,
        prior.threshold,
        now_ms(),
    );
    let signed = sign_epoch(&epoch, secrets)?;
    signed.verify_against_prior(&prior.members, prior.threshold)?;
    Ok(signed)
}

/// Whether a candidate's trust clears the admission floor.
pub fn eligible_for_vanguard(effective_trust: u64) -> bool {
    effective_trust >= MIN_VANGUARD_TRUST
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Describe a share-refresh after membership change: creators should re-deal
/// active videos to the new holder set. This module only computes the target
/// set; the node drives the escrow whispers.
#[derive(Debug, Clone)]
pub struct ShareRefreshPlan {
    pub epoch: u64,
    pub holders: Vec<[u8; 32]>,
    pub threshold: usize,
}

impl ShareRefreshPlan {
    pub fn from_registry(reg: &SignedRegistry) -> Self {
        Self {
            epoch: reg.epoch.epoch,
            holders: reg.epoch.members.clone(),
            threshold: reg.epoch.threshold,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SecretKey {
        SecretKey::generate()
    }

    #[test]
    fn genesis_round_trips_and_verifies() {
        let keys: Vec<_> = (0..3).map(|_| key()).collect();
        let members: Vec<_> = keys.iter().map(|k| *k.public().as_bytes()).collect();
        let reg = SignedRegistry::genesis(members.clone(), 2, &keys).unwrap();
        reg.verify_genesis().unwrap();
        assert_eq!(reg.epoch.members.len(), 3);
    }

    #[test]
    fn next_epoch_needs_prior_quorum() {
        let keys: Vec<_> = (0..3).map(|_| key()).collect();
        let members: Vec<_> = keys.iter().map(|k| *k.public().as_bytes()).collect();
        let genesis = SignedRegistry::genesis(members.clone(), 2, &keys).unwrap();

        let outsider = key();
        let mut next_members = members.clone();
        next_members.push(*outsider.public().as_bytes());
        // Only one prior member signs → fail.
        let bad = propose_next(&genesis.epoch, next_members.clone(), &keys[..1]);
        assert!(bad.is_err());

        let ok = propose_next(&genesis.epoch, next_members, &keys[..2]).unwrap();
        ok.verify_against_prior(&genesis.epoch.members, genesis.epoch.threshold)
            .unwrap();
        assert_eq!(ok.epoch.epoch, 1);
        assert_eq!(ok.epoch.members.len(), 4);
    }

    #[test]
    fn admission_floor() {
        assert!(!eligible_for_vanguard(69));
        assert!(eligible_for_vanguard(70));
        assert!(eligible_for_vanguard(100));
    }

    #[test]
    fn forged_signature_is_rejected() {
        let keys: Vec<_> = (0..3).map(|_| key()).collect();
        let members: Vec<_> = keys.iter().map(|k| *k.public().as_bytes()).collect();
        let mut reg = SignedRegistry::genesis(members, 2, &keys).unwrap();
        reg.signatures[0] = vec![0u8; 64];
        assert!(reg.verify_genesis().is_err());
    }
}
