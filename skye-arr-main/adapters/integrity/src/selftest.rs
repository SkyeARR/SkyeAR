//! Three-lane proof for the ABI registry.
//!
//! `deny` passes only by exiting [`EX_SANDBOX_UNAVAILABLE`] after `confine`
//! returns the ENOSYS diagnostic and the process can still write a file.
//! `enforce` and `degrade` exit 0 only when a child prints `restrict_self: 0`
//! and the canaries, plus a second child that is granted `MakeDir` on the
//! same path. Anything else is a non-zero exit. A green build that never
//! reaches `restrict_self` is not an enforce pass.
//!
//! Posture: The deny lane passes only by exiting after confine returns ENOSYS. It does not claim the process was restricted when the kernel lacks the call.

use crate::abi_registry::{
    self, EX_LANE_KERNEL_MISMATCH, EX_SANDBOX_MISCONFIGURED, EX_SANDBOX_UNAVAILABLE, Lane,
};
use crate::harden::{confine, confine_granting_mkdir, confinement_exit_code};
use crate::lifecycle::{open_alert_append, write_append_checked};
use anyhow::{Context, Result, bail};
use signal_lane::{SignalReceiver, Sigusr1Watch, wait_signalfd};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs one matrix lane. Role workers exit the process; the parent returns a code.
pub(crate) fn landlock_selftest(lane: &str) -> i32 {
    if let Ok(role) = std::env::var("SKYE_LL_ROLE") {
        let code = match run_role(&role) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("landlock: policy misconfigured: {err:#}; refusing to run unprotected");
                EX_SANDBOX_MISCONFIGURED
            }
        };
        std::process::exit(code);
    }
    match lane {
        "deny" => deny_lane(),
        "enforce" => prove_lane(Lane::Enforce),
        "degrade" => prove_lane(Lane::Degrade),
        other => {
            eprintln!(
                "landlock: policy misconfigured: unknown lane {other}; refusing to run unprotected"
            );
            EX_SANDBOX_MISCONFIGURED
        }
    }
}

fn deny_lane() -> i32 {
    let planned = match abi_registry::plan(landlock_abi::probe()) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("landlock: policy misconfigured: {err:#}; refusing to run unprotected");
            return EX_SANDBOX_MISCONFIGURED;
        }
    };
    if planned.exit_code != Some(EX_SANDBOX_UNAVAILABLE) {
        eprintln!(
            "landlock: deny lane expected ENOSYS but this kernel is not the negative kernel (abi={:?}); refusing to treat that as a pass",
            planned.abi
        );
        println!("restrict_self: skipped");
        println!(
            "abi: {}",
            planned
                .abi
                .map(|n| n.to_string())
                .unwrap_or_else(|| "none".into())
        );
        return EX_LANE_KERNEL_MISMATCH;
    }

    let dir = temp_dir("deny");
    let root = dir.join("root");
    if let Err(err) = std::fs::create_dir(&root) {
        eprintln!("landlock: policy misconfigured: {err}; refusing to run unprotected");
        return EX_SANDBOX_MISCONFIGURED;
    }
    let lock = root.join(".watchdog.lock");
    if File::create(&lock).is_err() {
        eprintln!(
            "landlock: policy misconfigured: cannot create lock; refusing to run unprotected"
        );
        return EX_SANDBOX_MISCONFIGURED;
    }
    let code = match confine(&root, &root.join(".quarantine"), &lock, false) {
        Ok(_) => {
            eprintln!(
                "landlock: policy misconfigured: restrict_self returned on an ENOSYS kernel; refusing to run unprotected"
            );
            EX_SANDBOX_MISCONFIGURED
        }
        Err(err) => {
            let code = confinement_exit_code(&err).unwrap_or(EX_SANDBOX_MISCONFIGURED);
            eprintln!("{err:#}");
            code
        }
    };
    if code != EX_SANDBOX_UNAVAILABLE {
        return code;
    }
    if std::fs::write(root.join("still-writable"), b"x").is_err() {
        eprintln!(
            "landlock: policy misconfigured: process could not write after ENOSYS refusal; refusing to run unprotected"
        );
        return EX_SANDBOX_MISCONFIGURED;
    }
    println!("abi: none");
    println!("lane_observed: deny");
    println!("restrict_self: skipped");
    let _ = abi_registry::write_evidence(&planned, &mut std::io::stdout());
    let _ = std::fs::remove_dir_all(&dir);
    EX_SANDBOX_UNAVAILABLE
}

