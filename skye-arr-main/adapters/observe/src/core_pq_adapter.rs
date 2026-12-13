//! Historical `core_pq` bridge, kept in this file on purpose.
//!
//! Lineage change, stated here and in `docs/posture-triage.md`: this module
//! used to wrap `core_pq::SignedChain` and the domain dashboard's async
//! verifier. That crate is not in the workspace, and an adapter may not
//! import a domain. Both of those bindings are gone.
//!
//! What did not change is the contract from `policies/post-quantum-mandate`:
//! an empty seal set is pending (`verified == 0`, `failed == 0`), a bad seal
//! is `failed >= 1` with `Ok`, and only a verifier that cannot run is `Err`.
//! The signatures are the existing Ed25519 + ML-DSA-65 pair from
//! `adapter-integrity`. This is not a second algorithm and not an operator
//! baseline. An operator baseline is still the watchdog's dual-signed tree.
//!
//! Posture: lineage runs check as a self-test. A tampered seal increments failed and stays Ok. Empty seals are pending, not a failure. This is not an operator baseline and it does not send.

#![forbid(unsafe_code)]

use adapter_integrity::{HybridPqcVerifier, HybridSeal, PublicBundle};
use port_safety::{PqcReport, PqcVerifier};

/// Verifies a fixed set of hybrid seals.
///
/// The historical name is `CorePqVerifier`. The implementation is
/// [`HybridPqcVerifier`].
pub struct CorePqVerifier {
    inner: HybridPqcVerifier,
}

impl CorePqVerifier {
    /// `seals` empty is pending, not a failure and not a verification.
    pub fn new(public_key: PublicBundle, seals: Vec<HybridSeal>) -> Self {
        Self { inner: HybridPqcVerifier::new(public_key, seals) }
    }

    /// Inherent check so a composition root can call this without importing the port trait.
    pub fn check(&self) -> Result<PqcReport, &'static str> {
        self.inner.verify_all()
    }
}

impl PqcVerifier for CorePqVerifier {
    fn verify_all(&self) -> Result<PqcReport, &'static str> {
        self.check()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adapter_integrity::{gen_keypair, sign_hybrid, DOMAIN_CTX};
    use port_safety::PqcVerifier;

    fn key() -> (adapter_integrity::PublicBundle, adapter_integrity::PrivateBundle) {
        match gen_keypair() {
            Ok(pair) => pair,
            Err(_) => unreachable!("test keygen must succeed"),
        }
    }

    #[test]
    fn empty_chain_is_pending_not_a_failure() {
        let (public, _private) = key();
        let verifier = CorePqVerifier::new(public, Vec::new());
        let report = match verifier.verify_all() {
            Ok(report) => report,
            Err(_) => unreachable!("an empty set must return a report"),
        };
        assert_eq!(report.verified, 0);
        assert_eq!(report.failed, 0);
    }

    #[test]
    fn a_hybrid_seal_verifies_and_a_tampered_one_fails_closed() {
        let (public, private) = key();
        let mut message = DOMAIN_CTX.to_vec();
        message.extend_from_slice(b"\ncore-pq-adapter/v1\n");
        let signature = match sign_hybrid(&private, &message) {
            Ok(signature) => signature,
            Err(_) => unreachable!("test sign must succeed"),
        };
        let good = CorePqVerifier::new(
            public.clone(),
            vec![HybridSeal { message: message.clone(), signature: signature.clone() }],
        );
        let good_report = match good.verify_all() {
            Ok(report) => report,
            Err(_) => unreachable!("verifier must return a report"),
        };
        assert_eq!(good_report.verified, 1);
        assert_eq!(good_report.failed, 0);

        message.push(b'x');
        let bad = CorePqVerifier::new(public, vec![HybridSeal { message, signature }]);
        let bad_report = match bad.verify_all() {
            Ok(report) => report,
            Err(_) => unreachable!("a bad seal is a report, not a verifier crash"),
        };
        assert_eq!(bad_report.verified, 0);
        assert!(bad_report.failed >= 1);
    }
}
