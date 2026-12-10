//! Compensating seccomp filters.
//!
//! Classic BPF cannot read a `sockaddr_un`, so an empty `sun_path` allowlist
//! is implemented as "deny every `connect`". UDP is denied at
//! `socket(AF_INET|AF_INET6, SOCK_DGRAM)`, including the flag bits via a
//! masked compare.
//!
//! Signal sending is a second filter whose match action is `SECCOMP_RET_TRAP`.
//! `kill`, `tkill`, `tgkill`, `rt_sigqueueinfo`, and `rt_tgsigqueueinfo` raise
//! `SIGSYS` and do not run. `pidfd_send_signal` is not in that filter: it is
//! the only outbound signal path, and Landlock still scopes the recipient.
//!
//! A third filter returns `EPERM` for `fcntl` commands that arm `SIGIO`:
//! `F_SETOWN`, `F_SETOWN_EX`, `F_SETSIG`, and `F_SETFL` when `O_ASYNC` is set.
//! Other `fcntl` commands, including `F_SETFL` without `O_ASYNC`, stay allowed.
//!
//! Each filter's mismatch action is allow. Filters stack; the strictest
//! matching action wins.

use anyhow::{Context, Result};
use seccompiler::{
    apply_filter, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};
use std::collections::BTreeMap;
use std::convert::TryInto;

/// Installs the UDP and pathname-unix compensating filter on this thread.
/// Threads created afterward inherit it. Existing threads do not: `confine`
/// refuses to run unless this process is still the only thread.
pub(crate) fn install_compensating_seccomp() -> Result<()> {
    let arch = arch()?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    rules.insert(
        libc::SYS_socket,
        vec![udp_rule(libc::AF_INET)?, udp_rule(libc::AF_INET6)?],
    );
    rules.insert(libc::SYS_connect, Vec::new());
    apply(rules, SeccompAction::Errno(libc::EPERM as u32), arch)
}

/// Installs the `SIGSYS` recorder, then the kill trap and the `fcntl` denials.
///
/// The recorder must be installed first. `SECCOMP_RET_TRAP` with a blocked
/// or default `SIGSYS` kills the thread instead of returning.
pub(crate) fn install_signal_boundary() -> Result<()> {
    signal_lane::install_sigsys_recorder().context("sigsys recorder")?;
    let arch = arch()?;
    let mut kill_rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for nr in [
        libc::SYS_kill,
        libc::SYS_tkill,
        libc::SYS_tgkill,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
    ] {
        kill_rules.insert(nr, Vec::new());
    }
    apply(kill_rules, SeccompAction::Trap, arch)?;
    let mut fcntl_rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    fcntl_rules.insert(libc::SYS_fcntl, owner_rules()?);
    apply(
        fcntl_rules,
        SeccompAction::Errno(libc::EPERM as u32),
        arch,
    )
}

fn arch() -> Result<TargetArch> {
    std::env::consts::ARCH
        .try_into()
        .context("seccomp: this architecture has no filter")
}

fn apply(
    rules: BTreeMap<i64, Vec<SeccompRule>>,
    matched: SeccompAction,
    arch: TargetArch,
) -> Result<()> {
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, matched, arch)
        .context("seccomp: build filter")?;
    let program: seccompiler::BpfProgram = filter.try_into().context("seccomp: compile filter")?;
    apply_filter(&program).context("seccomp: apply filter")?;
    Ok(())
}

fn owner_rules() -> Result<Vec<SeccompRule>> {
    let mut rules = Vec::new();
    for cmd in [libc::F_SETOWN, signal_lane::F_SETOWN_EX, signal_lane::F_SETSIG] {
        rules.push(eq_rule(1, cmd as u64)?);
    }
    let cmd = SeccompCondition::new(
        1,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Eq,
        libc::F_SETFL as u64,
    )
    .context("seccomp: F_SETFL condition")?;
    let async_bit = SeccompCondition::new(
        2,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::MaskedEq(libc::O_ASYNC as u64),
        libc::O_ASYNC as u64,
    )
    .context("seccomp: O_ASYNC condition")?;
    rules.push(SeccompRule::new(vec![cmd, async_bit]).context("seccomp: O_ASYNC rule")?);
    Ok(rules)
}

fn eq_rule(arg: u8, value: u64) -> Result<SeccompRule> {
    let cond = SeccompCondition::new(arg, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, value)
        .context("seccomp: fcntl condition")?;
    SeccompRule::new(vec![cond]).context("seccomp: fcntl rule")
}

