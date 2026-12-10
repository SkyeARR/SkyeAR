//! Integrity adapter: hybrid signatures, the signed baseline, decoys, and Landlock confinement.
//!
//! The binary in `bins/integrity` is the only caller of confinement. This crate does not open a network socket.

#![forbid(unsafe_code)]

pub mod crypto;
mod harden;
mod scan;
pub mod lifecycle;
pub mod trap;
pub mod watchdog;

pub(crate) use watchdog::Severity;

pub use crypto::ALGO_ID;
pub use crypto::BASELINE_VERSION;
pub use crypto::DOMAIN_CTX;
pub use crypto::PublicBundle;
pub use crypto::PrivateBundle;
pub use crypto::EncryptedPrivateBundle;
pub use crypto::Argon2Params;
pub use crypto::HybridSignature;
pub use crypto::gen_keypair;
pub use crypto::compute_key_id;
pub use crypto::sign_hybrid;
pub use crypto::verify_hybrid;
pub use crypto::build_sign_message;
pub use crypto::encrypt_private;
pub use crypto::decrypt_private;
pub use crypto::load_public;
pub use lifecycle::LockGuard;
pub use lifecycle::acquire_singleton;
pub use lifecycle::install_signal_handler;
pub use lifecycle::install_panic_hook;
pub use trap::TRAP_DIR;
pub use trap::CANARIES;
pub use trap::install;
pub use trap::is_trap;
pub use watchdog::FileEntry;
pub use watchdog::Watchdog;
