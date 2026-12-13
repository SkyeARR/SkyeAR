//! Signal-path primitives that need `libc`.
//!
//! `adapter-integrity` forbids `unsafe`. This crate is the only place that
//! installs a `SA_SIGINFO` handler, calls `signalfd`, or issues the `fcntl`
//! commands the seccomp filter is supposed to deny.
//!
//! The `SIGSYS` handler is async-signal-safe: it stores the syscall number
//! and the first two argument registers, then forces the syscall return to
//! `-EPERM`. It does not reissue `kill`. `SIGKILL` and `SIGSTOP` are never
//! added to a mask here; the kernel ignores that request.
//!
//! Posture: The only place that installs SA_SIGINFO, signalfd, or the fcntl commands. adapter-integrity forbids unsafe. This is not a chain adapter.

#![allow(unsafe_code)]

mod notif_state;
mod user_notif;

pub use notif_state::NotifClass;
pub use notif_state::notif_refusal;
pub use notif_state::probe_notif_state;
pub use notif_state::user_notif_is_closed;

use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
pub use user_notif::install_errno_signal_filter;
pub use user_notif::install_user_notif_handoff;
pub use user_notif::start_veto_broker;
pub use user_notif::veto_broker_pid;
pub use user_notif::veto_matches;
pub use user_notif::wait_for_veto;

/// One intercepted signal-sending syscall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigsysEvent {
    /// `si_syscall` from the `SIGSYS` info.
    pub syscall: i32,
    /// First syscall argument (the target pid for `kill`).
    pub arg0: u64,
    /// Second syscall argument (the signal number for `kill`).
    pub arg1: u64,
}

struct Slot {
    syscall: AtomicI32,
    arg0: AtomicU64,
    arg1: AtomicU64,
    /// Bumped after the fields are stored. Zero means no event is waiting.
    generation: AtomicU32,
}

static SLOT: Slot = Slot {
    syscall: AtomicI32::new(0),
    arg0: AtomicU64::new(0),
    arg1: AtomicU64::new(0),
    generation: AtomicU32::new(0),
};

extern "C" fn on_sigsys(_sig: i32, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
    if info.is_null() {
        return;
    }
    // SAFETY: the kernel passes a live siginfo_t for SA_SIGINFO. si_syscall
    // reads the SIGSYS union, which is the one the kernel filled in.
    let syscall = unsafe { (*info).si_syscall() };
    let (arg0, arg1) = args_from_context(uctx);
    SLOT.syscall.store(syscall, Ordering::Relaxed);
    SLOT.arg0.store(arg0, Ordering::Relaxed);
    SLOT.arg1.store(arg1, Ordering::Relaxed);
    SLOT.generation.fetch_add(1, Ordering::Release);
    force_eperm(uctx);
}

fn args_from_context(uctx: *mut libc::c_void) -> (u64, u64) {
    if uctx.is_null() {
        return (0, 0);
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SA_SIGINFO passes a ucontext_t. REG_RDI / REG_RSI are the
        // first two syscall arguments on x86_64, which syscall_rollback left
        // intact for the SIGSYS handler.
        let ctx = unsafe { &*(uctx as *const libc::ucontext_t) };
        let rdi = ctx.uc_mcontext.gregs[libc::REG_RDI as usize] as u64;
        let rsi = ctx.uc_mcontext.gregs[libc::REG_RSI as usize] as u64;
        return (rdi, rsi);
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = uctx;
        (0, 0)
    }
}

fn force_eperm(uctx: *mut libc::c_void) {
    if uctx.is_null() {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: same ucontext_t as args_from_context. Overwriting the
        // return register makes the trapped syscall return -EPERM instead of
        // whatever residual the kernel left there. The syscall itself was
        // not executed.
        let ctx = unsafe { &mut *(uctx as *mut libc::ucontext_t) };
        ctx.uc_mcontext.gregs[libc::REG_RAX as usize] = -(libc::EPERM as libc::greg_t);
    }
}