fn udp_rule(family: i32) -> Result<SeccompRule> {
    let family = SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Eq,
        family as u64,
    )
    .context("seccomp: family condition")?;
    let kind = SeccompCondition::new(
        1,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::MaskedEq(0xf),
        libc::SOCK_DGRAM as u64,
    )
    .context("seccomp: datagram condition")?;
    SeccompRule::new(vec![family, kind]).context("seccomp: udp rule")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn socket_dgram_and_unlisted_connect_return_eperm() {
        if std::env::var("SKYE_SECCOMP_CHILD").ok().as_deref() == Some("1") {
            if install_compensating_seccomp().is_err() {
                std::process::exit(8);
            }
            let udp = rustix::net::socket(
                rustix::net::AddressFamily::INET,
                rustix::net::SocketType::DGRAM,
                None,
            );
            let udp6 = rustix::net::socket(
                rustix::net::AddressFamily::INET6,
                rustix::net::SocketType::DGRAM,
                Some(rustix::net::ipproto::UDP),
            );
            let stream = rustix::net::socket(
                rustix::net::AddressFamily::UNIX,
                rustix::net::SocketType::STREAM,
                None,
            );
            let Ok(sock) = stream else {
                std::process::exit(7);
            };
            let path = std::env::temp_dir().join(format!(
                "skyearr-unlisted-{}.sock",
                std::process::id()
            ));
            let addr = match rustix::net::SocketAddrUnix::new(&path) {
                Ok(addr) => addr,
                Err(_) => std::process::exit(7),
            };
            let connect = rustix::net::connect(&sock, &addr);
            let udp_denied = matches!(udp, Err(err) if err.raw_os_error() == libc::EPERM);
            let udp6_denied = matches!(udp6, Err(err) if err.raw_os_error() == libc::EPERM);
            let connect_denied = matches!(connect, Err(err) if err.raw_os_error() == libc::EPERM);
            std::process::exit(if udp_denied && udp6_denied && connect_denied {
                42
            } else {
                9
            });
        }

        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(exe)
            .env("SKYE_SECCOMP_CHILD", "1")
            .arg("--exact")
            .arg("seccomp_comp::tests::socket_dgram_and_unlisted_connect_return_eperm")
            .arg("--test-threads=1")
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(42),
            "seccomp child failed: {status:?} (assert_socket_dgram_EPERM, assert_connect_to_unlisted_path_EPERM)"
        );
    }

    #[test]
    fn kill_is_sigsys_and_fcntl_owner_is_eperm_and_pidfd_is_not_trapped() {
        if std::env::var("SKYE_SIGNAL_CHILD").ok().as_deref() == Some("1") {
            let mut sleeper = match std::process::Command::new("sleep").arg("30").spawn() {
                Ok(child) => child,
                Err(_) => std::process::exit(7),
            };
            let pid = match rustix::process::Pid::from_raw(sleeper.id() as i32) {
                Some(pid) => pid,
                None => {
                    let _ = sleeper.kill();
                    std::process::exit(7);
                }
            };
            let pidfd = match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
            {
                Ok(fd) => fd,
                Err(_) => {
                    let _ = sleeper.kill();
                    std::process::exit(7);
                }
            };
            if install_signal_boundary().is_err() {
                let _ = rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::KILL);
                let _ = sleeper.wait();
                std::process::exit(8);
            }
            let probe = match signal_lane::probe_fcntl_owner() {
                Ok(probe) => probe,
                Err(_) => std::process::exit(7),
            };
            let fcntl_ok = probe.setown == libc::EPERM
                && probe.setsig == libc::EPERM
                && probe.setfl_async == libc::EPERM
                && probe.setfl_nonblock == 0;
            let parent = match rustix::process::getppid() {
                Some(pid) => pid,
                None => std::process::exit(7),
            };
            let kill = rustix::process::kill_process(parent, rustix::process::Signal::KILL);
            let trapped = signal_lane::take_sigsys();
            let kill_denied = kill.is_err()
                && trapped.is_some_and(|ev| {
                    ev.syscall == libc::SYS_kill as i32 && ev.arg1 == libc::SIGKILL as u64
                });
            let sent = rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::URG);
            let _ = rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::KILL);
            let _ = sleeper.wait();
            std::process::exit(if fcntl_ok && kill_denied && sent.is_ok() {
                42
            } else {
                9
            });
        }

        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(exe)
            .env("SKYE_SIGNAL_CHILD", "1")
            .arg("--exact")
            .arg("seccomp_comp::tests::kill_is_sigsys_and_fcntl_owner_is_eperm_and_pidfd_is_not_trapped")
            .arg("--test-threads=1")
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(42),
            "signal boundary child failed: {status:?} (assert_kill_sigsys, assert_fcntl_setown_eperm, assert_pidfd_not_kill)"
        );
    }
}
