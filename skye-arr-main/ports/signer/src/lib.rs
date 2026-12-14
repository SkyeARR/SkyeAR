//! Signer port. The desk names this contract `port_signer`.
//!
//! Domains and binaries depend on this trait. Key bytes, files, and hardware
//! live in an adapter. This crate has no cryptography and no I/O.

#![forbid(unsafe_code)]

use std::fmt;

/// Why a signer refused to load, sign, rotate, or destroy a key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignerError {
    /// The request was rejected before any secret was used.
    Refused(&'static str),
    /// The in-memory key is locked or the lock was poisoned.
    Locked,
    /// The key was destroyed. Further use must fail.
    Destroyed,
    /// Sealing, unsealing, or the key file failed. The string is an
    /// operator diagnostic and must not contain key material.
    Seal(String),
}

impl fmt::Display for SignerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => write!(f, "refused: {reason}"),
            Self::Locked => f.write_str("signer lock poisoned"),
            Self::Destroyed => f.write_str("signer destroyed"),
            Self::Seal(reason) => write!(f, "seal: {reason}"),
        }
    }
}

impl std::error::Error for SignerError {}

/// Lifecycle of one signing key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyPhase {
    /// The secret is loaded and may sign.
    Active,
    /// The secret has been zeroized. The public key may still verify old signatures.
    Retired,
    /// The secret and the sealed file are gone.
    Destroyed,
}

/// Public description of a key. No secret bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyRecord {
    /// Stable id derived from the public key.
    pub key_id: String,
    /// Lifecycle phase after the operation that produced this record.
    pub phase: KeyPhase,
    /// Raw public key bytes.
    pub public_key: Vec<u8>,
}

/// The signer port (`port_signer`).
///
/// Implementations store and rotate secrets. Callers only see signatures and
/// public key records. `sign` must refuse an empty domain or an empty message.
pub trait PortSigner: Send + Sync {
    /// Id of the active key.
    fn key_id(&self) -> Result<String, SignerError>;

    /// Phase of the active key.
    fn phase(&self) -> Result<KeyPhase, SignerError>;

    /// Public key of the active key.
    fn public_key(&self) -> Result<Vec<u8>, SignerError>;

    /// Sign `message` under `domain`. The implementation binds the domain so a
    /// signature from one domain does not verify in another.
    fn sign(&self, domain: &[u8], message: &[u8]) -> Result<Vec<u8>, SignerError>;

    /// Generate a new active key, seal it, and zeroize the previous secret.
    fn rotate(&self, passphrase: &str) -> Result<KeyRecord, SignerError>;

    /// Zeroize the secret and erase the sealed file.
    fn destroy(&self) -> Result<(), SignerError>;
}
