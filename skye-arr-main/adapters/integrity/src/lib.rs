//! Integrity adapter: hybrid signatures, the signed baseline, decoys, and Landlock confinement.
//!
//! The binary in `bins/integrity` is the only caller of confinement. This crate does not open a network socket.
//!
//! Posture: Exports sign_hybrid, verify_hybrid, sign_sha256_hybrid, and verify_sha256_hybrid. SHA-256 is not an authenticity check by itself. Domains must not depend on this crate.

#![forbid(unsafe_code)]

pub mod crypto;
pub mod pqc;
mod abi_registry;
mod harden;
mod scan;
#[cfg(target_os = "linux")]
mod seccomp_comp;
#[cfg(target_os = "linux")]
mod selftest;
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
pub use crypto::sign_sha256_hybrid;
pub use crypto::verify_sha256_hybrid;
pub use crypto::build_sign_message;
pub use crypto::encrypt_private;
pub use crypto::decrypt_private;
pub use crypto::load_public;
pub use pqc::HybridPqcVerifier;
pub use pqc::HybridSeal;
pub use harden::ConfinementRefusal;
pub use harden::confinement_exit_code;
pub use abi_registry::EX_LANE_KERNEL_MISMATCH;
pub use abi_registry::EX_SANDBOX_MISCONFIGURED;
pub use abi_registry::EX_SANDBOX_TOO_OLD;
pub use abi_registry::EX_SANDBOX_UNAVAILABLE;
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

/// Runs one Landlock matrix lane.
///
/// `deny` returns [`EX_SANDBOX_UNAVAILABLE`] when the kernel (or the ENOSYS
/// shim) has no Landlock. `enforce` and `degrade` return 0 only when
/// `restrict_self` and the canaries were proven. This never returns 0 just
/// because the build was quiet.
#[cfg(target_os = "linux")]
pub fn landlock_selftest(lane: &str) -> i32 {
    selftest::landlock_selftest(lane)
}

/// Non-Linux targets have no Landlock. The lane refuses instead of passing.
#[cfg(not(target_os = "linux"))]
pub fn landlock_selftest(_lane: &str) -> i32 {
    eprintln!("{}", abi_registry::ENOSYS_DIAGNOSTIC);
    EX_SANDBOX_UNAVAILABLE
}
