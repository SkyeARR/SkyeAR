//! Post-quantum verification port.
//!
//! A domain may depend on this trait. An adapter may implement it. Neither
//! side imports the other. A seal that does not verify is `failed >= 1` with
//! `Ok`, not an error. An error means the verifier itself could not run.
//!
//! Posture: PqcVerifier is the port. The implementation is adapter-observe CorePqVerifier, which calls Ed25519 + ML-DSA-65. This file does not verify by itself and SHA-256 is not this port.

/// Result of checking every seal the verifier holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PqcReport {
    /// Seals whose dual signature verified.
    pub verified: u64,
    /// Seals that were present and did not verify. One is enough to go red.
    pub failed: u64,
}

/// Checks a dual-signed chain without knowing which dashboard will display it.
pub trait PqcVerifier: Send + Sync {
    /// `Ok` with `failed >= 1` is a verification failure.
    /// `Err` is a verifier failure and is also fail-closed.
    fn verify_all(&self) -> Result<PqcReport, &'static str>;
}
