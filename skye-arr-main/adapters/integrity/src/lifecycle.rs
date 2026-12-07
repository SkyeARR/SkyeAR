//! Process lock, panic log, and signal stop.
//!
//! `ctrlc` calls one handler for both SIGINT and SIGTERM and does not say
//! which signal arrived. The process exits 130 in either case.
//! `std::process::exit` does not run `Drop`. The lock is an flock on an
//! open file, so the kernel releases it when the process exits.
//!
//! Timestamps are UTC. `chrono::Local` would read timezone files outside
//! the watched tree after Landlock is applied.

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use fs4::fs_std::FileExt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ALERT_PATH: OnceLock<PathBuf> = OnceLock::new();

pub struct LockGuard {
    _file: std::fs::File,
}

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

pub fn install_signal_handler(alert_path: PathBuf) -> Result<()> {
    if ALERT_PATH.set(alert_path).is_err() {
        bail!("signal handler is already installed");
    }
    ctrlc::set_handler(|| {
        append_alert("SIGINT or SIGTERM received; watcher exiting 130");
        std::process::exit(130);
    })
    .context("ctrlc::set_handler")?;
    Ok(())
}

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
    let Some(path) = ALERT_PATH.get() else {
        return;
    };
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(line.as_bytes()));
      }
