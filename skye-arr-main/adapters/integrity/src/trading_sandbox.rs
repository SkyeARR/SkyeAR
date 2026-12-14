//! Landlock domain for the `skye` trading path.
//!
//! The watchdog lanes stay on `check` and `watch`. This ruleset is the same
//! floor (ABI v6, filesystem through `IoctlDev`, TCP bind and connect, signal
//! and abstract-unix scopes) with two grants the desk needs: read on the
//! config root, and write on the journal directory. TCP connect is granted
//! only for the ports the caller lists. An empty list means connect is
//! handled and not granted, which is the dry-run posture.
//!
//! A kernel that cannot enforce the ruleset returns an error. Callers must
//! not continue the trading path after that error.

use std::path::Path;

use crate::abi_registry::{EX_SANDBOX_MISCONFIGURED, EX_SANDBOX_TOO_OLD, EX_SANDBOX_UNAVAILABLE};
use crate::harden::{ConfinementRefusal, assert_only_thread};

/// Directories and connect ports for one trading process.
#[derive(Clone, Debug)]
pub struct TradingPaths<'a> {
    /// Read-only tree. Execute and mkdir are not granted.
    pub read_dir: &'a Path,
    /// Journal directory. Regular-file writes are granted here only.
    pub journal_dir: &'a Path,
    /// TCP ports the process may connect to. Empty denies every connect.
    pub connect_ports: &'a [u16],
}

/// Restrict the calling thread before trading work.
///
/// Non-Linux targets fail closed. This does not install the watchdog seccomp
/// supervisor; UDP is denied by the Landlock ruleset when the kernel has it.
pub fn confine_trading(paths: &TradingPaths<'_>) -> Result<(), ConfinementRefusal> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = paths;
        return Err(ConfinementRefusal {
            code: EX_SANDBOX_UNAVAILABLE,
            diagnostic: crate::abi_registry::ENOSYS_DIAGNOSTIC.to_owned(),
        });
    }
    #[cfg(target_os = "linux")]
    {
        confine_linux(paths)
    }
}

