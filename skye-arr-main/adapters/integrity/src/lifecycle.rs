//! Process lock, panic log, and signal stop.
//!
//! `ctrlc` calls one handler for both SIGINT and SIGTERM and does not say
//! which signal arrived. The process exits 130 in either case. The host can
//! still deliver those signals; this process does not catch SIGKILL.
//! `install_signal_handler` must run after Landlock `restrict_self`. The
//! handler runs on a thread `ctrlc` creates at that call, and that thread
//! inherits the domain. A thread created earlier would not.
//! `std::process::exit` does not run `Drop`. The lock is an flock on an
//! open file, so the kernel releases it when the process exits.
//!
//! Timestamps are UTC. `chrono::Local` would read timezone files outside
//! the watched tree after Landlock is applied.

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use fs4::fs_std::FileExt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// The alert log, opened write-only append before Landlock confinement.
/// After confine there is no path to it; this descriptor is the channel.
static ALERT_FD: OnceLock<Mutex<File>> = OnceLock::new();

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

/// Records SIGINT and SIGTERM on the alert descriptor, then exits 130.
///
/// Call this only after a successful `confine`. The handler thread is
/// created here and must inherit the Landlock domain.
pub fn install_signal_handler(alert: File) -> Result<()> {
    if ALERT_FD.set(Mutex::new(alert)).is_err() {
        bail!("signal handler is already installed");
    }
    ctrlc::set_handler(|| {
        append_alert("SIGINT or SIGTERM received; watcher exiting 130");
        std::process::exit(130);
    })
    .context("ctrlc::set_handler")?;
    Ok(())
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
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}
