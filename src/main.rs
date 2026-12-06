//! Directory-integrity watcher.
//!
//! Records a signed baseline of one directory tree and later reports
//! added, removed, and modified paths. It does not run file contents,
//! attach to processes, or open sockets of its own.
//!
//! A baseline is valid only when both signatures verify: Ed25519 and
//! ML-DSA-65. Either failure rejects the baseline.
//!
//! Subcommands:
//! - `keygen`: write a public key and a passphrase-encrypted private key.
//! - `trap`: write decoy files under `.watchdog_traps`. This does not
//!   sign anything and does not confine the process. Run `baseline` after
//!   installing decoys so they are part of the signed tree.
//! - `baseline`: hash a trusted tree and sign the manifest. This process
//!   is not Landlock-confined. It needs the private key and write access
//!   to the manifest.
//! - `check` and `watch`: verify the manifest, then call `harden::confine`,
//!   then compare the tree. Exit 0 when nothing differs, 1 when a
//!   difference is reported, 2 on a fatal error.
//!
//! `harden::confine` runs only on `check` and `watch`, and only after the
//! public keys are loaded and the lock is held. On non-Linux it must
//! return an error. A successful return on Linux restricts the calling
//! thread's Landlock domain. Threads created before that call are not
//! covered. The call does not, by itself, mean `execve` is impossible.

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

mod crypto;
mod harden;
mod lifecycle;
mod scan;
mod trap;
mod watchdog;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Severity {
    Low,
    Med,
    High,
    Crit,
}

impl Severity {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Severity::Low => "LOW",
            Severity::Med => "MED",
            Severity::High => "HIGH",
            Severity::Crit => "CRIT",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Alert {
    pub(crate) sev: Severity,
    pub(crate) rel: String,
    pub(crate) why: String,
}

#[derive(Parser)]
#[command(
    name = "codebase-watchdog",
    version,
    about = "Directory-integrity watcher. A baseline counts only if both the Ed25519 and ML-DSA-65 signatures verify.",
    after_help = "Exit codes: 0 no differences, 1 differences reported, 2 fatal error."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a public key and a passphrase-encrypted private key.
    Keygen {
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long, default_value = "default")]
        name: String,
    },

    /// Write decoy files under <dir>/.watchdog_traps. Does not sign or confine. Run `baseline` afterward.
    Trap {
        dir: PathBuf,
    },

    /// Hash a trusted tree and sign the manifest. Not Landlock-confined.
    Baseline {
        dir: PathBuf,
        #[arg(long)]
        signing_key: PathBuf,
        #[arg(long)]
        public_key: PathBuf,
    },

    /// Compare the tree with the signed baseline once.
    Check {
        dir: PathBuf,
        #[arg(long, required = true, num_args = 1..)]
        public_key: Vec<PathBuf>,
        /// Move a content-hashed mismatch into <dir>/.quarantine. Does not run the file.
        #[arg(long)]
        quarantine: bool,
        /// Compare size and mtime only. Does not hash. Cannot be combined with --quarantine.
        #[arg(long)]
        fast: bool,
    },

    /// Repeat `check` on an interval until the process is signaled.
    Watch {
        dir: PathBuf,
        #[arg(long, required = true, num_args = 1..)]
        public_key: Vec<PathBuf>,
        #[arg(long, default_value_t = 5.0)]
        interval: f64,
        /// Move a content-hashed mismatch into <dir>/.quarantine. Does not run the file.
        #[arg(long)]
        quarantine: bool,
        /// Compare size and mtime only. Does not hash. Cannot be combined with --quarantine.
        #[arg(long)]
        fast: bool,
    },
}

fn main() {
    let code = match Cli::parse().cmd {
        Cmd::Keygen { out_dir, name } => cmd_keygen(out_dir, name),
        Cmd::Trap { dir } => cmd_trap(dir),
        Cmd::Baseline {
            dir,
            signing_key,
            public_key,
        } => cmd_baseline(dir, signing_key, public_key),
        Cmd::Check {
            dir,
            public_key,
            quarantine,
            fast,
        } => cmd_check(dir, public_key, quarantine, fast),
        Cmd::Watch {
            dir,
            public_key,
            interval,
            quarantine,
            fast,
        } => cmd_watch(dir, public_key, interval, quarantine, fast),
    };

    std::process::exit(match code {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[fatal] {e:#}");
            2
        }
    });
}

struct RuntimePaths {
    root: PathBuf,
    alert_path: PathBuf,
    quarantine_dir: PathBuf,
    lock_file: PathBuf,
}

