//! Decoy files under `<root>/.watchdog_traps/`.
//!
//! A later baseline includes these files. A later check reports a changed,
//! renamed, or removed decoy as a file difference. This module does not
//! open a socket, and it does not detect use of these bytes outside this
//! directory tree.
//!
//! The filenames resemble credential names so a change is obvious in a
//! directory listing. The contents are not credentials.
//!
//! `install` does not take the process lock. Do not run it beside `check`
//! or `watch`. Files are created mode 0400, with no execute bit.
//! `is_trap` expects a relative path split on `/`, with no `.` or `..`
//! components. A backslash is a filename byte, not a separator.
//! A leading `./` is ignored.
//!
//! Posture: Writes decoy files. It does not sign them and does not confine the process. A later check reports a changed decoy as a file difference.

use anyhow::{bail, Context, Result};
use std::fs;
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::Write;
use std::path::Path;

/// Directory name, under the watched root, that holds decoy files.
pub const TRAP_DIR: &str = ".watchdog_traps";

/// Decoy filename and body pairs. The bodies are not credentials.
pub const CANARIES: &[(&str, &[u8])] = &[
    (
        ".env",
        b"codebase-watchdog integrity decoy. Not a credential. Do not edit.\n\
          AWS_ACCESS_KEY_ID=not-a-real-access-key\n\
          AWS_SECRET_ACCESS_KEY=not-a-real-secret\n\
          STRIPE_SECRET_KEY=not-a-real-stripe-key\n",
    ),
    (
        "id_rsa",
        b"codebase-watchdog integrity decoy. Not an SSH private key. Do not edit.\n\
          marker-id-rsa\n",
    ),
    (
        "credentials.json",
        b"{\"decoy\":true,\"note\":\"not a service-account key\",\"marker\":\"credentials\"}\n",
    ),
    (
        "wallet.json",
        b"{\"decoy\":true,\"note\":\"not a wallet seed\",\"marker\":\"wallet\"}\n",
    ),
    (
        "marker.txt",
        b"codebase-watchdog integrity decoy. A byte change in this directory is a file difference. Do not edit.\n",
    ),
    (
        "README.md",
        b"Integrity decoys for codebase-watchdog. Do not edit, rename, or delete these files.\n",
    ),
];

/// Creates the decoy directory and writes each canary mode 0400.
#[cfg(unix)]
pub fn install(root: &Path) -> Result<()> {
    let dir = root.join(TRAP_DIR);
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err).with_context(|| format!("create {}", dir.display())),
    }
    let meta = fs::symlink_metadata(&dir)
        .with_context(|| format!("inspect {}", dir.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        bail!("{} exists and is not a real directory", dir.display());
    }
    let dir_handle = open_trap_dir(&dir)
        .with_context(|| format!("open decoy directory {}", dir.display()))?;
    if dir_handle.metadata()?.is_dir() && fs::read_dir(&dir)?.next().is_some() {
        bail!(
            "decoy directory {} is not empty; remove it before installing again",
            dir.display()
        );
    }

    for (name, body) in CANARIES {
        write_readonly(&dir_handle, name, body)?;
        println!("[trap] wrote {TRAP_DIR}/{name}");
    }
    dir_handle.sync_all().context("sync decoy directory")?;
    println!(
        "[trap] wrote {} decoy files; run baseline before the next check",
        CANARIES.len()
    );
    Ok(())
}

#[cfg(not(unix))]
pub fn install(_root: &Path) -> Result<()> {
    bail!("secure trap installation is unavailable on this platform")
}

#[cfg(unix)]
fn open_trap_dir(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(unix)]
fn write_readonly(dir: &File, name: &str, body: &[u8]) -> Result<()> {
    use rustix::fs::{openat, Mode, OFlags};
    use std::os::fd::AsFd;

    let fd = openat(
        dir.as_fd(),
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o400),
    )
    .context("cannot create decoy file")?;
    let mut file = File::from(fd);
    file.write_all(body)?;
    file.sync_all()?;
    Ok(())
}

/// True when the first path component is the decoy directory.
pub fn is_trap(rel: &str) -> bool {
    let rel = rel.strip_prefix("./").unwrap_or(rel);
    rel.split('/')
        .find(|part| !part.is_empty())
        == Some(TRAP_DIR)
}
