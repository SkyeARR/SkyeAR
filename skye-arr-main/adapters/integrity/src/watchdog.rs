//! Signed file-integrity snapshot and later comparison.
//!
//! `snapshot` records regular files, symlinks, and non-regular files under
//! the root, then signs that map. It does not run file contents.
//! `check_once` and `watch` report differences from that signed map.
//!
//! Not signed, by directory name, anywhere except the root itself:
//! `.git` (other than `<root>/.git/hooks`), `node_modules`, `__pycache__`,
//! `.venv`, `venv`, `target`, `dist`, `build`, `.next`, `.mypy_cache`,
//! `.pytest_cache`.
//! `<root>/.quarantine` is not signed. `.quarantine` elsewhere is signed.
//! These root files are not signed: `.watchdog_baseline.json`,
//! `.watchdog_baseline.json.tmp`, `.watchdog_alerts.log`, `.watchdog.lock`.
//! The same names in a subdirectory are signed.
//! The baseline is written mode `0600`. Its temporary file is a random
//! name in the destination directory, created with `O_EXCL`.
//! A regular file larger than 32 MiB is not hashed.
//! The signed payload includes `created`, a monotonic `seq`, and `prev`
//! (the digest of the previous chain record). The chain is a log outside
//! the watched root, mode `0600`, opened only for append. The baseline
//! must be the last record. Age is not a control: a current tip is
//! accepted at any age, and an older signed baseline is rejected at any
//! age. The log and its directory must support `FS_APPEND_FL`, so they
//! cannot be shortened. Failure to apply the seal is fatal. `prepare_trusted_state`
//! re-reads `FS_APPEND_FL` before it loads a tip, when the chain directory exists.
//! `check_once` and every `watch` pass re-read that flag and fail closed if it is gone.
//! The descriptors are opened before confinement, because the chain lives
//! outside the landlock ruleset.
//!
//! `--fast` compares size and whole-second mtime for ordinary files.
//! It does not hash those files. Decoys, dependency manifests, and
//! `<root>/.git/hooks` are still hashed. `--fast` cannot be combined
//! with quarantine.
//!
//! Quarantine renames the directory entry into `<root>/.quarantine`.
//! It does not write a replacement at the original path and it does not
//! follow a symlink. A missing path is reported once per distinct
//! message. Watch repeats a path only when its message changes.
//! Messages for a content or type difference include both hash prefixes,
//! so a later write is not suppressed.
//!
//! Any path that is not in the baseline is critical, including a benign
//! new file. A missing ordinary file is medium. A missing decoy is
//! critical. Permission bits other than the execute bit are stored and
//! not compared.
//!
//! Posture: snapshot signs the map with Ed25519 + ML-DSA-65. Content hashes inside the map are not that signature. check re-reads FS_APPEND_FL before loading a tip and before comparing the tree. `<root>/.quarantine` and the root baseline, alert, and lock files are not in the signed map; a local owner who can write those paths is outside the signature. A symlink is not followed into a hash of another tree.

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha3::{Digest, Sha3_256, Sha3_512};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use subtle::ConstantTimeEq;
use walkdir::{DirEntry, WalkDir};

use crate::crypto::{self, ALGO_ID, BASELINE_VERSION};
use crate::crypto::{HybridSignature, PrivateBundle, PublicBundle};
use crate::scan;
use crate::trap;
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Severity {
    Med,
    High,
    Crit,
}

fn read_regular_nofollow(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = open_nofollow(path).with_context(|| format!("open {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("metadata opened file {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() > limit {
        bail!("{} is over the {limit} byte read limit", path.display());
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    if bytes.len() as u64 > limit {
        bail!("{} exceeded the {limit} byte read limit", path.display());
    }
    Ok(bytes)
}

/// Opens a regular file beneath `root` without following path symlinks.
pub fn open_regular_beneath(root: &File, relative: &Path) -> Result<File> {
    let components = relative.components().collect::<Vec<_>>();
    if components.is_empty()
        || relative.is_absolute()
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        bail!("resource path is not a safe relative path");
    }

    #[cfg(unix)]
    {
        use rustix::fs::{openat, Mode, OFlags};
        use std::os::fd::AsFd;

        if !root.metadata()?.is_dir() {
            bail!("resource root is not a directory");
        }
        let mut directory = root.try_clone().context("clone resource root handle")?;

        for component in components.iter().take(components.len() - 1) {
            let Component::Normal(name) = component else {
                bail!("resource path contains an unsafe component");
            };
            let fd = openat(
                directory.as_fd(),
                *name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("open resource directory {}", name.to_string_lossy()))?;
            directory = File::from(fd);
        }

        let Some(Component::Normal(name)) = components.last() else {
            bail!("resource path contains an unsafe component");
        };
        let fd = openat(
            directory.as_fd(),
            *name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .with_context(|| format!("open resource {}", name.to_string_lossy()))?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            bail!("resource is not a regular file");
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, relative);
        bail!("safe resource opening is unavailable on this platform");
    }
}

impl Severity {
    fn as_str(&self) -> &'static str {
        match self {
            Severity::Med => "MED",
            Severity::High => "HIGH",
            Severity::Crit => "CRIT",
        }
    }
}

#[derive(Clone, Debug)]
struct Alert {
    sev: Severity,
    rel: String,
    why: String,
}

/// `alert` is the alert log opened write-only append by the caller, before
/// confinement. After confine, this descriptor is the only way the process
/// can record an alert: the ruleset grants no path to it. Cooperative stops
/// are read from a `signalfd` on this thread. No helper thread is started.
pub fn check_confined(
    root: PathBuf,
    alert: fs::File,
    quarantine_dir: &Path,
    lock_file: &Path,
    quarantine: bool,
    pubs: Vec<PublicBundle>,
    fast: bool,
) -> Result<usize> {
    let mut wd = Watchdog::new(root, quarantine, pubs)?;
    if quarantine && quarantine_dir != wd.quar_dir() {
        bail!(
            "quarantine directory {} is not {}",
            quarantine_dir.display(),
            wd.quar_dir().display()
        );
    }
    let signal_alert = alert
        .try_clone()
        .context("clone alert descriptor for the signal thread")?;
    wd.set_alert_fd(alert);
    wd.prepare_trusted_state()?;
    wd.arm_append_watch()?;
    crate::harden::confine(wd.root(), wd.quar_dir(), lock_file, quarantine)?;
    // signalfd does not create a thread. A thread created before restrict_self
    // would stay outside the domain until ABI v8.
    crate::lifecycle::install_signal_handler(signal_alert)?;
    wd.check_once(fast)
}

/// See [`check_confined`] for the pre-opened alert descriptor contract.
pub fn watch_confined(
    root: PathBuf,
    alert: fs::File,
    quarantine_dir: &Path,
    lock_file: &Path,
    quarantine: bool,
    pubs: Vec<PublicBundle>,
    interval: Duration,
    fast: bool,
) -> Result<()> {
    let mut wd = Watchdog::new(root, quarantine, pubs)?;
    if quarantine && quarantine_dir != wd.quar_dir() {
        bail!(
            "quarantine directory {} is not {}",
            quarantine_dir.display(),
            wd.quar_dir().display()
        );
    }
    let signal_alert = alert
        .try_clone()
        .context("clone alert descriptor for the signal thread")?;
    wd.set_alert_fd(alert);
    wd.prepare_trusted_state()?;
    wd.arm_append_watch()?;
    crate::harden::confine(wd.root(), wd.quar_dir(), lock_file, quarantine)?;
    crate::lifecycle::install_signal_handler(signal_alert)?;
    wd.watch(interval, fast)
}

const SKIP_DIR_NAMES: &[&str] = &[
    ".git",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "target",
    "dist",
    "build",
    ".next",
    ".mypy_cache",
    ".pytest_cache",
];

const ROOT_FILES: &[&str] = &[
    ".watchdog_baseline.json",
    ".watchdog_baseline.json.tmp",
    ".watchdog_alerts.log",
    ".watchdog.lock",
];

/// A regular file above this size is not hashed. Snapshot refuses it.
/// A later check reports it and keeps going, so one huge file cannot
/// pin the watcher in a read loop.
const MAX_HASH_BYTES: u64 = 32 * 1024 * 1024;
/// A signed baseline is metadata, but parsing it must still be bounded.
const MAX_BASELINE_BYTES: u64 = 64 * 1024 * 1024;

/// The chain log is one short record per snapshot. A larger file is refused.
const MAX_CHAIN_BYTES: u64 = 32 * 1024 * 1024;

/// One chain record is a single line of digests and a timestamp.
const MAX_CHAIN_LINE: usize = 1024;

/// One signed record in the baseline map.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    /// SHA3-256 of the file bytes. For a symlink, the hash is of the
    /// target path's raw bytes, not of the target file. For a fifo,
    /// socket, or device, the hash is of a fixed type tag and the file
    /// is not opened.
    pub sha3_256: String,
    /// Length in bytes. Zero for a symlink or a non-regular file.
    pub size: u64,
    /// True when any execute bit is set.
    pub exec: bool,
    /// Permission bits other than the execute bit. Stored, not compared.
    pub mode: Option<u32>,
    /// Whole-second modification time. `--fast` uses this for ordinary files.
    pub mtime: Option<i64>,
    /// Symlink target bytes. Not a lossy Unicode path. Absent for other files.
    pub symlink_target: Option<Vec<u8>>,
    /// Special-file type, omitted for regular files and symlinks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// True when this path is a decoy under `.watchdog_traps`.
    #[serde(default)]
    pub trap: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselineFile {
    version: u32,
    created: String,
    seq: u64,
    prev: String,
    algorithm: String,
    key_id: String,
    files_sha3_512: String,
    signature: HybridSignature,
    files: BTreeMap<String, FileEntry>,
}

#[derive(Clone, PartialEq, Eq)]
struct ChainLink {
    seq: u64,
    created: String,
    key_id: String,
    files_sha3_512: String,
    prev: String,
}

struct Observed {
    entry: FileEntry,
    /// True only when `sha3_256` is the hash of bytes read from a
    /// regular file opened with `O_NOFOLLOW`.
    hashed_file: bool,
}

/// Chain store descriptors opened before confinement. Later checks ioctl
/// these fds. Opening the chain path after `confine` cannot succeed: the
/// store is outside the ruleset.
struct AppendFds {
    log: File,
    dir: File,
    records: File,
}

/// Compares a tree to a signed baseline. Does not run file contents.
pub struct Watchdog {
    root: PathBuf,
    quarantine: bool,
    trusted_pubs: Vec<PublicBundle>,
    baseline_path: PathBuf,
    alert_path: PathBuf,
    quar_dir: PathBuf,
    chain_dir: PathBuf,
    chain_log: PathBuf,
    trusted_state: RefCell<Option<ChainLink>>,
    quarantined: RefCell<HashSet<String>>,
    /// Pre-opened write-only append descriptor, set before confinement.
    alert_fd: RefCell<Option<fs::File>>,
    /// Set by [`Watchdog::arm_append_watch`] before confinement.
    append_fds: RefCell<Option<AppendFds>>,
}

/// Refuses when `dir` is a symlink. A missing path is not a symlink.
pub fn refuse_quarantine_symlink(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("{} is a symlink; refusing quarantine", dir.display());
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("lstat {}", dir.display())),
    }
}

