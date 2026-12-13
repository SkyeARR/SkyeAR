//! Supervisor veto for signal and SIGIO-arming syscalls.
//!
//! `SECCOMP_RET_USER_NOTIF` blocks the calling thread inside the kernel and
//! asks a different process what to do. That process is forked before
//! Landlock, so it is not in the sandbox. It holds the notification fd.
//! The sandboxed process does not. Every notified syscall is answered with
//! `error = -EPERM` after `SECCOMP_IOCTL_NOTIF_ID_VALID`. The kernel copies
//! that field into the return register, so a positive errno would look like
//! success and the SIGIO arming calls would appear to have landed. There is
//! no allow path and `flags` is never `SECCOMP_USER_NOTIF_FLAG_CONTINUE`.
//!
//! The same filter returns `EPERM` for `ptrace`, `process_vm_readv`,
//! `process_vm_writev`, and `pidfd_getfd`. Those do not go through Landlock.
//! A parent can otherwise attach to this broker or duplicate its listener
//! and answer the notification itself. The broker also sets itself
//! non-dumpable so `/proc/<pid>/mem` is not a same-uid write.
//!
//! `SECCOMP_RET_TRAP` is a higher-precedence action. If a trap filter is
//! stacked on the same syscall, the kernel delivers `SIGSYS` to the sender
//! and the supervisor is never asked. Production does not install that
//! trap. The precedence test does, and it checks that the veto pipe stays
//! empty. If this broker dies, the kernel returns `ENOSYS` and the syscall
//! does not run.
//!
//! Posture: SECCOMP_RET_USER_NOTIF asks a different process. That process is forked before the filter is installed. A veto here is not a trading halt.

#![allow(unsafe_op_in_unsafe_fn)]

use std::io;
use std::os::fd::RawFd;
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct ParentSide {
    sock: RawFd,
    report: RawFd,
    broker: libc::pid_t,
    pending: Vec<u8>,
}

static PARENT: Mutex<Option<ParentSide>> = Mutex::new(None);

/// Forks the veto process and leaves it blocked until the listener fd arrives.
///
/// Call this before `restrict_self`. The child path uses only libc, then
/// `_exit`, so it does not run Rust destructors.
pub fn start_veto_broker() -> io::Result<()> {
    {
        let guard = PARENT.lock().unwrap_or_else(|err| err.into_inner());
        if guard.is_some() {
            return Err(io::Error::other("veto broker is already running"));
        }
    }
    // SAFETY: socketpair and pipe2 return owned fds. fork is followed in the
    // child by libc only. The parent stores the fds after fork returns.
    let started = unsafe { fork_broker() }?;
    let mut guard = PARENT.lock().unwrap_or_else(|err| err.into_inner());
    if guard.is_some() {
        unsafe {
            libc::close(started.sock);
            libc::close(started.report);
        }
        return Err(io::Error::other("veto broker is already running"));
    }
    *guard = Some(ParentSide {
        sock: started.sock,
        report: started.report,
        broker: started.broker,
        pending: Vec::new(),
    });
    Ok(())
}

/// Pid of the veto process. Valid after [`start_veto_broker`] and until it exits.
pub fn veto_broker_pid() -> io::Result<libc::pid_t> {
    let guard = PARENT.lock().unwrap_or_else(|err| err.into_inner());
    guard
        .as_ref()
        .map(|side| side.broker)
        .ok_or_else(|| io::Error::other("veto broker was not started"))
}

/// Installs the user-notification filter and passes the listener to the broker.
///
/// The local copy of the listener is closed. A later `kill` blocks until the
/// broker answers. If the broker is gone, the kernel returns `ENOSYS` and
/// the syscall does not run.
pub fn install_user_notif_handoff() -> io::Result<()> {
    let sock = {
        let guard = PARENT.lock().unwrap_or_else(|err| err.into_inner());
        guard
            .as_ref()
            .map(|side| side.sock)
            .ok_or_else(|| io::Error::other("veto broker was not started"))?
    };
    // SAFETY: the filter is a classic BPF program over seccomp_data. The
    // listener fd is sent with SCM_RIGHTS and then closed.
    unsafe { install_and_send(sock) }
}

