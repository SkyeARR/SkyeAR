//! Linux Landlock restriction for `check` and `watch`.
//!
//! The ABI control registry decides the lane. Required rights (filesystem
//! through `IoctlDev`, including `MakeDir` which is handled and not granted,
//! TCP bind and connect, `Signal`, `AbstractUnixSocket`) are `HardRequirement`.
//! A kernel that cannot enforce that set is an error. The process does not
//! run the check unconfined.
//!
//! Optional ABIs are not silently dropped:
//! - `ResolveUnix` (ABI v9) and UDP (ABI v10) are added to the ruleset only
//!   when the probe says the kernel has them, still as `HardRequirement`.
//! - UDP and pathname `connect` are also denied by seccomp, which is the
//!   compensating control the registry names. Seccomp stays installed when
//!   the native ABI exists, because a missing filter would be an untested
//!   branch the moment the probe is wrong.
//! - `all_threads` (ABI v8) is not required. The process must still be the
//!   only thread at `restrict_self`. The stop handler is started after that,
//!   so it inherits the domain and the filter.
//!
//! Rule paths are opened with `openat2(RESOLVE_NO_SYMLINKS)`. A symlink in
//! any component is refused and is not the ruleset's parent.
//!
//! After `restrict_self` the process proves the domain: `mkdir` must return
//! `EACCES`, a same-uid parent that was signalable must now return `EPERM`
//! from `kill(pid, 0)`, and `pidfd_send_signal` of `SIGURG` to that same
//! parent must return `EPERM`. Then the signal boundary is installed:
//! `SECCOMP_RET_USER_NOTIF` on `kill`/`tkill`/`tgkill`/`rt_sigqueueinfo`/
//! `rt_tgsigqueueinfo` and on the `fcntl` commands that arm `SIGIO`. The
//! listener is held by a process forked before `restrict_self`. That process
//! is outside the domain. It answers `-EPERM` and nothing else. `SECCOMP_RET_TRAP`
//! is not installed on those syscalls: it outranks user notification, so the
//! sender's `SIGSYS` handler would become the authority. The self-canary calls
//! `kill(supervisor, SIGKILL)` and requires a supervisor veto line. A canary
//! that succeeds is `EX_SANDBOX_MISCONFIGURED`. `pidfd_send_signal` is not
//! notified. It is the only outbound signal path, and Landlock still chooses
//! the recipient.
//!
//! Posture: Landlock for check and watch only, after the ABI registry selects the lane. skye does not call this. MakeDir is handled and not granted.

use crate::abi_registry::{
    self, EX_SANDBOX_MISCONFIGURED, EX_SANDBOX_TOO_OLD, EX_SANDBOX_UNAVAILABLE, Lane, Plan,
};
use crate::seccomp_comp::{
    install_compensating_seccomp, install_errno_signal_boundary, install_signal_boundary,
};
use anyhow::{Context, Result, bail};
use landlock::{RulesetCreatedAttr, RulesetStatus};
use std::fmt;
use std::fs::File;
use std::io::Write;
use std::path::Path;

/// Exit status for a confinement failure. `main` maps this through
/// [`confinement_exit_code`] instead of using the generic fatal code.
#[derive(Debug)]
pub struct ConfinementRefusal {
    /// Process exit code. See the `EX_SANDBOX_*` constants.
    pub code: i32,
    /// One sentence an operator and the CI lane can both grep.
    pub diagnostic: String,
}

impl fmt::Display for ConfinementRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.diagnostic)
    }
}

impl std::error::Error for ConfinementRefusal {}

/// Walks an error chain for a [`ConfinementRefusal`] exit code.
pub fn confinement_exit_code(err: &anyhow::Error) -> Option<i32> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<ConfinementRefusal>().map(|r| r.code))
}

