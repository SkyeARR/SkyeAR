//! Live classification of the user-notification state machine on this kernel.
//!
//! An interrupted `SECCOMP_IOCTL_NOTIF_ADDFD` with `SECCOMP_ADDFD_FLAG_SEND`
//! has two independent failures. The first leaves `knotif->state` at
//! `NOTIFY_REPLIED` with `error == 0` and `val == 0`: the tracee returns 0,
//! and a retry is `EINPROGRESS`. Restoring `NOTIFY_SENT` is a separate patch
//! from the one that must then `wake_up_poll` with `EPOLLOUT|EPOLLWRNORM`.
//! Shipping the restore alone leaves the supervisor blocked in `EPOLLET`.
//! A CVE id or a version string is not evidence either patch is in this kernel.
//!
//! `Closed` is returned only after an attempt actually entered that window
//! (the addfd ioctl returned `EINTR` after the tracee had been woken) and both
//! the state restore and the poll wake were observed. `SCHED_FIFO` is not
//! available here. The tracee is `SCHED_IDLE` on one CPU. A normal-priority
//! helper is already runnable on that CPU, so when this thread blocks, the
//! helper runs instead of the idle tracee, delivers one signal, and keeps
//! the CPU until the ioctl has returned. A `SIGALRM` backstop covers the
//! attempt whose signal was delivered before the ioctl. An addfd ioctl that
//! returns the installed fd did not enter the window.
//!
//! Posture: Classifies the user-notification state machine, including the interrupted ADDFD failure. It does not send and it does not sign.

#![allow(unsafe_op_in_unsafe_fn)]

use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicU32, Ordering};

/// What this kernel did with an interrupted atomic addfd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifClass {
    /// `NOTIFY_SENT` was restored and an `EPOLLOUT|EPOLLWRNORM` waiter was woken.
    Closed,
    /// State stayed `NOTIFY_REPLIED`. The restore to `SENT` was not observed.
    Replied,
    /// `SENT` was restored, but the waiter blocked across that edge was not woken.
    Poll,
    /// The window was not reached. An installed fd is this outcome, not a pass.
    Unproven,
}

impl std::fmt::Display for NotifClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NotifClass::Closed => "closed",
            NotifClass::Replied => "replied",
            NotifClass::Poll => "poll",
            NotifClass::Unproven => "unproven",
        })
    }
}

/// True only for [`NotifClass::Closed`].
pub fn user_notif_is_closed(class: NotifClass) -> bool {
    matches!(class, NotifClass::Closed)
}

/// Words for the exit-5 diagnostic. The short token is [`NotifClass`]'s `Display`.
pub fn notif_refusal(class: NotifClass) -> &'static str {
    match class {
        NotifClass::Closed => "closed",
        NotifClass::Replied => "replied: state stayed NOTIFY_REPLIED",
        NotifClass::Poll => "poll: SENT restored, EPOLLOUT|EPOLLWRNORM waiter not woken",
        NotifClass::Unproven => "unproven: interrupted addfd window was not entered",
    }
}

/// Runs the interrupted addfd window on this kernel.
pub fn probe_notif_state() -> io::Result<NotifClass> {
    // Entering the wait is a race against the idle tracee. A miss is not
    // evidence. The first real classification stops the loop.
    for _ in 0..160 {
        match unsafe { attempt() }? {
            Attempt::Replied => return Ok(NotifClass::Replied),
            Attempt::Poll => return Ok(NotifClass::Poll),
            Attempt::Closed => return Ok(NotifClass::Closed),
            Attempt::Again => {}
        }
    }
    Ok(NotifClass::Unproven)
}

enum Attempt {
    Closed,
    Replied,
    Poll,
    Again,
}

struct Fds {
    memfd: RawFd,
    listener: RawFd,
    result: RawFd,
    poll_read: RawFd,
    listen_dup: RawFd,
    page: *mut libc::c_void,
}

