//! ML-KEM-backed compartment session keys.
//!
//! Enforces `policies/zero-trust-compartments.md`: every cross-compartment
//! channel establishes a fresh ML-KEM session key before any data flows.

#![forbid(unsafe_code)]

use core_pq::{ChannelKeypair, PqError};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Ephemeral session key. Zeroised on drop.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SessionKey([u8; 32]);

impl SessionKey {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Initiator side: encapsulate against the peer's ML-KEM public key.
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