/// Proof that `restrict_self` returned fully enforced and every canary was denied.
#[derive(Debug)]
pub(crate) struct ConfinementReport {
    /// Probed Landlock ABI.
    pub abi: u32,
    /// `enforce` when every numeric optional ABI is present, otherwise `degrade`.
    pub lane: Lane,
    /// Threads observed before `restrict_self`. Always 1 on success.
    pub threads: usize,
    /// True when at least one optional numeric ABI is missing.
    pub optional_gap: bool,
    /// Compensating controls that were required to fire.
    pub controls: Vec<String>,
    /// `EPERM` or `skipped-preexisting` when the parent was already unsignalable.
    pub canary_signal: &'static str,
    /// `EPERM` from `pidfd_send_signal` to the supervisor, or `skipped-preexisting`.
    pub canary_pidfd: &'static str,
    /// `USER_NOTIF` when the outside broker vetoed `kill(SIGKILL)` with `EPERM`.
    pub canary_sigkill: &'static str,
    /// `closed` only after the interrupted addfd window was entered and both
    /// the state restore and the poll wake held on this kernel.
    pub canary_notif_state: &'static str,
    /// `EPERM` from `fcntl(F_SETOWN)` after the fd-owner filter.
    pub canary_fcntl_setown: &'static str,
    /// `EPERM` from `fcntl(F_SETFL)` with `O_ASYNC` set.
    pub canary_fcntl_async: &'static str,
    /// `EPERM` from arming `SIGIO` at the supervisor's process group. No byte
    /// was written.
    pub canary_sigio_group: &'static str,
    /// `EPERM` from raw `fcntl(F_SETOWN | (1 << 32))`.
    pub canary_fcntl_high: &'static str,
    /// `wrote` when `SKYE_HEARTBEAT_PATH` accepted a byte, otherwise `unwired`.
    pub heartbeat: &'static str,
    /// `armed` when this process ran the SIGIO probe, otherwise `skipped`.
    pub sigio_probe: &'static str,
}

impl ConfinementReport {
    /// Writes the stable self-test lines. Present only after every canary failed closed.
    pub(crate) fn write_lines(&self, out: &mut dyn Write) -> std::io::Result<()> {
        writeln!(out, "abi: {}", self.abi)?;
        writeln!(out, "lane_observed: {}", self.lane)?;
        writeln!(out, "optional_gap: {}", self.optional_gap)?;
        writeln!(out, "threads_before_restrict: {}", self.threads)?;
        writeln!(out, "restrict_self: 0")?;
        writeln!(out, "canary_mkdir: EACCES")?;
        writeln!(out, "canary_signal: {}", self.canary_signal)?;
        writeln!(out, "canary_pidfd: {}", self.canary_pidfd)?;
        writeln!(out, "canary_sigkill: {}", self.canary_sigkill)?;
        writeln!(
            out,
            "canary_sigkill_authority: {}",
            sigkill_authority(self.canary_sigkill)
        )?;
        writeln!(out, "canary_notif_state: {}", self.canary_notif_state)?;
        writeln!(out, "canary_fcntl_setown: {}", self.canary_fcntl_setown)?;
        writeln!(out, "canary_fcntl_async: {}", self.canary_fcntl_async)?;
        writeln!(out, "canary_sigio_group: {}", self.canary_sigio_group)?;
        writeln!(out, "canary_fcntl_high: {}", self.canary_fcntl_high)?;
        writeln!(out, "canary_udp: EPERM")?;
        writeln!(out, "canary_connect: EPERM")?;
        writeln!(out, "heartbeat: {}", self.heartbeat)?;
        writeln!(out, "sigio_probe: {}", self.sigio_probe)?;
        writeln!(out, "controls: {}", self.controls.join(","))?;
        Ok(())
    }
}

/// Which filter produced the sigkill `EPERM`. Derived from the canary
/// result so an `EPERM` line cannot be printed without naming `seccomp_errno`,
/// and `user_notif` is printed only when the broker's veto was the denial.
fn sigkill_authority(canary: &str) -> &'static str {
    match canary {
        "USER_NOTIF" => "user_notif",
        "EPERM" => "seccomp_errno",
        _ => "not-checked",
    }
}

fn refusal(code: i32, diagnostic: impl Into<String>) -> anyhow::Error {
    ConfinementRefusal {
        code,
        diagnostic: diagnostic.into(),
    }
    .into()
}