/// Reads veto lines until `want` matches one of them, or `budget` elapses.
pub fn wait_for_veto(want: impl Fn(&str) -> bool, budget: Duration) -> io::Result<bool> {
    let start = Instant::now();
    let mut held = String::new();
    loop {
        let mut guard = PARENT.lock().unwrap_or_else(|err| err.into_inner());
        let Some(side) = guard.as_mut() else {
            return Err(io::Error::other("veto broker was not started"));
        };
        let report = side.report;
        let pending = &mut side.pending;
        // SAFETY: report is the read end opened by fork_broker. O_NONBLOCK
        // was set on this end only.
        unsafe { drain_report(report, pending)? };
        while let Some(pos) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=pos).collect();
            held.push_str(&String::from_utf8_lossy(&line));
        }
        drop(guard);
        if held.lines().any(&want) {
            return Ok(true);
        }
        if start.elapsed() >= budget {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Started {
    sock: RawFd,
    report: RawFd,
    broker: libc::pid_t,
}

unsafe fn fork_broker() -> io::Result<Started> {
    let mut sv = [0; 2];
    if libc::socketpair(
        libc::AF_UNIX,
        libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
        0,
        sv.as_mut_ptr(),
    ) != 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut pipefd = [0; 2];
    if libc::pipe2(pipefd.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
        let err = io::Error::last_os_error();
        libc::close(sv[0]);
        libc::close(sv[1]);
        return Err(err);
    }
    let flags = libc::fcntl(pipefd[0], libc::F_GETFL);
    if flags < 0 || libc::fcntl(pipefd[0], libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
        let err = io::Error::last_os_error();
        libc::close(sv[0]);
        libc::close(sv[1]);
        libc::close(pipefd[0]);
        libc::close(pipefd[1]);
        return Err(err);
    }
    let pid = libc::fork();
    if pid < 0 {
        let err = io::Error::last_os_error();
        libc::close(sv[0]);
        libc::close(sv[1]);
        libc::close(pipefd[0]);
        libc::close(pipefd[1]);
        return Err(err);
    }
    if pid == 0 {
        libc::close(sv[0]);
        libc::close(pipefd[0]);
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
        if libc::getppid() == 1 {
            libc::_exit(0);
        }
        broker_child(sv[1], pipefd[1]);
    }
    libc::close(sv[1]);
    libc::close(pipefd[1]);
    Ok(Started {
        sock: sv[0],
        report: pipefd[0],
        broker: pid,
    })
}

unsafe fn broker_child(sock: RawFd, report: RawFd) -> ! {
    // Same-uid parent must not open /proc/<pid>/mem and rewrite the answer.
    libc::prctl(libc::PR_SET_DUMPABLE, 0);
    // Blocked signals do not interrupt NOTIF_RECV or NOTIF_SEND. SIGKILL
    // and the parent's death signal still land. This is not a substitute
    // for the kernel state-machine canary.
    let mut blocked: libc::sigset_t = std::mem::zeroed();
    libc::sigfillset(&mut blocked);
    libc::sigprocmask(libc::SIG_BLOCK, &blocked, std::ptr::null_mut());
    let listener = match recv_fd(sock) {
        Ok(fd) => fd,
        Err(code) => libc::_exit(code),
    };
    libc::close(sock);
    veto_loop(listener, report);
}

unsafe fn recv_fd(sock: RawFd) -> Result<RawFd, i32> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr() as *mut libc::c_void,
        iov_len: 1,
    };
    let mut cbuf = [0u64; 16];
    let mut msg: libc::msghdr = std::mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = std::mem::size_of_val(&cbuf) as _;
    let n = libc::recvmsg(sock, &mut msg, 0);
    if n < 0 {
        return Err(73);
    }
    let hdr = libc::CMSG_FIRSTHDR(&msg);
    if hdr.is_null() {
        return Err(74);
    }
    let fd = std::ptr::read_unaligned(libc::CMSG_DATA(hdr) as *const RawFd);
    if fd < 0 {
        return Err(75);
    }
    Ok(fd)
}

unsafe fn veto_loop(listener: RawFd, report: RawFd) -> ! {
    loop {
        let mut notif: libc::seccomp_notif = std::mem::zeroed();
        let rc = libc::ioctl(listener, libc::SECCOMP_IOCTL_NOTIF_RECV, &mut notif);
        if rc < 0 {
            let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            libc::_exit(0);
        }
        let mut id = notif.id;
        if libc::ioctl(listener, libc::SECCOMP_IOCTL_NOTIF_ID_VALID, &mut id) < 0 {
            continue;
        }
        // The kernel writes `error` into the syscall return register as-is.
        // -EPERM is the failure. A positive EPERM is the success value 1,
        // which is how F_SETOWN would look installed. flags stays 0: CONTINUE
        // would run the syscall in the sandbox.
        let resp = libc::seccomp_notif_resp {
            id: notif.id,
            val: 0,
            error: -(libc::EPERM as i32),
            flags: 0,
        };
        if libc::ioctl(listener, libc::SECCOMP_IOCTL_NOTIF_SEND, &resp) < 0 {
            // EINPROGRESS means the notification is stuck replied. Writing
            // the veto line would claim a refusal the tracee did not receive.
            libc::_exit(6);
        }
        write_veto(
            report,
            notif.data.nr,
            notif.data.args[0],
            notif.data.args[1],
        );
    }
}