fn runtime_paths(dir: &Path) -> Result<RuntimePaths> {
    let root = fs::canonicalize(dir)
        .with_context(|| format!("cannot canonicalize {}", dir.display()))?;
    Ok(RuntimePaths {
        alert_path: root.join(".watchdog_alerts.log"),
        quarantine_dir: root.join(".quarantine"),
        lock_file: root.join(".watchdog.lock"),
        root,
    })
}

fn reject_fast_quarantine(fast: bool, quarantine: bool) -> Result<()> {
    if fast && quarantine {
        bail!("--fast cannot be combined with --quarantine: quarantine requires a content hash, and --fast does not hash");
    }
    Ok(())
}

fn load_public_keys(paths: &[PathBuf]) -> Result<Vec<crypto::PublicBundle>> {
    paths
        .iter()
        .map(|p| {
            crypto::load_public(p)
                .with_context(|| format!("cannot load public key {}", p.display()))
        })
        .collect()
}

fn ensure_append_file(path: &Path) -> Result<()> {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    Ok(())
}

fn write_new_secret(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn read_passphrase(prompt: &str, min_len: usize) -> Result<Zeroizing<String>> {
    let mut pw = rpassword::prompt_password(prompt)?;
    if pw.len() < min_len {
        pw.zeroize();
        bail!("passphrase must be at least {min_len} characters");
    }
    Ok(Zeroizing::new(pw))
}

fn cmd_keygen(out_dir: PathBuf, name: String) -> Result<i32> {
    fs::create_dir_all(&out_dir)?;
    let pub_path = out_dir.join(format!("{name}.pub"));
    let key_path = out_dir.join(format!("{name}.key"));

    if pub_path.exists() || key_path.exists() {
        bail!(
            "refusing to overwrite existing key files in {}",
            out_dir.display()
        );
    }

    let (pub_bundle, priv_bundle) = crypto::gen_keypair()?;
    let pw1 = read_passphrase("Passphrase for private key: ", 12)?;
    let pw2 = Zeroizing::new(rpassword::prompt_password("Confirm passphrase: ")?);
    if pw1.as_str() != pw2.as_str() {
        bail!("passphrases do not match");
    }

    let enc = crypto::encrypt_private(&priv_bundle, pw1.as_str())?;
    // Drop runs PrivateBundle's wipe only if crypto.rs implements it.
    drop(priv_bundle);

    fs::write(&pub_path, serde_json::to_vec_pretty(&pub_bundle)?)?;
    write_new_secret(&key_path, &serde_json::to_vec_pretty(&enc)?)?;

    let ed_len = hex::decode(&pub_bundle.ed25519)?.len();
    let ml_len = hex::decode(&pub_bundle.ml_dsa_65)?.len();

    println!("[keygen] public  key -> {}", pub_path.display());
    println!(
        "[keygen] private key -> {} (mode 0600, passphrase-encrypted)",
        key_path.display()
    );
    println!("[keygen] key_id       = {}", pub_bundle.key_id);
    println!("[keygen] algorithm    = {}", pub_bundle.algo);
    println!(
        "[keygen] public sizes = ed25519 {ed_len} B, ML-DSA-65 {ml_len} B"
    );
    println!("         verifiers need only the .pub file");
    Ok(0)
}

fn cmd_trap(dir: PathBuf) -> Result<i32> {
    let paths = runtime_paths(&dir)?;
    println!("[trap] root = {}", paths.root.display());
    trap::install(&paths.root)?;
    Ok(0)
}

fn cmd_baseline(dir: PathBuf, signing_key: PathBuf, public_key: PathBuf) -> Result<i32> {
    let pub_bundle = crypto::load_public(&public_key)
        .with_context(|| format!("cannot load public key {}", public_key.display()))?;

    let key_bytes = fs::read(&signing_key)
        .with_context(|| format!("cannot read {}", signing_key.display()))?;
    let enc: crypto::EncryptedPrivateBundle = serde_json::from_slice(&key_bytes)?;

    let pw = Zeroizing::new(rpassword::prompt_password("Passphrase: ")?);
    let priv_bundle = crypto::decrypt_private(&enc, pw.as_str())?;

    // Sufficient only when key_id is the digest defined in the crypto contract.
    let derived = priv_bundle.to_public()?;
    if derived.key_id != pub_bundle.key_id {
        bail!(
            "private key does not match public key (key_id {} vs {})",
            derived.key_id,
            pub_bundle.key_id
        );
    }

    let paths = runtime_paths(&dir)?;
    println!("[baseline] root = {}", paths.root.display());
    let _lock = lifecycle::acquire_singleton(&paths.lock_file)?;
    lifecycle::install_panic_hook();

    let wd = watchdog::Watchdog::new(paths.root, false, vec![pub_bundle.clone()])?;
    wd.snapshot(&priv_bundle, &pub_bundle)?;
    Ok(0)
}

fn cmd_check(
    dir: PathBuf,
    public_key_paths: Vec<PathBuf>,
    quarantine: bool,
    fast: bool,
) -> Result<i32> {
    reject_fast_quarantine(fast, quarantine)?;
    let paths = runtime_paths(&dir)?;
    println!("[check] root = {}", paths.root.display());
    if fast {
        eprintln!("[check] --fast compares size and mtime only; file contents are not hashed");
    }

    let _lock = lifecycle::acquire_singleton(&paths.lock_file)?;
    lifecycle::install_panic_hook();
    lifecycle::install_signal_handler(paths.alert_path.clone())?;

    let pubs = load_public_keys(&public_key_paths)?;
    ensure_append_file(&paths.alert_path)?;
    if quarantine {
        fs::create_dir_all(&paths.quarantine_dir)?;
    }

    harden::confine(
        &paths.root,
        &paths.alert_path,
        &paths.quarantine_dir,
        &paths.lock_file,
        quarantine,
    )?;

    let wd = watchdog::Watchdog::new(paths.root, quarantine, pubs)?;
    Ok(if wd.check_once(fast)? > 0 { 1 } else { 0 })
}

fn cmd_watch(
    dir: PathBuf,
    public_key_paths: Vec<PathBuf>,
    interval: f64,
    quarantine: bool,
    fast: bool,
) -> Result<i32> {
    const MAX_INTERVAL_SECS: f64 = 86_400.0 * 365.0;
    if !interval.is_finite() || interval <= 0.0 || interval > MAX_INTERVAL_SECS {
        bail!("--interval must be a finite number of seconds greater than 0 and at most 365 days");
    }
    reject_fast_quarantine(fast, quarantine)?;

    let paths = runtime_paths(&dir)?;
    println!("[watch] root = {}", paths.root.display());
    if fast {
        eprintln!("[watch] --fast compares size and mtime only; file contents are not hashed");
    }

    let _lock = lifecycle::acquire_singleton(&paths.lock_file)?;
    lifecycle::install_panic_hook();
    lifecycle::install_signal_handler(paths.alert_path.clone())?;

    let pubs = load_public_keys(&public_key_paths)?;
    ensure_append_file(&paths.alert_path)?;
    if quarantine {
        fs::create_dir_all(&paths.quarantine_dir)?;
    }

    harden::confine(
        &paths.root,
        &paths.alert_path,
        &paths.quarantine_dir,
        &paths.lock_file,
        quarantine,
    )?;

    let wd = watchdog::Watchdog::new(paths.root, quarantine, pubs)?;
    Ok(if wd.check_once(fast)? > 0 { 1 } else { 0 })
}

fn cmd_watch(
    dir: PathBuf,
    public_key_paths: Vec<PathBuf>,
    interval: f64,
    quarantine: bool,
    fast: bool,
) -> Result<i32> {
    const MAX_INTERVAL_SECS: f64 = 86_400.0 * 365.0;
    if !interval.is_finite() || interval <= 0.0 || interval > MAX_INTERVAL_SECS {
        bail!("--interval must be a finite number of seconds greater than 0 and at most 365 days");
    }
    reject_fast_quarantine(fast, quarantine)?;

    let paths = runtime_paths(&dir)?;
    println!("[watch] root = {}", paths.root.display());
    if fast {
        eprintln!("[watch] --fast compares size and mtime only; file contents are not hashed");
    }

    let _lock = lifecycle::acquire_singleton(&paths.lock_file)?;
    lifecycle::install_panic_hook();
    lifecycle::install_signal_handler(paths.alert_path.clone())?;

    let pubs = load_public_keys(&public_key_paths)?;
    ensure_append_file(&paths.alert_path)?;
    if quarantine {
        fs::create_dir_all(&paths.quarantine_dir)?;
    }

    harden::confine(
        &paths.root,
        &paths.alert_path,
        &paths.quarantine_dir,
        &paths.lock_file,
        quarantine,
    )?;

    let wd = watchdog::Watchdog::new(paths.root, quarantine, pubs)?;
    wd.watch(Duration::from_secs_f64(interval), fast)?;
    Ok(0)
  }