/// The alert log is not a path rule. The caller opens it before this call.
#[cfg(target_os = "linux")]
pub(crate) fn confine(
    root: &Path,
    quarantine_dir: &Path,
    lock_file: &Path,
    quarantine: bool,
) -> Result<ConfinementReport> {
    restrict(root, quarantine_dir, lock_file, quarantine, false)
}

/// Same ruleset as [`confine`], but `MakeDir` is granted on `root`.
/// The self-test uses this to show the denial was the missing grant, not a
/// broken path rule. Production check and watch do not call it.
#[cfg(target_os = "linux")]
pub(crate) fn confine_granting_mkdir(root: &Path, lock_file: &Path) -> Result<()> {
    let _ = restrict(root, root, lock_file, false, true)?;
    let canary = root.join(".watchdog_canary");
    std::fs::create_dir(&canary).with_context(|| {
        format!(
            "landlock: policy misconfigured: granted mkdir of {} failed",
            canary.display()
        )
    })?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn restrict(
    root: &Path,
    quarantine_dir: &Path,
    lock_file: &Path,
    quarantine: bool,
    grant_mkdir: bool,
) -> Result<ConfinementReport> {
    // Open before the ruleset exists so a symlink is refused even when the
    // kernel has no Landlock. Each rule consumes its descriptor.
    let root_fd = open_resolved(root, true)?;
    let lock_fd = open_resolved(lock_file, false)?;
    let quarantine_fd = if quarantine {
        Some(open_resolved(quarantine_dir, true)?)
    } else {
        None
    };
    let root_move_fd = if quarantine {
        Some(open_resolved(root, true)?)
    } else {
        None
    };

    let planned = abi_registry::plan(landlock_abi::probe())?;
    if let Some(code) = planned.exit_code {
        return Err(refusal(code, planned.diagnostic));
    }
    let abi = planned.abi.unwrap_or(0);
    if abi < 6 {
        return Err(refusal(
            EX_SANDBOX_TOO_OLD,
            abi_registry::TOO_OLD_DIAGNOSTIC,
        ));
    }
    let threads = assert_only_thread()?;
    // User notification is the veto only when this kernel's addfd machine
    // is closed. Otherwise the registry's compensating control is a direct
    // errno filter: same denials, no listener, no addfd race. The check
    // still runs. ENOSYS and ABI-too-old have already returned.
    let notif = signal_lane::probe_notif_state().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: user notification probe {err}; refusing to run unprotected"
            ),
        )
    })?;
    let user_notif = signal_lane::user_notif_is_closed(notif);
    let notif_state = match notif {
        signal_lane::NotifClass::Closed => "closed",
        signal_lane::NotifClass::Replied => "replied",
        signal_lane::NotifClass::Poll => "poll",
        signal_lane::NotifClass::Unproven => "unproven",
    };
    let signal_armed = signal_parent_is_reachable();
    let supervisor = supervisor_pid()?;
    let supervisor_fd = rustix::process::pidfd_open(
        supervisor,
        rustix::process::PidfdFlags::empty(),
    )
    .map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: pidfd_open errno {}; refusing to run unprotected",
                err.raw_os_error()
            ),
        )
    })?;
    if let Some(file) = crate::lifecycle::open_heartbeat_from_env().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!("landlock: policy misconfigured: {err:#}; refusing to run unprotected"),
        )
    })? {
        crate::lifecycle::bind_heartbeat(file).map_err(|err| {
            refusal(
                EX_SANDBOX_MISCONFIGURED,
                format!("landlock: policy misconfigured: {err:#}; refusing to run unprotected"),
            )
        })?;
    }
    if user_notif {
        signal_lane::start_veto_broker().map_err(|err| {
            refusal(
                EX_SANDBOX_MISCONFIGURED,
                format!(
                    "landlock: policy misconfigured: veto broker {err}; refusing to run unprotected"
                ),
            )
        })?;
    }

    let mut ruleset = ruleset_for_abi(abi)?;
    ruleset = ruleset
        .add_rule(landlock::PathBeneath::new(
            root_fd,
            tree_access(grant_mkdir),
        ))
        .with_context(|| format!("landlock: read rule for {}", root.display()))?;
    ruleset = ruleset
        .add_rule(landlock::PathBeneath::new(lock_fd, lock_write()))
        .with_context(|| format!("landlock: write rule for {}", lock_file.display()))?;
    if let (Some(quarantine_fd), Some(root_move_fd)) = (quarantine_fd, root_move_fd) {
        ruleset = ruleset
            .add_rule(landlock::PathBeneath::new(root_move_fd, move_out()))
            .with_context(|| format!("landlock: rename rule for {}", root.display()))?;
        ruleset = ruleset
            .add_rule(landlock::PathBeneath::new(
                quarantine_fd,
                quarantine_write(),
            ))
            .with_context(|| {
                format!("landlock: quarantine rule for {}", quarantine_dir.display())
            })?;
    }

    let status = ruleset
        .restrict_self()
        .map_err(|err| map_ruleset_error(err, &planned))?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        return Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: not fully enforced (ruleset={:?}, no_new_privs={:?}); refusing to run unprotected",
                status.ruleset, status.no_new_privs
            ),
        ));
    }

    if !grant_mkdir {
        deny_mkdir_canary(root)?;
        let canary_signal = signal_canary(signal_armed)?;
        let sigio_probe = run_sigio_probe()?;
        install_signal_stack(user_notif)?;
        let canary_sigkill = sigkill_canary(signal_armed, supervisor, user_notif)?;
        let canary_pidfd = pidfd_canary(signal_armed, &supervisor_fd)?;
        fcntl_owner_canary(user_notif)?;
        ioctl_owner_canary(user_notif)?;
        sigio_group_canary()?;
        fcntl_high_canary()?;
        udp_canary()?;
        connect_canary()?;
        let heartbeat = write_heartbeat()?;
        return Ok(ConfinementReport {
            abi,
            lane: planned.lane,
            threads,
            optional_gap: planned.optional_gap,
            controls: planned.controls,
            canary_signal,
            canary_pidfd,
            canary_sigkill,
            canary_notif_state: notif_state,
            canary_fcntl_setown: "EPERM",
            canary_fcntl_async: "EPERM",
            canary_sigio_group: "EPERM",
            canary_fcntl_high: "EPERM",
            heartbeat,
            sigio_probe,
        });
    }

    install_signal_stack(user_notif)?;
    let _ = (signal_armed, threads, supervisor_fd);
    Ok(ConfinementReport {
        abi,
        lane: planned.lane,
        threads,
        optional_gap: planned.optional_gap,
        controls: planned.controls,
        canary_signal: "not-checked",
        canary_pidfd: "not-checked",
        canary_sigkill: "not-checked",
        canary_notif_state: notif_state,
        canary_fcntl_setown: "not-checked",
        canary_fcntl_async: "not-checked",
        canary_sigio_group: "not-checked",
        canary_fcntl_high: "not-checked",
        heartbeat: "unwired",
        sigio_probe: "skipped",
    })
}

