//! Post-quantum cryptography for SkyeAR.
//!
//! Binding policy: `policies/post-quantum-mandate.md`.
//! Mathematics:    `docs/post-quantum-mathematics.md`.
//!
//! - **ML-DSA** (FIPS 204) signs provenance roots.
//! - **ML-KEM** (FIPS 203) establishes compartment channel keys.
//!
//! This crate wraps the `pqcrypto` reference implementations (PQClean C,
//! audited). Do not add a software fallback — the mandate is fail-closed.
//!
//! ## Why this crate does not import `core-pq` from `core-integrity`
//!
//! It's the other way around: `core-integrity` defines the `Seal` trait and
//! this crate implements it. That keeps the graph acyclic:
//!
//! ```text
//! core-pq ──► core-integrity
//! core-channel ──► core-pq
//! dashboard ──► core-pq, core-integrity
//! ```

#![forbid(unsafe_code)]

use core_integrity::{CommitmentChain, Digest32, Hasher, Seal, SealedOutput};
use pqcrypto_mldsa::mldsa65;
use pqcrypto_mlkem::mlkem768;
use pqcrypto_traits::kem::{
    Ciphertext as _, PublicKey as KemPublicKey, SecretKey as KemSecretKey,
    SharedSecret as _,
};
use pqcrypto_traits::sign::{
    DetachedSignature as _, PublicKey as SignPublicKey, SecretKey as SignSecretKey,
};
use thiserror::Error;

/// Recommended parameter set for the current phase of the mandate.
///
/// Phase 0 (immediate): ML-DSA-65 / ML-KEM-768.
/// Phase 1 (30 days):   ML-DSA-87 for policy documents and Safety Authority.
/// Phase 2 (90 days):   ML-KEM-1024 for all compartments.
pub const PARAM_SET: &str = "ML-DSA-65 / ML-KEM-768";

#[derive(Debug, Error)]
pub enum PqError {
    #[error("signature verification failed")]
    VerificationFailed,
    #[error("key encapsulation failed")]
    KeyExchangeFailed,
    #[error("malformed key or signature material")]
    Malformed,
    #[error("serialization failed: {0}")]
    Serialization(String),
}

impl PqError {
    fn from_display<E: std::fmt::Display>(e: E) -> Self {
        PqError::Serialization(e.to_string())
    }
}

// ── ML-DSA (signing) ─────────────────────────────────────────────────────────

/// ML-DSA signing keypair.
pub struct SigningKeypair {
    pk: mldsa65::PublicKey,
    sk: mldsa65::SecretKey,
}

impl SigningKeypair {
    /// Generate a fresh keypair.
    ///
    /// In production, call this inside an HSM or secure enclave for
    /// ML-DSA-87 keys (mandate §3.3). Software generation is acceptable for
    /// ML-DSA-65 dev/test keys.
    pub fn generate() -> Self {
        let (pk, sk) = mldsa65::keypair();
        Self { pk, sk }
    }

    /// Public key bytes (safe to publish).
    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.pk.as_bytes().to_vec()
    }

    /// Sign an arbitrary message with this keypair.
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        mldsa65::detached_sign(message, &self.sk).as_bytes().to_vec()
    }
}

/// Verify an ML-DSA signature.
pub fn verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> Result<(), PqError> {
    let pk = mldsa65::PublicKey::from_bytes(public_key).map_err(|_| PqError::Malformed)?;
    let sig =
        mldsa65::DetachedSignature::from_bytes(signature).map_err(|_| PqError::Malformed)?;
    mldsa65::verify_detached_signature(&sig, message, &pk)
        .map_err(|_| PqError::VerificationFailed)
}

/// A provenance root sealed with an ML-DSA signature.
#[derive(Debug, Clone)]
pub struct SignedProvenance {
    pub root: Digest32,
    pub public_key: Vec<u8>,
    pub signature: Vec<u8>,
}

impl SignedProvenance {
    /// Re-seal an existing (unsigned) chain root with `keypair`.
    ///
    /// This is a **migration** helper: use it to upgrade a legacy
    /// SHA-256-only chain to a signed one. At new output boundaries, prefer
    /// `SignedChain::append_signed` — it seals the per-append root.
    pub fn seal(chain: &CommitmentChain, keypair: &SigningKeypair) -> Self {
        let root = chain.root();
        // `Digest32::as_bytes()` returns `&[u8]` (confirmed by
        // `CommitmentChain::append`, which passes it as `&[&[u8]]` to the
        // hasher).
        let signature = keypair.sign(root.as_bytes());
        Self {
            root,
            public_key: keypair.public_key_bytes(),
            signature,
        }
    }

    /// Verify the seal. Callers MUST treat `Err` as fail-closed.
    pub fn verify(&self) -> Result<(), PqError> {
        verify(&self.public_key, self.root.as_bytes(), &self.signature)
    }
}

// ── Bridge into `core-integrity::Seal` ──────────────────────────────────────

impl Seal for SigningKeypair {
    type Error = PqError;