fn prove_lane(expect: Lane) -> i32 {
    let planned = match abi_registry::plan(landlock_abi::probe()) {
        Ok(plan) => plan,
        Err(err) => {
            eprintln!("landlock: policy misconfigured: {err:#}; refusing to run unprotected");
            return EX_SANDBOX_MISCONFIGURED;
        }
    };
    if let Some(code) = planned.exit_code {
        eprintln!("{}", planned.diagnostic);
        println!("restrict_self: skipped");
        println!(
            "abi: {}",
            planned
                .abi
                .map(|n| n.to_string())
                .unwrap_or_else(|| "none".into())
        );
        println!("lane_observed: {}", planned.lane);
        return code;
    }
    if expect == Lane::Degrade && !planned.optional_gap {
        eprintln!(
            "landlock: lane degrade requires a kernel with a missing optional ABI (got abi {}); refusing to report a degrade pass",
            planned.abi.unwrap_or(0)
        );
        println!("restrict_self: skipped");
        return EX_LANE_KERNEL_MISMATCH;
    }
    if expect == Lane::Enforce && planned.abi.unwrap_or(0) < 6 {
        eprintln!("{}", abi_registry::TOO_OLD_DIAGNOSTIC);
        println!("restrict_self: skipped");
        return crate::abi_registry::EX_SANDBOX_TOO_OLD;
    }

    let dir = temp_dir("prove");
    let root = dir.join("root");
    if std::fs::create_dir(&root).is_err() || File::create(root.join(".watchdog.lock")).is_err() {
        eprintln!(
            "landlock: policy misconfigured: cannot prepare the lane root; refusing to run unprotected"
        );
        return EX_SANDBOX_MISCONFIGURED;
    }
    let fifo = dir.join("heartbeat.fifo");
    let beat_read = match open_heartbeat_fifo(&fifo) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("landlock: policy misconfigured: {err:#}; refusing to run unprotected");
            return EX_SANDBOX_MISCONFIGURED;
        }
    };
    let probe = match Sigusr1Watch::arm() {
        Ok(watch) => watch,
        Err(err) => {
            eprintln!(
                "landlock: policy misconfigured: SIGUSR1 watch {err}; refusing to run unprotected"
            );
            return EX_SANDBOX_MISCONFIGURED;
        }
    };
    let deny = match spawn_deny(&root, &fifo, &beat_read) {
        Ok(child) => child,
        Err(err) => {
            eprintln!("landlock: policy misconfigured: {err:#}; refusing to run unprotected");
            println!("restrict_self: skipped");
            return EX_SANDBOX_MISCONFIGURED;
        }
    };
    if deny.code != 0 {
        eprint!("{}", deny.stderr);
        println!("restrict_self: skipped");
        let _ = std::fs::remove_dir_all(&dir);
        return if deny.code == 0 {
            EX_SANDBOX_MISCONFIGURED
        } else {
            deny.code
        };
    }
    let canary = root.join(".watchdog_canary");
    if canary.exists() {
        eprintln!(
            "landlock: policy misconfigured: mkdir canary left {} behind; refusing to run unprotected",
            canary.display()
        );
        println!("restrict_self: skipped");
        let _ = std::fs::remove_dir_all(&dir);
        return EX_SANDBOX_MISCONFIGURED;
    }
    let grant = match spawn_role("grant-mkdir", &root) {
        Ok(child) => child,
        Err(err) => {
            eprintln!("landlock: policy misconfigured: {err:#}; refusing to run unprotected");
            return EX_SANDBOX_MISCONFIGURED;
        }
    };
    if grant.code != 0 || !canary.is_dir() {
        eprint!("{}", grant.stderr);
        println!("restrict_self: skipped");
        let _ = std::fs::remove_dir_all(&dir);
        return if grant.code == 0 {
            EX_SANDBOX_MISCONFIGURED
        } else {
            grant.code
        };
    }
    if !deny.stdout.contains("restrict_self: 0")
        || !deny.stdout.contains("canary_mkdir: EACCES")
        || !deny.stdout.contains("canary_signal: EPERM")
        || !deny.stdout.contains("canary_pidfd: EPERM")
        || !signal_evidence_matches(&deny.stdout)
        || !deny.stdout.contains("canary_fcntl_setown: EPERM")
        || !deny.stdout.contains("canary_fcntl_async: EPERM")
        || !deny.stdout.contains("canary_sigio_group: EPERM")
        || !deny.stdout.contains("canary_fcntl_high: EPERM")
        || !deny.stdout.contains("canary_udp: EPERM")
        || !deny.stdout.contains("canary_connect: EPERM")
        || !deny.stdout.contains("heartbeat: wrote")
        || !deny.stdout.contains("sigio_probe: armed")
        || !deny.stdout.contains("signalfd: SIGTERM")
        || !deny.stdout.contains("append_rewrite: detected")
        || !grant.stdout.contains("mkdir_grant: ok")
    {
        eprintln!(
            "landlock: policy misconfigured: lane children did not prove every canary; refusing to run unprotected"
        );
        println!("restrict_self: skipped");
        let _ = std::fs::remove_dir_all(&dir);
        return EX_SANDBOX_MISCONFIGURED;
    }
    let bypass = match probe.received() {
        Ok(got) => got,
        Err(err) => {
            eprintln!(
                "landlock: policy misconfigured: SIGIO probe read {err}; refusing to run unprotected"
            );
            println!("restrict_self: skipped");
            return EX_SANDBOX_MISCONFIGURED;
        }
    };
    if bypass {
        eprintln!(
            "landlock: SIGIO scope bypass: SIGUSR1 reached the out-of-domain supervisor; refusing to run unprotected"
        );
        println!("sigio_scope: bypass");
        println!("restrict_self: skipped");
        let _ = std::fs::remove_dir_all(&dir);
        return EX_SANDBOX_MISCONFIGURED;
    }
    print!("{}", deny.stdout);
    print!("{}", grant.stdout);
    println!("sigio_scope: contained");
    let mut stdout = std::io::stdout();
    let _ = abi_registry::write_evidence(&planned, &mut stdout);
    let _ = writeln!(stdout, "optional_gap: {}", planned.optional_gap);
    let _ = std::fs::remove_dir_all(&dir);
    0
}

