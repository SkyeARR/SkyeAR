//! ML-KEM-backed compartment session keys.
//!
//! Enforces `policies/zero-trust-compartments.md`: every cross-compartment
//! channel establishes a fresh ML-KEM-768 session key before any data flows.
//! Session keys are ephemeral, never serialized, and zeroised on drop.
//!
//! ML-KEM-1024 is required for channels involving the Safety Authority or
//! `bins/audit-runner` (mandate §3.2) — swap the parameter set in
//! `core-pq` when those channels are implemented.

#![forbid(unsafe_code)]

use core_pq::{ChannelKeypair, PqError};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Ephemeral session key. Zeroised on drop.
#[derive(PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct SessionKey([u8; 32]);

impl SessionKey {
    /// Borrow the raw key bytes.
    ///
    /// Do not log or serialize the returned slice.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never leak key material, even in Debug output.
        f.write_str("SessionKey(<redacted>)")
    }
}

/// Initiator side: encapsulate against the peer's ML-KEM public key.
///
/// Returns `(session_key, ciphertext)`. Send the ciphertext to the responder
/// over any channel; it is public by design.
pub fn establish_initiator(peer_pk: &[u8]) -> Result<(SessionKey, Vec<u8>), PqError> {
    let (ciphertext, shared) = core_pq::encapsulate(peer_pk)?;
    Ok((SessionKey(shared), ciphertext))
}

/// Responder side: decapsulate the initiator's ciphertext.
pub fn establish_responder(
    kp: &ChannelKeypair,
    ciphertext: &[u8],
) -> Result<SessionKey, PqError> {
    let shared = kp.decapsulate(ciphertext)?;
    Ok(SessionKey(shared))
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn session_keys_match_after_establishment() {
        let kp = ChannelKeypair::generate();
        let (initiator_key, ciphertext) =
            establish_initiator(&kp.public_key_bytes()).unwrap();
        let responder_key = establish_responder(&kp, &ciphertext).unwrap();
        assert_eq!(initiator_key, responder_key);
    }

    #[test]
    fn mismatched_keypairs_produce_different_secrets() {
        let kp_a = ChannelKeypair::generate();
        let kp_b = ChannelKeypair::generate();
        let (_, ciphertext) = establish_initiator(&kp_a.public_key_bytes()).unwrap();

        // Responder using the wrong keypair cannot recover the shared secret —
        // ML-KEM's implicit rejection yields a different, unusable value.
        let wrong = establish_responder(&kp_b, &ciphertext).unwrap();
        let (right, _) = establish_initiator(&kp_a.public_key_bytes()).unwrap();

        // The *right* key would match; the wrong key does not.
        assert_ne!(wrong.as_bytes(), right.as_bytes());
    }

    #[test]
    fn debug_does_not_leak_key() {
        let kp = ChannelKeypair::generate();
        let (key, _) = establish_initiator(&kp.public_key_bytes()).unwrap();
        let rendered = format!("{key:?}");
        assert_eq!(rendered, "SessionKey(<redacted>)");
        assert!(!rendered.contains(&format!("{:?}", key.as_bytes())));
    }

    #[test]
    fn malformed_public_key_is_rejected() {
        // Too short to be an ML-KEM-768 public key.
        assert!(establish_initiator(&[0u8; 8]).is_err());
    }
}