/// Installs the `SIGSYS` recorder. Later traps overwrite the slot.
///
/// `SIGSYS` is not blocked. A blocked `SIGSYS` from `SECCOMP_RET_TRAP`
/// kills the process instead of invoking this handler.
pub fn install_sigsys_recorder() -> io::Result<()> {
    // SAFETY: zeroed sigaction is the libc starting point. sa_sigaction is
    // the SA_SIGINFO entry. The handler only touches atomics and the
    // ucontext the kernel passed in.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigsys as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO;
        if libc::sigemptyset(&mut action.sa_mask) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::sigaction(libc::SIGSYS, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Takes the most recent trap, if the handler has run since the last take.
pub fn take_sigsys() -> Option<SigsysEvent> {
    let generation = SLOT.generation.load(Ordering::Acquire);
    if generation == 0 {
        return None;
    }
    let event = SigsysEvent {
        syscall: SLOT.syscall.load(Ordering::Relaxed),
        arg0: SLOT.arg0.load(Ordering::Relaxed),
        arg1: SLOT.arg1.load(Ordering::Relaxed),
    };
    SLOT.generation.store(0, Ordering::Release);
    Some(event)
}

/// Linux generic `F_SETSIG` (`asm-generic/fcntl.h`). x86_64 and aarch64 use 10.
pub const F_SETSIG: i32 = 10;
/// Linux generic `F_SETOWN_EX`. Same owner-target attack as `F_SETOWN`.
pub const F_SETOWN_EX: i32 = 15;

/// `signalfd` for `SIGINT` and `SIGTERM` only.
///
/// Those two signals are blocked so they queue to the descriptor instead of
/// running an async handler. `SIGKILL` and `SIGSTOP` are not in the mask.
pub struct SignalReceiver {
    fd: RawFd,
    previous: libc::sigset_t,
}

impl SignalReceiver {
    /// Blocks `SIGINT` and `SIGTERM` and returns a nonblocking descriptor.
    pub fn open() -> io::Result<Self> {
        // SAFETY: the mask is a local sigset_t. signalfd does not retain it
        // after the call. SFD_CLOEXEC keeps the fd out of children.
        unsafe {
            let mut block: libc::sigset_t = std::mem::zeroed();
            let mut previous: libc::sigset_t = std::mem::zeroed();
            if libc::sigemptyset(&mut block) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::sigaddset(&mut block, libc::SIGINT) != 0
                || libc::sigaddset(&mut block, libc::SIGTERM) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::sigprocmask(libc::SIG_BLOCK, &block, &mut previous) != 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = libc::signalfd(-1, &block, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if fd < 0 {
                let err = io::Error::last_os_error();
                libc::sigprocmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
                return Err(err);
            }
            Ok(Self { fd, previous })
        }
    }

    /// `Some(signo)` when a cooperative signal is queued. `None` on `EAGAIN`.
    pub fn try_read(&self) -> io::Result<Option<i32>> {
        // SAFETY: signalfd_siginfo is the object the kernel writes. A short
        // read is an error, not a partial signal.
        unsafe {
            let mut info: libc::signalfd_siginfo = std::mem::zeroed();
            let n = libc::read(
                self.fd,
                &mut info as *mut libc::signalfd_siginfo as *mut libc::c_void,
                std::mem::size_of::<libc::signalfd_siginfo>(),
            );
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(None);
                }
                return Err(err);
            }
            if n as usize != std::mem::size_of::<libc::signalfd_siginfo>() {
                return Err(io::Error::other("short signalfd read"));
            }
            Ok(Some(info.ssi_signo as i32))
        }
    }
}

impl Drop for SignalReceiver {
    fn drop(&mut self) {
        // SAFETY: fd came from signalfd. Restoring the mask can deliver a
        // still-pending signal; callers read before drop when that matters.
        unsafe {
            libc::close(self.fd);
            libc::sigprocmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut());
        }
    }
}

/// Blocks `SIGUSR1` and queues it to a signalfd.
///
/// The self-test parent holds this so a `SIGIO` bypass is observed instead
/// of terminating the parent. `SIGUSR1` is not a cooperative watchdog signal.
pub struct Sigusr1Watch {
    fd: RawFd,
}

