//! Security-hardened continuity adapter for SkyeAR.
//!
//! Key properties:
//! - state locks are never held across disk or journal I/O;
//! - a single writer task preserves mutation/persistence order;
//! - Unix temp-file creation rejects symlinks and uses mode 0o600;
//! - corrupt primary state falls back to the durable backup;
//! - published snapshots are Arc-backed and O(1) to read;
//! - persistence verification compares SHA-256 digests.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    ffi::OsString,
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
    sync::{mpsc, oneshot, Mutex, RwLock},
    task::JoinHandle,
    time::{timeout, Duration},
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

pub const SCHEMA_VERSION: &str = "1";
pub const JOURNAL_TIMEOUT_MS: u64 = 2_000;
pub const CRITIQUE_DEDUP_WINDOW_MS: i64 = 5_000;
pub const DEFAULT_STATE_PATH: &str = "./continuity_state.json";

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Capacity {
    #[serde(rename = "MAX_LESSONS")]
    pub max_lessons: usize,
    #[serde(rename = "MAX_UPGRADE_FLAGS")]
    pub max_upgrade_flags: usize,
    #[serde(rename = "MAX_MILESTONES")]
    pub max_milestones: usize,
    #[serde(rename = "MAX_CRITIQUES")]
    pub max_critiques: usize,
}

pub const CAPACITY: Capacity = Capacity {
    max_lessons: 20,
    max_upgrade_flags: 10,
    max_milestones: 50,
    max_critiques: 30,
};

#[derive(Debug)]
pub struct SkyeArContinuityError {
    pub message: String,
    pub context: Option<Value>,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl SkyeArContinuityError {
    fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), context: None, source: None }
    }

    fn with_context(message: impl Into<String>, context: Value) -> Self {
        Self { message: message.into(), context: Some(context), source: None }
    }

    fn with_source<E>(message: impl Into<String>, source: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        Self { message: message.into(), context: None, source: Some(Box::new(source)) }
    }
}

impl fmt::Display for SkyeArContinuityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}", self.message) }
}

impl std::error::Error for SkyeArContinuityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|e| e as &(dyn std::error::Error + 'static))
    }
}

type Result<T> = std::result::Result<T, SkyeArContinuityError>;