impl Watchdog {
    /// Canonicalizes `root` and trusts only the public keys in `trusted_pubs`.
    pub fn new(root: PathBuf, quarantine: bool, trusted_pubs: Vec<PublicBundle>) -> Result<Self> {
        let root = fs::canonicalize(&root)
            .with_context(|| format!("cannot canonicalize {}", root.display()))?;
        let chain_dir = chain_dir_path(&root);
        let chain_log = chain_dir.join("log");
        let trusted_state = if chain_dir.exists() {
            read_chain(&chain_dir, &chain_log)?
        } else {
            None
        };
        Ok(Self {
            baseline_path: root.join(".watchdog_baseline.json"),
            alert_path: root.join(".watchdog_alerts.log"),
            quar_dir: root.join(".quarantine"),
            chain_dir,
            chain_log,
            trusted_state: RefCell::new(trusted_state),
            quarantined: RefCell::new(HashSet::new()),
            alert_fd: RefCell::new(None),
            append_fds: RefCell::new(None),
            root,
            quarantine,
            trusted_pubs,
        })
    }

    /// The canonical watched root.
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// `<root>/.quarantine`. This is not followed if it is a symlink.
    pub fn quar_dir(&self) -> &Path {
        &self.quar_dir
    }

    /// Install the pre-opened alert descriptor. Must happen before
    /// `harden::confine`, which keeps no path rights to the alert log.
    pub fn set_alert_fd(&mut self, alert: fs::File) {
        *self.alert_fd.borrow_mut() = Some(alert);
    }

    /// Open the chain log, its directory, and the records directory, and
    /// keep the descriptors. Must run before `harden::confine`. Refuses
    /// unless each inode already has `FS_APPEND_FL`.
    pub fn arm_append_watch(&self) -> Result<()> {
        let records = self.chain_dir.join("records");
        let log = File::open(&self.chain_log)
            .with_context(|| format!("open {} to arm FS_APPEND_FL watch", self.chain_log.display()))?;
        let dir = File::open(&self.chain_dir)
            .with_context(|| format!("open {} to arm FS_APPEND_FL watch", self.chain_dir.display()))?;
        let records_file = File::open(&records)
            .with_context(|| format!("open {} to arm FS_APPEND_FL watch", records.display()))?;
        require_append_flag(&log, &self.chain_log)?;
        require_append_flag(&dir, &self.chain_dir)?;
        require_append_flag(&records_file, &records)?;
        *self.append_fds.borrow_mut() = Some(AppendFds {
            log,
            dir,
            records: records_file,
        });
        Ok(())
    }

    /// Re-read `FS_APPEND_FL`. Armed checks use the pre-opened descriptors.
    /// An unconfined check opens by path. Either way a missing flag fails closed.
    fn require_append_only(&self) -> Result<()> {
        let records = self.chain_dir.join("records");
        if let Some(fds) = self.append_fds.borrow().as_ref() {
            require_append_flag(&fds.log, &self.chain_log)?;
            require_append_flag(&fds.dir, &self.chain_dir)?;
            require_append_flag(&fds.records, &records)?;
            return Ok(());
        }
        let log = File::open(&self.chain_log).with_context(|| {
            format!("open {} to re-read FS_APPEND_FL", self.chain_log.display())
        })?;
        let dir = File::open(&self.chain_dir).with_context(|| {
            format!("open {} to re-read FS_APPEND_FL", self.chain_dir.display())
        })?;
        let records_file = File::open(&records)
            .with_context(|| format!("open {} to re-read FS_APPEND_FL", records.display()))?;
        require_append_flag(&log, &self.chain_log)?;
        require_append_flag(&dir, &self.chain_dir)?;
        require_append_flag(&records_file, &records)?;
        Ok(())
    }

    fn prepare_trusted_state(&self) -> Result<()> {
        if self.chain_dir.exists() {
            self.require_append_only()?;
        }
        self.reload_chain()?;
        if self.trusted_state.borrow().is_none() {
            bail!(
                "no chain tip at {} — run `baseline` on a tree you trust first",
                self.chain_log.display()
            );
        }
        Ok(())
    }

    /// Reloads the append-only log. A higher tip replaces memory.
    /// A lower tip is a rewind and is rejected. The log is not rewritten.
    /// After confinement the chain is outside the ruleset, so a check uses
    /// the tip loaded here.
    fn reload_chain(&self) -> Result<()> {
        if !self.chain_dir.exists() {
            return Ok(());
        }
        let disk = read_chain(&self.chain_dir, &self.chain_log)?;
        let memory = self.trusted_state.borrow().clone();
        match (disk, memory) {
            (None, None) => Ok(()),
            (None, Some(_)) => {
                bail!("chain log {} was rewound", self.chain_log.display())
            }
            (Some(disk), None) => {
                *self.trusted_state.borrow_mut() = Some(disk);
                Ok(())
            }
            (Some(disk), Some(memory)) if disk.seq > memory.seq => {
                *self.trusted_state.borrow_mut() = Some(disk);
                Ok(())
            }
            (Some(disk), Some(memory)) if disk.seq < memory.seq => bail!(
                "chain log {} was rewound from seq {} to {}",
                self.chain_log.display(),
                memory.seq,
                disk.seq
            ),
            (Some(disk), Some(memory)) => {
                if disk != memory {
                    bail!(
                        "chain log {} does not match this process",
                        self.chain_log.display()
                    );
                }
                Ok(())
            }
        }
    }

    fn ensure_chain(&self) -> Result<()> {
        ensure_chain_store(&self.chain_dir, &self.chain_log)
    }