#[cfg(target_os = "linux")]
fn ruleset_for_abi(abi: u32) -> Result<landlock::RulesetCreated> {
    use landlock::{CompatLevel, Compatible, Ruleset, RulesetAttr};

    let mut fs = handled_fs();
    if abi >= 9 {
        fs |= landlock::AccessFs::ResolveUnix;
    }
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(fs)
        .context("landlock: handle filesystem access")?
        .handle_access(handled_net())
        .context("landlock: handle TCP bind and connect")?;
    if abi >= 10 {
        ruleset = ruleset
            .handle_access(landlock::AccessNet::BindUdp | landlock::AccessNet::ConnectSendUdp)
            .context("landlock: handle UDP bind and connect")?;
    }
    ruleset
        .scope(handled_scope())
        .context(
            "landlock: signal and abstract-unix scope require ABI v6 (Linux 6.12); refusing a weaker ruleset",
        )?
        .create()
        .context("landlock: create ruleset")
}

#[cfg(target_os = "linux")]
fn map_ruleset_error(err: landlock::RulesetError, planned: &Plan) -> anyhow::Error {
    if chain_errno(&err) == Some(libc::ENOSYS) {
        return refusal(EX_SANDBOX_UNAVAILABLE, abi_registry::ENOSYS_DIAGNOSTIC);
    }
    if chain_errno(&err) == Some(libc::EOPNOTSUPP) {
        return refusal(
            EX_SANDBOX_TOO_OLD,
            "landlock: EOPNOTSUPP: Landlock is disabled; refusing to run unprotected",
        );
    }
    refusal(
        EX_SANDBOX_MISCONFIGURED,
        format!(
            "landlock: policy misconfigured: {err} (abi={:?}); refusing to run unprotected",
            planned.abi
        ),
    )
}