#[cfg(target_os = "linux")]
fn confine_linux(paths: &TradingPaths<'_>) -> Result<(), ConfinementRefusal> {
    if paths.connect_ports.len() > 8 || paths.connect_ports.contains(&0) {
        return Err(misconfigured(
            "landlock: trading connect list is empty-port or longer than 8",
        ));
    }
    let abi = match landlock_abi::probe() {
        Ok(abi) => abi,
        Err(landlock_abi::ProbeError::NotBuilt) => {
            return Err(ConfinementRefusal {
                code: EX_SANDBOX_UNAVAILABLE,
                diagnostic: crate::abi_registry::ENOSYS_DIAGNOSTIC.to_owned(),
            });
        }
        Err(landlock_abi::ProbeError::NotEnabled) => {
            return Err(ConfinementRefusal {
                code: EX_SANDBOX_TOO_OLD,
                diagnostic: "landlock: disabled; refusing to trade unprotected".into(),
            });
        }
        Err(landlock_abi::ProbeError::Other(code)) => {
            return Err(misconfigured(&format!(
                "landlock: probe errno {code}; refusing to trade unprotected"
            )));
        }
    };
    if abi < 6 {
        return Err(ConfinementRefusal {
            code: EX_SANDBOX_TOO_OLD,
            diagnostic: crate::abi_registry::TOO_OLD_DIAGNOSTIC.to_owned(),
        });
    }
    if let Err(err) = assert_only_thread() {
        return Err(misconfigured(&format!("{err:#}")));
    }
    let read_fd = open_resolved(paths.read_dir, true)?;
    let journal_fd = open_resolved(paths.journal_dir, true)?;

    use landlock::{
        AccessFs, AccessNet, CompatLevel, Compatible, NetPort, PathBeneath, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus,
    };

    let mut fs = AccessFs::Execute
        | AccessFs::WriteFile
        | AccessFs::ReadFile
        | AccessFs::ReadDir
        | AccessFs::RemoveDir
        | AccessFs::RemoveFile
        | AccessFs::MakeChar
        | AccessFs::MakeDir
        | AccessFs::MakeBlock
        | AccessFs::MakeReg
        | AccessFs::MakeSock
        | AccessFs::MakeFifo
        | AccessFs::MakeSym
        | AccessFs::Refer
        | AccessFs::Truncate
        | AccessFs::IoctlDev;
    if abi >= 9 {
        fs |= AccessFs::ResolveUnix;
    }
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(fs)
        .map_err(|err| misconfigured(&format!("landlock: handle filesystem access: {err}")))?
        .handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp)
        .map_err(|err| misconfigured(&format!("landlock: handle TCP: {err}")))?;
    if abi >= 10 {
        ruleset = ruleset
            .handle_access(AccessNet::BindUdp | AccessNet::ConnectSendUdp)
            .map_err(|err| misconfigured(&format!("landlock: handle UDP: {err}")))?;
    }
    let mut created = ruleset
        .scope(landlock::Scope::Signal | landlock::Scope::AbstractUnixSocket)
        .map_err(|err| misconfigured(&format!("landlock: scope: {err}")))?
        .create()
        .map_err(|err| misconfigured(&format!("landlock: create ruleset: {err}")))?;

    created = created
        .add_rule(PathBeneath::new(
            read_fd,
            AccessFs::ReadFile | AccessFs::ReadDir,
        ))
        .map_err(|err| misconfigured(&format!("landlock: read rule: {err}")))?;
    created = created
        .add_rule(PathBeneath::new(
            journal_fd,
            AccessFs::ReadFile
                | AccessFs::ReadDir
                | AccessFs::WriteFile
                | AccessFs::Truncate
                | AccessFs::MakeReg
                | AccessFs::RemoveFile,
        ))
        .map_err(|err| misconfigured(&format!("landlock: journal rule: {err}")))?;
    for port in paths.connect_ports {
        created = created
            .add_rule(NetPort::new(*port, AccessNet::ConnectTcp))
            .map_err(|err| misconfigured(&format!("landlock: connect port {port}: {err}")))?;
    }

    let status = created
        .restrict_self()
        .map_err(|err| misconfigured(&format!("landlock: restrict_self: {err}")))?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        return Err(misconfigured(
            "landlock: trading ruleset was not fully enforced; refusing to trade unprotected",
        ));
    }

    let canary = paths.read_dir.join(".skye_trading_canary");
    match std::fs::create_dir(&canary) {
        Err(err) if err.raw_os_error() == Some(libc::EACCES) => Ok(()),
        Ok(()) => {
            let _ = std::fs::remove_dir(&canary);
            Err(misconfigured(
                "landlock: trading mkdir canary was not denied; refusing to trade unprotected",
            ))
        }
        Err(err) => Err(misconfigured(&format!(
            "landlock: trading mkdir canary returned {err}; refusing to trade unprotected"
        ))),
    }
}

#[cfg(target_os = "linux")]
fn open_resolved(path: &Path, directory: bool) -> Result<std::fs::File, ConfinementRefusal> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    match openat2(CWD, path, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS) {
        Ok(owned) => Ok(std::fs::File::from(owned)),
        Err(err) if err.raw_os_error() == libc::ELOOP => Err(misconfigured(&format!(
            "{} is a symlink; refusing landlock rule",
            path.display()
        ))),
        Err(err) => Err(misconfigured(&format!(
            "landlock openat2 {}: {err}",
            path.display()
        ))),
    }
}

fn misconfigured(diagnostic: &str) -> ConfinementRefusal {
    ConfinementRefusal {
        code: EX_SANDBOX_MISCONFIGURED,
        diagnostic: diagnostic.to_owned(),
    }
}