    /// Hashes the tree and writes `.watchdog_baseline.json` only when every symlink stays inside the tree.
    pub fn snapshot(&self, signing_key: &PrivateBundle, signing_pub: &PublicBundle) -> Result<()> {
        let derived = signing_key.to_public()?;
        if derived.key_id != signing_pub.key_id {
            bail!("signing private key does not match the public key");
        }
        if !self
            .trusted_pubs
            .iter()
            .any(|k| k.key_id == signing_pub.key_id)
        {
            bail!("signing public key is not in this process's trusted set");
        }

        let walked = self.walk_all()?;
        let hashed: Vec<Result<(String, Observed)>> = walked
            .par_iter()
            .map(|(rel, abs)| {
                fingerprint(abs, None, false, trap::is_trap(rel), rel, Path::new(rel))
                    .map(|obs| (rel.clone(), obs))
            })
            .collect();

        let mut map = BTreeMap::new();
        let mut failures = 0usize;
        let mut first_failure: Option<String> = None;
        for item in hashed {
            match item {
                Ok((rel, obs)) => {
                    if let Some(target) = &obs.entry.symlink_target {
                        if symlink_escapes(target) {
                            bail!("{rel} symlink target is absolute or contains ..");
                        }
                    }
                    map.insert(rel, obs.entry);
                }
                Err(err) => {
                    failures += 1;
                    if first_failure.is_none() {
                        first_failure = Some(format!("{err:#}"));
                    }
                }
            }
        }
        if let Some(msg) = first_failure {
            bail!("{msg} ({failures} paths could not be recorded)");
        }

        self.ensure_chain()?;
        self.reload_chain()?;
        let (seq, prev) = match self.trusted_state.borrow().clone() {
            Some(tip) => {
                let seq = tip
                    .seq
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("baseline sequence number is exhausted"))?;
                (seq, link_digest(&tip))
            }
            None => (1, genesis_prev()),
        };
        let files_hash = files_digest(&map)?;
        let created = Utc::now().to_rfc3339();
        let msg = crypto::build_sign_message(
            &created,
            seq,
            &prev,
            ALGO_ID,
            &signing_pub.key_id,
            &files_hash,
        );
        let signature = crypto::sign_hybrid(signing_key, &msg)?;
        let bf = BaselineFile {
            version: BASELINE_VERSION,
            created,
            seq,
            prev,
            algorithm: ALGO_ID.into(),
            key_id: signing_pub.key_id.clone(),
            files_sha3_512: files_hash,
            signature,
            files: map,
        };
        let bytes = serde_json::to_vec_pretty(&bf)?;
        let parsed: BaselineFile = serde_json::from_slice(&bytes)?;
        let n = parsed.files.len();
        self.verify_signed_baseline(&parsed)?;
        write_private_atomic(&self.baseline_path, &bytes)?;
        let link = ChainLink {
            seq: parsed.seq,
            created: parsed.created.clone(),
            key_id: parsed.key_id.clone(),
            files_sha3_512: parsed.files_sha3_512.clone(),
            prev: parsed.prev.clone(),
        };
        append_link(&self.chain_dir, &self.chain_log, &link)?;
        let tip = read_chain(&self.chain_dir, &self.chain_log)?
            .ok_or_else(|| anyhow!("chain log has no tip after it was appended"))?;
        if tip != link {
            bail!("chain tip does not match the baseline that was just written");
        }
        *self.trusted_state.borrow_mut() = Some(tip);
        self.load_and_verify_baseline()
            .context("baseline failed verification after it was written")?;
        println!(
            "[baseline] recorded {n} paths"
        );
        Ok(())
    }

    fn load_and_verify_baseline(&self) -> Result<BTreeMap<String, FileEntry>> {
        let data = read_regular_nofollow(&self.baseline_path, MAX_BASELINE_BYTES).with_context(|| {
            format!(
                "no baseline at {} — run `baseline` on a tree you trust first",
                self.baseline_path.display()
            )
        })?;
        let bf: BaselineFile = serde_json::from_slice(&data)?;
        let files = self.verify_signed_baseline(&bf)?;
        self.enforce_current(&bf)?;
        Ok(files)
    }

    fn enforce_current(&self, bf: &BaselineFile) -> Result<()> {
        let state = self.trusted_state.borrow().clone().ok_or_else(|| {
            anyhow!(
                "no chain tip at {} — run `baseline` on a tree you trust first",
                self.chain_log.display()
            )
        })?;
        if state.seq != bf.seq
            || state.created != bf.created
            || state.key_id != bf.key_id
            || state.files_sha3_512 != bf.files_sha3_512
            || state.prev != bf.prev
        {
            bail!("baseline is not the latest authorized snapshot");
        }
        Ok(())
    }

    fn verify_signed_baseline(&self, bf: &BaselineFile) -> Result<BTreeMap<String, FileEntry>> {
        if bf.version != BASELINE_VERSION {
            bail!("baseline version {} is not {BASELINE_VERSION}", bf.version);
        }
        if bf.algorithm != ALGO_ID {
            bail!("baseline algorithm {} is not {ALGO_ID}", bf.algorithm);
        }
        if bf.seq == 0 {
            bail!("baseline has no sequence number");
        }
        if !is_digest(&bf.prev) {
            bail!("baseline prev is not a chain digest");
        }
        let pk = self
            .trusted_pubs
            .iter()
            .find(|k| k.key_id == bf.key_id)
            .ok_or_else(|| {
                anyhow!(
                    "baseline key_id {} is not in the trusted set ({})",
                    bf.key_id,
                    self.trusted_pubs
                        .iter()
                        .map(|k| k.key_id.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                )
            })?;
        let computed = files_digest(&bf.files)?;
        if computed != bf.files_sha3_512 {
            bail!("baseline file map does not match files_sha3_512");
        }
        let msg = crypto::build_sign_message(
            &bf.created,
            bf.seq,
            &bf.prev,
            &bf.algorithm,
            &bf.key_id,
            &bf.files_sha3_512,
        );
        crypto::verify_hybrid(pk, &msg, &bf.signature)
            .context("baseline signature did not verify")?;
        Ok(bf.files.clone())
    }

    fn emit(&self, a: &Alert) {
        let line = format!(
            "[{}] {:<4} {} :: {}",
            Utc::now().format("%Y-%m-%d %H:%M:%S"),
            a.sev.as_str(),
            one_line(&a.rel),
            one_line(&a.why)
        );
        println!("{line}");
        let bytes = format!("{line}\n");
        let mut borrowed = self.alert_fd.borrow_mut();
        if let Some(f) = borrowed.as_mut() {
            // The pre-opened descriptor: the only channel once confined.
            if let Err(err) = crate::lifecycle::write_append_checked(f, bytes.as_bytes()) {
                eprintln!("[fatal] {err:#}");
                std::process::exit(2);
            }
        } else if let Ok(mut f) = crate::lifecycle::open_alert_append(&self.alert_path) {
            if let Err(err) = crate::lifecycle::write_append_checked(&mut f, bytes.as_bytes()) {
                eprintln!("[fatal] {err:#}");
                std::process::exit(2);
            }
        }
        if self.quarantine && matches!(a.sev, Severity::High | Severity::Crit) {
            self.move_to_quarantine(&a.rel);
        }
    }

    fn move_to_quarantine(&self, rel: &str) {
        if let Err(err) = refuse_quarantine_symlink(&self.quar_dir) {
            println!("           -> quarantine refused: {err:#}");
            return;
        }
        if !safe_rel(rel) || is_excluded_rel(rel) || self.quarantined.borrow().contains(rel) {
            return;
        }
        let src = self.root.join(rel);
        if src.symlink_metadata().is_err() {
            return;
        }
        let flat = rel.replace('/', "__").replace('\\', "__");
        for i in 0..1_000u32 {
            let name = if i == 0 {
                flat.clone()
            } else {
                format!("{flat}.{i}")
            };
            let dst = self.quar_dir.join(name);
            if dst.symlink_metadata().is_ok() {
                continue;
            }
            match fs::rename(&src, &dst) {
                Ok(()) => {
                    self.quarantined.borrow_mut().insert(rel.to_string());
                    match make_readonly_file(&dst) {
                        Ok(()) => println!("           -> moved to {}", dst.display()),
                        Err(err) => println!(
                            "           -> moved to {} (mode 0400 not set: {err})",
                            dst.display()
                        ),
                    }
                }
                Err(err) => println!("           -> move to quarantine failed: {err}"),
            }
            return;
        }
        println!("           -> move to quarantine failed: destination names exhausted");
    }

    fn collect_alerts(&self, fast: bool) -> Result<Vec<Alert>> {
        if fast && self.quarantine {
            bail!("--fast cannot be combined with --quarantine");
        }
        let baseline = self.load_and_verify_baseline()?;
        let mut alerts = Vec::new();
        let mut seen = HashSet::new();
        let root = self.root.clone();

        for entry in WalkDir::new(&self.root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !is_skipped_dir(&root, e))
        {
            let entry = match entry {
                Ok(e) => e,
                Err(err) => {
                    let rel = err
                        .path()
                        .map(|p| display_rel(&self.root, p))
                        .unwrap_or_else(|| "?".into());
                    alerts.push(alert(
                        Severity::High,
                        rel,
                        format!("directory entry could not be read: {err}"),
                    ));
                    continue;
                }
            };
            if entry.file_type().is_dir() {
                continue;
            }
            let abs = entry.path();
            let rel = match abs.strip_prefix(&self.root) {
                Ok(r) => rel_key(r),
                Err(_) => continue,
            };
            if !safe_rel(&rel) || is_excluded_rel(&rel) {
                continue;
            }
            seen.insert(rel.clone());
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_trap = trap::is_trap(&rel);
            match baseline.get(&rel) {
                None => self.note_new(&mut alerts, abs, &rel, &name, is_trap),
                Some(prev) => self.note_known(&mut alerts, abs, &rel, &name, prev, fast, is_trap),
            }
        }

        for (rel, entry) in &baseline {
            if !safe_rel(rel) {
                alerts.push(alert(
                    Severity::Crit,
                    rel.clone(),
                    "baseline path is not a relative path under the root".into(),
                ));
                continue;
            }
            if is_excluded_rel(rel) || seen.contains(rel) {
                continue;
            }
            let (sev, why) = if entry.trap || trap::is_trap(rel) {
                (Severity::Crit, "decoy file is missing from the tree".into())
            } else {
                (Severity::Med, "file is missing from the tree".into())
            };
            alerts.push(alert(sev, rel.clone(), why));
        }
        Ok(alerts)
    }

    fn note_new(&self, alerts: &mut Vec<Alert>, abs: &Path, rel: &str, name: &str, is_trap: bool) {
        let obs = match fingerprint(abs, None, false, is_trap, rel, Path::new(name)) {
            Ok(obs) => obs,
            Err(err) => {
                alerts.push(alert(
                    Severity::High,
                    rel.to_string(),
                    format!("path is not in the baseline and could not be read: {err}"),
                ));
                return;
            }
        };
        let why = if is_trap {
            format!(
                "decoy path is not in the baseline ({})",
                prefix(&obs.entry.sha3_256)
            )
        } else if !obs.hashed_file && obs.entry.symlink_target.is_none() {
            format!(
                "path is not in the baseline and is not a regular file ({})",
                prefix(&obs.entry.sha3_256)
            )
        } else {
            format!(
                "path is not in the baseline ({})",
                prefix(&obs.entry.sha3_256)
            )
        };
        alerts.push(alert(Severity::Crit, rel.to_string(), why));
        self.note_symlink_and_scan(alerts, abs, rel, name, None, &obs);
    }

    fn note_known(
        &self,
        alerts: &mut Vec<Alert>,
        abs: &Path,
        rel: &str,
        name: &str,
        prev: &FileEntry,
        fast: bool,
        is_trap: bool,
    ) {
        let obs = match fingerprint(abs, Some(prev), fast, is_trap, rel, Path::new(name)) {
            Ok(obs) => obs,
            Err(err) => {
                alerts.push(alert(
                    Severity::High,
                    rel.to_string(),
                    format!("baseline path could not be read: {err}"),
                ));
                return;
            }
        };
        let cur = &obs.entry;
        let target_changed = symlink_targets_differ(&prev.symlink_target, &cur.symlink_target);
        if cur.sha3_256 != prev.sha3_256 || target_changed || cur.kind != prev.kind {
            let why = if prev.trap || is_trap {
                format!(
                    "decoy file differs from the baseline ({} -> {})",
                    prefix(&prev.sha3_256),
                    prefix(&cur.sha3_256)
                )
            } else if prev.symlink_target.is_none() && cur.symlink_target.is_some() {
                format!(
                    "regular file replaced by a symlink ({} -> {})",
                    prefix(&prev.sha3_256),
                    prefix(&cur.sha3_256)
                )
            } else if prev.symlink_target.is_some() && cur.symlink_target.is_none() {
                format!(
                    "symlink replaced by a non-symlink ({} -> {})",
                    prefix(&prev.sha3_256),
                    prefix(&cur.sha3_256)
                )
            } else if cur.symlink_target.is_some() {
                format!(
                    "symlink target differs from the baseline ({} -> {})",
                    prefix(&prev.sha3_256),
                    prefix(&cur.sha3_256)
                )
            } else if !obs.hashed_file {
                format!(
                    "non-regular file differs from the baseline ({} -> {}); contents were not read",
                    prefix(&prev.sha3_256),
                    prefix(&cur.sha3_256)
                )
            } else {
                format!(
                    "content differs from the baseline ({} -> {})",
                    prefix(&prev.sha3_256),
                    prefix(&cur.sha3_256)
                )
            };
            let sev = if prev.trap || is_trap {
                Severity::Crit
            } else {
                Severity::High
            };
            alerts.push(alert(sev, rel.to_string(), why));
            if obs.hashed_file && scan::is_dependency_manifest(name) {
                alerts.push(alert(
                    Severity::Crit,
                    rel.to_string(),
                    format!(
                        "dependency manifest bytes differ from the baseline ({} -> {})",
                        prefix(&prev.sha3_256),
                        prefix(&cur.sha3_256)
                    ),
                ));
            }
        }
        if cur.exec && !prev.exec {
            alerts.push(alert(
                Severity::Med,
                rel.to_string(),
                "execute permission was added".into(),
            ));
        }
        self.note_symlink_and_scan(alerts, abs, rel, name, Some(prev), &obs);
    }

    fn note_symlink_and_scan(
        &self,
        alerts: &mut Vec<Alert>,
        abs: &Path,
        rel: &str,
        name: &str,
        prev: Option<&FileEntry>,
        obs: &Observed,
    ) {
        if let Some(target) = &obs.entry.symlink_target {
            let changed = match prev {
                None => true,
                Some(prev) => match &prev.symlink_target {
                    Some(old) => bytes_differ(old, target),
                    None => true,
                },
            };
            if changed && symlink_escapes(target) {
                alerts.push(alert(
                    Severity::High,
                    rel.to_string(),
                    format!(
                        "symlink target is absolute or contains .. ({})",
                        prefix(&obs.entry.sha3_256)
                    ),
                ));
            }
        }
        let hash_changed = match prev {
            None => true,
            Some(prev) => obs.entry.sha3_256 != prev.sha3_256,
        };
        if obs.hashed_file && hash_changed {
            // `*.rs` is a scan extension. `lib.rs` is also scanned by name.
            if prev.is_none() && !obs.entry.exec && !scan::has_scan_ext(name) {
                return;
            }
            if prev.is_some() && !scan::has_scan_ext(name) {
                return;
            }
            for (sev, why) in scan::scan_content(abs) {
                alerts.push(alert(sev, rel.to_string(), why.into()));
            }
        }
    }

    /// Compares the tree once. Returns the number of alerts.
    /// Fails closed when the chain store no longer has `FS_APPEND_FL`.
    pub fn check_once(&self, fast: bool) -> Result<usize> {
        self.require_append_only()?;
        let alerts = self.collect_alerts(fast)?;
        for a in &alerts {
            self.emit(a);
        }
        Ok(alerts.len())
    }

    /// Compares the tree until the process is stopped. Repeats a path only when its message changes.
    /// Each pass re-reads `FS_APPEND_FL` before comparing the tree.
    pub fn watch(&self, interval: Duration, fast: bool) -> Result<()> {
        println!(
            "[watchdog] comparing {} every {:?} (stop with SIGINT or SIGTERM)",
            self.root.display(),
            interval
        );
        if !crate::lifecycle::heartbeat_wired() {
            eprintln!(
                "heartbeat: unwired; SIGKILL cannot be observed here, and this process will not signal a supervisor to claim it is alive"
            );
        }
        let mut active: HashSet<(String, String)> = HashSet::new();
        loop {
            self.require_append_only()?;
            let alerts = self.collect_alerts(fast)?;
            let mut now = HashSet::new();
            for a in &alerts {
                let key = (a.rel.clone(), a.why.clone());
                now.insert(key.clone());
                if !active.contains(&key) {
                    self.emit(a);
                }
            }
            active = now;
            crate::lifecycle::pulse_heartbeat()?;
            if crate::lifecycle::wait_cooperative(interval)? {
                crate::lifecycle::exit_on_cooperative_stop()?;
            }
        }
    }

    fn walk_all(&self) -> Result<Vec<(String, PathBuf)>> {
        let mut out = Vec::new();
        let root = self.root.clone();
        for entry in WalkDir::new(&self.root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !is_skipped_dir(&root, e))
        {
            let entry = entry?;
            if entry.file_type().is_dir() {
                continue;
            }
            let abs = entry.path().to_path_buf();
            let rel = match abs.strip_prefix(&self.root) {
                Ok(r) => rel_key(r),
                Err(_) => continue,
            };
            if !safe_rel(&rel) || is_excluded_rel(&rel) {
                continue;
            }
            out.push((rel, abs));
        }
        Ok(out)
    }
}

