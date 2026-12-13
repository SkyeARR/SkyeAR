//! Process lock, panic log, cooperative signals, and the heartbeat pipe.
//!
//! `SIGINT` and `SIGTERM` are read from a `signalfd`. They do not run an
//! async handler, and installing the receiver does not create a thread.
//! `SIGKILL` and `SIGSTOP` cannot be queued there. A supervisor that wants
//! to know this process is still alive reads `SKYE_HEARTBEAT_PATH`; this
//! process only writes that fifo. It does not signal the supervisor to
//! report liveness.
//!
//! The stop path exits 130. `std::process::exit` does not run `Drop`. The
//! lock is an flock on an open file, so the kernel releases it on exit.
//!
//! Timestamps are UTC. `chrono::Local` would read timezone files outside
//! the watched tree after Landlock is applied.
//!
//! Posture: signalfd for SIGINT and SIGTERM. Installing the receiver does not create a second thread by itself. This is the watchdog process, not the desk.

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use fs4::fs_std::FileExt;
use signal_lane::SignalReceiver;
use std::fs::{File, OpenOptions};
use std::io::{Seek, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// The alert log, opened write-only append before Landlock confinement.
/// After confine there is no path to it; this descriptor is the channel.
static ALERT_FD: OnceLock<Mutex<File>> = OnceLock::new();

/// Cooperative `SIGINT` / `SIGTERM` receiver. No helper thread.
static RECEIVER: OnceLock<Mutex<SignalReceiver>> = OnceLock::new();

/// Heartbeat fifo write end, opened before confinement when the supervisor
/// set `SKYE_HEARTBEAT_PATH`.
static HEARTBEAT: OnceLock<Mutex<File>> = OnceLock::new();

/// Holds the exclusive lock for the process lifetime. Drop releases the flock.
pub struct LockGuard {
    _file: std::fs::File,
}

/// Takes the exclusive lock, or returns an error if another watchdog holds it.
pub fn acquire_singleton(lock_path: &Path) -> Result<LockGuard> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(lock_path)
        .with_context(|| format!("open lock {}", lock_path.display()))?;
    file.try_lock_exclusive().map_err(|_| {
        anyhow!(
            "another watchdog is already running (lock: {})",
            lock_path.display()
        )
    })?;
    Ok(LockGuard { _file: file })
}

/// Blocks `SIGINT` and `SIGTERM` onto a `signalfd` and keeps `alert` for the
/// stop line. Call this after `confine`, from the same thread. It does not
/// spawn a thread, so there is no sibling left outside the Landlock domain.
pub fn install_signal_handler(alert: File) -> Result<()> {
    if ALERT_FD.set(Mutex::new(alert)).is_err() {
        bail!("signal handler is already installed");
    }
    let receiver = SignalReceiver::open().context("signalfd")?;
    if RECEIVER.set(Mutex::new(receiver)).is_err() {
        bail!("signal receiver is already installed");
    }
    Ok(())
}

/// Opens `SKYE_HEARTBEAT_PATH` write-only, without following a symlink.
///
/// Absent means the supervisor did not wire a liveness pipe. That is not a
/// pass: callers report `heartbeat: unwired` and must not claim the process
/// can prove it is alive.
pub fn open_heartbeat_from_env() -> Result<Option<File>> {
    let Some(path) = std::env::var_os("SKYE_HEARTBEAT_PATH") else {
        return Ok(None);
    };
    let path = Path::new(&path);
    let mut opts = OpenOptions::new();
    opts.write(true);
    use std::os::unix::fs::OpenOptionsExt;
    opts.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    match opts.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            bail!(
                "heartbeat {} is a symlink; refusing to follow it",
                path.display()
            )
        }
        Err(err) => Err(err).with_context(|| format!("cannot open heartbeat {}", path.display())),
    }
}

/// Keeps the heartbeat descriptor for later pulses.
pub fn bind_heartbeat(file: File) -> Result<()> {
    if HEARTBEAT.set(Mutex::new(file)).is_err() {
        bail!("heartbeat is already bound");
    }
    Ok(())
}

/// Writes one `beat\n`. No-op when the supervisor did not wire a pipe.
/// A broken pipe is an error: the supervisor is gone and this process must
/// not keep running as if it were still watched.
pub fn pulse_heartbeat() -> Result<()> {
    let Some(slot) = HEARTBEAT.get() else {
        return Ok(());
    };
    let mut file = slot.lock().unwrap_or_else(|err| err.into_inner());
    file.write_all(b"beat\n").context("heartbeat write")?;
    file.flush().context("heartbeat flush")?;
    Ok(())
}

