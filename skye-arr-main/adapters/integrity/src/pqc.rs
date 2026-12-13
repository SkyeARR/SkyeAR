//! Dual-signature verifier behind [`port_safety::PqcVerifier`].
//!
//! This adapter does not import a domain crate. The `core-pq` feature on
//! `adapter-observe` stays off: that module names the dashboard, which an
//! adapter is not allowed to depend on.
//!
//! Posture: Verifies hybrid seals. The unit test a_sha256_digest_does_not_verify_under_another_digest checks that a different digest fails. This is not an operator baseline.

use crate::crypto::{verify_hybrid, HybridSignature, PublicBundle};
use port_safety::{PqcReport, PqcVerifier};

/// One message and the two signatures that must both verify over it.
pub struct HybridSeal {
    /// Bytes that were signed. They must start with the baseline domain.
    pub message: Vec<u8>,
    /// Ed25519 and ML-DSA-65 signatures over `message`.
    pub signature: HybridSignature,
}

/// Verifies a fixed set of seals with one public bundle.
pub struct HybridPqcVerifier {
    public_key: PublicBundle,
    seals: Vec<HybridSeal>,
}

impl HybridPqcVerifier {
    /// Empty `seals` is a pending check (`verified == 0`, `failed == 0`), not a failure.
    pub fn new(public_key: PublicBundle, seals: Vec<HybridSeal>) -> Self {
        Self { public_key, seals }
    }
}

impl PqcVerifier for HybridPqcVerifier {
    fn verify_all(&self) -> Result<PqcReport, &'static str> {
        let mut verified = 0u64;
        let mut failed = 0u64;
        for seal in &self.seals {
            match verify_hybrid(&self.public_key, &seal.message, &seal.signature) {
                Ok(()) => verified = verified.saturating_add(1),
                Err(_) => failed = failed.saturating_add(1),
            }
        }
        Ok(PqcReport { verified, failed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{gen_keypair, sign_hybrid, DOMAIN_CTX};

    #[test]
    fn a_bad_seal_fails_closed_without_a_verifier_error() {
        let (public_key, private_key) = match gen_keypair() {
            Ok(pair) => pair,
            Err(_) => unreachable!("test keygen must succeed"),
        };
        let message = DOMAIN_CTX.to_vec();
        let signature = match sign_hybrid(&private_key, &message) {
            Ok(signature) => signature,
            Err(_) => unreachable!("test sign must succeed"),
        };
        let good = HybridPqcVerifier::new(
            public_key.clone(),
            vec![HybridSeal { message: message.clone(), signature: signature.clone() }],
        );
        let good_report = match good.verify_all() {
            Ok(report) => report,
            Err(_) => unreachable!("verifier must return a report"),
        };
        assert_eq!(good_report.verified, 1);
        assert_eq!(good_report.failed, 0);

        let mut broken = message.clone();
        broken.push(b'x');
        let bad = HybridPqcVerifier::new(
            public_key,
            vec![HybridSeal { message: broken, signature }],
        );
        let bad_report = match bad.verify_all() {
            Ok(report) => report,
            Err(_) => unreachable!("a bad seal is a report, not a verifier crash"),
        };
        assert_eq!(bad_report.verified, 0);
        assert!(bad_report.failed >= 1);
    }

    #[test]
    fn a_sha256_digest_does_not_verify_under_another_digest() {
        use crate::crypto::{sign_sha256_hybrid, verify_sha256_hybrid};
        let (public_key, private_key) = match gen_keypair() {
            Ok(pair) => pair,
            Err(_) => unreachable!("test keygen must succeed"),
        };
        let digest = "ab".repeat(32);
        let signature = match sign_sha256_hybrid(&private_key, &digest) {
            Ok(signature) => signature,
            Err(_) => unreachable!("digest sign must succeed"),
        };
        assert!(verify_sha256_hybrid(&public_key, &digest, &signature).is_ok());
        let other = "ac".repeat(32);
        assert!(verify_sha256_hybrid(&public_key, &other, &signature).is_err());
    }
}