fn files_digest(map: &BTreeMap<String, FileEntry>) -> Result<String> {
    Ok(hex::encode(Sha3_512::digest(serde_json::to_vec(map)?)))
}

fn chain_dir_path(root: &Path) -> PathBuf {
    root.parent()
        .unwrap_or_else(|| Path::new("/"))
        .join(format!(
            ".{}.watchdog_chain",
            root.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("root")
        ))
}

fn genesis_prev() -> String {
    hex::encode(Sha3_512::digest(
        b"codebase-watchdog/baseline-chain/genesis\n",
    ))
}

fn link_digest(link: &ChainLink) -> String {
    let canonical = format!(
        "codebase-watchdog/baseline-chain/v1\nseq={}\ncreated={}\nkey_id={}\nfiles_sha3_512={}\nprev={}\n",
        link.seq, link.created, link.key_id, link.files_sha3_512, link.prev
    );
    hex::encode(Sha3_512::digest(canonical.as_bytes()))
}

fn is_digest(value: &str) -> bool {
    value.len() == 128 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn ensure_chain_store(dir: &Path, log: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("{} is a symlink; refusing the chain log", dir.display());
        }
        Ok(meta) if !meta.is_dir() => bail!("{} is not a directory", dir.display()),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        Err(err) => return Err(err).with_context(|| format!("lstat {}", dir.display())),
    }
    set_owner_mode(dir, 0o700)?;
    let records = dir.join("records");
    match fs::symlink_metadata(&records) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("{} is a symlink; refusing chain records", records.display());
        }
        Ok(meta) if !meta.is_dir() => bail!("{} is not a directory", records.display()),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&records).with_context(|| format!("create {}", records.display()))?;
        }
        Err(err) => return Err(err).with_context(|| format!("lstat {}", records.display())),
    }
    set_owner_mode(&records, 0o700)?;
    match fs::symlink_metadata(log) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => bail!("{} is not a regular file", log.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(log)
                .with_context(|| format!("create {}", log.display()))?;
        }
        Err(err) => return Err(err).with_context(|| format!("lstat {}", log.display())),
    }
    set_owner_mode(log, 0o600)?;
    seal_append_only(log)?;
    seal_append_only(dir)?;
    seal_append_only(&records)?;
    Ok(())
}

