//! Simulation-only adversarial roles (leech, sybil-leech, corruptor, bad uploader,
//! brigader).
//!
//! In a normal build this is a zero-sized type whose accessors are constant `false`: the
//! binary has no flag, config field or code path that makes a node misbehave. Roles can only
//! be enabled when the crate is built with the `sim` feature (used by the Shadow simulations).

#[derive(Debug, Clone, Copy, Default)]
pub struct Adversary {
    /// Refuse blob GET and compute jobs; fetch aggressively.
    #[cfg(feature = "sim")]
    pub leech: bool,
    /// Periodically zero pinned `.data` files so audits see digest mismatches.
    #[cfg(feature = "sim")]
    pub corruptor: bool,
    /// Leech + refuse audits; cycles identity after enough rejects.
    #[cfg(feature = "sim")]
    pub sybil_leech: bool,
    /// Publishes a violating video so moderation can pause then revoke it.
    #[cfg(feature = "sim")]
    pub bad_uploader: bool,
    /// Low-reciprocity mass-flag / comment spam.
    #[cfg(feature = "sim")]
    pub brigader: bool,
}

macro_rules! role {
    ($name:ident, $doc:literal, $expr:expr) => {
        #[doc = $doc]
        pub fn $name(&self) -> bool {
            #[cfg(feature = "sim")]
            {
                let _ = self;
                #[allow(clippy::redundant_closure_call)]
                ($expr)(self)
            }
            #[cfg(not(feature = "sim"))]
            {
                let _ = self;
                false
            }
        }
    };
}

impl Adversary {
    role!(
        leech,
        "Refuses to serve (a leech or a sybil-leech).",
        |a: &Adversary| a.leech || a.sybil_leech
    );
    role!(sybil_leech, "Sybil-leech role.", |a: &Adversary| a
        .sybil_leech);
    role!(corruptor, "Corruptor role.", |a: &Adversary| a.corruptor);
    role!(bad_uploader, "Bad-uploader role.", |a: &Adversary| a
        .bad_uploader);
    role!(brigader, "Brigader role.", |a: &Adversary| a.brigader);
}
