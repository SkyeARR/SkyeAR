//! Linux Landlock restriction for `check` and `watch`.
//!
//! On success, for the calling thread and threads it creates afterward:
//! - `Execute` is handled and not granted, so executing a file returns EACCES.
//! - `MakeDir` and `MakeSym` are handled and not granted.
//! - TCP bind and TCP connect are handled and not granted.
//! - The process cannot signal another process outside this Landlock domain,
//!   and cannot connect to an abstract Unix socket created outside it.
//!   That scope is Landlock ABI v6 (Linux 6.12). A kernel that cannot
//!   enforce it is an error. Incoming signals from the host are unchanged.
//! - reads of `root` are `ReadFile` and `ReadDir` only.
//! - the only granted write is the lock file. The alert log arrives as a
//!   pre-opened write-only append descriptor and keeps no path rights.
//! - when `quarantine` is true, the tree also gets `RemoveFile` and `Refer`,
//!   and the quarantine directory gets the rights needed to receive a
//!   renamed regular file. The tree does not get `WriteFile`, `MakeDir`,
//!   `MakeSym`, or `Execute`.
//!
//! Rule paths are opened with `O_NOFOLLOW`. A symlink at `root`, the lock
//! file, or the quarantine directory is refused and is not the ruleset's
//! parent. `O_NOFOLLOW` does not cover a symlink in a parent directory.
//!
//! File descriptors opened before this call keep the access they already
//! have. Threads that already exist stay outside the domain: covering them
//! needs `all_threads` (Landlock ABI v8, Linux 7.0), which this ruleset does
//! not require. The stop handler is therefore started after this call.
//!
//! Still not mediated here, and not claimed as denied:
//! - UDP bind and send (Landlock ABI v10, Linux 7.2).
//! - Connecting to a pathname Unix socket (Landlock ABI v9, Linux 7.1).
//! - `fcntl` clearing `O_APPEND` on the alert descriptor.
//!
//! Anything short of full enforcement, or a non-Linux target, is an error.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::path::Path;