fn read_chain(dir: &Path, log: &Path) -> Result<Option<ChainLink>> {
    if !dir.is_dir() {
        bail!("{} is not a chain directory", dir.display());
    }
    let log_bytes = fs::read(log).with_context(|| format!("read {}", log.display()))?;
    if log_bytes.len() as u64 > MAX_CHAIN_BYTES {
        bail!(
            "chain log {} is over the {MAX_CHAIN_BYTES} byte limit",
            log.display()
        );
    }
    let from_log = parse_chain(&log_bytes)?;
    let from_records = read_record_files(&dir.join("records"))?;
    match (from_log, from_records) {
        (None, None) => Ok(None),
        (Some(log_tip), Some(record_tip)) if log_tip == record_tip => Ok(Some(log_tip)),
        _ => bail!("chain log {} does not match its records", log.display()),
    }
}

fn read_record_files(dir: &Path) -> Result<Option<ChainLink>> {
    if !dir.is_dir() {
        bail!("{} is not a chain-record directory", dir.display());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            bail!("chain record name is not unicode");
        };
        if text.len() != 20 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            bail!("unexpected chain record {text}");
        }
        names.push(text.to_owned());
    }
    names.sort();
    let mut body = String::new();
    for name in &names {
        let bytes =
            fs::read(dir.join(name)).with_context(|| format!("read chain record {name}"))?;
        if bytes.len() as u64 > MAX_CHAIN_LINE as u64 {
            bail!("chain record {name} is too long");
        }
        let line = std::str::from_utf8(&bytes).context("chain record is not utf-8")?;
        if !line.ends_with('\n') || line.matches('\n').count() != 1 {
            bail!("chain record {name} is not one line");
        }
        body.push_str(line);
    }
    parse_chain(body.as_bytes())
}

fn parse_chain(bytes: &[u8]) -> Result<Option<ChainLink>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let text = std::str::from_utf8(bytes).context("chain log is not utf-8")?;
    if !text.ends_with('\n') {
        bail!("chain log is truncated");
    }
    let mut prev_digest = genesis_prev();
    let mut expect = 1u64;
    let mut tip = None;
    for (index, line) in text.split_terminator('\n').enumerate() {
        if line.is_empty() {
            bail!("chain log has an empty record");
        }
        if line.len() > MAX_CHAIN_LINE {
            bail!("chain record {} is too long", index + 1);
        }
        let link = parse_log_line(line)?;
        if link.seq != expect {
            bail!("chain seq {} is not {expect}", link.seq);
        }
        if link.prev != prev_digest {
            bail!("chain record {} does not link to its predecessor", link.seq);
        }
        prev_digest = link_digest(&link);
        expect = expect
            .checked_add(1)
            .ok_or_else(|| anyhow!("chain sequence is exhausted"))?;
        tip = Some(link);
    }
    Ok(tip)
}

fn parse_log_line(line: &str) -> Result<ChainLink> {
    let mut seq = None;
    let mut created = None;
    let mut key_id = None;
    let mut files_sha3_512 = None;
    let mut prev = None;
    for part in line.split(' ') {
        let (key, value) = part
            .split_once('=')
            .ok_or_else(|| anyhow!("chain record is not valid"))?;
        if value.is_empty() || value.bytes().any(|byte| byte.is_ascii_whitespace()) {
            bail!("chain record is not valid");
        }
        let slot = match key {
            "seq" => &mut seq,
            "created" => &mut created,
            "key_id" => &mut key_id,
            "files_sha3_512" => &mut files_sha3_512,
            "prev" => &mut prev,
            _ => bail!("chain record is not valid"),
        };
        if slot.is_some() {
            bail!("chain record repeats {key}");
        }
        *slot = Some(value.to_owned());
    }
    let seq = seq.ok_or_else(|| anyhow!("chain record has no seq"))?;
    let seq = seq
        .parse::<u64>()
        .map_err(|_| anyhow!("chain seq is not a number"))?;
    let created = created.ok_or_else(|| anyhow!("chain record has no created"))?;
    let key_id = key_id.ok_or_else(|| anyhow!("chain record has no key_id"))?;
    let files_sha3_512 = files_sha3_512.ok_or_else(|| anyhow!("chain record has no files hash"))?;
    let prev = prev.ok_or_else(|| anyhow!("chain record has no prev"))?;
    if !is_digest(&files_sha3_512) || !is_digest(&prev) {
        bail!("chain record has a bad digest");
    }
    if seq == 0 {
        bail!("chain record has no sequence number");
    }
    Ok(ChainLink {
        seq,
        created,
        key_id,
        files_sha3_512,
        prev,
    })
}

fn append_link(dir: &Path, log: &Path, link: &ChainLink) -> Result<()> {
    let line = format_log_line(link)?;
    let record = dir.join("records").join(format!("{:020}", link.seq));
    if record.exists() {
        bail!("{} already exists", record.display());
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o400);
    }
    {
        let mut file = opts
            .open(&record)
            .with_context(|| format!("create {}", record.display()))?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
    }
    set_owner_mode(&record, 0o400)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .append(true)
        .open(log)
        .with_context(|| format!("append {}", log.display()))?;
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    if let Some(parent) = log.parent() {
        let _ = File::open(parent).and_then(|opened| opened.sync_all());
    }
    Ok(())
}