unsafe fn write_veto(fd: RawFd, nr: i32, arg0: u64, arg1: u64) {
    let mut buf = [0u8; 80];
    let mut i = 0;
    buf[i] = b'v';
    i += 1;
    buf[i] = b' ';
    i += 1;
    push_i64(&mut buf, &mut i, nr as i64);
    buf[i] = b' ';
    i += 1;
    push_u64(&mut buf, &mut i, arg0);
    buf[i] = b' ';
    i += 1;
    push_u64(&mut buf, &mut i, arg1);
    buf[i] = b'\n';
    i += 1;
    let mut off = 0;
    while off < i {
        let n = libc::write(fd, buf[off..].as_ptr() as *const libc::c_void, i - off);
        if n < 0 {
            let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            return;
        }
        off += n as usize;
    }
}

fn push_i64(buf: &mut [u8], i: &mut usize, n: i64) {
    if n < 0 {
        buf[*i] = b'-';
        *i += 1;
        push_u64(buf, i, n.unsigned_abs());
    } else {
        push_u64(buf, i, n as u64);
    }
}

fn push_u64(buf: &mut [u8], i: &mut usize, mut n: u64) {
    let mut tmp = [0u8; 20];
    let mut t = 0;
    if n == 0 {
        tmp[0] = b'0';
        t = 1;
    } else {
        while n > 0 {
            tmp[t] = b'0' + (n % 10) as u8;
            t += 1;
            n /= 10;
        }
    }
    while t > 0 {
        t -= 1;
        buf[*i] = tmp[t];
        *i += 1;
    }
}

unsafe fn drain_report(fd: RawFd, pending: &mut Vec<u8>) -> io::Result<()> {
    let mut buf = [0u8; 256];
    loop {
        let n = libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Ok(());
        }
        pending.extend_from_slice(&buf[..n as usize]);
    }
}

unsafe fn install_and_send(sock: RawFd) -> io::Result<()> {
    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut prog = kill_and_fcntl_prog(libc::SECCOMP_RET_USER_NOTIF);
    let mut fprog = libc::sock_fprog {
        len: prog.len() as libc::c_ushort,
        filter: prog.as_mut_ptr(),
    };
    let fd = libc::syscall(
        libc::SYS_seccomp,
        libc::SECCOMP_SET_MODE_FILTER,
        libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
        &mut fprog,
    );
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let send = send_fd(sock, fd as RawFd);
    libc::close(fd as RawFd);
    libc::close(sock);
    send
}