/// `USER_NOTIF` is evidence only when the addfd machine was `closed`.
/// Any other class uses the errno filter and must not claim the broker.
fn signal_evidence_matches(stdout: &str) -> bool {
    let closed = stdout.contains("canary_notif_state: closed");
    let other = stdout.contains("canary_notif_state: replied")
        || stdout.contains("canary_notif_state: poll")
        || stdout.contains("canary_notif_state: unproven");
    if closed == other {
        return false;
    }
    if closed {
        stdout.contains("canary_sigkill: USER_NOTIF")
            && stdout.contains("canary_sigkill_authority: user_notif")
    } else {
        stdout.contains("canary_sigkill: EPERM")
            && !stdout.contains("canary_sigkill: USER_NOTIF")
            && stdout.contains("canary_sigkill_authority: seccomp_errno")
            && !stdout.contains("canary_sigkill_authority: user_notif")
    }
}

struct ChildOut {
    code: i32,
    stdout: String,
    stderr: String,
}

fn spawn_deny(root: &Path, fifo: &Path, beat: &File) -> Result<ChildOut> {
    let exe = std::env::current_exe().context("current_exe")?;
    let mut child = Command::new(exe)
        .args(std::env::args().skip(1))
        .env("SKYE_LL_ROLE", "deny-mkdir")
        .env("SKYE_LL_ROOT", root)
        .env("SKYE_SIGIO_PROBE", "1")
        .env("SKYE_HEARTBEAT_PATH", fifo)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn landlock role deny-mkdir")?;
    if !fifo_has_beat(beat, Duration::from_secs(5))? {
        let _ = child.kill();
        let output = child.wait_with_output().context("reap deny-mkdir")?;
        bail!(
            "heartbeat byte did not arrive\nstdout:{}\nstderr:{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let pid = rustix::process::Pid::from_raw(child.id() as i32).context("child pid")?;
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)
        .context("signal child SIGTERM")?;
    let output = child.wait_with_output().context("wait deny-mkdir")?;
    Ok(ChildOut {
        code: output.status.code().unwrap_or(EX_SANDBOX_MISCONFIGURED),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn open_heartbeat_fifo(path: &Path) -> Result<File> {
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        path,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .context("mkfifo heartbeat")?;
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    opts.custom_flags(libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOFOLLOW);
    opts.open(path).context("open heartbeat read end")
}

fn fifo_has_beat(beat: &File, budget: Duration) -> Result<bool> {
    let mut beat = beat.try_clone().context("clone heartbeat read")?;
    let start = Instant::now();
    let mut buf = Vec::new();
    while start.elapsed() < budget {
        let mut tmp = [0u8; 64];
        match beat.read(&mut tmp) {
            Ok(0) => std::thread::sleep(Duration::from_millis(20)),
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"beat") {
                    return Ok(true);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(err).context("read heartbeat"),
        }
    }
    Ok(false)
}

fn spawn_role(role: &str, root: &Path) -> Result<ChildOut> {
    let exe = std::env::current_exe().context("current_exe")?;
    let output = Command::new(exe)
        .args(std::env::args().skip(1))
        .env("SKYE_LL_ROLE", role)
        .env("SKYE_LL_ROOT", root)
        .output()
        .with_context(|| format!("spawn landlock role {role}"))?;
    Ok(ChildOut {
        code: output.status.code().unwrap_or(EX_SANDBOX_MISCONFIGURED),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn run_role(role: &str) -> Result<i32> {
    let root = PathBuf::from(std::env::var("SKYE_LL_ROOT").context("SKYE_LL_ROOT")?);
    let lock = root.join(".watchdog.lock");
    match role {
        "deny-mkdir" => {
            assert_rewrite_attempt_detected(&root)?;
            println!("append_rewrite: detected");
            let receiver = SignalReceiver::open().context("signalfd")?;
            match confine(&root, &root.join(".quarantine"), &lock, false) {
                Ok(report) => {
                    report.write_lines(&mut std::io::stdout())?;
                    let _ = std::io::stdout().flush();
                    let sig = wait_signalfd(&receiver, Duration::from_secs(5))
                        .context("signalfd wait")?;
                    match sig {
                        Some(sig) if sig == libc::SIGTERM => {
                            println!("signalfd: SIGTERM");
                            Ok(0)
                        }
                        Some(sig) => {
                            bail!("signalfd delivered {sig}, not SIGTERM")
                        }
                        None => bail!(
                            "signalfd did not receive SIGTERM; cooperative signals were not pulled into the receiver"
                        ),
                    }
                }
                Err(err) => {
                    eprintln!("{err:#}");
                    Ok(confinement_exit_code(&err).unwrap_or(EX_SANDBOX_MISCONFIGURED))
                }
            }
        }
        "grant-mkdir" => match confine_granting_mkdir(&root, &lock) {
            Ok(()) => {
                println!("restrict_self: 0");
                println!("mkdir_grant: ok");
                Ok(0)
            }
            Err(err) => {
                eprintln!("{err:#}");
                Ok(confinement_exit_code(&err).unwrap_or(EX_SANDBOX_MISCONFIGURED))
            }
        },
        other => {
            bail!("unknown landlock role {other}")
        }
    }
}

/// Clears `O_APPEND` on a throwaway descriptor and requires the verifier to notice.
fn assert_rewrite_attempt_detected(dir: &Path) -> Result<()> {
    let path = dir.join(".append-probe");
    let mut file = open_alert_append(&path)?;
    write_append_checked(&mut file, b"one\n")?;
    let flags = rustix::fs::fcntl_getfl(&file).context("fcntl F_GETFL")?;
    let cleared = flags.difference(rustix::fs::OFlags::APPEND);
    rustix::fs::fcntl_setfl(&file, cleared).context("fcntl F_SETFL")?;
    match write_append_checked(&mut file, b"two\n") {
        Ok(()) => bail!(
            "landlock: policy misconfigured: append rewrite was not detected; refusing to run unprotected"
        ),
        Err(err) => {
            let msg = format!("{err:#}");
            if msg.contains("O_APPEND") || msg.contains("monotonic") {
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "skye-lane-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn enosys_kernel_refuses_every_lane_without_claiming_restrict_self() {
        if !matches!(
            landlock_abi::probe(),
            Err(landlock_abi::ProbeError::NotBuilt)
        ) {
            eprintln!("kernel has Landlock; bins/integrity lane test is the enforcement proof");
            return;
        }
        assert_eq!(landlock_selftest("deny"), EX_SANDBOX_UNAVAILABLE);
        assert_eq!(landlock_selftest("enforce"), EX_SANDBOX_UNAVAILABLE);
        assert_eq!(landlock_selftest("degrade"), EX_SANDBOX_UNAVAILABLE);
    }

    #[test]
    fn rewrite_attempt_is_detected_without_landlock() {
        let dir = temp_dir("append");
        assert_rewrite_attempt_detected(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sigkill_authority_is_named_and_does_not_collapse() {
        let closed = "\
canary_notif_state: closed
canary_sigkill: USER_NOTIF
canary_sigkill_authority: user_notif
";
        assert!(signal_evidence_matches(closed));
        let errno = "\
canary_notif_state: replied
canary_sigkill: EPERM
canary_sigkill_authority: seccomp_errno
";
        assert!(signal_evidence_matches(errno));
        let collapsed = "\
canary_notif_state: replied
canary_sigkill: EPERM
";
        assert!(!signal_evidence_matches(collapsed));
        let crossed = "\
canary_notif_state: closed
canary_sigkill: USER_NOTIF
canary_sigkill_authority: seccomp_errno
";
        assert!(!signal_evidence_matches(crossed));
        let claimed = "\
canary_notif_state: poll
canary_sigkill: EPERM
canary_sigkill_authority: user_notif
";
        assert!(!signal_evidence_matches(claimed));
    }
}