/// The alert log is not a path rule: the caller opens it write-only append
/// before this call, so the confined process holds an appending descriptor
/// and has no path rights to truncate or replace it.
#[cfg(target_os = "linux")]
pub(crate) fn confine(
    root: &Path,
    quarantine_dir: &Path,
    lock_file: &Path,
    quarantine: bool,
) -> Result<()> {
    use landlock::{
        CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr, RulesetCreatedAttr,
        RulesetStatus,
    };

    // Open before the ruleset exists so a symlink is refused even when the
    // kernel has no Landlock. Each rule consumes its descriptor.
    let root_fd = open_nofollow(root, true)?;
    let lock_fd = open_nofollow(lock_file, false)?;
    let quarantine_fd = if quarantine {
        Some(open_nofollow(quarantine_dir, true)?)
    } else {
        None
    };
    let root_move_fd = if quarantine {
        Some(open_nofollow(root, true)?)
    } else {
        None
    };

    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(handled_fs())
        .context("landlock: handle filesystem access")?
        .handle_access(handled_net())
        .context("landlock: handle TCP bind and connect")?
        .scope(handled_scope())
        .context(
            "landlock: signal and abstract-unix scope require ABI v6 (Linux 6.12); refusing a weaker ruleset",
        )?
        .create()
        .context("landlock: create ruleset")?;

    ruleset = ruleset
        .add_rule(PathBeneath::new(root_fd, tree_read()))
        .with_context(|| format!("landlock: read rule for {}", root.display()))?;
    ruleset = ruleset
        .add_rule(PathBeneath::new(lock_fd, lock_write()))
        .with_context(|| format!("landlock: write rule for {}", lock_file.display()))?;
    if let (Some(quarantine_fd), Some(root_move_fd)) = (quarantine_fd, root_move_fd) {
        ruleset = ruleset
            .add_rule(PathBeneath::new(root_move_fd, move_out()))
            .with_context(|| format!("landlock: rename rule for {}", root.display()))?;
        ruleset = ruleset
            .add_rule(PathBeneath::new(quarantine_fd, quarantine_write()))
            .with_context(|| {
                format!("landlock: quarantine rule for {}", quarantine_dir.display())
            })?;
    }

    let status = ruleset.restrict_self().context("landlock: restrict_self")?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        bail!(
            "landlock is not fully enforced (ruleset={:?}, no_new_privs={:?})",
            status.ruleset,
            status.no_new_privs
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn handled_fs() -> landlock::BitFlags<landlock::AccessFs> {
    // Named explicitly. A right missing from this set is allowed.
    // Do not use AccessFs::from_all or from_read: from_read includes Execute,
    // and from_all would grant nothing extra but hides the list.
    use landlock::AccessFs;
    AccessFs::Execute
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
        | AccessFs::IoctlDev
}

#[cfg(target_os = "linux")]
fn handled_net() -> landlock::BitFlags<landlock::AccessNet> {
    use landlock::AccessNet;
    AccessNet::BindTcp | AccessNet::ConnectTcp
}

#[cfg(target_os = "linux")]
fn handled_scope() -> landlock::BitFlags<landlock::Scope> {
    use landlock::Scope;
    Scope::Signal | Scope::AbstractUnixSocket
}

#[cfg(target_os = "linux")]
fn tree_read() -> landlock::BitFlags<landlock::AccessFs> {
    use landlock::AccessFs;
    AccessFs::ReadFile | AccessFs::ReadDir
}

#[cfg(target_os = "linux")]
fn lock_write() -> landlock::BitFlags<landlock::AccessFs> {
    use landlock::AccessFs;
    AccessFs::WriteFile | AccessFs::Truncate
}

#[cfg(target_os = "linux")]
fn move_out() -> landlock::BitFlags<landlock::AccessFs> {
    use landlock::AccessFs;
    AccessFs::RemoveFile | AccessFs::Refer
}

#[cfg(target_os = "linux")]
fn quarantine_write() -> landlock::BitFlags<landlock::AccessFs> {
    use landlock::AccessFs;
    AccessFs::ReadFile
        | AccessFs::ReadDir
        | AccessFs::WriteFile
        | AccessFs::Truncate
        | AccessFs::MakeReg
        | AccessFs::RemoveFile
        | AccessFs::Refer
}

/// Opens `path` without following a symlink at the final component.
/// `directory` requires the final component to be a real directory.
///
/// Linux returns `ENOTDIR`, not `ELOOP`, for `O_NOFOLLOW|O_DIRECTORY` on a
/// symlink. `lstat` is the check. The open is still `O_NOFOLLOW` so a
/// symlink that appears after the `lstat` is not the ruleset parent.
#[cfg(target_os = "linux")]
fn open_nofollow(path: &Path, directory: bool) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("{} is a symlink; refusing landlock rule", path.display())
        }
        Ok(_) => {}
        Err(err) => {
            return Err(err).with_context(|| format!("lstat {}", path.display()));
        }
    }
    let mut flags = libc::O_NOFOLLOW;
    if directory {
        flags |= libc::O_DIRECTORY;
    }
    match File::options().read(true).custom_flags(flags).open(path) {
        Ok(file) => Ok(file),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            bail!("{} is a symlink; refusing landlock rule", path.display())
        }
        Err(err) => Err(err).with_context(|| format!("landlock open {}", path.display())),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn confine(
    _root: &Path,
    _quarantine_dir: &Path,
    _lock_file: &Path,
    _quarantine: bool,
) -> Result<()> {
    bail!("landlock is Linux-only; check and watch refuse to run without it");
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use landlock::{AccessFs, Scope};
    use std::os::unix::fs::symlink;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "skye-ll-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs_remove(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fs_remove(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn handled_rights_include_mkdir_and_outbound_signals() {
        let handled = handled_fs();
        assert!(handled.contains(AccessFs::MakeDir));
        assert!(handled.contains(AccessFs::Execute));
        assert!(handled.contains(AccessFs::MakeSym));
        assert!(handled.contains(AccessFs::IoctlDev));
        let read = tree_read();
        assert!(!read.contains(AccessFs::Execute));
        assert!(!read.contains(AccessFs::MakeDir));
        assert!(!read.contains(AccessFs::WriteFile));
        assert!(!read.contains(AccessFs::MakeSym));
        let into_quar = quarantine_write();
        assert!(!into_quar.contains(AccessFs::Execute));
        assert!(!into_quar.contains(AccessFs::MakeDir));
        assert!(!into_quar.contains(AccessFs::MakeSym));
        let scope = handled_scope();
        assert!(scope.contains(Scope::Signal));
        assert!(scope.contains(Scope::AbstractUnixSocket));
    }

    #[test]
    fn a_symlinked_rule_path_is_refused_before_the_ruleset() {
        let dir = temp_dir("rule");
        let outside = temp_dir("out");
        let root = dir.join("root");
        std::fs::create_dir(&root).unwrap();
        let lock = root.join(".watchdog.lock");
        File::create(&lock).unwrap();
        symlink(&outside, root.join(".quarantine")).unwrap();
        let err = confine(&root, &root.join(".quarantine"), &lock, true).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("symlink"), "{msg}");
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());

        let linked_root = dir.join("linked-root");
        symlink(&root, &linked_root).unwrap();
        let err = confine(&linked_root, &root.join(".quarantine"), &lock, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("symlink"), "{msg}");
        fs_remove(&dir);
        fs_remove(&outside);
    }
}