fn chain_errno(err: &(dyn std::error::Error + 'static)) -> Option<i32> {
    let mut cur = Some(err);
    while let Some(item) = cur {
        if let Some(io) = item.downcast_ref::<std::io::Error>() {
            if let Some(code) = io.raw_os_error() {
                return Some(code);
            }
        }
        cur = item.source();
    }
    None
}

#[cfg(target_os = "linux")]
fn deny_mkdir_canary(root: &Path) -> Result<()> {
    let canary = root.join(".watchdog_canary");
    match std::fs::create_dir(&canary) {
        Err(err) if err.raw_os_error() == Some(libc::EACCES) => Ok(()),
        Ok(()) => {
            let _ = std::fs::remove_dir(&canary);
            Err(refusal(
                EX_SANDBOX_MISCONFIGURED,
                "landlock: self-canary was not denied (mkdir); refusing to run unprotected",
            ))
        }
        Err(err) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: mkdir canary returned {err}; refusing to run unprotected"
            ),
        )),
    }
}

#[cfg(target_os = "linux")]
fn signal_parent_is_reachable() -> bool {
    rustix::process::getppid()
        .map(|pid| rustix::process::test_kill_process(pid).is_ok())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn supervisor_pid() -> Result<rustix::process::Pid> {
    rustix::process::getppid().ok_or_else(|| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            "landlock: policy misconfigured: no parent pid; refusing to run unprotected",
        )
    })
}

#[cfg(target_os = "linux")]
fn install_signal_stack(user_notif: bool) -> Result<()> {
    if user_notif {
        install_signal_boundary().map_err(|err| {
            refusal(
                EX_SANDBOX_MISCONFIGURED,
                format!("landlock: policy misconfigured: {err:#}; refusing to run unprotected"),
            )
        })?;
    } else {
        install_errno_signal_boundary().map_err(|err| {
            refusal(
                EX_SANDBOX_MISCONFIGURED,
                format!(
                    "landlock: policy misconfigured: errno signal filter {err:#}; refusing to run unprotected"
                ),
            )
        })?;
    }
    install_compensating_seccomp().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!("landlock: policy misconfigured: {err:#}; refusing to run unprotected"),
        )
    })?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_sigio_probe() -> Result<&'static str> {
    if std::env::var_os("SKYE_SIGIO_PROBE").is_none() {
        return Ok("skipped");
    }
    signal_lane::arm_sigio_probe().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: SIGIO probe could not arm ({err}); refusing to run unprotected"
            ),
        )
    })?;
    Ok("armed")
}

#[cfg(target_os = "linux")]
fn sigkill_canary(
    armed: bool,
    pid: rustix::process::Pid,
    user_notif: bool,
) -> Result<&'static str> {
    if !armed {
        return Ok("skipped-preexisting");
    }
    match rustix::process::kill_process(pid, rustix::process::Signal::KILL) {
        Ok(()) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            "landlock: self-canary was not denied (sigkill); refusing to run unprotected",
        )),
        Err(err) if err.raw_os_error() == libc::EPERM && !user_notif => Ok("EPERM"),
        Err(err) if err.raw_os_error() == libc::EPERM => match signal_lane::wait_for_veto(
            |line| signal_lane::veto_matches(line, libc::SYS_kill as i64, libc::SIGKILL as u64),
            std::time::Duration::from_secs(2),
        ) {
            Ok(true) => Ok("USER_NOTIF"),
            Ok(false) => Err(refusal(
                EX_SANDBOX_MISCONFIGURED,
                format!(
                    "landlock: policy misconfigured: sigkill errno {} was not vetoed by the supervisor; refusing to run unprotected",
                    err.raw_os_error()
                ),
            )),
            Err(wait) => Err(refusal(
                EX_SANDBOX_MISCONFIGURED,
                format!(
                    "landlock: policy misconfigured: sigkill veto {wait}; refusing to run unprotected"
                ),
            )),
        },
        Err(err) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: sigkill errno {} was not EPERM; refusing to run unprotected",
                err.raw_os_error()
            ),
        )),
    }
}

