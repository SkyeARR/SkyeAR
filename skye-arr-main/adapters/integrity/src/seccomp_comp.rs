//! Compensating seccomp filters.
//!
//! Classic BPF cannot read a `sockaddr_un`, so an empty `sun_path` allowlist
//! is implemented as "deny every `connect`". UDP is denied at
//! `socket(AF_INET|AF_INET6, SOCK_DGRAM)`, including the flag bits via a
//! masked compare.
//!
//! Signal sending is not decided here. `signal_lane` installs
//! `SECCOMP_RET_USER_NOTIF` and a process forked before Landlock answers
//! `-EPERM`. `SECCOMP_RET_TRAP` is only installed by the precedence test:
//! it outranks user notification, so stacking it would hide the supervisor.
//!
//! Posture: Compensating filters. An empty unix-socket allowlist denies every connect. This is not a trading control and skye does not load it.

use anyhow::{Context, Result};
use seccompiler::{
    SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
    TargetArch, apply_filter,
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
    rules.insert(libc::SYS_io_uring_setup, Vec::new());
    rules.insert(libc::SYS_io_uring_enter, Vec::new());
    rules.insert(libc::SYS_io_uring_register, Vec::new());
    apply(rules, SeccompAction::Errno(libc::EPERM as u32), arch)
}

/// Hands the kill and SIGIO-arming syscalls to the broker started before
/// `restrict_self`. This process does not keep the listener. Only when this
/// kernel's addfd state machine was classified `closed`.
pub(crate) fn install_signal_boundary() -> Result<()> {
    signal_lane::install_user_notif_handoff().context("seccomp user notification")
}

/// Same denials as [`install_signal_boundary`], returned by the kernel.
/// No broker and no notification fd. This is the compensating control when
/// the addfd machine is not `closed`.
pub(crate) fn install_errno_signal_boundary() -> Result<()> {
    signal_lane::install_errno_signal_filter().context("seccomp errno signal filter")
}