unsafe fn attempt() -> io::Result<Attempt> {
    let memfd = libc::memfd_create(c"skye-notif".as_ptr(), 0);
    if memfd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut sv = [0; 2];
    if libc::socketpair(
        libc::AF_UNIX,
        libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
        0,
        sv.as_mut_ptr(),
    ) != 0
    {
        libc::close(memfd);
        return Err(io::Error::last_os_error());
    }
    let mut result = [0; 2];
    if libc::pipe2(result.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
        libc::close(memfd);
        libc::close(sv[0]);
        libc::close(sv[1]);
        return Err(io::Error::last_os_error());
    }
    let mut poll_rep = [0; 2];
    if libc::pipe2(poll_rep.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
        close_pipe(&sv);
        close_pipe(&result);
        libc::close(memfd);
        return Err(io::Error::last_os_error());
    }
    let page = libc::mmap(
        std::ptr::null_mut(),
        4096,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_SHARED | libc::MAP_ANONYMOUS,
        -1,
        0,
    );
    if page == libc::MAP_FAILED {
        let err = io::Error::last_os_error();
        close_pipe(&sv);
        close_pipe(&result);
        close_pipe(&poll_rep);
        libc::close(memfd);
        return Err(err);
    }
    let flag = page as *mut AtomicU32;
    std::ptr::write(flag, AtomicU32::new(0));

    let tracee = libc::fork();
    if tracee < 0 {
        let err = io::Error::last_os_error();
        libc::munmap(page, 4096);
        close_pipe(&sv);
        close_pipe(&result);
        close_pipe(&poll_rep);
        libc::close(memfd);
        return Err(err);
    }
    if tracee == 0 {
        libc::close(sv[0]);
        libc::close(result[0]);
        libc::close(poll_rep[0]);
        libc::close(poll_rep[1]);
        libc::close(memfd);
        libc::munmap(page, 4096);
        tracee_child(sv[1], result[1]);
    }
    libc::close(sv[1]);
    libc::close(result[1]);

    let listener = match recv_fd(sv[0]) {
        Some(fd) => fd,
        None => {
            reap(tracee);
            libc::munmap(page, 4096);
            libc::close(sv[0]);
            libc::close(result[0]);
            close_pipe(&poll_rep);
            libc::close(memfd);
            return Err(io::Error::other("listener handoff failed"));
        }
    };
    libc::close(sv[0]);
    if !wait_readable(listener, 1000) {
        reap(tracee);
        libc::munmap(page, 4096);
        libc::close(listener);
        libc::close(result[0]);
        close_pipe(&poll_rep);
        libc::close(memfd);
        return Err(io::Error::other("tracee never notified"));
    }
    let mut notif: libc::seccomp_notif = std::mem::zeroed();
    if libc::ioctl(listener, libc::SECCOMP_IOCTL_NOTIF_RECV, &mut notif) < 0 {
        let err = io::Error::last_os_error();
        reap(tracee);
        libc::munmap(page, 4096);
        libc::close(listener);
        libc::close(result[0]);
        close_pipe(&poll_rep);
        libc::close(memfd);
        return Err(err);
    }
    let before = voluntary_switches(tracee).unwrap_or(0);

    let listen_dup = libc::dup(listener);
    let waiter = if listen_dup >= 0 {
        fork_waiter(listen_dup, poll_rep[1])
    } else {
        -1
    };
    libc::close(poll_rep[1]);
    if waiter <= 0 || !consume_byte(poll_rep[0], 500) {
        if waiter > 0 {
            libc::kill(waiter, libc::SIGKILL);
            reap(waiter);
        }
        libc::kill(tracee, libc::SIGKILL);
        reap(tracee);
        drop_fds(Fds {
            memfd,
            listener,
            result: result[0],
            poll_read: poll_rep[0],
            listen_dup,
            page,
        });
        return Ok(Attempt::Again);
    }
    // The arm byte is written just before the waiter blocks. Let it enter
    // epoll_wait so the edge, if the kernel generates one, is not missed.
    std::thread::sleep(std::time::Duration::from_millis(5));

    let mut ready = [0; 2];
    if libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
        let err = io::Error::last_os_error();
        libc::kill(waiter, libc::SIGKILL);
        reap(waiter);
        libc::kill(tracee, libc::SIGKILL);
        reap(tracee);
        drop_fds(Fds {
            memfd,
            listener,
            result: result[0],
            poll_read: poll_rep[0],
            listen_dup,
            page,
        });
        return Err(err);
    }
    let parent_pid = libc::getpid();
    let parent_tid = libc::syscall(libc::SYS_gettid) as libc::pid_t;
    let helper = libc::fork();
    if helper == 0 {
        libc::close(listener);
        libc::close(result[0]);
        libc::close(poll_rep[0]);
        libc::close(ready[0]);
        libc::close(memfd);
        if listen_dup >= 0 {
            libc::close(listen_dup);
        }
        helper_child(ready[1], flag, parent_pid, parent_tid);
    }
    libc::close(ready[1]);
    if helper < 0 || !consume_byte(ready[0], 500) {
        libc::close(ready[0]);
        if helper > 0 {
            libc::kill(helper, libc::SIGKILL);
            reap(helper);
        }
        libc::kill(waiter, libc::SIGKILL);
        reap(waiter);
        libc::kill(tracee, libc::SIGKILL);
        reap(tracee);
        drop_fds(Fds {
            memfd,
            listener,
            result: result[0],
            poll_read: poll_rep[0],
            listen_dup,
            page,
        });
        return Ok(Attempt::Again);
    }
    libc::close(ready[0]);

    if !pin(tracee) || !pin(helper) || !pin(0) {
        cleanup_people(tracee, waiter, helper);
        drop_fds(Fds {
            memfd,
            listener,
            result: result[0],
            poll_read: poll_rep[0],
            listen_dup,
            page,
        });
        return Err(io::Error::last_os_error());
    }
    if libc::sched_setscheduler(
        tracee,
        libc::SCHED_IDLE,
        &libc::sched_param { sched_priority: 0 },
    ) != 0
    {
        let err = io::Error::last_os_error();
        cleanup_people(tracee, waiter, helper);
        drop_fds(Fds {
            memfd,
            listener,
            result: result[0],
            poll_read: poll_rep[0],
            listen_dup,
            page,
        });
        return Err(err);
    }

    let mut previous: libc::sigaction = std::mem::zeroed();
    let mut action: libc::sigaction = std::mem::zeroed();
    action.sa_sigaction = on_usr1 as *const () as usize;
    action.sa_flags = 0;
    libc::sigemptyset(&mut action.sa_mask);
    if libc::sigaction(libc::SIGUSR1, &action, &mut previous) != 0 {
        let err = io::Error::last_os_error();
        cleanup_people(tracee, waiter, helper);
        drop_fds(Fds {
            memfd,
            listener,
            result: result[0],
            poll_read: poll_rep[0],
            listen_dup,
            page,
        });
        return Err(err);
    }
    unblock_usr1();
    let mut previous_alrm: libc::sigaction = std::mem::zeroed();
    if libc::sigaction(libc::SIGALRM, &action, &mut previous_alrm) != 0 {
        let err = io::Error::last_os_error();
        libc::sigaction(libc::SIGUSR1, &previous, std::ptr::null_mut());
        cleanup_people(tracee, waiter, helper);
        drop_fds(Fds {
            memfd,
            listener,
            result: result[0],
            poll_read: poll_rep[0],
            listen_dup,
            page,
        });
        return Err(err);
    }
    // The helper is spinning on this CPU at normal priority and will not
    // signal until `flag` flips. The tracee is SCHED_IDLE, so once this
    // thread blocks in the addfd wait the helper runs and the tracee does
    // not. The helper then signals and keeps spinning until `flag == 2`,
    // which is after the kernel has left the wait. That holds the idle
    // tracee off the CPU across list_del. SIGALRM is only the backstop for
    // the attempt where the helper's signal was delivered before ioctl.
    arm_backstop();
    (*flag).store(1, Ordering::Release);
    let addfd = libc::seccomp_notif_addfd {
        id: notif.id,
        flags: (libc::SECCOMP_ADDFD_FLAG_SETFD | libc::SECCOMP_ADDFD_FLAG_SEND) as u32,
        srcfd: memfd as u32,
        newfd: 42,
        newfd_flags: 0,
    };
    let add_rc = libc::ioctl(listener, libc::SECCOMP_IOCTL_NOTIF_ADDFD, &addfd);
    let add_err = io::Error::last_os_error().raw_os_error();
    (*flag).store(2, Ordering::Release);
    clear_itimer();
    libc::sigaction(libc::SIGUSR1, &previous, std::ptr::null_mut());
    libc::sigaction(libc::SIGALRM, &previous_alrm, std::ptr::null_mut());
    libc::kill(helper, libc::SIGKILL);
    reap(helper);

    let fds = Fds {
        memfd,
        listener,
        result: result[0],
        poll_read: poll_rep[0],
        listen_dup,
        page,
    };
    if add_rc >= 0 || add_err != Some(libc::EINTR) {
        cleanup_people(tracee, waiter, -1);
        drop_fds(fds);
        return Ok(Attempt::Again);
    }

    // EINTR from the mutex, before the state flip, does not wake the tracee.
    // That is not the window. EINTR from the completion wait does wake it:
    // the unfixed kernel then returns 0, and a fixed one puts it back to sleep.
    libc::sched_setscheduler(
        tracee,
        libc::SCHED_OTHER,
        &libc::sched_param { sched_priority: 0 },
    );
    if let Some(got) = wait_i64(result[0], 40) {
        let class = if got == 0 {
            Attempt::Replied
        } else {
            Attempt::Again
        };
        cleanup_people(tracee, waiter, -1);
        drop_fds(fds);
        return Ok(class);
    }
    let after = voluntary_switches(tracee).unwrap_or(before);
    if after == before {
        cleanup_people(tracee, waiter, -1);
        drop_fds(fds);
        return Ok(Attempt::Again);
    }

    let woke = read_poll_bit(poll_rep[0]);
    if !woke {
        // The tracee ran and went back to sleep, so SENT was restored.
        // The waiter blocked across that edge was not woken.
        cleanup_people(tracee, waiter, -1);
        drop_fds(fds);
        return Ok(Attempt::Poll);
    }

    let resp = libc::seccomp_notif_resp {
        id: notif.id,
        val: 0,
        error: -(libc::EPERM as i32),
        flags: 0,
    };
    let sent = libc::ioctl(listener, libc::SECCOMP_IOCTL_NOTIF_SEND, &resp);
    let sent_err = io::Error::last_os_error().raw_os_error();
    if sent < 0 && sent_err == Some(libc::EINPROGRESS) {
        cleanup_people(tracee, waiter, -1);
        drop_fds(fds);
        return Ok(Attempt::Replied);
    }
    if sent < 0 {
        cleanup_people(tracee, waiter, -1);
        drop_fds(fds);
        return Ok(Attempt::Again);
    }
    let outcome = wait_i64(result[0], 500);
    cleanup_people(tracee, waiter, -1);
    drop_fds(fds);
    if outcome == Some(0) {
        return Ok(Attempt::Replied);
    }
    if outcome == Some(-(libc::EPERM as i64)) {
        return Ok(Attempt::Closed);
    }
    Ok(Attempt::Again)
}