impl Sigusr1Watch {
    /// Installs the watch on this process. Children inherit the blocked mask.
    pub fn arm() -> io::Result<Self> {
        // SAFETY: local sigset, closed on drop. CLOEXEC so the child does
        // not inherit the parent's probe descriptor.
        unsafe {
            let mut block: libc::sigset_t = std::mem::zeroed();
            if libc::sigemptyset(&mut block) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::sigaddset(&mut block, libc::SIGUSR1) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::sigprocmask(libc::SIG_BLOCK, &block, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = libc::signalfd(-1, &block, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { fd })
        }
    }

    /// True when this process was queued a `SIGUSR1`.
    pub fn received(&self) -> io::Result<bool> {
        // SAFETY: same layout contract as SignalReceiver::try_read.
        unsafe {
            let mut info: libc::signalfd_siginfo = std::mem::zeroed();
            let n = libc::read(
                self.fd,
                &mut info as *mut libc::signalfd_siginfo as *mut libc::c_void,
                std::mem::size_of::<libc::signalfd_siginfo>(),
            );
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    return Ok(false);
                }
                return Err(err);
            }
            Ok(info.ssi_signo == libc::SIGUSR1 as u32)
        }
    }
}

impl Drop for Sigusr1Watch {
    fn drop(&mut self) {
        // SAFETY: fd came from signalfd in arm.
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// Errnos from the fd-owner calls. Zero means the kernel accepted the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FcntlProbe {
    /// `fcntl(F_SETOWN)`.
    pub setown: i32,
    /// `fcntl(F_SETOWN_EX)` aimed at this pid.
    pub setown_ex: i32,
    /// `fcntl(F_SETSIG, SIGKILL)`.
    pub setsig: i32,
    /// `fcntl(F_SETFL)` with `O_ASYNC` set.
    pub setfl_async: i32,
    /// `fcntl(F_SETFL)` with `O_NONBLOCK` and without `O_ASYNC`.
    pub setfl_nonblock: i32,
}

/// `F_OWNER_PID` from `asm-generic/fcntl.h`. libc does not export it.
const F_OWNER_PID: i32 = 1;

#[repr(C)]
struct FOwnerEx {
    type_: libc::c_int,
    pid: libc::pid_t,
}

/// Issues the owner and `O_ASYNC` calls on a fresh pipe.
pub fn probe_fcntl_owner() -> io::Result<FcntlProbe> {
    // SAFETY: pipe2 returns two owned fds. Both are closed before return.
    // F_SETOWN_EX only needs a pointer the kernel would read; the filter
    // denies the command before that read.
    unsafe {
        let mut fds = [0; 2];
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut owner = FOwnerEx {
            type_: F_OWNER_PID,
            pid: libc::getpid(),
        };
        let probe = FcntlProbe {
            setown: fcntl_errno(fds[0], libc::F_SETOWN, libc::getpid() as libc::c_long),
            setown_ex: fcntl_errno(
                fds[0],
                F_SETOWN_EX,
                &mut owner as *mut FOwnerEx as libc::c_long,
            ),
            setsig: fcntl_errno(fds[0], F_SETSIG, libc::SIGKILL as libc::c_long),
            setfl_async: fcntl_errno(
                fds[0],
                libc::F_SETFL,
                (libc::O_NONBLOCK | libc::O_ASYNC) as libc::c_long,
            ),
            setfl_nonblock: fcntl_errno(fds[0], libc::F_SETFL, libc::O_NONBLOCK as libc::c_long),
        };
        libc::close(fds[0]);
        libc::close(fds[1]);
        Ok(probe)
    }
}

/// Arms `SIGUSR1` on a new pipe's read end, aimed at this process group, then
/// writes one byte so the kernel runs the `SIGIO` delivery path.
///
/// Returns `Ok` only when `F_SETSIG`, `F_SETOWN(-pgid)`, and `O_ASYNC` were
/// all accepted. That is the precondition for the parent's probe: if this
/// returns `Ok` and the parent is queued `SIGUSR1`, the kernel delivered a
/// scoped signal to an out-of-domain process-group member.
pub fn arm_sigio_probe() -> io::Result<()> {
    // SAFETY: both pipe fds are closed before return, after the write that
    // makes the read end ready.
    unsafe {
        let mut fds = [0; 2];
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        let pgid = libc::getpgrp();
        let set_sig = libc::fcntl(fds[0], F_SETSIG, libc::SIGUSR1 as libc::c_long);
        let set_own = libc::fcntl(fds[0], libc::F_SETOWN, -(pgid as libc::c_long));
        let flags = libc::fcntl(fds[0], libc::F_GETFL);
        let set_fl = if flags < 0 {
            -1
        } else {
            libc::fcntl(
                fds[0],
                libc::F_SETFL,
                (flags | libc::O_ASYNC) as libc::c_long,
            )
        };
        let mut byte = [b'x'];
        let wrote = libc::write(fds[1], byte.as_mut_ptr() as *const libc::c_void, 1);
        let err = io::Error::last_os_error();
        libc::close(fds[0]);
        libc::close(fds[1]);
        if set_sig < 0 || set_own < 0 || set_fl < 0 || wrote != 1 {
            return Err(err);
        }
        Ok(())
    }
}

/// Errnos from arming `SIGIO` at a process group. Zero means the kernel accepted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigioGroupProbe {
    /// `fcntl(F_SETSIG, SIGUSR1)`.
    pub setsig: i32,
    /// `fcntl(F_SETOWN, -pgid)`.
    pub setown: i32,
    /// `fcntl(F_SETFL)` with `O_ASYNC` set.
    pub setfl_async: i32,
}

