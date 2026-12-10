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

use anyhow::{bail, Context, Result};
use std::fs;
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
pub fn install(root: &Path) -> Result<()> {
    let dir = root.join(TRAP_DIR);
    if dir.exists() && !dir.is_dir() {
        bail!("{} exists and is not a directory", dir.display());
    }
    if dir.is_dir() && fs::read_dir(&dir)?.next().is_some() {
        bail!(
            "decoy directory {} is not empty; remove it before installing again",
            dir.display()
        );
    }
    fs::create_dir_all(&dir)?;

    for (name, body) in CANARIES {
        let path = dir.join(name);
        write_readonly(&path, body)?;
        println!("[trap] wrote {}", path.display());
    }
    fs::File::open(&dir)
        .and_then(|f| f.sync_all())
        .context("sync decoy directory")?;
    println!(
        "[trap] wrote {} decoy files; run baseline before the next check",
        CANARIES.len()
    );
    Ok(())
}

fn write_readonly(path: &Path, body: &[u8]) -> Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o400);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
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