/// True when the supervisor set `SKYE_HEARTBEAT_PATH`.
pub fn heartbeat_wired() -> bool {
    HEARTBEAT.get().is_some()
}

/// Sleeps `total`, waking early when `SIGINT` or `SIGTERM` is queued.
///
/// Returns true when the process should exit 130. Without a receiver this
/// just sleeps.
pub fn wait_cooperative(total: Duration) -> Result<bool> {
    let slice = Duration::from_millis(50);
    let start = std::time::Instant::now();
    loop {
        if cooperative_pending()? {
            return Ok(true);
        }
        let left = total.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Ok(false);
        }
        std::thread::sleep(slice.min(left));
    }
}

/// Records the stop and exits 130. Does not signal any other process.
pub fn exit_on_cooperative_stop() -> Result<()> {
    append_alert("SIGINT or SIGTERM received; watcher exiting 130");
    std::process::exit(130);
}

fn cooperative_pending() -> Result<bool> {
    let Some(slot) = RECEIVER.get() else {
        return Ok(false);
    };
    let receiver = slot.lock().unwrap_or_else(|err| err.into_inner());
    Ok(receiver.try_read().context("signalfd read")?.is_some())
}

/// Writes panic location and payload to the alert descriptor.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "?".into());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_owned()
        };
        append_alert(&format!("panic at {loc}: {payload}"));
    }));
}

fn append_alert(msg: &str) {
    let line = format!(
        "[{}] CRIT lifecycle {msg}\n",
        Utc::now().format("%Y-%m-%d %H:%M:%S")
    );
    eprintln!("{line}");
    let Some(fd) = ALERT_FD.get() else {
        return;
    };
    if let Ok(mut f) = fd.lock() {
        // The handler is stopping anyway. A failed append must not skip the exit.
        let _ = write_append_checked(&mut f, line.as_bytes());
    }
}

/// Opens the alert log `O_APPEND | O_CLOEXEC | O_NOFOLLOW | O_DSYNC`.
/// A symlink at the final component is refused. The descriptor is checked
/// before it is returned.
pub fn open_alert_append(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).append(true);
    opts.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_DSYNC);
    match opts.open(path) {
        Ok(file) => {
            verify_alert_fd(&file)?;
            Ok(file)
        }
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            bail!("alert log {} is a symlink; refusing to follow it", path.display())
        }
        Err(err) => Err(err).with_context(|| format!("cannot open {}", path.display())),
    }
}

/// Refuses a descriptor that lost `O_APPEND` or `FD_CLOEXEC`.
pub fn verify_alert_fd(file: &File) -> Result<()> {
    let status = rustix::fs::fcntl_getfl(file).context("fcntl F_GETFL on alert log")?;
    if !status.contains(rustix::fs::OFlags::APPEND) {
        bail!("alert log is missing O_APPEND; refusing to use it");
    }
    let fd_flags = rustix::io::fcntl_getfd(file).context("fcntl F_GETFD on alert log")?;
    if !fd_flags.contains(rustix::io::FdFlags::CLOEXEC) {
        bail!("alert log is missing FD_CLOEXEC; refusing to use it");
    }
    Ok(())
}

/// Writes `bytes` and refuses the descriptor if `O_APPEND` is gone or the
/// file size did not grow by exactly the write. That is the check Landlock
/// cannot do, because it does not mediate `fcntl`.
pub fn write_append_checked(file: &mut File, bytes: &[u8]) -> Result<()> {
    verify_alert_fd(file)?;
    let before = file.metadata().context("stat alert log")?.len();
    file.write_all(bytes).context("write alert log")?;
    file.flush().context("flush alert log")?;
    verify_alert_fd(file)?;
    let after = file.metadata().context("stat alert log after write")?.len();
    let end = file.stream_position().context("alert log offset")?;
    if after != before.saturating_add(bytes.len() as u64) || end != after {
        bail!(
            "alert log offset did not advance monotonically ({before} -> {after}, cursor {end}, wrote {} bytes); refusing to continue",
            bytes.len()
        );
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn clearing_o_append_is_detected() {
        let dir = std::env::temp_dir().join(format!(
            "skye-append-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alert.log");
        let mut file = open_alert_append(&path).unwrap();
        write_append_checked(&mut file, b"one\n").unwrap();
        let flags = rustix::fs::fcntl_getfl(&file).unwrap();
        let cleared = flags.difference(rustix::fs::OFlags::APPEND);
        rustix::fs::fcntl_setfl(&file, cleared).unwrap();
        let err = write_append_checked(&mut file, b"two\n").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("O_APPEND") || msg.contains("monotonic"),
            "{msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