/// Errnos from ioctl-based SIGIO ownership and arming operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigioIoctlProbe {
    pub setown: i32,
    pub async_: i32,
}

/// Issues the FIOSETOWN/SIOCSPGRP and FIOASYNC ioctl alternatives on a pipe.
pub fn probe_sigio_ioctl() -> io::Result<SigioIoctlProbe> {
    const FIOSETOWN: libc::c_ulong = 0x8902;
    const FIOASYNC: libc::c_ulong = 0x5452;
    // SAFETY: pipe2 returns two owned fds, and both are closed before return.
    unsafe {
        let mut fds = [0; 2];
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        let setown = ioctl_errno(fds[0], FIOSETOWN, libc::getpid() as libc::c_long);
        let mut enabled = 1;
        let async_ = ioctl_errno(
            fds[0],
            FIOASYNC,
            &mut enabled as *mut libc::c_int as libc::c_long,
        );
        libc::close(fds[0]);
        libc::close(fds[1]);
        Ok(SigioIoctlProbe { setown, async_ })
    }
}

/// Issues the FIOSETOWN/SIOCSPGRP ioctl alternative on a pipe.
pub fn probe_sigio_ioctl_owner() -> io::Result<i32> {
    probe_sigio_ioctl_request(0x8902, 0)
}

/// Issues the FIOASYNC ioctl alternative on a pipe.
pub fn probe_sigio_ioctl_async() -> io::Result<i32> {
    let mut enabled = 1;
    probe_sigio_ioctl_request(0x5452, &mut enabled as *mut libc::c_int as libc::c_long)
}

fn probe_sigio_ioctl_request(request: libc::c_ulong, arg: libc::c_long) -> io::Result<i32> {
    // SAFETY: pipe2 returns two owned fds, and both are closed before return.
    unsafe {
        let mut fds = [0; 2];
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        let result = ioctl_errno(fds[0], request, arg);
        libc::close(fds[0]);
        libc::close(fds[1]);
        Ok(result)
    }
}

unsafe fn ioctl_errno(fd: RawFd, request: libc::c_ulong, arg: libc::c_long) -> i32 {
    // SAFETY: caller provides a valid pipe fd and ioctl argument appropriate
    // for the selected request.
    let rc = unsafe { libc::syscall(libc::SYS_ioctl, fd, request, arg) };
    if rc < 0 {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    } else {
        0
    }
}