#[cfg(target_os = "linux")]
fn pidfd_canary(armed: bool, pidfd: &impl std::os::fd::AsFd) -> Result<&'static str> {
    if !armed {
        return Ok("skipped-preexisting");
    }
    match rustix::process::pidfd_send_signal(pidfd, rustix::process::Signal::URG) {
        Err(err) if err.raw_os_error() == libc::EPERM => Ok("EPERM"),
        Ok(()) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            "landlock: self-canary was not denied (pidfd); refusing to run unprotected",
        )),
        Err(err) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: pidfd canary errno {}; refusing to run unprotected",
                err.raw_os_error()
            ),
        )),
    }
}

#[cfg(target_os = "linux")]
fn fcntl_owner_canary(user_notif: bool) -> Result<()> {
    let probe = signal_lane::probe_fcntl_owner().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: fcntl probe {err}; refusing to run unprotected"
            ),
        )
    })?;
    if probe.setown != libc::EPERM
        || probe.setown_ex != libc::EPERM
        || probe.setsig != libc::EPERM
        || probe.setfl_async != libc::EPERM
    {
        return Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: self-canary was not denied (fcntl owner setown={} setown_ex={} setsig={} async={}); refusing to run unprotected",
                probe.setown, probe.setown_ex, probe.setsig, probe.setfl_async
            ),
        ));
    }
    if probe.setfl_nonblock != 0 {
        return Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: F_SETFL without O_ASYNC returned errno {}; refusing to run unprotected",
                probe.setfl_nonblock
            ),
        ));
    }
    if !user_notif {
        return Ok(());
    }
    match signal_lane::wait_for_veto(
        |line| signal_lane::veto_matches(line, libc::SYS_fcntl as i64, libc::F_SETOWN as u64),
        std::time::Duration::from_secs(2),
    ) {
        Ok(true) => Ok(()),
        Ok(false) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            "landlock: policy misconfigured: F_SETOWN was not vetoed by the supervisor; refusing to run unprotected",
        )),
        Err(err) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: fcntl veto {err}; refusing to run unprotected"
            ),
        )),
    }
}

#[cfg(target_os = "linux")]
fn ioctl_owner_canary(user_notif: bool) -> Result<()> {
    let probe = signal_lane::probe_sigio_ioctl().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!("landlock: policy misconfigured: SIGIO ioctl probe {err}; refusing to run unprotected"),
        )
    })?;
    if probe.setown != libc::EPERM || probe.async_ != libc::EPERM {
        return Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: self-canary was not denied (SIGIO ioctl setown={} async={}); refusing to run unprotected",
                probe.setown, probe.async_
            ),
        ));
    }
    if !user_notif {
        return Ok(());
    }
    for request in [0x8902u64, 0x5452u64] {
        match signal_lane::wait_for_veto(
            |line| signal_lane::veto_matches(line, libc::SYS_ioctl as i64, request),
            std::time::Duration::from_secs(2),
        ) {
            Ok(true) => {}
            Ok(false) => {
                return Err(refusal(
                    EX_SANDBOX_MISCONFIGURED,
                    "landlock: SIGIO ioctl was not vetoed by the supervisor; refusing to run unprotected",
                ));
            }
            Err(err) => {
                return Err(refusal(
                    EX_SANDBOX_MISCONFIGURED,
                    format!("landlock: SIGIO ioctl veto {err}; refusing to run unprotected"),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn sigio_group_canary() -> Result<&'static str> {
    let probe = signal_lane::probe_sigio_group().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: SIGIO group probe {err}; refusing to run unprotected"
            ),
        )
    })?;
    if probe.setsig != libc::EPERM
        || probe.setown != libc::EPERM
        || probe.setfl_async != libc::EPERM
    {
        return Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: self-canary was not denied (sigio group setsig={} setown={} async={}); refusing to run unprotected",
                probe.setsig, probe.setown, probe.setfl_async
            ),
        ));
    }
    Ok("EPERM")
}

