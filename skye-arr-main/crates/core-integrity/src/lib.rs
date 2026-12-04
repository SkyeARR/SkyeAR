//! Cryptographic digests and domain-separated commitment chains.

#![forbid(unsafe_code)]

pub mod sealed;
pub use sealed::{Seal, SealError, SealedChain, SealedOutput};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use subtle::ConstantTimeEq;

/// 32-byte cryptographic digest.
#[derive(Clone, Copy, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Digest32([u8; 32]);

impl Digest32 {
    /// All-zero digest used as a genesis commitment root.
    pub const ZERO: Self = Self([0_u8; 32]);

    /// Constructs a `Digest32` from raw bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the underlying 32-byte array.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl ConstantTimeEq for Digest32 {
    fn ct_eq(&self, other: &Self) -> subtle::Choice {
        self.0.ct_eq(&other.0)
    }
}

impl fmt::Debug for Digest32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest32({self})")
    }
}

impl fmt::Display for Digest32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Domain-separated, length-prefixed cryptographic hasher.
pub trait Hasher: Send + Sync + 'static {
    /// Computes a 32-byte digest over `domain` and `fields`.
    fn digest(&self, domain: &'static str, fields: &[&[u8]]) -> Digest32;
}

/// SHA-256 implementation of [`Hasher`] using domain separation and length-prefixed fields.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sha256Hasher;

impl Hasher for Sha256Hasher {
    fn digest(&self, domain: &'static str, fields: &[&[u8]]) -> Digest32 {
        let mut hasher = Sha256::new();
        let domain_bytes = domain.as_bytes();
        hasher.update((domain_bytes.len() as u64).to_le_bytes());
        hasher.update(domain_bytes);
        hasher.update((fields.len() as u64).to_le_bytes());
        for field in fields {
            hasher.update((field.len() as u64).to_le_bytes());
            hasher.update(field);
        }
        let result: [u8; 32] = hasher.finalize().into();
        Digest32::from_bytes(result)
    }
}

/// Sequential commitment chain linking canonical payloads to a running root digest.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CommitmentChain {
    root: Digest32,
}

impl CommitmentChain {
    /// Creates a new `CommitmentChain` starting from `initial_root`.
    pub const fn new(initial_root: Digest32) -> Self {
        Self { root: initial_root }
    }

    /// Returns the current commitment root.
    pub const fn root(&self) -> Digest32 {
        self.root
    }

    /// Appends a canonical payload under `domain` and updates the chain root.
  #[deprecated(
    since = "0.2.0",
    note = "Use `SealedChain::append` at output boundaries — see policies/post-quantum-mandate.md §3.1"
)]  
    pub fn append(
        &mut self,
        hasher: &dyn Hasher,
        domain: &'static str,
        canonical_payload: &[u8],
    ) -> Digest32 {
        let next = hasher.digest(domain, &[self.root.as_bytes(), canonical_payload]);
        self.root = next;
        next
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn domain_separation_and_length_prefixing_prevent_collisions() {
        let hasher = Sha256Hasher;
        let a = hasher.digest("dom.a", &[b"ab", b"c"]);
        let b = hasher.digest("dom.a", &[b"a", b"bc"]);
        let c = hasher.digest("dom.b", &[b"ab", b"c"]);
        assert_ne!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn commitment_chain_advances_root() {
        let hasher = Sha256Hasher;
        let mut chain = CommitmentChain::new(Digest32::ZERO);
        let r1 = chain.append(&hasher, "exec.v1", b"payload-1");
        let r2 = chain.append(&hasher, "exec.v1", b"payload-2");
        assert_ne!(r1, Digest32::ZERO);
        assert_ne!(r2, r1);
        assert_eq!(chain.root(), r2);
    }
}

impl Digest32 {
    /// All-zero digest, used as the initial commitment root.
    pub const ZERO: Self = Self([0u8; 32]);

    /// Construct a digest from raw bytes (useful in tests and adapters).
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}