unsafe fn send_fd(sock: RawFd, fd: RawFd) -> io::Result<()> {
    let mut byte = [1u8];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr() as *mut libc::c_void,
        iov_len: 1,
    };
    let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as libc::c_uint) as usize;
    let mut cbuf = [0u64; 8];
    let mut msg: libc::msghdr = std::mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space as _;
    let hdr = libc::CMSG_FIRSTHDR(&msg);
    if hdr.is_null() {
        return Err(io::Error::other("cmsg header"));
    }
    (*hdr).cmsg_level = libc::SOL_SOCKET;
    (*hdr).cmsg_type = libc::SCM_RIGHTS;
    (*hdr).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as libc::c_uint) as _;
    std::ptr::write_unaligned(libc::CMSG_DATA(hdr) as *mut RawFd, fd);
    msg.msg_controllen = (*hdr).cmsg_len;
    let n = libc::sendmsg(sock, &msg, 0);
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Direct `EPERM` for the same syscalls the broker would answer.
///
/// Used when this kernel's addfd state machine is not `closed`. There is no
/// listener and no `SECCOMP_ADDFD_FLAG_SEND`, so the interrupted-reply race
/// does not exist. The kernel writes `-EPERM` itself.
pub fn install_errno_signal_filter() -> io::Result<()> {
    // SAFETY: the program is the production filter with ERRNO instead of
    // USER_NOTIF. No fd is installed in another task.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut prog = kill_and_fcntl_prog(libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32));
        let mut fprog = libc::sock_fprog {
            len: prog.len() as libc::c_ushort,
            filter: prog.as_mut_ptr(),
        };
        let rc = libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &mut fprog,
        );
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn stmt(code: u32, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

fn kill_and_fcntl_prog(matched: u32) -> Vec<libc::sock_filter> {
    const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
    const OFF_NR: u32 = 0;
    const OFF_ARCH: u32 = 4;
    const OFF_ARG1: u32 = 24;
    const OFF_ARG2: u32 = 32;
    let ld = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let jeq = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let jset = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    let user = matched;
    let allow = libc::SECCOMP_RET_ALLOW;
    let kill = libc::SECCOMP_RET_KILL_PROCESS;
    let eperm = libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32);
    let mut prog = vec![
        stmt(ld, OFF_ARCH),
        jump(jeq, AUDIT_ARCH_X86_64, 1, 0),
        stmt(ret, kill),
        stmt(ld, OFF_NR),
    ];
    for nr in [
        libc::SYS_kill,
        libc::SYS_tkill,
        libc::SYS_tgkill,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
    ] {
        prog.push(jump(jeq, nr as u32, 0, 1));
        prog.push(stmt(ret, user));
    }
    // Not Landlock-mediated. Denying them here is what keeps the listener
    // in the broker: ptrace and process_vm write its memory, pidfd_getfd
    // duplicates the notification fd back into the sandbox.
    for nr in [
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
    ] {
        prog.push(jump(jeq, nr as u32, 0, 1));
        prog.push(stmt(ret, eperm));
    }
    // ioctl(2) aliases F_SETOWN/SIOCSPGRP and FIOASYNC for file descriptors
    // that support SIGIO; deny these alternate arms as well.
    const IOCTL_OWNER_SKIP: usize = 8;
    const _: () = assert!(IOCTL_OWNER_SKIP <= u8::MAX as usize);
    prog.push(jump(
        jeq,
        libc::SYS_ioctl as u32,
        0,
        IOCTL_OWNER_SKIP as u8,
    ));
    prog.push(stmt(ld, OFF_ARG1));
    // FIOSETOWN (0x8901), SIOCSPGRP (0x8902), FIOASYNC (0x5452).
    for request in [0x8901u32, 0x8902u32, 0x5452u32] {
        prog.push(jump(jeq, request, 0, 1));
        prog.push(stmt(ret, user));
    }
    prog.push(stmt(ret, allow));
    // not fcntl: skip the owner tail and land on the ALLOW that follows it.
    // The skip is the tail's length. A longer or shorter tail does not
    // compile against FCNTL_OWNER_SKIP, so F_SETOWN cannot fall through
    // to ALLOW because a literal offset was left behind.
    const FCNTL_OWNER_SKIP: usize = 11;
    const _: () = assert!(FCNTL_OWNER_SKIP <= u8::MAX as usize);
    let owner: [libc::sock_filter; FCNTL_OWNER_SKIP] = [
        stmt(ld, OFF_ARG1),
        jump(jeq, libc::F_SETOWN as u32, 0, 1),
        stmt(ret, user),
        jump(jeq, crate::F_SETOWN_EX as u32, 0, 1),
        stmt(ret, user),
        jump(jeq, crate::F_SETSIG as u32, 0, 1),
        stmt(ret, user),
        jump(jeq, libc::F_SETFL as u32, 0, 3),
        stmt(ld, OFF_ARG2),
        jump(jset, libc::O_ASYNC as u32, 0, 1),
        stmt(ret, user),
    ];
    prog.push(jump(jeq, libc::SYS_fcntl as u32, 0, FCNTL_OWNER_SKIP as u8));
    prog.extend(owner);
    prog.push(stmt(ret, allow));
    prog
}

/// True when a veto line names this syscall and second argument.
pub fn veto_matches(line: &str, nr: i64, arg1: u64) -> bool {
    let mut parts = line.split_whitespace();
    if parts.next() != Some("v") {
        return false;
    }
    let Some(got_nr) = parts.next().and_then(|s| s.parse::<i64>().ok()) else {
        return false;
    };
    let Some(_arg0) = parts.next() else {
        return false;
    };
    let Some(got_arg1) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    got_nr == nr && got_arg1 == arg1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fcntl_false_edge_lands_on_allow() {
        let prog = kill_and_fcntl_prog(libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32));
        let jeq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
        let fcntl_at = prog
            .iter()
            .position(|insn| insn.code == jeq && insn.k == libc::SYS_fcntl as u32)
            .expect("fcntl compare");
        let skip = prog[fcntl_at].jf as usize;
        let land = fcntl_at + 1 + skip;
        assert_eq!(
            land + 1,
            prog.len(),
            "false edge must be the final instruction"
        );
        assert_eq!(prog[land].k, libc::SECCOMP_RET_ALLOW);
        assert_eq!(prog[land].code, (libc::BPF_RET | libc::BPF_K) as u16);
    }
}