fn format_log_line(link: &ChainLink) -> Result<String> {
    if link.created.is_empty()
        || link.created.bytes().any(|byte| byte.is_ascii_whitespace())
        || link.key_id.bytes().any(|byte| byte.is_ascii_whitespace())
        || !is_digest(&link.files_sha3_512)
        || !is_digest(&link.prev)
    {
        bail!("chain record fields are not safe to append");
    }
    Ok(format!(
        "seq={} created={} key_id={} files_sha3_512={} prev={}\n",
        link.seq, link.created, link.key_id, link.files_sha3_512, link.prev
    ))
}

fn set_owner_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let current = fs::symlink_metadata(path)?.permissions().mode() & 0o777;
        if current != mode {
            fs::set_permissions(path, fs::Permissions::from_mode(mode))
                .with_context(|| format!("restrict permissions on {}", path.display()))?;
        }
    }
    let _ = (path, mode);
    Ok(())
}

fn require_append_flag(file: &File, path: &Path) -> Result<()> {
    let flags = rustix::fs::ioctl_getflags(file)
        .with_context(|| format!("read flags of {}", path.display()))?;
    if flags.contains(rustix::fs::IFlags::APPEND) {
        Ok(())
    } else {
        bail!("{} is missing FS_APPEND_FL", path.display())
    }
}

fn seal_append_only(path: &Path) -> Result<()> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let flags = match rustix::fs::ioctl_getflags(&file) {
        Ok(flags) => flags,
        Err(err) => {
            return Err(err).with_context(|| format!("read flags of {}", path.display()));
        }
    };
    if flags.contains(rustix::fs::IFlags::APPEND) {
        return Ok(());
    }
    match rustix::fs::ioctl_setflags(&file, flags | rustix::fs::IFlags::APPEND) {
        Ok(()) => Ok(()),
        Err(err) => append_only_set_error(path, err),
    }
}

fn append_only_set_error(path: &Path, err: rustix::io::Errno) -> Result<()> {
    Err(err).with_context(|| {
        format!(
            "{} could not be made append-only; CAP_LINUX_IMMUTABLE is required",
            path.display()
        )
    })
}

#[cfg(test)]
fn clear_append_only(path: &Path) {
    let Ok(file) = File::open(path) else {
        return;
    };
    let Ok(flags) = rustix::fs::ioctl_getflags(&file) else {
        return;
    };
    let _ = rustix::fs::ioctl_setflags(&file, flags.difference(rustix::fs::IFlags::APPEND));
}

fn fingerprint(
    path: &Path,
    prev: Option<&FileEntry>,
    fast: bool,
    is_trap: bool,
    rel: &str,
    name: &Path,
) -> Result<Observed> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("metadata {}", path.display()))?;
    if meta.file_type().is_symlink() {
        let target = symlink_target_bytes(path)?;
        return Ok(Observed {
            entry: FileEntry {
                sha3_256: sha3_256_bytes(&target),
                size: 0,
                exec: false,
                mode: None,
                mtime: None,
                symlink_target: Some(target),
                kind: None,
                trap: is_trap,
            },
            hashed_file: false,
        });
    }
    if let Some(kind) = special_kind(&meta) {
        return Ok(Observed {
            entry: FileEntry {
                sha3_256: sha3_256_bytes(format!("codebase-watchdog/type/{kind}").as_bytes()),
                size: 0,
                exec: is_exec_meta(&meta),
                mode: Some(mode_of(&meta)),
                mtime: Some(mtime_secs(&meta)),
                symlink_target: None,
                kind: Some(kind.to_owned()),
                trap: is_trap,
            },
            hashed_file: false,
        });
    }
    if !meta.is_file() {
        bail!("{} is not a regular file or a symlink", path.display());
    }

    let size = meta.len();
    let exec = is_exec_meta(&meta);
    let mode = Some(mode_of(&meta));
    let mtime = mtime_secs(&meta);
    let name_str = name.to_string_lossy();
    if let Some(prev) = prev {
        if fast
            && !is_trap
            && !prev.trap
            && !scan::is_dependency_manifest(&name_str)
            && !rel.starts_with(".git/hooks/")
            && prev.symlink_target.is_none()
            && prev.size == size
            && prev.mtime == Some(mtime)
        {
            return Ok(Observed {
                entry: FileEntry {
                    sha3_256: prev.sha3_256.clone(),
                    size,
                    exec,
                    mode,
                    mtime: Some(mtime),
                    symlink_target: None,
                    kind: None,
                    trap: is_trap,
                },
                hashed_file: false,
            });
        }
    }

    let (hash, nbytes) = hash_regular_file(path)?;
    if nbytes != size {
        bail!(
            "{} changed size while it was read (metadata {size}, read {nbytes})",
            path.display()
        );
    }
    Ok(Observed {
        entry: FileEntry {
            sha3_256: hash,
            size,
            exec,
            mode,
            mtime: Some(mtime),
            symlink_target: None,
            kind: None,
            trap: is_trap,
        },
        hashed_file: true,
    })
}

fn hash_regular_file(path: &Path) -> Result<(String, u64)> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("metadata {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() > MAX_HASH_BYTES {
        bail!(
            "{} is {} bytes, over the {MAX_HASH_BYTES} byte hash limit",
            path.display(),
            meta.len()
        );
    }
    let mut file = open_nofollow(path).with_context(|| format!("open {}", path.display()))?;
    let opened_meta = file
        .metadata()
        .with_context(|| format!("metadata opened file {}", path.display()))?;
    if !opened_meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if opened_meta.len() > MAX_HASH_BYTES {
        bail!(
            "{} is {} bytes, over the {MAX_HASH_BYTES} byte hash limit",
            path.display(),
            opened_meta.len()
        );
    }
    let mut hasher = Sha3_256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            break;
        }
        let next = total.saturating_add(n as u64);
        if next > MAX_HASH_BYTES {
            bail!(
                "{} exceeded the {MAX_HASH_BYTES} byte hash limit while it was read",
                path.display()
            );
        }
        total = next;
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn sha3_256_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha3_256::digest(bytes))
}

#[cfg(unix)]
fn open_nofollow(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_nofollow(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

#[cfg(unix)]
fn special_kind(meta: &fs::Metadata) -> Option<&'static str> {
    use std::os::unix::fs::FileTypeExt;
    let t = meta.file_type();
    if t.is_fifo() {
        Some("fifo")
    } else if t.is_socket() {
        Some("socket")
    } else if t.is_block_device() {
        Some("block-device")
    } else if t.is_char_device() {
        Some("char-device")
    } else {
        None
    }
}

#[cfg(not(unix))]
fn special_kind(_meta: &fs::Metadata) -> Option<&'static str> {
    None
}

#[cfg(unix)]
fn mode_of(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode_of(_meta: &fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn is_exec_meta(meta: &fs::Metadata) -> bool {
    mode_of(meta) & 0o111 != 0
}

#[cfg(not(unix))]
fn is_exec_meta(_meta: &fs::Metadata) -> bool {
    false
}

fn mtime_secs(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn make_readonly_file(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = open_nofollow(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o400))?;
    }
    Ok(())
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix(".watchdog-").suffix(".tmp").rand_bytes(16);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o600));
    }
    let mut tmp = builder
        .tempfile_in(parent)
        .with_context(|| format!("create temporary file in {}", parent.display()))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("rename temporary file to {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restrict permissions on {}", path.display()))?;
    }
    if let Some(dir) = path.parent() {
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

fn is_skipped_dir(root: &Path, entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let rel = match entry.path().strip_prefix(root) {
        Ok(r) => r,
        Err(_) => return true,
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    if rel == Path::new(".git")
        || rel == Path::new(".git/hooks")
        || rel.starts_with(Path::new(".git/hooks"))
    {
        return false;
    }
    if rel == Path::new(".quarantine") || rel.starts_with(Path::new(".quarantine")) {
        return true;
    }
    if rel.starts_with(Path::new(".git")) {
        return true;
    }
    let name = entry.file_name();
    SKIP_DIR_NAMES.iter().any(|skip| name == *skip)
}

fn is_excluded_rel(rel: &str) -> bool {
    let comps: Vec<&str> = rel.split('/').filter(|part| !part.is_empty()).collect();
    let Some(first) = comps.first().copied() else {
        return false;
    };
    if comps.len() == 1 && ROOT_FILES.contains(&first) {
        return true;
    }
    if first == ".quarantine" {
        return true;
    }
    if first == ".git" {
        return match comps.get(1).copied() {
            Some("hooks" | "config") => false,
            _ => true,
        };
    }
    false
}

fn safe_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') {
        return false;
    }
    let path = Path::new(rel);
    !path.is_absolute()
        && !path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

fn symlink_escapes(target: &[u8]) -> bool {
    let path = path_from_target_bytes(target);
    path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir))
}