#[async_trait]
pub trait Journal: Send + Sync + 'static {
    async fn log_evidence(
        &self,
        event: &str,
        payload: Value,
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeEntry {
    pub text: String,
    #[serde(default = "legacy")]
    pub provenance: String,
    #[serde(default = "unknown")]
    pub model_id: String,
    pub ts: i64,
}

fn legacy() -> String { "legacy".into() }
fn unknown() -> String { "unknown".into() }
fn schema_version() -> String { SCHEMA_VERSION.into() }
fn entity_name() -> String { "SkyeAR".into() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Milestone {
    pub ts: i64,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Critique {
    pub ts: i64,
    pub directive: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContinuityState {
    #[serde(default = "schema_version")]
    pub schema_version: String,
    #[serde(default = "entity_name")]
    pub entity: String,
    #[serde(default)]
    pub bootstrap_version: Option<String>,
    #[serde(default)]
    pub boot_seal: Option<String>,
    #[serde(default)]
    pub last_updated: Option<i64>,
    #[serde(default)]
    pub systemic_lessons: VecDeque<KnowledgeEntry>,
    #[serde(default)]
    pub upgrade_flags: VecDeque<KnowledgeEntry>,
    #[serde(default)]
    pub milestone_log: VecDeque<Milestone>,
    #[serde(default)]
    pub severe_critiques: VecDeque<Critique>,
}

impl Default for ContinuityState {
    fn default() -> Self {
        Self {
            schema_version: schema_version(),
            entity: entity_name(),
            bootstrap_version: None,
            boot_seal: None,
            last_updated: None,
            systemic_lessons: VecDeque::new(),
            upgrade_flags: VecDeque::new(),
            milestone_log: VecDeque::new(),
            severe_critiques: VecDeque::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkyeStatus {
    pub component: String,
    pub version: String,
    pub healthy: bool,
    pub loaded: bool,
    pub recovered_from_backup: bool,
    pub state_path: String,
    pub schema_version: Option<String>,
    pub bootstrap_version: Option<String>,
    pub boot_seal: Option<String>,
    pub lessons: usize,
    pub flags: usize,
    pub milestones: usize,
    pub critiques: usize,
    pub write_count: u64,
    pub write_errors: u64,
    pub capacity: Capacity,
    pub uptime_ms: i64,
    pub timestamp: i64,
    #[serde(rename = "_ts")]
    pub ts: i64,
    #[serde(rename = "_mono")]
    pub mono: u128,
}

struct StateCell {
    snapshot: Option<Arc<ContinuityState>>,
}

struct WriteJob {
    snapshot: Arc<ContinuityState>,
    evidence_key: String,
    ack: oneshot::Sender<Result<()>>,
}

pub struct SkyeArContinuity<J: Journal, C: Clock> {
    journal: Arc<J>,
    clock: Arc<C>,
    state_path: PathBuf,
    state: Mutex<StateCell>,
    writer_tx: RwLock<Option<mpsc::UnboundedSender<WriteJob>>>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
    write_count: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
    recovered_from_backup: AtomicBool,
    started_at_ms: i64,
    monotonic_start: Instant,
}

impl<J: Journal, C: Clock> SkyeArContinuity<J, C> {
    pub fn new(journal: Arc<J>, clock: Arc<C>, state_path: Option<impl Into<PathBuf>>) -> Result<Self> {
        let requested = state_path.map(Into::into).unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_PATH));
        let state_path = if requested.is_absolute() {
            requested
        } else {
            std::env::current_dir()
                .map_err(|e| SkyeArContinuityError::with_source("Cannot resolve state path", e))?
                .join(requested)
        };

        let (writer_tx, writer_rx) = mpsc::unbounded_channel();
        let write_count = Arc::new(AtomicU64::new(0));
        let write_errors = Arc::new(AtomicU64::new(0));
        let handle = tokio::spawn(writer_loop(
            writer_rx,
            Arc::clone(&journal),
            state_path.clone(),
            Arc::clone(&write_count),
            Arc::clone(&write_errors),
        ));
        let started_at_ms = clock.now_ms();

        Ok(Self {
            journal,
            clock,
            state_path,
            state: Mutex::new(StateCell { snapshot: None }),
            writer_tx: RwLock::new(Some(writer_tx)),
            writer_handle: Mutex::new(Some(handle)),
            write_count,
            write_errors,
            recovered_from_backup: AtomicBool::new(false),
            started_at_ms,
            monotonic_start: Instant::now(),
        })
    }

    async fn safe_journal(&self, event: &str, payload: Value) {
        safe_journal(&self.journal, event, payload).await;
    }

    pub async fn load_state(&self) -> Result<Arc<ContinuityState>> {
        let backup_path = append_suffix(&self.state_path, ".bak");
        let primary = read_state(&self.state_path).await;

        let (mut loaded, recovered) = match primary {
            Ok(Some(state)) => (state, false),
            Ok(None) => match read_state(&backup_path).await {
                Ok(Some(state)) => (state, true),
                Ok(None) => (ContinuityState::default(), false),
                Err(backup_error) => return Err(backup_error),
            },
            Err(primary_error) => {
                self.safe_journal("skyear_continuity_state_corrupt", json!({
                    "_ts": self.clock.now_ms(),
                    "path": self.state_path,
                    "error": primary_error.to_string()
                })).await;

                match read_state(&backup_path).await {
                    Ok(Some(state)) => (state, true),
                    Ok(None) => {
                        self.write_errors.fetch_add(1, Ordering::Relaxed);
                        return Err(SkyeArContinuityError::with_context(
                            "Primary continuity state is corrupt and no backup exists",
                            json!({"path": self.state_path, "backup": backup_path}),
                        ));
                    }
                    Err(backup_error) => {
                        self.write_errors.fetch_add(1, Ordering::Relaxed);
                        return Err(SkyeArContinuityError::with_context(
                            "Primary and backup continuity states are unreadable",
                            json!({
                                "path": self.state_path,
                                "primary_error": primary_error.to_string(),
                                "backup_error": backup_error.to_string()
                            }),
                        ));
                    }
                }
            }
        };

        migrate_state(&mut loaded)?;
        let snapshot = Arc::new(loaded);
        self.state.lock().await.snapshot = Some(Arc::clone(&snapshot));
        self.recovered_from_backup.store(recovered, Ordering::Release);

        self.safe_journal("skyear_continuity_state_loaded", json!({
            "_ts": self.clock.now_ms(),
            "path": self.state_path,
            "schema_version": snapshot.schema_version,
            "recovered_from_backup": recovered,
            "lessons": snapshot.systemic_lessons.len(),
            "flags": snapshot.upgrade_flags.len(),
            "milestones": snapshot.milestone_log.len(),
            "critiques": snapshot.severe_critiques.len(),
            "boot_seal": snapshot.boot_seal.as_deref().unwrap_or("unset")
        })).await;

        Ok(snapshot)
    }

    pub async fn set_boot_seal(&self, seal: impl Into<String>) -> Result<()> {
        self.mutate_and_persist("skyear_continuity_boot_seal_set", move |state, _| {
            state.boot_seal = Some(seal.into());
            true
        }).await.map(|_| ())
    }

    pub async fn set_bootstrap_version(&self, version: impl Into<String>) -> Result<()> {
        self.mutate_and_persist("skyear_continuity_bootstrap_version_set", move |state, _| {
            state.bootstrap_version = Some(version.into());
            true
        }).await.map(|_| ())
    }

    pub async fn record_milestone(&self, summary: impl Into<String>) -> Result<()> {
        self.mutate_and_persist("skyear_continuity_milestone", move |state, now| {
            state.milestone_log.push_back(Milestone { ts: now, summary: summary.into() });
            trim(&mut state.milestone_log, CAPACITY.max_milestones);
            true
        }).await.map(|_| ())
    }

    pub async fn record_severe_critique(
        &self,
        directive: impl Into<String>,
        timestamp: Option<i64>,
    ) -> Result<bool> {
        let directive = directive.into();
        self.mutate_and_persist("skyear_continuity_severe_critique", move |state, now| {
            let cutoff = now - CRITIQUE_DEDUP_WINDOW_MS;
            if state.severe_critiques.iter().any(|entry| {
                entry.directive == directive && entry.ts >= cutoff
            }) {
                return false;
            }
            state.severe_critiques.push_back(Critique {
                ts: timestamp.unwrap_or(now),
                directive,
                signature: None,
                operator: None,
            });
            trim(&mut state.severe_critiques, CAPACITY.max_critiques);
            true
        }).await
    }

    pub async fn add_systemic_lesson(&self, entry: KnowledgeEntry) -> Result<bool> {
        self.mutate_and_persist("skyear_continuity_lesson_added", move |state, _| {
            if state.systemic_lessons.iter().any(|existing| {
                existing.text == entry.text && existing.provenance == entry.provenance
            }) {
                return false;
            }
            state.systemic_lessons.push_back(entry);
            trim(&mut state.systemic_lessons, CAPACITY.max_lessons);
            true
        }).await
    }

    pub async fn add_upgrade_flag(&self, entry: KnowledgeEntry) -> Result<bool> {
        self.mutate_and_persist("skyear_continuity_flag_added", move |state, _| {
            if state.upgrade_flags.iter().any(|existing| {
                existing.text == entry.text && existing.provenance == entry.provenance
            }) {
                return false;
            }
            state.upgrade_flags.push_back(entry);
            trim(&mut state.upgrade_flags, CAPACITY.max_upgrade_flags);
            true
        }).await
    }

    pub async fn clear_upgrade_flag(&self, flag_text: &str) -> Result<()> {
        let flag_text = flag_text.to_owned();
        self.mutate_and_persist("skyear_continuity_flag_cleared", move |state, _| {
            state.upgrade_flags.retain(|flag| flag.text != flag_text);
            true
        }).await.map(|_| ())
    }

    pub async fn append_operator_override(
        &self,
        directive: &str,
        signature: String,
        operator: String,
    ) -> Result<()> {
        let directive = directive.to_owned();
        self.mutate_and_persist("skyear_continuity_operator_override", move |state, now| {
            state.severe_critiques.push_back(Critique {
                ts: now,
                directive: format!("OPERATOR_OVERRIDE: {directive}"),
                signature: Some(signature),
                operator: Some(operator),
            });
            trim(&mut state.severe_critiques, CAPACITY.max_critiques);
            true
        }).await.map(|_| ())
    }

    pub async fn get_state(&self) -> Result<Arc<ContinuityState>> {
        self.state
            .lock()
            .await
            .snapshot
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(not_loaded)
    }

    pub async fn flush(&self) -> Result<()> {
        let snapshot = self.get_state().await?;
        self.enqueue_write(snapshot, "skyear_continuity_flush").await
    }

    pub async fn destroy(&self) -> Result<()> {
        if self.state.lock().await.snapshot.is_some() {
            self.flush().await?;
        }
        self.state.lock().await.snapshot = None;

        let sender = self.writer_tx.write().await.take();
        drop(sender);
        if let Some(handle) = self.writer_handle.lock().await.take() {
            handle.await.map_err(|e| SkyeArContinuityError::with_source("Writer task failed", e))?;
        }
        Ok(())
    }

    pub async fn get_skye_status(&self) -> SkyeStatus {
        let now = self.clock.now_ms();
        let snapshot = self.state.lock().await.snapshot.as_ref().map(Arc::clone);
        let write_errors = self.write_errors.load(Ordering::Relaxed);
        SkyeStatus {
            component: "SkyeARContinuity".into(),
            version: SCHEMA_VERSION.into(),
            healthy: snapshot.is_some() && write_errors == 0,
            loaded: snapshot.is_some(),
            recovered_from_backup: self.recovered_from_backup.load(Ordering::Acquire),
            state_path: self.state_path.to_string_lossy().into_owned(),
            schema_version: snapshot.as_ref().map(|s| s.schema_version.clone()),
            bootstrap_version: snapshot.as_ref().and_then(|s| s.bootstrap_version.clone()),
            boot_seal: snapshot.as_ref().and_then(|s| s.boot_seal.clone()),
            lessons: snapshot.as_ref().map_or(0, |s| s.systemic_lessons.len()),
            flags: snapshot.as_ref().map_or(0, |s| s.upgrade_flags.len()),
            milestones: snapshot.as_ref().map_or(0, |s| s.milestone_log.len()),
            critiques: snapshot.as_ref().map_or(0, |s| s.severe_critiques.len()),
            write_count: self.write_count.load(Ordering::Relaxed),
            write_errors,
            capacity: CAPACITY,
            uptime_ms: now - self.started_at_ms,
            timestamp: now,
            ts: now,
            mono: self.monotonic_start.elapsed().as_millis(),
        }
    }

    async fn mutate_and_persist<F>(&self, evidence_key: &str, mutate: F) -> Result<bool>
    where
        F: FnOnce(&mut ContinuityState, i64) -> bool,
    {
        let now = self.clock.now_ms();

        // The unbounded sender performs no await. It is called before releasing the
        // state mutex, so queue order exactly matches mutation order.
        let (snapshot, ack_rx) = {
            let mut cell = self.state.lock().await;
            let current = cell.snapshot.as_ref().ok_or_else(not_loaded)?;
            let mut next = (**current).clone();
            if !mutate(&mut next, now) {
                return Ok(false);
            }
            next.last_updated = Some(now);
            let snapshot = Arc::new(next);
            let (ack_tx, ack_rx) = oneshot::channel();
            let sender_guard = self.writer_tx.read().await;
            let sender = sender_guard.as_ref().ok_or_else(writer_closed)?;
            sender.send(WriteJob {
                snapshot: Arc::clone(&snapshot),
                evidence_key: evidence_key.to_owned(),
                ack: ack_tx,
            }).map_err(|_| writer_closed())?;
            cell.snapshot = Some(Arc::clone(&snapshot));
            (snapshot, ack_rx)
        };

        // No state lock is held while the dedicated writer journals or touches disk.
        let result = ack_rx.await.map_err(|_| writer_closed())?;
        if result.is_err() {
            // Snapshot remains published but health becomes false through write_errors.
            // Callers receive the persistence error and can fail closed.
            drop(snapshot);
        }
        result.map(|_| true)
    }

    async fn enqueue_write(&self, snapshot: Arc<ContinuityState>, evidence_key: &str) -> Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        let sender_guard = self.writer_tx.read().await;
        let sender = sender_guard.as_ref().ok_or_else(writer_closed)?;
        sender.send(WriteJob {
            snapshot,
            evidence_key: evidence_key.to_owned(),
            ack: ack_tx,
        }).map_err(|_| writer_closed())?;
        drop(sender_guard);
        ack_rx.await.map_err(|_| writer_closed())?
    }
}

async fn writer_loop<J: Journal>(
    mut rx: mpsc::UnboundedReceiver<WriteJob>,
    journal: Arc<J>,
    state_path: PathBuf,
    write_count: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
) {
    while let Some(job) = rx.recv().await {
        let result = persist_snapshot(&journal, &state_path, &job.snapshot, &job.evidence_key).await;
        match &result {
            Ok(()) => { write_count.fetch_add(1, Ordering::Relaxed); }
            Err(error) => {
                write_errors.fetch_add(1, Ordering::Relaxed);
                safe_journal(&journal, "skyear_continuity_writer_error", json!({
                    "path": state_path,
                    "error": error.to_string()
                })).await;
            }
        }
        let _ = job.ack.send(result);
    }
}

async fn persist_snapshot<J: Journal>(
    journal: &Arc<J>,
    state_path: &Path,
    state: &ContinuityState,
    evidence_key: &str,
) -> Result<()> {
    let json_text = serde_json::to_string_pretty(state)
        .map_err(|e| SkyeArContinuityError::with_source("State serialization failed", e))?;
    let digest = Sha256::digest(json_text.as_bytes());
    let digest_hex = hex::encode(&digest);

    safe_journal(journal, evidence_key, json!({
        "_ts": state.last_updated,
        "path": state_path,
        "digest": &digest_hex[..16],
        "lessons": state.systemic_lessons.len(),
        "flags": state.upgrade_flags.len()
    })).await;

    let parent = state_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).await.map_err(io_error("Cannot create state directory"))?;

    let tmp_path = append_suffix(state_path, ".tmp");
    let bak_path = append_suffix(state_path, ".bak");

    // Remove only a stale regular temp file. Never follow or remove a symlink.
    remove_stale_regular_file(&tmp_path).await?;

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }

    let mut file = options.open(&tmp_path).await
        .map_err(io_error("Cannot securely create temporary state file"))?;
    file.write_all(json_text.as_bytes()).await.map_err(io_error("Cannot write state"))?;
    file.sync_data().await.map_err(io_error("Cannot sync state data"))?;
    drop(file);

    if fs::try_exists(state_path).await.map_err(io_error("Cannot inspect current state"))? {
        remove_stale_regular_file(&bak_path).await?;
        fs::rename(state_path, &bak_path).await
            .map_err(io_error("Cannot rotate current state to backup"))?;
    }

    fs::rename(&tmp_path, state_path).await.map_err(io_error("Atomic state rename failed"))?;
    sync_directory(parent).await?;

    let written = fs::read(state_path).await.map_err(io_error("Cannot verify persisted state"))?;
    let written_digest = Sha256::digest(&written);
    if written_digest.as_slice() != digest.as_slice() {
        return Err(SkyeArContinuityError::with_context(
            "Persist verification failed: SHA-256 mismatch",
            json!({
                "path": state_path,
                "expected": digest_hex,
                "actual": hex::encode(written_digest)
            }),
        ));
    }

    // Keep .bak intentionally. It is the recovery source for a corrupt primary.
    Ok(())
}

async fn read_state(path: &Path) -> Result<Option<ContinuityState>> {
    match fs::read(path).await {
        Ok(bytes) => {
            let state = serde_json::from_slice::<ContinuityState>(&bytes)
                .map_err(|e| SkyeArContinuityError::with_source(
                    format!("Cannot parse continuity state at {}", path.to_string_lossy()),
                    e,
                ))?;
            Ok(Some(state))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SkyeArContinuityError::with_source(
            format!("Cannot read continuity state at {}", path.to_string_lossy()),
            error,
        )),
    }
}

fn migrate_state(state: &mut ContinuityState) -> Result<()> {
    match state.schema_version.as_str() {
        "1" => Ok(()),
        version => Err(SkyeArContinuityError::with_context(
            "Unsupported continuity-state schema version",
            json!({"found": version, "supported": SCHEMA_VERSION}),
        )),
    }
}

async fn safe_journal<J: Journal>(journal: &Arc<J>, event: &str, payload: Value) {
    let _ = timeout(
        Duration::from_millis(JOURNAL_TIMEOUT_MS),
        journal.log_evidence(event, payload),
    ).await;
}

async fn remove_stale_regular_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(
            SkyeArContinuityError::with_context(
                "Refusing to operate on symlink",
                json!({"path": path.to_string_lossy()}),
            ),
        ),
        Ok(metadata) if metadata.is_file() => {
            fs::remove_file(path).await.map_err(io_error("Cannot remove stale file"))
        }
        Ok(_) => Err(SkyeArContinuityError::with_context(
            "Refusing to replace non-regular file",
            json!({"path": path.to_string_lossy()}),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SkyeArContinuityError::with_source("Cannot inspect path", error)),
    }
}

async fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || std::fs::File::open(path).and_then(|file| file.sync_all()))
            .await
            .map_err(|e| SkyeArContinuityError::with_source("Directory sync task failed", e))?
            .map_err(io_error("Directory sync failed"))?;
    }
    Ok(())
}

fn trim<T>(items: &mut VecDeque<T>, max: usize) {
    while items.len() > max { items.pop_front(); }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value: OsString = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn not_loaded() -> SkyeArContinuityError {
    SkyeArContinuityError::new(
        "SkyeArContinuity.load_state() must be called before accessing state.",
    )
}

fn writer_closed() -> SkyeArContinuityError {
    SkyeArContinuityError::new("Continuity writer is closed")
}

fn io_error(message: &'static str) -> impl FnOnce(io::Error) -> SkyeArContinuityError {
    move |error| SkyeArContinuityError::with_source(message, error)
}