#[cfg(target_os = "linux")]
fn fcntl_high_canary() -> Result<&'static str> {
    let err = signal_lane::probe_fcntl_high_bit().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: fcntl high-bit probe {err}; refusing to run unprotected"
            ),
        )
    })?;
    if err != libc::EPERM {
        return Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: self-canary was not denied (fcntl high bit errno {err}); refusing to run unprotected"
            ),
        ));
    }
    Ok("EPERM")
}

#[cfg(target_os = "linux")]
fn write_heartbeat() -> Result<&'static str> {
    if !crate::lifecycle::heartbeat_wired() {
        return Ok("unwired");
    }
    crate::lifecycle::pulse_heartbeat().map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: heartbeat {err:#}; refusing to run unprotected"
            ),
        )
    })?;
    Ok("wrote")
}

#[cfg(target_os = "linux")]
fn signal_canary(armed: bool) -> Result<&'static str> {
    if !armed {
        return Ok("skipped-preexisting");
    }
    let Some(pid) = rustix::process::getppid() else {
        return Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            "landlock: policy misconfigured: parent disappeared during signal canary; refusing to run unprotected",
        ));
    };
    match rustix::process::test_kill_process(pid) {
        Err(err) if err.raw_os_error() == libc::EPERM => Ok("EPERM"),
        Ok(()) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            "landlock: self-canary was not denied (signal); refusing to run unprotected",
        )),
        Err(err) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: signal canary errno {}; refusing to run unprotected",
                err.raw_os_error()
            ),
        )),
    }
}

#[cfg(target_os = "linux")]
fn udp_canary() -> Result<()> {
    match rustix::net::socket(
        rustix::net::AddressFamily::INET,
        rustix::net::SocketType::DGRAM,
        None,
    ) {
        Err(err) if err.raw_os_error() == libc::EPERM => Ok(()),
        Ok(_sock) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            "landlock: self-canary was not denied (udp); refusing to run unprotected",
        )),
        Err(err) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: udp canary errno {}; refusing to run unprotected",
                err.raw_os_error()
            ),
        )),
    }
}

#[cfg(target_os = "linux")]
fn connect_canary() -> Result<()> {
    let sock = rustix::net::socket(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        None,
    )
    .map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: unix socket errno {}; refusing to run unprotected",
                err.raw_os_error()
            ),
        )
    })?;
    let path = std::env::temp_dir().join(format!("skyearr-unlisted-{}.sock", std::process::id()));
    let addr = rustix::net::SocketAddrUnix::new(&path).map_err(|err| {
        refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: unix address {err}; refusing to run unprotected"
            ),
        )
    })?;
    match rustix::net::connect(&sock, &addr) {
        Err(err) if err.raw_os_error() == libc::EPERM => Ok(()),
        Ok(()) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            "landlock: self-canary was not denied (connect); refusing to run unprotected",
        )),
        Err(err) => Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: policy misconfigured: connect canary errno {}; refusing to run unprotected",
                err.raw_os_error()
            ),
        )),
    }
}

/// Refuses `restrict_self` unless this process has exactly one thread.
#[cfg(target_os = "linux")]
pub(crate) fn assert_only_thread() -> Result<usize> {
    let mut n = 0usize;
    for entry in std::fs::read_dir("/proc/self/task").context("read /proc/self/task")? {
        let _ = entry.context("read /proc/self/task entry")?;
        n += 1;
    }
    if n != 1 {
        return Err(refusal(
            EX_SANDBOX_MISCONFIGURED,
            format!(
                "landlock: refusing to restrict_self: {n} threads exist; single-threaded control is active until all_threads; refusing to run unprotected"
            ),
        ));
    }
    Ok(n)
}