fn symlink_target_bytes(path: &Path) -> Result<Vec<u8>> {
    let target = fs::read_link(path).with_context(|| format!("readlink {}", path.display()))?;
    Ok(target.into_os_string().into_encoded_bytes())
}

#[cfg(unix)]
fn path_from_target_bytes(target: &[u8]) -> &Path {
    use std::os::unix::ffi::OsStrExt;
    Path::new(std::ffi::OsStr::from_bytes(target))
}

#[cfg(not(unix))]
fn path_from_target_bytes(target: &[u8]) -> &Path {
    match std::str::from_utf8(target) {
        Ok(text) => Path::new(text),
        Err(_) => Path::new("."),
    }
}

fn bytes_differ(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return true;
    }
    !bool::from(left.ct_eq(right))
}

fn symlink_targets_differ(prev: &Option<Vec<u8>>, cur: &Option<Vec<u8>>) -> bool {
    match (prev, cur) {
        (Some(left), Some(right)) => bytes_differ(left, right),
        (None, None) => false,
        _ => true,
    }
}

fn rel_key(rel: &Path) -> String {
    rel.components()
        .filter_map(|comp| match comp {
            Component::Normal(name) => Some(path_component_key(name)),
            Component::CurDir => None,
            other => Some(path_component_key(other.as_os_str())),
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn path_component_key(name: &std::ffi::OsStr) -> String {
    let bytes = name.as_encoded_bytes();
    let mut out = String::new();
    let mut offset = 0;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(valid) => {
                push_path_text(&mut out, valid);
                break;
            }
            Err(error) => {
                let valid_end = offset + error.valid_up_to();
                if valid_end > offset {
                    if let Ok(valid) = std::str::from_utf8(&bytes[offset..valid_end]) {
                        push_path_text(&mut out, valid);
                    }
                    offset = valid_end;
                }
                let invalid_len = error.error_len().unwrap_or(bytes.len() - offset);
                for byte in &bytes[offset..offset + invalid_len] {
                    out.push_str(&format!("%{byte:02X}"));
                }
                offset += invalid_len;
            }
        }
    }
    out
}

fn push_path_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        if ch == '%' {
            out.push_str("%25");
        } else {
            out.push(ch);
        }
    }
}

fn display_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(rel_key)
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

fn prefix(hash: &str) -> &str {
    hash.get(..12).unwrap_or(hash)
}

fn one_line(text: &str) -> String {
    let flat = text.replace(['\n', '\r'], " ");
    if flat.chars().count() <= 200 {
        flat
    } else {
        let mut cut: String = flat.chars().take(200).collect();
        cut.push_str("...");
        cut
    }
}

fn alert(sev: Severity, rel: String, why: String) -> Alert {
    Alert { sev, rel, why }
}

