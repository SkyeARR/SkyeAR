//! Compiler-enforced sealing at output boundaries.
//!
//! Binding policy: `policies/post-quantum-mandate.md` §3.1.
//!
//! `SealedChain<S: Seal>` is the **only** way to append at an output
//! boundary. The raw `CommitmentChain::append` is `#[deprecated]`; the CI
//! gate in `.github/workflows/pqc.yml` rejects any raw call inside `bins/`.
//!
//! ## Dependency discipline
//!
//! This module defines the `Seal` **trait** (the abstract signer) and does
//! **not** import `core-pq`. `core-pq` implements `Seal` for its ML-DSA
//! keypair. That keeps the dependency graph acyclic:
//!
//! ```text
//! core-pq ──► core-integrity
//! ```
//!
//! ## API assumptions
//!
//! This module expects the following from `core-integrity::lib`:
//! - `CommitmentChain::new(Digest32)` constructor
//! - `CommitmentChain::append(&self, &dyn Hasher, &str, &[u8]) -> Digest32`
//! - `CommitmentChain::root(&self) -> Digest32`
//! - `Digest32::ZERO` and `Digest32: AsRef<[u8]>`
//!
//! If your `append` is `&mut self` instead of `&self`, no change is needed
//! here — `&mut self.inner` coerces to `&self` automatically.

#![forbid(unsafe_code)]

use crate::{CommitmentChain, Digest32, Hasher};
use thiserror::Error;

/// Error returned by a `Seal` implementation.
#[derive(Debug, Error)]
pub enum SealError {
    /// The backing signer failed to produce a signature.
    #[error("seal signing failed: {0}")]
    Signing(String),
    /// The signature did not verify against the supplied root.
    #[error("seal verification failed: {0}")]
    Verification(String),
    /// The seal backend is unavailable (HSM offline, key revoked, …).
    #[error("seal backend unavailable")]
    Unavailable,
}

/// Pluggable signature backend.
///
/// `core-pq::SigningKeypair` implements this trait with ML-DSA-65.
/// `core-integrity` provides no implementation, so there is no dependency
/// on `core-pq` and therefore no cycle.
pub trait Seal: Send + Sync {
    /// Backend-specific error type. Must be a proper `Error` so callers can
    /// propagate it via `?`.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Public key bytes for this signer (ML-DSA public key in `core-pq`).
    fn public_key_bytes(&self) -> Vec<u8>;

    /// Sign a provenance root.
    fn sign_root(&self, root: &Digest32) -> Result<Vec<u8>, Self::Error>;

    /// Verify a signature over a provenance root.
    ///
    /// Callers MUST treat `Err` as fail-closed.
    fn verify_root(&self, root: &Digest32, signature: &[u8]) -> Result<(), Self::Error>;
}

/// Output of `SealedChain::append`.
///
/// Field-identical to `core_pq::SignedProvenance`. `core-pq` adds
/// `impl From<SealedOutput> for SignedProvenance` so the conversion is free
/// and `chain.append(...)?.into()` yields the boundary type directly.
#[derive(Debug, Clone)]
pub struct SealedOutput {
    /// Provenance root at the moment of sealing.
    pub root: Digest32,
    /// Public key that produced `signature`.
    pub public_key: Vec<u8>,
    /// Signature over `root` produced by the signer.
    pub signature: Vec<u8>,
}

/// A `CommitmentChain` that **cannot be appended to without signing**.
///
/// Use this in `bins/*` and in any `domains/*` code that emits a journal
/// record, execution plan, policy document, or audit result.
pub struct SealedChain<S: Seal> {
    inner: CommitmentChain,
    signer: S,
    outputs: Vec<SealedOutput>,
}

impl<S: Seal> SealedChain<S> {
    /// Create a new sealed chain with a fresh commitment chain and the
    /// supplied signer.
    pub fn new(signer: S) -> Self {
        Self {
            inner: CommitmentChain::new(Digest32::ZERO),
            signer,
            outputs: Vec::new(),
        }
    }

