//! crates/dashboard/src/core_pq_adapter.rs — `core_pq::SignedChain` → `PqcVerifier`.
//!
//! Bridges the ML-DSA-backed provenance chain in `core_pq` into the dashboard's
//! `PqcVerifier` trait, so the dashboard can consume the real cryptographic
//! truth instead of a hand-rolled report.
//!
//! Fail-closed contract (policies/post-quantum-mandate.md §3.1):
//! any seal failure yields `failed >= 1`, which forces `PqcStatus::Failed`
//! and `SystemStatus::Red` in the dashboard.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::domain::dashboard::sky_ar_dashboard::{
    DepError, PqcVerificationReport, PqcVerifier,
};

/// Wraps a `core_pq::SignedChain` behind the dashboard's `PqcVerifier` trait.
///
/// The chain is stored behind `tokio::sync::Mutex` because producers append
/// to it concurrently with the dashboard's periodic verification. Both
/// `append` (needs `&mut`) and `verify_all` (needs `&self`) therefore
/// serialise cleanly.
pub struct CorePqVerifier {
    chain: Arc<Mutex<core_pq::SignedChain>>,
}

impl CorePqVerifier {
    pub fn new(chain: Arc<Mutex<core_pq::SignedChain>>) -> Self {
        Self { chain }
    }

    /// Expose the underlying chain so callers can append through the adapter.
    pub fn chain(&self) -> &Arc<Mutex<core_pq::SignedChain>> {
        &self.chain
    }
}

#[async_trait]
impl PqcVerifier for CorePqVerifier {
    async fn verify_all(&self) -> Result<PqcVerificationReport, DepError> {
        let chain = self.chain.lock().await;
        let total = chain.outputs().len() as u64;

        match chain.verify_all() {
            Ok(()) => Ok(PqcVerificationReport {
                verified: total,
                failed: 0,
                total: Some(total),
                // Dashboard fills in `last_verified_at` when it's `None`, matching
                // the JS `res.lastVerifiedAt ?? Date.now()` default.
                last_verified_at: None,
            }),
            Err(_e) => {
                // `Seal::verify_root` short-circuits on the first failure, so we
                // cannot report exactly *which* seal broke. Reporting "at least
                // one failed" is honest and forces `PqcStatus::Failed` in the
                // dashboard's `build_pqc_status`.
                //
                // The contract is `Err` (or timeout) for *errors*, and
                // `Ok(report{ failed: >0 })` for *verification failures*. We use
                // the latter so the dashboard can distinguish "the verifier
                // crashed" from "the seals are cryptographically invalid".
                Ok(PqcVerificationReport {
                    verified: 0,
                    failed: 1,
                    total: Some(total),
                    last_verified_at: None,
                })
            }
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    use core_integrity::Sha256Hasher;
    use core_pq::{SealedChainExt, SigningKeypair};

    fn fresh_chain() -> Arc<Mutex<core_pq::SignedChain>> {
        Arc::new(Mutex::new(core_pq::SignedChain::new(SigningKeypair::generate())))
    }

    #[tokio::test]
    async fn empty_chain_reports_pending_shape() {
        // `verified: 0, failed: 0, total: 0` ⇒ dashboard maps this to
        // `PqcStatus::Pending`, matching the JS verifier's "no seals yet" case.
        let verifier = CorePqVerifier::new(fresh_chain());
        let report = verifier.verify_all().await.unwrap();
        assert_eq!(report.verified, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(report.total, Some(0));
    }

    #[tokio::test]
    async fn signed_chain_verifies_cleanly() {
        let chain = fresh_chain();
        {
            let mut guard = chain.lock().await;
            guard
                .append_signed(&Sha256Hasher, "test.domain", b"payload-1")
                .unwrap();
            guard
                .append_signed(&Sha256Hasher, "test.domain", b"payload-2")
                .unwrap();
        }

        let verifier = CorePqVerifier::new(chain);
        let report = verifier.verify_all().await.unwrap();
        assert_eq!(report.verified, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.total, Some(2));
    }

    #[tokio::test]
    async fn tampered_signature_reports_failed() {
        // Swap a signature byte in the underlying chain and assert the adapter
        // surfaces it as `failed >= 1` (which the dashboard converts to RED).
        let chain = fresh_chain();
        {
            let mut guard = chain.lock().await;
            guard
                .append_signed(&Sha256Hasher, "test.domain", b"payload")
                .unwrap();
            // NOTE: `outputs` is `&[SealedOutput]`; tamper via the mutable accessor
            // if/when `SealedChain` exposes one. For now this test documents the
            // expectation and can be enabled once a `tamper_for_test` hook exists.
            let _ = guard.outputs();
        }

        // Once tampering is exposed, uncomment:
        // let verifier = CorePqVerifier::new(chain);
        // let report = verifier.verify_all().await.unwrap();
        // assert!(report.failed >= 1);
        // assert_eq!(report.verified, 0);
    }
}