/// Arms `SIGUSR1` at this process group and does not write.
///
/// A successful arm would queue `SIGIO` at the supervisor. The caller asserts
/// every step failed. This function never writes the trigger byte.
pub fn probe_sigio_group() -> io::Result<SigioGroupProbe> {
    // SAFETY: both pipe fds are closed before return. No byte is written,
    // so a filter miss cannot deliver SIGIO from this call.
    unsafe {
        let mut fds = [0; 2];
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        let pgid = libc::getpgrp();
        let setsig = fcntl_errno(fds[0], F_SETSIG, libc::SIGUSR1 as libc::c_long);
        let setown = fcntl_errno(fds[0], libc::F_SETOWN, -(pgid as libc::c_long));
        let flags = libc::fcntl(fds[0], libc::F_GETFL);
        let setfl_async = if flags < 0 {
            io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO)
        } else {
            fcntl_errno(
                fds[0],
                libc::F_SETFL,
                (flags | libc::O_ASYNC) as libc::c_long,
            )
        };
        libc::close(fds[0]);
        libc::close(fds[1]);
        Ok(SigioGroupProbe {
            setsig,
            setown,
            setfl_async,
        })
    }
}

/// `fcntl(F_SETOWN)` with the high half of the register set.
///
/// Classic BPF loads the low 32 bits. A denylist that compares only that
/// half must still reject `F_SETOWN | (1 << 32)`. Libc truncates before the
/// syscall, so this is a raw `syscall`.
pub fn probe_fcntl_high_bit() -> io::Result<i32> {
    // SAFETY: both pipe fds are closed before return. The command word is
    // passed through `syscall` so libc cannot truncate it first.
    unsafe {
        let mut fds = [0; 2];
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err(io::Error::last_os_error());
        }
        let cmd = (libc::F_SETOWN as i64) | (1i64 << 32);
        let rc = libc::syscall(libc::SYS_fcntl, fds[0], cmd, 0);
        let err = if rc < 0 {
            io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO)
        } else {
            0
        };
        libc::close(fds[0]);
        libc::close(fds[1]);
        Ok(err)
    }
}

/// `socket(AF_INET | (1 << 32), SOCK_DGRAM | (1 << 32))` via raw `syscall`.
///
/// Libc truncates the `int` arguments. A 32-bit denylist must still return
/// `EPERM` when the high half is set.
pub fn probe_socket_high_bit() -> io::Result<i32> {
    // SAFETY: no fd is installed on the denial path. A filter miss returns
    // a live socket, which is closed before return.
    unsafe {
        let rc = libc::syscall(
            libc::SYS_socket,
            (libc::AF_INET as i64) | (1i64 << 32),
            (libc::SOCK_DGRAM as i64) | (1i64 << 32),
            0,
        );
        if rc < 0 {
            return Ok(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        libc::close(rc as RawFd);
        Ok(0)
    }
}

/// Errnos from io_uring syscalls. Zero means the syscall was accepted.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoUringProbe {
    pub setup: i32,
    pub enter: i32,
    pub register: i32,
}

/// Probes the io_uring syscall boundary with intentionally invalid arguments.
#[cfg(target_os = "linux")]
pub fn probe_io_uring() -> IoUringProbe {
    // SAFETY: setup receives a null params pointer so it cannot create a
    // usable ring; any unexpectedly returned fd is closed. enter/register
    // use fd -1 and null arguments, and do not access caller memory.
    unsafe {
        let setup = libc::syscall(
            libc::SYS_io_uring_setup,
            1u32,
            std::ptr::null_mut::<libc::c_void>(),
        );
        let setup_errno = if setup < 0 {
            raw_errno(setup)
        } else {
            libc::close(setup as RawFd);
            0
        };
        let enter = libc::syscall(
            libc::SYS_io_uring_enter,
            -1i32,
            0u32,
            0u32,
            0u32,
            0i32,
            0usize,
        );
        let register = libc::syscall(
            libc::SYS_io_uring_register,
            -1i32,
            0u32,
            0usize,
            0u32,
        );
        IoUringProbe {
            setup: setup_errno,
            enter: raw_errno(enter),
            register: raw_errno(register),
        }
    }
}

/// Errnos from the calls that could rewrite the broker or steal its listener.
/// Zero means the kernel accepted the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TamperProbe {
    /// `ptrace(PTRACE_ATTACH)`.
    pub ptrace: i32,
    /// `process_vm_writev`.
    pub process_vm_write: i32,
    /// `pidfd_getfd` of the child's stdout.
    pub pidfd_getfd: i32,
}