unsafe fn tracee_child(sock: RawFd, result: RawFd) -> ! {
    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    if libc::getppid() == 1 {
        libc::_exit(0);
    }
    let _ = libc::close(42);
    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
        libc::_exit(8);
    }
    let mut prog = dup_prog();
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
    if fd < 0 || !send_fd(sock, fd as RawFd) {
        libc::_exit(8);
    }
    libc::close(fd as RawFd);
    libc::close(sock);
    let rc = libc::dup(0);
    let bytes = (rc as i64).to_ne_bytes();
    let mut off = 0;
    while off < bytes.len() {
        let n = libc::write(
            result,
            bytes[off..].as_ptr() as *const libc::c_void,
            bytes.len() - off,
        );
        if n < 0 {
            let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == libc::EINTR {
                continue;
            }
            break;
        }
        off += n as usize;
    }
    libc::close(result);
    libc::_exit(0);
}

unsafe fn helper_child(
    ready: RawFd,
    flag: *const AtomicU32,
    parent: libc::pid_t,
    tid: libc::pid_t,
) -> ! {
    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    let armed = [1u8];
    libc::write(ready, armed.as_ptr() as *const libc::c_void, 1);
    libc::close(ready);
    while (*flag).load(Ordering::Acquire) == 0 {
        std::hint::spin_loop();
    }
    // Parent is in the addfd ioctl, or was preempted on the way in. One
    // signal. Keep this CPU busy afterwards so the idle tracee cannot
    // install the fd before the parent finishes the interrupted wait.
    libc::syscall(libc::SYS_tgkill, parent, tid, libc::SIGUSR1);
    while (*flag).load(Ordering::Acquire) != 2 {
        std::hint::spin_loop();
    }
    libc::_exit(0);
}