/// Stacks `SECCOMP_RET_TRAP` on the kill syscalls. Not used in production.
/// The kernel prefers this action over `SECCOMP_RET_USER_NOTIF`.
#[cfg(test)]
pub(crate) fn install_kill_trap_for_precedence_test() -> Result<()> {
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
    apply(kill_rules, SeccompAction::Trap, arch)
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

fn udp_rule(family: i32) -> Result<SeccompRule> {
    let family = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, family as u64)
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
            let path =
                std::env::temp_dir().join(format!("skyearr-unlisted-{}.sock", std::process::id()));
            let addr = match rustix::net::SocketAddrUnix::new(&path) {
                Ok(addr) => addr,
                Err(_) => std::process::exit(7),
            };
            let connect = rustix::net::connect(&sock, &addr);
            let udp_denied = matches!(udp, Err(err) if err.raw_os_error() == libc::EPERM);
            let udp6_denied = matches!(udp6, Err(err) if err.raw_os_error() == libc::EPERM);
            let connect_denied = matches!(connect, Err(err) if err.raw_os_error() == libc::EPERM);
            // libc truncates `int` arguments before the syscall. The filter
            // loads 32 bits, so the high half must still be denied.
            let high = signal_lane::probe_socket_high_bit();
            let high_denied = matches!(high, Ok(err) if err == libc::EPERM);
            let io_uring = signal_lane::probe_io_uring();
            let io_uring_setup_denied = io_uring.setup == libc::EPERM;
            let io_uring_enter_denied = io_uring.enter == libc::EPERM;
            let io_uring_register_denied = io_uring.register == libc::EPERM;
            std::process::exit(
                if udp_denied && udp6_denied && connect_denied && high_denied
                    && io_uring_setup_denied && io_uring_enter_denied && io_uring_register_denied
                {
                    42
                } else {
                    9
                },
            );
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
            "seccomp child failed: {status:?} (assert_socket_dgram_EPERM, assert_connect_to_unlisted_path_EPERM, assert_io_uring_EPERM)"
        );
    }

    #[test]
    fn errno_filter_denies_kill_and_fcntl_without_a_broker() {
        if std::env::var("SKYE_ERRNO_CHILD").ok().as_deref() == Some("1") {
            if install_errno_signal_boundary().is_err() {
                std::process::exit(8);
            }
            if signal_lane::veto_broker_pid().is_ok() {
                std::process::exit(9);
            }
            let parent = match rustix::process::getppid() {
                Some(pid) => pid,
                None => std::process::exit(7),
            };
            let kill = rustix::process::kill_process(parent, rustix::process::Signal::KILL);
            let kill_eperm = matches!(kill, Err(err) if err.raw_os_error() == libc::EPERM);
            let probe = match signal_lane::probe_fcntl_owner() {
                Ok(probe) => probe,
                Err(_) => std::process::exit(7),
            };
            let fcntl_ok = probe.setown == libc::EPERM
                && probe.setown_ex == libc::EPERM
                && probe.setsig == libc::EPERM
                && probe.setfl_async == libc::EPERM
                && probe.setfl_nonblock == 0;
            let group = signal_lane::probe_sigio_group();
            let group_ok = matches!(
                group,
                Ok(probe)
                    if probe.setsig == libc::EPERM
                        && probe.setown == libc::EPERM
                        && probe.setfl_async == libc::EPERM
            );
            let ioctl = signal_lane::probe_sigio_ioctl();
            let ioctl_ok = matches!(
                ioctl,
                Ok(probe) if probe.setown == libc::EPERM && probe.async_ == libc::EPERM
            );
            let high = signal_lane::probe_fcntl_high_bit();
            let high_ok = matches!(high, Ok(err) if err == libc::EPERM);
            if !(kill_eperm && fcntl_ok && group_ok && ioctl_ok && high_ok) {
                eprintln!("kill={kill:?} fcntl={probe:?} group={group:?} ioctl={ioctl:?} high={high:?}");
                std::process::exit(9);
            }
            std::process::exit(42);
        }

        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(exe)
            .env("SKYE_ERRNO_CHILD", "1")
            .arg("--exact")
            .arg("seccomp_comp::tests::errno_filter_denies_kill_and_fcntl_without_a_broker")
            .arg("--test-threads=1")
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(42),
            "errno-filter child failed: {status:?} (assert_errno_filter_when_notif_not_closed)"
        );
    }

    #[test]
    fn user_notif_denies_kill_and_fcntl_and_pidfd_is_not_trapped() {
        if std::env::var("SKYE_SIGNAL_CHILD").ok().as_deref() == Some("1") {
            if signal_lane::start_veto_broker().is_err() {
                std::process::exit(8);
            }
            let broker_pid = match signal_lane::veto_broker_pid() {
                Ok(pid) => pid,
                Err(_) => std::process::exit(8),
            };
            let broker = match rustix::process::Pid::from_raw(broker_pid) {
                Some(pid) => pid,
                None => std::process::exit(7),
            };
            // Opened before the filter so a later pidfd_getfd denial cannot
            // hide the listener-death check. The signal itself is not filtered.
            let broker_fd =
                match rustix::process::pidfd_open(broker, rustix::process::PidfdFlags::empty()) {
                    Ok(fd) => fd,
                    Err(_) => std::process::exit(7),
                };
            if install_signal_boundary().is_err() {
                std::process::exit(8);
            }
            let mut sleeper = match std::process::Command::new("sleep").arg("30").spawn() {
                Ok(child) => child,
                Err(_) => std::process::exit(7),
            };
            let pid = match rustix::process::Pid::from_raw(sleeper.id() as i32) {
                Some(pid) => pid,
                None => std::process::exit(7),
            };
            let pidfd = match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
            {
                Ok(fd) => fd,
                Err(_) => std::process::exit(7),
            };
            let probe = match signal_lane::probe_fcntl_owner() {
                Ok(probe) => probe,
                Err(_) => std::process::exit(7),
            };
            let fcntl_ok = probe.setown == libc::EPERM
                && probe.setown_ex == libc::EPERM
                && probe.setsig == libc::EPERM
                && probe.setfl_async == libc::EPERM
                && probe.setfl_nonblock == 0;
            let setown_veto = signal_lane::wait_for_veto(
                |line| {
                    signal_lane::veto_matches(line, libc::SYS_fcntl as i64, libc::F_SETOWN as u64)
                },
                std::time::Duration::from_secs(2),
            );
            let parent = match rustix::process::getppid() {
                Some(pid) => pid,
                None => std::process::exit(7),
            };
            let kill = rustix::process::kill_process(parent, rustix::process::Signal::KILL);
            let kill_veto = signal_lane::wait_for_veto(
                |line| signal_lane::veto_matches(line, libc::SYS_kill as i64, libc::SIGKILL as u64),
                std::time::Duration::from_secs(2),
            );
            let sent = rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::URG);
            let tamper = signal_lane::probe_broker_tamper(
                sleeper.id() as libc::pid_t,
                std::os::fd::AsRawFd::as_raw_fd(&pidfd),
            );
            let tamper_ok = tamper.ptrace == libc::EPERM
                && tamper.process_vm_write == libc::EPERM
                && tamper.pidfd_getfd == libc::EPERM;
            let group = signal_lane::probe_sigio_group();
            let group_ok = matches!(
                group,
                Ok(probe)
                    if probe.setsig == libc::EPERM
                        && probe.setown == libc::EPERM
                        && probe.setfl_async == libc::EPERM
            );
            let ioctl_owner = signal_lane::probe_sigio_ioctl_owner();
            let ioctl_owner_veto = signal_lane::wait_for_veto(
                |line| signal_lane::veto_matches(line, libc::SYS_ioctl as i64, 0x8902),
                std::time::Duration::from_secs(2),
            );
            let ioctl_async = signal_lane::probe_sigio_ioctl_async();
            let ioctl_async_veto = signal_lane::wait_for_veto(
                |line| signal_lane::veto_matches(line, libc::SYS_ioctl as i64, 0x5452),
                std::time::Duration::from_secs(2),
            );
            let ioctl_ok = matches!(ioctl_owner, Ok(code) if code == libc::EPERM)
                && matches!(ioctl_async, Ok(code) if code == libc::EPERM);
            let high = signal_lane::probe_fcntl_high_bit();
            let high_ok = matches!(high, Ok(err) if err == libc::EPERM);
            let killed_broker =
                rustix::process::pidfd_send_signal(&broker_fd, rustix::process::Signal::KILL);
            let _ = rustix::process::waitpid(Some(broker), rustix::process::WaitOptions::empty());
            let dead = rustix::process::kill_process(parent, rustix::process::Signal::KILL);
            let _ = rustix::process::pidfd_send_signal(&pidfd, rustix::process::Signal::KILL);
            let _ = sleeper.wait();
            let kill_eperm = matches!(kill, Err(err) if err.raw_os_error() == libc::EPERM);
            let listener_gone = matches!(dead, Err(err) if err.raw_os_error() == libc::ENOSYS);
            let ok = fcntl_ok
                && matches!(setown_veto, Ok(true))
                && kill_eperm
                && matches!(kill_veto, Ok(true))
                && sent.is_ok()
                && tamper_ok
                && group_ok
                && ioctl_ok
                && matches!(ioctl_owner_veto, Ok(true))
                && matches!(ioctl_async_veto, Ok(true))
                && high_ok
                && killed_broker.is_ok()
                && listener_gone;
            if !ok {
                eprintln!(
                    "fcntl={probe:?} setown_veto={setown_veto:?} kill={kill:?} kill_veto={kill_veto:?} sent={sent:?} tamper={tamper:?} group={group:?} ioctl={ioctl_owner:?}/{ioctl_async:?} ioctl_vetoes={ioctl_owner_veto:?}/{ioctl_async_veto:?} high={high:?} broker={killed_broker:?} dead={dead:?}"
                );
            }
            std::process::exit(if ok { 42 } else { 9 });
        }

        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(exe)
            .env("SKYE_SIGNAL_CHILD", "1")
            .arg("--exact")
            .arg("seccomp_comp::tests::user_notif_denies_kill_and_fcntl_and_pidfd_is_not_trapped")
            .arg("--test-threads=1")
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(42),
            "user-notif child failed: {status:?} (assert_kill_user_notif, assert_fcntl_setown_eperm, assert_broker_tamper_eperm, assert_kill_enosys_when_listener_closed)"
        );
    }

    #[test]
    fn trap_outranks_user_notif_and_the_supervisor_is_not_asked() {
        if std::env::var("SKYE_TRAP_CHILD").ok().as_deref() == Some("1") {
            if signal_lane::start_veto_broker().is_err()
                || install_signal_boundary().is_err()
                || install_kill_trap_for_precedence_test().is_err()
            {
                std::process::exit(8);
            }
            let parent = match rustix::process::getppid() {
                Some(pid) => pid,
                None => std::process::exit(7),
            };
            let kill = rustix::process::kill_process(parent, rustix::process::Signal::KILL);
            let trapped = signal_lane::take_sigsys();
            let veto = signal_lane::wait_for_veto(
                |line| signal_lane::veto_matches(line, libc::SYS_kill as i64, libc::SIGKILL as u64),
                std::time::Duration::from_millis(200),
            );
            let trap_won = kill.is_err()
                && trapped.is_some_and(|ev| {
                    ev.syscall == libc::SYS_kill as i32 && ev.arg1 == libc::SIGKILL as u64
                })
                && matches!(veto, Ok(false));
            std::process::exit(if trap_won { 42 } else { 9 });
        }

        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(exe)
            .env("SKYE_TRAP_CHILD", "1")
            .arg("--exact")
            .arg("seccomp_comp::tests::trap_outranks_user_notif_and_the_supervisor_is_not_asked")
            .arg("--test-threads=1")
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(42),
            "precedence child failed: {status:?} (TRAP must outrank USER_NOTIF)"
        );
    }
}