#[cfg(test)]
mod baseline_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn append_only_sealing_fails_closed_on_permission_errors() {
        let err =
            append_only_set_error(Path::new("chain.log"), rustix::io::Errno::PERM).unwrap_err();
        assert!(
            format!("{err:#}").contains("CAP_LINUX_IMMUTABLE is required"),
            "{err:#}"
        );
    }

    fn temp_dir(label: &str) -> (PathBuf, ChainGuard) {
        let dir = std::env::temp_dir().join(format!(
            "skye-wd-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = fs::canonicalize(&dir).unwrap();
        let guard = ChainGuard {
            dir: chain_dir_path(&root),
        };
        (root, guard)
    }

    fn keys() -> (PrivateBundle, PublicBundle) {
        let (public, private) = crypto::gen_keypair().unwrap();
        (private, public)
    }

    fn append_only_unavailable(err: &anyhow::Error) -> bool {
        let message = format!("{err:#}");
        message.contains("could not be made append-only") || message.contains("read flags of")
    }

    macro_rules! snapshot_or_skip_without_append_only {
        ($wd:expr, $sk:expr, $pk:expr) => {
            match $wd.snapshot($sk, $pk) {
                Ok(()) => {}
                Err(err) if append_only_unavailable(&err) => {
                    eprintln!("skipping snapshot test without append-only support: {err:#}");
                    return;
                }
                Err(err) => panic!("{err:#}"),
            }
        };
    }

    #[test]
    fn replayed_signed_baseline_is_rejected_as_not_latest() {
        let (root, _chain) = temp_dir("baseline-replay");
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk]).unwrap();
        fs::write(root.join("keep.txt"), b"old").unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &wd.trusted_pubs[0]);
        let old_baseline = fs::read(&wd.baseline_path).unwrap();

        fs::write(root.join("keep.txt"), b"new").unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &wd.trusted_pubs[0]);
        fs::write(root.join("keep.txt"), b"old").unwrap();
        fs::write(&wd.baseline_path, old_baseline).unwrap();

        let err = wd.collect_alerts(false).unwrap_err();
        assert!(
            format!("{err:#}").contains("not the latest authorized snapshot"),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_escaping_symlink_is_not_signed() {
        let (sk, pk) = keys();
        for (label, dest) in [("abs", "/tmp"), ("dotdot", "../outside")] {
            let (root, _chain) = temp_dir(label);
            fs::write(root.join("keep.txt"), b"ok").unwrap();
            symlink(dest, root.join(label)).unwrap();
            let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
            let err = wd.snapshot(&sk, &pk).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains(label), "{msg}");
            assert!(!root.join(".watchdog_baseline.json").exists(), "{label}");
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_changed_non_utf8_symlink_byte_alerts() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let (root, _chain) = temp_dir("rawlink");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let link = root.join("link");
        symlink(OsStr::from_bytes(b"rel\x80"), &link).unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        fs::remove_file(&link).unwrap();
        symlink(OsStr::from_bytes(b"rel\x81"), &link).unwrap();
        let alerts = wd.collect_alerts(false).unwrap();
        assert!(
            alerts.iter().any(|a| a.rel == "link"),
            "expected an alert for the raw target change, got {alerts:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn distinct_non_utf8_names_have_distinct_baseline_keys() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let (root, _chain) = temp_dir("rawname");
        let first = OsStr::from_bytes(b"\x80");
        let second = OsStr::from_bytes(b"\x81");
        fs::write(root.join(first), b"same").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        fs::remove_file(root.join(first)).unwrap();
        fs::write(root.join(second), b"same").unwrap();

        let alerts = wd.collect_alerts(false).unwrap();
        assert!(alerts.iter().any(|entry| entry.rel == "%80"), "{alerts:?}");
        assert!(alerts.iter().any(|entry| entry.rel == "%81"), "{alerts:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn special_file_fingerprint_includes_its_type() {
        use std::os::unix::net::UnixListener;

        let (root, _chain) = temp_dir("specialtype");
        let socket = root.join("special");
        let listener = UnixListener::bind(&socket).unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        drop(listener);
        fs::remove_file(&socket).unwrap();
        fs::write(&socket, b"codebase-watchdog/type/socket").unwrap();
        let alerts = wd.collect_alerts(false).unwrap();
        assert!(alerts.iter().any(|entry| entry.rel == "special"), "{alerts:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nonblocking_nofollow_open_cannot_hang_on_fifo() {
        let (root, _chain) = temp_dir("fifo-open");
        let path = root.join("fifo");
        let root_dir = File::open(&root).unwrap();
        rustix::fs::mkfifoat(
            &root_dir,
            "fifo",
            rustix::fs::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(open_nofollow(&path));
        });
        let file = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("FIFO open should be nonblocking")
            .unwrap();
        assert!(!file.metadata().unwrap().is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn baseline_read_is_size_bounded() {
        let (root, _chain) = temp_dir("baseline-limit");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let (_sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk]).unwrap();
        File::create(&wd.baseline_path)
            .unwrap()
            .set_len(MAX_BASELINE_BYTES + 1)
            .unwrap();
        let err = match wd.load_and_verify_baseline() {
            Ok(_) => panic!("oversized baseline should be rejected"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("read limit"), "{err:#}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn git_hooks_symlink_is_included_in_the_baseline() {
        let (root, _chain) = temp_dir("hooklink");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".git/hook-target")).unwrap();
        symlink("hook-target", root.join(".git/hooks")).unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        assert!(wd.collect_alerts(false).unwrap().is_empty());
        fs::remove_file(root.join(".git/hooks")).unwrap();
        symlink("different-hooks", root.join(".git/hooks")).unwrap();
        let alerts = wd.collect_alerts(false).unwrap();
        assert!(alerts.iter().any(|entry| entry.rel == ".git/hooks"), "{alerts:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn git_config_is_integrity_monitored() {
        let (root, _chain) = temp_dir("gitconfig");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/config"), b"[core]\n\thooksPath = hooks\n").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        fs::write(root.join(".git/config"), b"[core]\n\thooksPath = /tmp/hooks\n").unwrap();
        let alerts = wd.collect_alerts(false).unwrap();
        assert!(alerts.iter().any(|entry| entry.rel == ".git/config"), "{alerts:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trap_install_rejects_a_symlinked_destination_directory() {
        let (root, _chain) = temp_dir("trap-symlink");
        let (outside, _outside_chain) = temp_dir("trap-outside");
        symlink(&outside, root.join(trap::TRAP_DIR)).unwrap();
        assert!(trap::install(&root).is_err());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_symlinked_quarantine_creates_no_outside_file() {
        let (root, _chain) = temp_dir("quar");
        let (outside, _outside_chain) = temp_dir("quar-out");
        fs::write(root.join("keep.txt"), b"v1").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), true, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        symlink(&outside, root.join(".quarantine")).unwrap();
        fs::write(root.join("keep.txt"), b"v2").unwrap();
        let _ = wd.check_once(false);
        let written: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|ent| ent.unwrap().file_name())
            .collect();
        assert!(
            written.is_empty(),
            "quarantine wrote outside the tree: {written:?}"
        );
        assert!(
            root.join("keep.txt").is_file(),
            "source file was moved through the symlink"
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_backslash_filename_is_not_inside_git() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let (root, _chain) = temp_dir("bslash");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        let name = OsStr::from_bytes(b".git\\payload");
        fs::write(root.join(name), b"added").unwrap();
        let alerts = wd.collect_alerts(false).unwrap();
        assert!(
            alerts.iter().any(|a| a.rel == ".git\\payload"),
            "expected the backslash name as its own path, got {alerts:?}"
        );
        assert!(
            !alerts.iter().any(|a| a.rel.contains('/')),
            "backslash was rewritten into a directory, got {alerts:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_committed_fixture_still_verifies() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/watched");
        let pub_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/public.pub");
        let pk = crypto::load_public(&pub_path).unwrap();
        let wd = Watchdog::new(root, false, vec![pk]).unwrap();
        let baseline = fs::read(wd.baseline_path.clone()).unwrap();
        let parsed: BaselineFile = serde_json::from_slice(&baseline).unwrap();
        let files = wd.verify_signed_baseline(&parsed).unwrap();
        assert!(files.contains_key("policy.txt"));
        assert!(files.contains_key("nested/data.txt"));
        let alerts = wd.collect_alerts(false).unwrap();
        assert!(
            alerts.is_empty(),
            "committed chain tip must match the baseline, got {alerts:?}"
        );
    }

    #[test]
    fn an_older_signed_baseline_cannot_be_replayed() {
        let (root, _chain) = temp_dir("replay");
        fs::write(root.join("keep.txt"), b"v1").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        let old_baseline = fs::read(root.join(".watchdog_baseline.json")).unwrap();

        fs::write(root.join("keep.txt"), b"v2").unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        fs::write(root.join("keep.txt"), b"v1").unwrap();
        fs::write(root.join(".watchdog_baseline.json"), old_baseline).unwrap();

        let err = wd.collect_alerts(false).unwrap_err();
        assert!(
            format!("{err:#}").contains("not the latest authorized snapshot"),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rust_sources_are_content_scanned_and_the_build_dir_is_not() {
        let (root, _chain) = temp_dir("rustsrc");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), b"fn lib() { eval(1); }\n").unwrap();
        fs::write(root.join("src/watchdog.rs"), b"fn wd() { eval(2); }\n").unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::write(
            root.join("target/debug/lib.rs"),
            b"fn built() { eval(3); }\n",
        )
        .unwrap();
        assert!(!is_excluded_rel("src/lib.rs"));
        assert!(!is_excluded_rel("src/watchdog.rs"));
        let alerts = wd.collect_alerts(false).unwrap();
        for rel in ["src/lib.rs", "src/watchdog.rs"] {
            assert!(
                alerts.iter().any(|a| {
                    a.rel == rel && a.sev == Severity::High && a.why.contains("eval(")
                }),
                "missing content scan for {rel}: {alerts:?}"
            );
        }
        assert!(
            !alerts.iter().any(|a| a.rel.starts_with("target/")),
            "build directory was scanned: {alerts:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_baseline_and_its_state_are_owner_readable_only() {
        let (root, _chain) = temp_dir("mode");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let planted = root.join(".watchdog_baseline.json.tmp");
        fs::write(&planted, b"planted").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &wd.trusted_pubs[0]);
        assert_eq!(fs::read(&planted).unwrap(), b"planted");
        assert_eq!(unix_mode(&wd.baseline_path), 0o600, "baseline mode");
        assert_eq!(unix_mode(&wd.chain_log), 0o600, "chain log mode");
        assert_eq!(unix_mode(&wd.chain_dir), 0o700, "chain directory mode");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_over_the_hash_limit_is_not_hashed() {
        let (root, _chain) = temp_dir("hashcap");
        let huge = root.join("huge.bin");
        File::create(&huge)
            .unwrap()
            .set_len(MAX_HASH_BYTES + 1)
            .unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        let err = wd.snapshot(&sk, &pk).unwrap_err();
        assert!(format!("{err:#}").contains("hash limit"), "{err:#}");
        assert!(!wd.baseline_path.exists());

        fs::remove_file(&huge).unwrap();
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        File::create(&huge)
            .unwrap()
            .set_len(MAX_HASH_BYTES + 1)
            .unwrap();
        let alerts = wd.collect_alerts(false).unwrap();
        assert!(
            alerts
                .iter()
                .any(|a| a.rel == "huge.bin" && a.why.contains("hash limit")),
            "{alerts:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_current_tip_is_accepted_with_no_age_window() {
        let (root, _chain) = temp_dir("no-window");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &wd.trusted_pubs[0]);
        std::thread::sleep(Duration::from_millis(20));
        assert!(wd.collect_alerts(false).unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_restored_baseline_is_rejected_and_the_chain_cannot_be_rewound() {
        let (root, _chain) = temp_dir("rewind");
        fs::write(root.join("keep.txt"), b"v1").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        let old_baseline = fs::read(&wd.baseline_path).unwrap();
        fs::write(root.join("keep.txt"), b"v2").unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        fs::write(&wd.baseline_path, &old_baseline).unwrap();
        let err = wd.collect_alerts(false).unwrap_err();
        assert!(
            format!("{err:#}").contains("not the latest authorized snapshot"),
            "{err:#}"
        );
        let restarted = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        let err = restarted.collect_alerts(false).unwrap_err();
        assert!(
            format!("{err:#}").contains("not the latest authorized snapshot"),
            "{err:#}"
        );
        let text = fs::read_to_string(&wd.chain_log).unwrap();
        assert_eq!(text.lines().count(), 2, "chain log was shortened");
        let first = text.lines().next().unwrap().to_owned() + "\n";
        match fs::write(&wd.chain_log, first.as_bytes()) {
            Err(_) => {}
            Ok(()) => {
                let err = match Watchdog::new(root.clone(), false, vec![pk]) {
                    Ok(_) => panic!("shortened chain log was accepted"),
                    Err(err) => err,
                };
                assert!(
                    format!("{err:#}").contains("does not match its records"),
                    "{err:#}"
                );
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn check_rereads_fs_append_fl_and_fails_closed() {
        let (root, _chain) = temp_dir("append-reread");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        snapshot_or_skip_without_append_only!(&wd, &sk, &pk);
        wd.arm_append_watch().unwrap();
        clear_append_only(&wd.chain_log);
        clear_append_only(&wd.chain_dir);
        clear_append_only(&wd.chain_dir.join("records"));
        let err = wd.check_once(false).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("FS_APPEND_FL"), "{text}");
        let _ = fs::remove_dir_all(&root);
    }

    fn unix_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }
}

#[cfg(test)]
struct ChainGuard {
    dir: PathBuf,
}

#[cfg(test)]
impl Drop for ChainGuard {
    fn drop(&mut self) {
        let log = self.dir.join("log");
        clear_append_only(&log);
        clear_append_only(&self.dir);
        let _ = fs::remove_dir_all(&self.dir);
    }
}