unsafe fn fork_waiter(listener: RawFd, report: RawFd) -> libc::pid_t {
    let pid = libc::fork();
    if pid != 0 {
        return pid;
    }
    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    let ep = libc::epoll_create1(libc::EPOLL_CLOEXEC);
    if ep < 0 {
        libc::_exit(0);
    }
    let mut event = libc::epoll_event {
        events: (libc::EPOLLOUT as u32) | (libc::EPOLLWRNORM as u32) | (libc::EPOLLET as u32),
        u64: 0,
    };
    if libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, listener, &mut event) != 0 {
        libc::_exit(0);
    }
    let mut out = libc::epoll_event { events: 0, u64: 0 };
    let first = libc::epoll_wait(ep, &mut out, 1, 200);
    if first <= 0 {
        libc::_exit(0);
    }
    let armed = [1u8];
    libc::write(report, armed.as_ptr() as *const libc::c_void, 1);
    let n = libc::epoll_wait(ep, &mut out, 1, 800);
    let wake = (libc::EPOLLOUT as u32) | (libc::EPOLLWRNORM as u32);
    let bit = [if n > 0 && (out.events & wake) != 0 {
        1u8
    } else {
        0u8
    }];
    libc::write(report, bit.as_ptr() as *const libc::c_void, 1);
    libc::_exit(0);
}

