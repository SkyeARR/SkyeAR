//! Landlock ABI probe.
//!
//! `adapter-integrity` forbids `unsafe`. The version probe is one `syscall`
//! with a null attribute pointer, which this crate isolates.
//!
//! Posture: The only unsafe syscall for the Landlock version probe. adapter-integrity forbids unsafe and calls this crate. A probe is not confinement and not a send.

#![allow(unsafe_code)]

/// Why [`probe`] could not read a Landlock ABI version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeError {
    /// `landlock_create_ruleset` returned `ENOSYS`. The kernel was built
    /// without `CONFIG_SECURITY_LANDLOCK`.
    NotBuilt,
    /// `EOPNOTSUPP`. Landlock is compiled in and disabled.
    NotEnabled,
    /// Any other errno. Callers must fail closed.
    Other(i32),
}

/// Returns the kernel's Landlock ABI version, or why the probe failed.
///
/// A successful return is at least 1. This does not restrict the process.
pub fn probe() -> Result<u32, ProbeError> {
    #[cfg(not(target_os = "linux"))]
    {
        return Err(ProbeError::NotBuilt);
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: LANDLOCK_CREATE_RULESET_VERSION (flags = 1) does not read
        // the attribute pointer. Size 0 and a null pointer are the documented
        // probe. The return value is an ABI integer or -1 with errno set.
        let rc = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, 0, 0, 1) };
        if rc > 0 {
            return Ok(rc as u32);
        }
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        Err(match err {
            e if e == libc::ENOSYS => ProbeError::NotBuilt,
            e if e == libc::EOPNOTSUPP => ProbeError::NotEnabled,
            other => ProbeError::Other(other),
        })
    }
}