    /// Append and sign. Returns the `SealedOutput` (root + public key + signature).
    ///
    /// Callers that want a `SignedProvenance` should `.into()` the result:
    ///
    /// ```ignore
    /// let proof: core_pq::SignedProvenance =
    ///     chain.append(&hasher, "domain", payload)?.into();
    /// ```
    pub fn append(
        &mut self,
        hasher: &dyn Hasher,
        domain: &'static str,
        payload: &[u8],
    ) -> Result<SealedOutput, S::Error> {
        let root = self.inner.append(hasher, domain, payload);
        let signature = self.signer.sign_root(&root)?;
        let output = SealedOutput {
            root,
            public_key: self.signer.public_key_bytes(),
            signature,
        };
        self.outputs.push(output.clone());
        Ok(output)
    }

    /// Verify every output produced so far.
    ///
    /// **Fail-closed:** callers MUST treat `Err` as a hard stop. There is
    /// no degraded mode — see `policies/post-quantum-mandate.md` §3.1.
    pub fn verify_all(&self) -> Result<(), S::Error> {
        for out in &self.outputs {
            self.signer.verify_root(&out.root, &out.signature)?;
        }
        Ok(())
    }

    /// Borrow the inner `CommitmentChain` (read-only).
    pub fn chain(&self) -> &CommitmentChain {
        &self.inner
    }

    /// Borrow all sealed outputs produced so far.
    pub fn outputs(&self) -> &[SealedOutput] {
        &self.outputs
    }

    /// Borrow the signer.
    pub fn signer(&self) -> &S {
        &self.signer
    }

    /// Test-only hook: flip a byte in the signature of a sealed output so
    /// downstream tests can prove the chain rejects tampering.
    ///
    /// Gated behind `#[cfg(any(test, feature = "test-hooks"))]` so it can be
    /// enabled by integration tests via a `test-hooks` feature.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn tamper_for_test(&mut self, index: usize, byte: usize) {
        if let Some(out) = self.outputs.get_mut(index) {
            if byte < out.signature.len() {
                out.signature[byte] ^= 0xFF;
            }
        }
    }
}

// ── Tests (mock signer, no core-pq dependency) ───────────────────────────────

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A trivial XOR "signer" — proves the chain wiring, not cryptography.
    struct MockSigner {
        key: u8,
    }

    impl Seal for MockSigner {
        type Error = SealError;

        fn public_key_bytes(&self) -> Vec<u8> {
            vec![self.key]
        }

        fn sign_root(&self, root: &Digest32) -> Result<Vec<u8>, Self::Error> {
            Ok(root.as_ref().iter().map(|b| b ^ self.key).collect())
        }

        fn verify_root(&self, root: &Digest32, signature: &[u8]) -> Result<(), Self::Error> {
            let expected: Vec<u8> = root.as_ref().iter().map(|b| b ^ self.key).collect();
            if signature == expected.as_slice() {
                Ok(())
            } else {
                Err(SealError::Verification("mismatch".into()))
            }
        }
    }

    struct NullHasher;

    impl Hasher for NullHasher {
        fn hash(&self, _domain: &str, payload: &[u8]) -> Digest32 {
            let mut bytes = [0u8; 32];
            for (i, b) in payload.iter().enumerate().take(32) {
                bytes[i] = *b;
            }
            Digest32::from_bytes(bytes)
        }
    }

    #[test]
    fn sealed_append_verifies() {
        let mut chain = SealedChain::new(MockSigner { key: 0x42 });
        let out = chain.append(&NullHasher, "test.domain", b"payload").unwrap();
        assert_eq!(out.signature.len(), 32);
        chain.verify_all().unwrap();
    }

    #[test]
    fn tampered_output_fails_verification() {
        let mut chain = SealedChain::new(MockSigner { key: 0x42 });
        chain.append(&NullHasher, "test.domain", b"payload").unwrap();
        chain.tamper_for_test(0, 0);
        assert!(chain.verify_all().is_err());
    }
      }