fn dup_prog() -> [libc::sock_filter; 7] {
    const ARCH: u32 = 0xc000_003e;
    let ld = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    let jeq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    let ret = (libc::BPF_RET | libc::BPF_K) as u16;
    let user = libc::SECCOMP_RET_USER_NOTIF;
    let allow = libc::SECCOMP_RET_ALLOW;
    let kill = libc::SECCOMP_RET_KILL_PROCESS;
    [
        filt(ld, 0, 0, 4),
        filt(jeq, 1, 0, ARCH),
        filt(ret, 0, 0, kill),
        filt(ld, 0, 0, 0),
        filt(jeq, 0, 1, libc::SYS_dup as u32),
        filt(ret, 0, 0, user),
        filt(ret, 0, 0, allow),
    ]
}

fn filt(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

unsafe fn send_fd(sock: RawFd, fd: RawFd) -> bool {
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
        return false;
    }
    (*hdr).cmsg_level = libc::SOL_SOCKET;
    (*hdr).cmsg_type = libc::SCM_RIGHTS;
    (*hdr).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as libc::c_uint) as _;
    std::ptr::write_unaligned(libc::CMSG_DATA(hdr) as *mut RawFd, fd);
    msg.msg_controllen = (*hdr).cmsg_len;
    libc::sendmsg(sock, &msg, 0) >= 0
}

unsafe fn recv_fd(sock: RawFd) -> Option<RawFd> {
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
    if libc::recvmsg(sock, &mut msg, 0) < 0 {
        return None;
    }
    let hdr = libc::CMSG_FIRSTHDR(&msg);
    if hdr.is_null() {
        return None;
    }
    let fd = std::ptr::read_unaligned(libc::CMSG_DATA(hdr) as *const RawFd);
    if fd < 0 { None } else { Some(fd) }
}

