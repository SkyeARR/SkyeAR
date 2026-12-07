//! Linux Landlock restriction for `check` and `watch`.
//!
//! On success, for the calling thread and threads it creates afterward:
//! - `Execute` is handled and not granted, so executing a file returns EACCES.
//! - TCP bind and TCP connect are handled and not granted, so those calls
//!   return EACCES. UDP is not a Landlock network right.
//! - reads of `root` are `ReadFile` and `ReadDir` only.
//! - writes are limited to the alert log and the lock file.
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

#[cfg(target_os = "linux")]
pub fn confine(
    root: &Path,
    alert_log: &Path,
    quarantine_dir: &Path,
    lock_file: &Path,
    quarantine: bool,
) -> Result<()> {
    use landlock::{
        path_beneath_rules, Access, AccessFs, AccessNet, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus, ABI,
    };

    let abi = ABI::new_current();
    if abi < ABI::V4 {
        bail!("landlock ABI {abi:?} cannot deny TCP connect; need ABI v4 (Linux 6.7) or newer");
    }
    for path in [root, alert_log, lock_file] {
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

    let mut ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .context("landlock: handle filesystem access")?
        .handle_access(AccessNet::from_all(abi))
        .context("landlock: handle TCP bind and connect")?
        .create()
        .context("landlock: create ruleset")?;

    ruleset = ruleset
        .add_rules(path_beneath_rules([root], tree_read))
        .with_context(|| format!("landlock: read rule for {}", root.display()))?;
    for path in [alert_log, lock_file] {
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
    if status.ruleset != RulesetStatus::FullyEnforced
        || status.no_new_privs != RulesetStatus::FullyEnforced
    {
        bail!(
            "landlock is not fully enforced (ruleset={:?}, no_new_privs={:?})",
            status.ruleset,
            status.no_new_privs
        );
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn confine(
    _root: &Path,
    _alert_log: &Path,
    _quarantine_dir: &Path,
    _lock_file: &Path,
    _quarantine: bool,
) -> Result<()> {
    bail!("landlock is Linux-only; check and watch refuse to run without it");
                                           }
