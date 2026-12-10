//! Linux Landlock restriction for `check` and `watch`.
//!
//! On success, for the calling thread and threads it creates afterward:
//! - `Execute` is handled and not granted, so executing a file returns EACCES.
//! - TCP bind and TCP connect are handled and not granted, so those calls
//!   return EACCES. UDP is not a Landlock network right.
//! - reads of `root` are `ReadFile` and `ReadDir` only.
//! - the only granted write is the lock file. The alert log arrives as a
//!   pre-opened write-only append descriptor and keeps no path rights.
//! - when `quarantine` is true, the tree also gets `RemoveFile` and `Refer`,
//!   and the quarantine directory gets the rights needed to receive a
//!   renamed regular file. The tree does not get `WriteFile`, `MakeSym`,
//!   or `Execute`.
//!
//! File descriptors opened before this call keep the access they already
//! have. The kernel must support Landlock ABI v4 (Linux 6.7). Anything
//! less, a partial ruleset, or a non-Linux target is an error.

use anyhow::{bail, Context, Result};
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
        path_beneath_rules, AccessFs, AccessNet, CompatLevel, Compatible,
        Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
    };

    // The handled rights below include IoctlDev, so with HardRequirement a
    // kernel below Landlock ABI v5 (Linux 6.10) is an error, never a silent
    // downgrade. TCP denial has its floor at ABI v4 (Linux 6.7).
    for path in [root, lock_file] {
        if !path.exists() {
            bail!("landlock path does not exist: {}", path.display());
        }
    }
    if quarantine && !quarantine_dir.is_dir() {
        bail!(
            "quarantine directory does not exist: {}",
            quarantine_dir.display()
        );
    }

    // Do not use AccessFs::from_read. It includes Execute.
    let tree_read = AccessFs::ReadFile | AccessFs::ReadDir;
    let file_write = AccessFs::WriteFile | AccessFs::Truncate;
    let move_out = AccessFs::RemoveFile | AccessFs::Refer;
    let quarantine_write = AccessFs::ReadFile
        | AccessFs::ReadDir
        | AccessFs::WriteFile
        | AccessFs::Truncate
        | AccessFs::MakeReg
        | AccessFs::RemoveFile
        | AccessFs::Refer;

    // Handle every filesystem right the pinned ABI knows, named explicitly
    // so a review can see exactly what is denied by default.
    let all_fs = AccessFs::Execute
        | AccessFs::WriteFile
        | AccessFs::ReadFile
        | AccessFs::ReadDir
        | AccessFs::RemoveDir
        | AccessFs::RemoveFile
        | AccessFs::MakeChar
        | AccessFs::MakeBlock
        | AccessFs::MakeReg
        | AccessFs::MakeSock
        | AccessFs::MakeFifo
        | AccessFs::MakeSym
        | AccessFs::Refer
        | AccessFs::Truncate
        | AccessFs::IoctlDev;
    let all_net = AccessNet::BindTcp | AccessNet::ConnectTcp;
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(all_fs)
        .context("landlock: handle filesystem access")?
        .handle_access(all_net)
        .context("landlock: handle TCP bind and connect")?
        .create()
        .context("landlock: create ruleset")?;

    ruleset = ruleset
        .add_rules(path_beneath_rules([root], tree_read))
        .with_context(|| format!("landlock: read rule for {}", root.display()))?;
    for path in [lock_file] {
        ruleset = ruleset
            .add_rules(path_beneath_rules([path], file_write))
            .with_context(|| format!("landlock: write rule for {}", path.display()))?;
    }
    if quarantine {
        ruleset = ruleset
            .add_rules(path_beneath_rules([root], move_out))
            .with_context(|| format!("landlock: rename rule for {}", root.display()))?;
        ruleset = ruleset
            .add_rules(path_beneath_rules([quarantine_dir], quarantine_write))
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

#[cfg(not(target_os = "linux"))]
pub(crate) fn confine(
    _root: &Path,
    _alert_log: &Path,
    _quarantine_dir: &Path,
    _lock_file: &Path,
    _quarantine: bool,
) -> Result<()> {
    bail!("landlock is Linux-only; check and watch refuse to run without it");
                                           }