    fn public_key_bytes(&self) -> Vec<u8> {
        // Fully-qualified so the compiler picks the inherent impl, not this
        // trait method (avoids any recursion ambiguity).
        SigningKeypair::public_key_bytes(self)
    }

    fn sign_root(&self, root: &Digest32) -> Result<Vec<u8>, PqError> {
        Ok(self.sign(root.as_bytes()))
    }

    fn verify_root(&self, root: &Digest32, signature: &[u8]) -> Result<(), PqError> {
        verify(
            &SigningKeypair::public_key_bytes(self),
            root.as_bytes(),
            signature,
        )
    }
}

/// Convenience alias: a `SealedChain` whose signer is ML-DSA-65.
pub type SignedChain = core_integrity::SealedChain<SigningKeypair>;

impl From<SealedOutput> for SignedProvenance {
    fn from(o: SealedOutput) -> Self {
        Self {
            root: o.root,
            public_key: o.public_key,
            signature: o.signature,
        }
    }
}

/// Extension trait so `SignedChain::append_signed(...)` returns a
/// `SignedProvenance` directly, not a `SealedOutput`.
pub trait SealedChainExt {
    fn append_signed(
        &mut self,
        hasher: &dyn Hasher,
        domain: &'static str,
        payload: &[u8],
    ) -> Result<SignedProvenance, PqError>;
}

impl SealedChainExt for SignedChain {
    fn append_signed(
        &mut self,
        hasher: &dyn Hasher,
        domain: &'static str,
        payload: &[u8],
    ) -> Result<SignedProvenance, PqError> {
        Ok(self.append(hasher, domain, payload)?.into())
    }
}

// ── ML-KEM (key establishment) ──────────────────────────────────────────────

/// ML-KEM keypair used to bootstrap a compartment channel.
pub struct ChannelKeypair {
    pk: mlkem768::PublicKey,
    sk: mlkem768::SecretKey,
}

impl ChannelKeypair {
    pub fn generate() -> Self {
        let (pk, sk) = mlkem768::keypair();
        Self { pk, sk }
    }

    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.pk.as_bytes().to_vec()
    }

    /// Responder side: recover the shared secret from the initiator's ciphertext.
    pub fn decapsulate(&self, ciphertext: &[u8]) -> Result<[u8; 32], PqError> {
        let ct = mlkem768::Ciphertext::from_bytes(ciphertext)
            .map_err(|_| PqError::Malformed)?;
        let ss = mlkem768::decapsulate(&ct, &self.sk);
        let mut out = [0u8; 32];
        out.copy_from_slice(ss.as_bytes());
        Ok(out)
    }
}

/// Initiator side: encapsulate a fresh session key against `public_key`.
///
/// Returns `(ciphertext, shared_secret)`. The ciphertext is sent to the
/// responder; both sides end up with the same 32-byte shared secret.
pub fn encapsulate(public_key: &[u8]) -> Result<(Vec<u8>, [u8; 32]), PqError> {
    let pk = mlkem768::PublicKey::from_bytes(public_key).map_err(|_| PqError::Malformed)?;
    let (ss, ct) = mlkem768::encapsulate(&pk);
    let mut out = [0u8; 32];
    out.copy_from_slice(ss.as_bytes());
    Ok((ct.as_bytes().to_vec(), out))
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use core_integrity::Sha256Hasher;

    #[test]
    fn sign_and_verify_roundtrip() {
        let kp = SigningKeypair::generate();
        let msg = b"provenance root";
        let sig = kp.sign(msg);
        verify(&kp.public_key_bytes(), msg, &sig).unwrap();
    }

    #[test]
    fn tampered_signature_fails() {
        let kp = SigningKeypair::generate();
        let msg = b"provenance root";
        let mut sig = kp.sign(msg);
        sig[0] ^= 0xFF;
        assert!(verify(&kp.public_key_bytes(), msg, &sig).is_err());
    }

    #[test]
    fn kem_roundtrip() {
        let kp = ChannelKeypair::generate();
        let (ct, ss1) = encapsulate(&kp.public_key_bytes()).unwrap();
        let ss2 = kp.decapsulate(&ct).unwrap();
        assert_eq!(ss1, ss2);
    }

    #[test]
    fn signed_chain_verifies_all() {
        let kp = SigningKeypair::generate();
        let mut chain = SignedChain::new(kp);
        let hasher = Sha256Hasher;
        let p1 = chain
            .append_signed(&hasher, "test.domain", b"payload-1")
            .unwrap();
        let p2 = chain
            .append_signed(&hasher, "test.domain", b"payload-2")
            .unwrap();
        p1.verify().unwrap();
        p2.verify().unwrap();
        chain.verify_all().unwrap();
        assert_eq!(chain.outputs().len(), 2);
    }

    #[test]
    fn signed_chain_detects_tampering() {
        let kp = SigningKeypair::generate();
        let mut chain = SignedChain::new(kp);
        let hasher = Sha256Hasher;
        chain
            .append_signed(&hasher, "test.domain", b"payload")
            .unwrap();
        chain.tamper_for_test(0, 0);
        assert!(chain.verify_all().is_err());
    }
    }