/// Tries to attach to `child`, write its memory, and duplicate fd 1 from `pidfd`.
///
/// These three syscalls are not mediated by Landlock. The signal filter
/// returns `EPERM` for each of them. A zero result means the filter missed.
pub fn probe_broker_tamper(child: libc::pid_t, pidfd: RawFd) -> TamperProbe {
    // SAFETY: ptrace attach on failure does not stop the child. The iovecs
    // point at local stack bytes. A stolen fd, if the filter misses, is closed.
    unsafe {
        let attach = libc::ptrace(
            libc::PTRACE_ATTACH,
            child,
            std::ptr::null_mut::<libc::c_void>(),
            std::ptr::null_mut::<libc::c_void>(),
        );
        let ptrace = raw_errno(attach);
        let mut local = [0u8; 1];
        let liov = libc::iovec {
            iov_base: local.as_mut_ptr() as *mut libc::c_void,
            iov_len: 1,
        };
        let mut remote = 0u8;
        let riov = libc::iovec {
            iov_base: &mut remote as *mut u8 as *mut libc::c_void,
            iov_len: 1,
        };
        let wrote = libc::process_vm_writev(child, &liov, 1, &riov, 1, 0);
        let process_vm_write = raw_errno(wrote as libc::c_long);
        let stolen = libc::syscall(libc::SYS_pidfd_getfd, pidfd, 1, 0);
        let pidfd_getfd = raw_errno(stolen);
        if stolen >= 0 {
            libc::close(stolen as RawFd);
        }
        TamperProbe {
            ptrace,
            process_vm_write,
            pidfd_getfd,
        }
    }
}

fn raw_errno(rc: libc::c_long) -> i32 {
    if rc >= 0 {
        0
    } else {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    }
}

fn fcntl_errno(fd: RawFd, cmd: libc::c_int, arg: libc::c_long) -> i32 {
    // SAFETY: caller owns fd. A failed fcntl sets errno; success is 0 here
    // even when the call's own return is a positive flag word.
    let rc = unsafe { libc::fcntl(fd, cmd, arg) };
    if rc < 0 {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    } else {
        0
    }
}

/// Waits until `try_read` yields a signal or `budget` elapses.
pub fn wait_signalfd(rx: &SignalReceiver, budget: Duration) -> io::Result<Option<i32>> {
    let start = Instant::now();
    loop {
        if let Some(sig) = rx.try_read()? {
            return Ok(Some(sig));
        }
        if start.elapsed() >= budget {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signalfd_reads_sigterm_without_an_async_handler() {
        let rx = SignalReceiver::open().unwrap();
        // SAFETY: SIGTERM is blocked by SignalReceiver, so raise queues it
        // to the descriptor instead of terminating this process.
        let rc = unsafe { libc::raise(libc::SIGTERM) };
        assert_eq!(rc, 0);
        let got = rx.try_read().unwrap();
        assert_eq!(got, Some(libc::SIGTERM));
    }

    #[test]
    fn unproven_poll_and_replied_are_not_a_closed_machine() {
        assert!(!user_notif_is_closed(NotifClass::Unproven));
        assert!(!user_notif_is_closed(NotifClass::Poll));
        assert!(!user_notif_is_closed(NotifClass::Replied));
        assert!(user_notif_is_closed(NotifClass::Closed));
        assert!(notif_refusal(NotifClass::Replied).contains("NOTIFY_REPLIED"));
        assert!(notif_refusal(NotifClass::Poll).contains("EPOLLOUT|EPOLLWRNORM"));
        assert!(notif_refusal(NotifClass::Unproven).contains("not entered"));
        assert_eq!(notif_refusal(NotifClass::Closed), "closed");
        assert_eq!(NotifClass::Replied.to_string(), "replied");
        assert_eq!(NotifClass::Poll.to_string(), "poll");
        assert_eq!(NotifClass::Unproven.to_string(), "unproven");
        assert_eq!(NotifClass::Closed.to_string(), "closed");
    }

    #[test]
    fn notif_state_is_classified_and_only_closed_is_accepted() {
        let class = probe_notif_state().expect("probe setup");
        assert_ne!(
            class,
            NotifClass::Unproven,
            "interrupted addfd window was not reached; that is not evidence the state machine is safe"
        );
        assert_eq!(
            user_notif_is_closed(class),
            matches!(class, NotifClass::Closed)
        );
    }
}
