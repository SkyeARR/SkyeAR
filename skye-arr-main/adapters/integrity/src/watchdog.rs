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
//! The baseline and the high-water file are written mode `0600`.
//! The temporary file is a random name in the destination directory,
//! created with `O_EXCL`. It is not `.watchdog_baseline.json.tmp`.
//! A regular file larger than 32 MiB is not hashed.
//! The signed payload includes `created` and a monotonic `seq`.
//! The highest `seq` is stored outside the watched root. A lower `seq`
//! is a replay. A baseline older than seven days is rejected even when
//! that outside file has been rolled back with it.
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

/// Signed baselines older than this are rejected.
const BASELINE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How far `created` may sit ahead of the local clock.
const BASELINE_FUTURE_SKEW_SECS: i64 = 120;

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
    algorithm: String,
    key_id: String,
    files_sha3_512: String,
    signature: HybridSignature,
    files: BTreeMap<String, FileEntry>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselineState {
    seq: u64,
    created: String,
    key_id: String,
    files_sha3_512: String,
}

struct Observed {
    entry: FileEntry,
    /// True only when `sha3_256` is the hash of bytes read from a
    /// regular file opened with `O_NOFOLLOW`.
    hashed_file: bool,
}

/// Compares a tree to a signed baseline. Does not run file contents.
pub struct Watchdog {
    root: PathBuf,
    quarantine: bool,
    trusted_pubs: Vec<PublicBundle>,
    baseline_path: PathBuf,
    alert_path: PathBuf,
    quar_dir: PathBuf,
    state_path: PathBuf,
    trusted_state: RefCell<Option<BaselineState>>,
    quarantined: RefCell<HashSet<String>>,
    /// Pre-opened write-only append descriptor, set before confinement.
    alert_fd: RefCell<Option<fs::File>>,
    max_age: Duration,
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
        let state_path = baseline_state_path(&root);
        let trusted_state = read_state_file(&state_path)?;
        Ok(Self {
            baseline_path: root.join(".watchdog_baseline.json"),
            alert_path: root.join(".watchdog_alerts.log"),
            quar_dir: root.join(".quarantine"),
            state_path,
            trusted_state: RefCell::new(trusted_state),
            quarantined: RefCell::new(HashSet::new()),
            alert_fd: RefCell::new(None),
            max_age: BASELINE_MAX_AGE,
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

    /// Shortens the freshness window. The default is seven days.
    #[cfg(test)]
    fn set_max_age(&mut self, max_age: Duration) {
        self.max_age = max_age;
    }

    fn prepare_trusted_state(&self) -> Result<()> {
        self.load_state_from_disk()?;
        if self.trusted_state.borrow().is_none() {
            bail!(
                "no trusted baseline state at {} — run `baseline` on a tree you trust first",
                self.state_path.display()
            );
        }
        Ok(())
    }

    /// Reads the high-water file. A higher `seq` on disk replaces memory.
    /// A lower `seq` does not: this process keeps the highest seq it has
    /// already accepted. The file is not rewritten here. After confinement
    /// the state path is outside the ruleset, and a failed rewrite must
    /// not turn a check into a crash.
    fn load_state_from_disk(&self) -> Result<()> {
        let Some(disk) = read_state_file(&self.state_path)? else {
            return Ok(());
        };
        let replace = match self.trusted_state.borrow().as_ref() {
            None => true,
            Some(mem) if disk.seq > mem.seq => true,
            Some(mem) if disk.seq < mem.seq => false,
            Some(mem) => {
                if mem != &disk {
                    bail!(
                        "trusted baseline state at {} does not match this process",
                        self.state_path.display()
                    );
                }
                false
            }
        };
        if replace {
            *self.trusted_state.borrow_mut() = Some(disk);
        }
        Ok(())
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

        self.load_state_from_disk()?;
        let seq = match self.trusted_state.borrow().as_ref() {
            Some(state) => state
                .seq
                .checked_add(1)
                .ok_or_else(|| anyhow!("baseline sequence number is exhausted"))?,
            None => 1,
        };
        let files_hash = files_digest(&map)?;
        let created = Utc::now().to_rfc3339();
        let msg =
            crypto::build_sign_message(&created, seq, ALGO_ID, &signing_pub.key_id, &files_hash);
        let signature = crypto::sign_hybrid(signing_key, &msg)?;
        let bf = BaselineFile {
            version: BASELINE_VERSION,
            created,
            seq,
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
        let state = BaselineState {
            seq: parsed.seq,
            created: parsed.created.clone(),
            key_id: parsed.key_id.clone(),
            files_sha3_512: parsed.files_sha3_512.clone(),
        };
        write_trusted_state(&self.state_path, &state)?;
        *self.trusted_state.borrow_mut() = Some(state);
        self.load_and_verify_baseline()
            .context("baseline failed verification after it was written")?;
        println!(
            "[baseline] recorded {n} paths; key_id={} -> {}",
            signing_pub.key_id,
            self.baseline_path.display()
        );
        Ok(())
    }

    fn load_and_verify_baseline(&self) -> Result<BTreeMap<String, FileEntry>> {
        let data = fs::read(&self.baseline_path).with_context(|| {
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
                "no trusted baseline state at {} — run `baseline` on a tree you trust first",
                self.state_path.display()
            )
        })?;
        if state.seq != bf.seq
            || state.created != bf.created
            || state.key_id != bf.key_id
            || state.files_sha3_512 != bf.files_sha3_512
        {
            bail!("baseline is not the latest authorized snapshot");
        }
        self.enforce_age(&bf.created)
    }

    fn enforce_age(&self, created: &str) -> Result<()> {
        let signed_at = chrono::DateTime::parse_from_rfc3339(created)
            .with_context(|| format!("baseline created time {created} is not RFC3339"))?
            .with_timezone(&Utc);
        let now = Utc::now();
        if signed_at > now + chrono::Duration::seconds(BASELINE_FUTURE_SKEW_SECS) {
            bail!("baseline created time is too far in the future");
        }
        let age = now.signed_duration_since(signed_at);
        let max_age = chrono::Duration::from_std(self.max_age)
            .map_err(|_| anyhow!("baseline max age does not fit in a signed duration"))?;
        if age > max_age {
            bail!(
                "baseline is older than the allowed {}s window",
                self.max_age.as_secs()
            );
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
        if cur.sha3_256 != prev.sha3_256 || target_changed {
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
        if obs.hashed_file && (prev.is_none() || obs.entry.sha3_256 != prev.unwrap().sha3_256) {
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
    pub fn check_once(&self, fast: bool) -> Result<usize> {
        let alerts = self.collect_alerts(fast)?;
        for a in &alerts {
            self.emit(a);
        }
        Ok(alerts.len())
    }

    /// Compares the tree until the process is stopped. Repeats a path only when its message changes.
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

fn baseline_state_path(root: &Path) -> PathBuf {
    root.parent()
        .unwrap_or_else(|| Path::new("/"))
        .join(format!(
            ".{}.watchdog_baseline.state",
            root.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("root")
        ))
}

fn read_state_file(path: &Path) -> Result<Option<BaselineState>> {
    match fs::read(path) {
        Ok(bytes) => {
            let state: BaselineState = serde_json::from_slice(&bytes).with_context(|| {
                format!("trusted baseline state {} is not valid", path.display())
            })?;
            if state.seq == 0 {
                bail!(
                    "trusted baseline state {} has no sequence number",
                    path.display()
                );
            }
            Ok(Some(state))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => {
            Err(err).with_context(|| format!("read trusted baseline state {}", path.display()))
        }
    }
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
        .custom_flags(libc::O_NOFOLLOW)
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

fn write_trusted_state(path: &Path, state: &BaselineState) -> Result<()> {
    let bytes = serde_json::to_vec(state)?;
    write_private_atomic(path, &bytes)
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
            Some("hooks") => comps.len() < 3,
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
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            Component::CurDir => None,
            other => Some(other.as_os_str().to_string_lossy().into_owned()),
        })
        .collect::<Vec<_>>()
        .join("/")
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

    fn temp_dir(label: &str) -> PathBuf {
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
        dir
    }

    fn keys() -> (PrivateBundle, PublicBundle) {
        let (public, private) = crypto::gen_keypair().unwrap();
        (private, public)
    }

    #[test]
    fn replayed_signed_baseline_is_rejected_as_not_latest() {
        let root = temp_dir("baseline-replay");
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk]).unwrap();
        fs::write(root.join("keep.txt"), b"old").unwrap();
        wd.snapshot(&sk, &wd.trusted_pubs[0]).unwrap();
        let old_baseline = fs::read(&wd.baseline_path).unwrap();

        fs::write(root.join("keep.txt"), b"new").unwrap();
        wd.snapshot(&sk, &wd.trusted_pubs[0]).unwrap();
        fs::write(root.join("keep.txt"), b"old").unwrap();
        fs::write(&wd.baseline_path, old_baseline).unwrap();

        let err = wd.collect_alerts(false).unwrap_err();
        assert!(
            format!("{err:#}").contains("not the latest authorized snapshot"),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&wd.state_path);
    }

    #[test]
    fn an_escaping_symlink_is_not_signed() {
        let (sk, pk) = keys();
        for (label, dest) in [("abs", "/tmp"), ("dotdot", "../outside")] {
            let root = temp_dir(label);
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

        let root = temp_dir("rawlink");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let link = root.join("link");
        symlink(OsStr::from_bytes(b"rel\x80"), &link).unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        wd.snapshot(&sk, &pk).unwrap();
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
    fn a_symlinked_quarantine_creates_no_outside_file() {
        let root = temp_dir("quar");
        let outside = temp_dir("quar-out");
        fs::write(root.join("keep.txt"), b"v1").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), true, vec![pk.clone()]).unwrap();
        wd.snapshot(&sk, &pk).unwrap();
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

        let root = temp_dir("bslash");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        wd.snapshot(&sk, &pk).unwrap();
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
    }

    #[test]
    fn an_older_signed_baseline_cannot_be_replayed() {
        let root = temp_dir("replay");
        fs::write(root.join("keep.txt"), b"v1").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        wd.snapshot(&sk, &pk).unwrap();
        let old_baseline = fs::read(root.join(".watchdog_baseline.json")).unwrap();

        fs::write(root.join("keep.txt"), b"v2").unwrap();
        wd.snapshot(&sk, &pk).unwrap();
        fs::write(root.join("keep.txt"), b"v1").unwrap();
        fs::write(root.join(".watchdog_baseline.json"), old_baseline).unwrap();

        let err = wd.collect_alerts(false).unwrap_err();
        assert!(
            format!("{err:#}").contains("not the latest authorized snapshot"),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(wd.state_path);
    }

    #[test]
    fn rust_sources_are_content_scanned_and_the_build_dir_is_not() {
        let root = temp_dir("rustsrc");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        wd.snapshot(&sk, &pk).unwrap();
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
        let root = temp_dir("mode");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let planted = root.join(".watchdog_baseline.json.tmp");
        fs::write(&planted, b"planted").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk]).unwrap();
        wd.snapshot(&sk, &wd.trusted_pubs[0]).unwrap();
        assert_eq!(fs::read(&planted).unwrap(), b"planted");
        assert_eq!(unix_mode(&wd.baseline_path), 0o600, "baseline mode");
        assert_eq!(unix_mode(&wd.state_path), 0o600, "state mode");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&wd.state_path);
    }

    #[test]
    fn a_file_over_the_hash_limit_is_not_hashed() {
        let root = temp_dir("hashcap");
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
        wd.snapshot(&sk, &pk).unwrap();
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
        let _ = fs::remove_file(&wd.state_path);
    }

    #[test]
    fn a_baseline_older_than_the_window_is_rejected() {
        let root = temp_dir("max-age");
        fs::write(root.join("keep.txt"), b"ok").unwrap();
        let (sk, pk) = keys();
        let mut wd = Watchdog::new(root.clone(), false, vec![pk]).unwrap();
        wd.snapshot(&sk, &wd.trusted_pubs[0]).unwrap();
        wd.set_max_age(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(20));
        let err = wd.collect_alerts(false).unwrap_err();
        assert!(format!("{err:#}").contains("older than"), "{err:#}");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&wd.state_path);
    }

    #[test]
    fn a_rolled_back_state_file_cannot_replay_outside_the_window() {
        let root = temp_dir("state-replay");
        fs::write(root.join("keep.txt"), b"v1").unwrap();
        let (sk, pk) = keys();
        let wd = Watchdog::new(root.clone(), false, vec![pk.clone()]).unwrap();
        wd.snapshot(&sk, &pk).unwrap();
        let old_baseline = fs::read(&wd.baseline_path).unwrap();
        let old_state = fs::read(&wd.state_path).unwrap();
        fs::write(root.join("keep.txt"), b"v2").unwrap();
        wd.snapshot(&sk, &pk).unwrap();
        fs::write(&wd.baseline_path, old_baseline).unwrap();
        fs::write(&wd.state_path, old_state).unwrap();
        let err = wd.collect_alerts(false).unwrap_err();
        assert!(
            format!("{err:#}").contains("not the latest authorized snapshot"),
            "{err:#}"
        );
        let mut restarted = Watchdog::new(root.clone(), false, vec![pk]).unwrap();
        restarted.set_max_age(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(20));
        let err = restarted.collect_alerts(false).unwrap_err();
        assert!(format!("{err:#}").contains("older than"), "{err:#}");
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_file(&wd.state_path);
    }

    fn unix_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }
}