#[cfg(target_os = "linux")]
fn handled_fs() -> landlock::BitFlags<landlock::AccessFs> {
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
fn tree_access(grant_mkdir: bool) -> landlock::BitFlags<landlock::AccessFs> {
    use landlock::AccessFs;
    let read = AccessFs::ReadFile | AccessFs::ReadDir;
    if grant_mkdir {
        read | AccessFs::MakeDir
    } else {
        read
    }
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

/// Opens `path` with `openat2(RESOLVE_NO_SYMLINKS)`.
/// A symlink in any component is `ELOOP` and is not the ruleset parent.
#[cfg(target_os = "linux")]
fn open_resolved(path: &Path, directory: bool) -> Result<File> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    match openat2(CWD, path, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS) {
        Ok(owned) => Ok(File::from(owned)),
        Err(err) if err.raw_os_error() == libc::ELOOP => {
            bail!("{} is a symlink; refusing landlock rule", path.display())
        }
        Err(err) => Err(anyhow::Error::msg(err.to_string()))
            .context(format!("landlock openat2 {}", path.display())),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn confine(
    _root: &Path,
    _quarantine_dir: &Path,
    _lock_file: &Path,
    _quarantine: bool,
) -> Result<ConfinementReport> {
    Err(refusal(
        EX_SANDBOX_UNAVAILABLE,
        abi_registry::ENOSYS_DIAGNOSTIC,
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use landlock::{AccessFs, Scope};
    use landlock_abi::ProbeError;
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
        let _ = std::fs::remove_dir_all(&dir);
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
        let read = tree_access(false);
        assert!(!read.contains(AccessFs::Execute));
        assert!(!read.contains(AccessFs::MakeDir));
        assert!(!read.contains(AccessFs::WriteFile));
        assert!(!read.contains(AccessFs::MakeSym));
        let granted = tree_access(true);
        assert!(granted.contains(AccessFs::MakeDir));
        assert!(!granted.contains(AccessFs::Execute));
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

    #[test]
    fn a_symlink_parent_is_refused_by_openat2() {
        let dir = temp_dir("parent");
        let real = dir.join("real");
        std::fs::create_dir(&real).unwrap();
        let root = real.join("root");
        std::fs::create_dir(&root).unwrap();
        let lock = root.join(".watchdog.lock");
        File::create(&lock).unwrap();
        let via = dir.join("via");
        symlink(&real, &via).unwrap();
        let linked = via.join("root");
        let err = confine(&linked, &root.join(".quarantine"), &lock, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("symlink"), "{msg}");
        fs_remove(&dir);
    }

    #[test]
    fn enosys_refusal_does_not_confine_the_caller() {
        if !matches!(landlock_abi::probe(), Err(ProbeError::NotBuilt)) {
            eprintln!("kernel has Landlock; the binary lane test is the enforcement proof");
            return;
        }
        let dir = temp_dir("enosys");
        let root = dir.join("root");
        std::fs::create_dir(&root).unwrap();
        let lock = root.join(".watchdog.lock");
        File::create(&lock).unwrap();
        let err = confine(&root, &root.join(".quarantine"), &lock, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("ENOSYS"), "{msg}");
        assert!(msg.contains("CONFIG_SECURITY_LANDLOCK"), "{msg}");
        assert!(msg.contains("refusing to run unprotected"), "{msg}");
        assert_eq!(confinement_exit_code(&err), Some(EX_SANDBOX_UNAVAILABLE));
        std::fs::write(root.join("still-writable"), b"x").unwrap();
        fs_remove(&dir);
    }

    #[test]
    fn an_extra_thread_trips_the_single_thread_control() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = rx.recv();
        });
        let err = assert_only_thread().unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("threads exist"), "{msg}");
        assert_eq!(confinement_exit_code(&err), Some(EX_SANDBOX_MISCONFIGURED));
        let _ = tx.send(());
    }
}