unsafe fn pin(pid: libc::pid_t) -> bool {
    let mut set: libc::cpu_set_t = std::mem::zeroed();
    libc::CPU_ZERO(&mut set);
    libc::CPU_SET(0, &mut set);
    libc::sched_setaffinity(pid, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0
}

unsafe fn unblock_usr1() {
    let mut set: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut set);
    libc::sigaddset(&mut set, libc::SIGUSR1);
    libc::sigaddset(&mut set, libc::SIGALRM);
    libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
}

unsafe fn arm_backstop() {
    let mut it: libc::itimerval = std::mem::zeroed();
    it.it_value.tv_usec = 50_000;
    libc::setitimer(libc::ITIMER_REAL, &it, std::ptr::null_mut());
}

unsafe fn clear_itimer() {
    let it: libc::itimerval = std::mem::zeroed();
    libc::setitimer(libc::ITIMER_REAL, &it, std::ptr::null_mut());
}

extern "C" fn on_usr1(_sig: i32) {}

fn voluntary_switches(pid: libc::pid_t) -> io::Result<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
            return rest
                .trim()
                .parse()
                .map_err(|_| io::Error::other("voluntary_ctxt_switches"));
        }
    }
    Err(io::Error::other("voluntary_ctxt_switches missing"))
}

unsafe fn consume_byte(fd: RawFd, timeout_ms: i32) -> bool {
    if !wait_readable(fd, timeout_ms) {
        return false;
    }
    let mut buf = [0u8; 1];
    libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, 1) == 1
}

unsafe fn wait_readable(fd: RawFd, timeout_ms: i32) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    libc::poll(&mut pfd, 1, timeout_ms) > 0
}

unsafe fn read_i64(fd: RawFd) -> Option<i64> {
    let flags = libc::fcntl(fd, libc::F_GETFL);
    if flags >= 0 {
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let mut buf = [0u8; 8];
    let n = libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
    if n == 8 {
        Some(i64::from_ne_bytes(buf))
    } else {
        None
    }
}

unsafe fn wait_i64(fd: RawFd, timeout_ms: i32) -> Option<i64> {
    if !wait_readable(fd, timeout_ms) {
        return None;
    }
    read_i64(fd)
}

unsafe fn read_poll_bit(fd: RawFd) -> bool {
    if !wait_readable(fd, 1000) {
        return false;
    }
    let mut buf = [0u8; 1];
    let n = libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, 1);
    n == 1 && buf[0] == 1
}

unsafe fn reap(pid: libc::pid_t) {
    if pid <= 0 {
        return;
    }
    let mut status = 0;
    while libc::waitpid(pid, &mut status, 0) < 0 {
        let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err != libc::EINTR {
            break;
        }
    }
}

unsafe fn cleanup_people(tracee: libc::pid_t, waiter: libc::pid_t, helper: libc::pid_t) {
    if helper > 0 {
        libc::kill(helper, libc::SIGKILL);
        reap(helper);
    }
    if waiter > 0 {
        libc::kill(waiter, libc::SIGKILL);
        reap(waiter);
    }
    if tracee > 0 {
        libc::kill(tracee, libc::SIGKILL);
        reap(tracee);
    }
}

fn close_pipe(pair: &[RawFd; 2]) {
    unsafe {
        libc::close(pair[0]);
        libc::close(pair[1]);
    }
}

fn drop_fds(fds: Fds) {
    unsafe {
        if fds.memfd >= 0 {
            libc::close(fds.memfd);
        }
        if fds.listener >= 0 {
            libc::close(fds.listener);
        }
        if fds.result >= 0 {
            libc::close(fds.result);
        }
        if fds.poll_read >= 0 {
            libc::close(fds.poll_read);
        }
        if fds.listen_dup >= 0 {
            libc::close(fds.listen_dup);
        }
        if !fds.page.is_null() && fds.page != libc::MAP_FAILED {
            libc::munmap(fds.page, 4096);
        }
    }
}
