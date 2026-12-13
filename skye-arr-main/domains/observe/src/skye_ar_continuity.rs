//! Continuity adapter for the SkyeAR system, translated from JavaScript v1.3.
//!
//! This implementation keeps the original async API, bounded history,
//! serialized writes, timeout-protected journaling, SHA-256 evidence digests,
//! and POSIX-style temp-file + sync + rename persistence.
//!
//! Posture: SHA-256 in this history detects a changed record. It is not Ed25519 + ML-DSA-65. skye does not call this adapter. A continuity row is not an order.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fmt,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
    sync::Mutex,
    time::{timeout, Duration},
};

#[doc = "SCHEMA VERSION."] pub const SCHEMA_VERSION: &str = "1";
#[doc = "JOURNAL TIMEOUT MS."] pub const JOURNAL_TIMEOUT_MS: u64 = 2_000;
#[doc = "CRITIQUE DEDUP WINDOW MS."] pub const CRITIQUE_DEDUP_WINDOW_MS: i64 = 5_000;
#[doc = "DEFAULT STATE PATH."] pub const DEFAULT_STATE_PATH: &str = "./continuity_state.json";

#[derive(Debug, Clone, Copy, Serialize)]
#[doc = "Capacity."] pub struct Capacity {
    #[serde(rename = "MAX_LESSONS")]
    #[doc = "Max lessons."] pub max_lessons: usize,
    #[serde(rename = "MAX_UPGRADE_FLAGS")]
    #[doc = "Max upgrade flags."] pub max_upgrade_flags: usize,
    #[serde(rename = "MAX_MILESTONES")]
    #[doc = "Max milestones."] pub max_milestones: usize,
    #[serde(rename = "MAX_CRITIQUES")]
    #[doc = "Max critiques."] pub max_critiques: usize,
}

#[doc = "CAPACITY."] pub const CAPACITY: Capacity = Capacity {
    max_lessons: 20,
    max_upgrade_flags: 10,
    max_milestones: 50,
    max_critiques: 30,
};

#[derive(Debug)]
#[doc = "Skye Ar Continuity Error."] pub struct SkyeArContinuityError {
    #[doc = "Message."] pub message: String,
    #[doc = "Context."] pub context: Option<Value>,
    #[doc = "Source."] pub source: Option<Box<dyn std::error::Error + Send + Sync>>,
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
#[doc = "Contract for journal."] pub trait Journal: Send + Sync {
    #[doc = "Log evidence."] async fn log_evidence(&self, event: &str, payload: Value) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

#[doc = "Contract for clock."] pub trait Clock: Send + Sync {
    #[doc = "Now ms."] fn now_ms(&self) -> i64;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[doc = "Knowledge Entry."] pub struct KnowledgeEntry {
    #[doc = "Text."] pub text: String,
    #[serde(default = "legacy")]
    #[doc = "Provenance."] pub provenance: String,
    #[serde(default = "unknown")]
    #[doc = "El id."] pub model_id: String,
    #[doc = "Ts."] pub ts: i64,
}
fn schema_version() -> String { SCHEMA_VERSION.into() }
fn legacy() -> String { "legacy".into() }
fn unknown() -> String { "unknown".into() }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc = "Milestone."] pub struct Milestone {
    #[doc = "Ts."] pub ts: i64,
    #[doc = "Summary."] pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc = "Critique."] pub struct Critique {
    #[doc = "Ts."] pub ts: i64,
    #[doc = "Directive."] pub directive: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[doc = "Signature."] pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[doc = "Operator."] pub operator: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[doc = "Continuity State."] pub struct ContinuityState {
    #[serde(default = "schema_version")]
    #[doc = "Schema version."] pub schema_version: String,
    #[doc = "Entity."] pub entity: String,
    #[doc = "Bootstrap version."] pub bootstrap_version: Option<String>,
    #[doc = "Boot seal."] pub boot_seal: Option<String>,
    #[doc = "Last updated."] pub last_updated: Option<i64>,
    #[serde(default)]
    #[doc = "Systemic lessons."] pub systemic_lessons: VecDeque<KnowledgeEntry>,
    #[serde(default)]
    #[doc = "Upgrade flags."] pub upgrade_flags: VecDeque<KnowledgeEntry>,
    #[serde(default)]
    #[doc = "Milestone log."] pub milestone_log: VecDeque<Milestone>,
    #[serde(default)]
    #[doc = "Severe critiques."] pub severe_critiques: VecDeque<Critique>,
}

impl Default for ContinuityState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION.into(),
            entity: "SkyeAR".into(),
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
#[doc = "Skye Status."] pub struct SkyeStatus {
    #[doc = "Component."] pub component: String,
    #[doc = "Version."] pub version: String,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Loaded."] pub loaded: bool,
    #[doc = "State path."] pub state_path: String,
    #[doc = "Schema version."] pub schema_version: Option<String>,
    #[doc = "Bootstrap version."] pub bootstrap_version: Option<String>,
    #[doc = "Boot seal."] pub boot_seal: Option<String>,
    #[doc = "Lessons."] pub lessons: usize,
    #[doc = "Flags."] pub flags: usize,
    #[doc = "Milestones."] pub milestones: usize,
    #[doc = "Critiques."] pub critiques: usize,
    #[doc = "Write count."] pub write_count: u64,
    #[doc = "Write errors."] pub write_errors: u64,
    #[doc = "Capacity."] pub capacity: Capacity,
    #[doc = "Uptime ms."] pub uptime_ms: i64,
    #[doc = "Timestamp."] pub timestamp: i64,
    #[serde(rename = "_ts")]
    #[doc = "Ts."] pub ts: i64,
    #[serde(rename = "_mono")]
    #[doc = "Mono."] pub mono: u128,
}

struct Inner {
    state: Option<ContinuityState>,
    write_count: u64,
    write_errors: u64,
}

#[doc = "Skye Ar Continuity."] pub struct SkyeArContinuity<J: Journal, C: Clock> {
    journal: Arc<J>,
    clock: Arc<C>,
    state_path: PathBuf,
    inner: Mutex<Inner>,
    started_at_ms: i64,
    monotonic_start: Instant,
}

impl<J: Journal, C: Clock> SkyeArContinuity<J, C> {
    #[doc = "New."] pub fn new(journal: Arc<J>, clock: Arc<C>, state_path: Option<impl Into<PathBuf>>) -> Result<Self> {
        let path = state_path.map(Into::into).unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_PATH));
        let state_path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir().map_err(|e| SkyeArContinuityError::with_source("Cannot resolve state path", e))?.join(path)
        };
        let started_at_ms = clock.now_ms();
        Ok(Self {
            journal,
            clock,
            state_path,
            inner: Mutex::new(Inner { state: None, write_count: 0, write_errors: 0 }),
            started_at_ms,
            monotonic_start: Instant::now(),
        })
    }

    async fn safe_journal(&self, event: &str, payload: Value) {
        let _ = timeout(
            Duration::from_millis(JOURNAL_TIMEOUT_MS),
            self.journal.log_evidence(event, payload),
        ).await;
    }

    #[doc = "Load state."] pub async fn load_state(&self) -> Arc<ContinuityState> {
        let state = match fs::read_to_string(&self.state_path).await {
            Ok(raw) => match serde_json::from_str::<ContinuityState>(&raw) {
                Ok(mut parsed) => {
                    if parsed.schema_version.is_empty() { parsed.schema_version = SCHEMA_VERSION.into(); }
                    parsed
                }
                Err(err) => {
                    self.safe_journal("skyear_continuity_state_corrupt", json!({
                        "_ts": self.clock.now_ms(), "path": self.state_path, "error": err.to_string()
                    })).await;
                    ContinuityState::default()
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => ContinuityState::default(),
            Err(err) => {
                self.safe_journal("skyear_continuity_state_corrupt", json!({
                    "_ts": self.clock.now_ms(), "path": self.state_path, "error": err.to_string()
                })).await;
                ContinuityState::default()
            }
        };

        let snapshot = Arc::new(state.clone());
        {
            let mut inner = self.inner.lock().await;
            inner.state = Some(state);
        }
        self.safe_journal("skyear_continuity_state_loaded", json!({
            "_ts": self.clock.now_ms(), "path": self.state_path,
            "schema_version": snapshot.schema_version,
            "lessons": snapshot.systemic_lessons.len(), "flags": snapshot.upgrade_flags.len(),
            "milestones": snapshot.milestone_log.len(), "critiques": snapshot.severe_critiques.len(),
            "boot_seal": snapshot.boot_seal.as_deref().unwrap_or("unset")
        })).await;
        snapshot
    }

    #[doc = "Set boot seal."] pub async fn set_boot_seal(&self, seal: impl Into<String>) -> Result<()> {
        self.mutate_and_persist("skyear_continuity_boot_seal_set", |s, _| s.boot_seal = Some(seal.into())).await
    }

    #[doc = "Set bootstrap version."] pub async fn set_bootstrap_version(&self, version: impl Into<String>) -> Result<()> {
        self.mutate_and_persist("skyear_continuity_bootstrap_version_set", |s, _| s.bootstrap_version = Some(version.into())).await
    }

    #[doc = "Record milestone."] pub async fn record_milestone(&self, summary: impl Into<String>) -> Result<()> {
        self.mutate_and_persist("skyear_continuity_milestone", |s, now| {
            s.milestone_log.push_back(Milestone { ts: now, summary: summary.into() });
            trim(&mut s.milestone_log, CAPACITY.max_milestones);
        }).await
    }

    #[doc = "Record severe critique."] pub async fn record_severe_critique(&self, directive: impl Into<String>, timestamp: Option<i64>) -> Result<bool> {
        let directive = directive.into();
        let mut added = false;
        self.mutate_and_maybe_persist("skyear_continuity_severe_critique", |s, now| {
            let cutoff = now - CRITIQUE_DEDUP_WINDOW_MS;
            if s.severe_critiques.iter().any(|c| c.directive == directive && c.ts >= cutoff) { return false; }
            s.severe_critiques.push_back(Critique { ts: timestamp.unwrap_or(now), directive, signature: None, operator: None });
            trim(&mut s.severe_critiques, CAPACITY.max_critiques);
            added = true;
            true
        }).await?;
        Ok(added)
    }

    #[doc = "Add systemic lesson."] pub async fn add_systemic_lesson(&self, entry: KnowledgeEntry) -> Result<bool> {
        let mut added = false;
        self.mutate_and_maybe_persist("skyear_continuity_lesson_added", |s, _| {
            if s.systemic_lessons.iter().any(|x| x.text == entry.text && x.provenance == entry.provenance) { return false; }
            s.systemic_lessons.push_back(entry);
            trim(&mut s.systemic_lessons, CAPACITY.max_lessons);
            added = true;
            true
        }).await?;
        Ok(added)
    }

    #[doc = "Add upgrade flag."] pub async fn add_upgrade_flag(&self, entry: KnowledgeEntry) -> Result<bool> {
        let mut added = false;
        self.mutate_and_maybe_persist("skyear_continuity_flag_added", |s, _| {
            if s.upgrade_flags.iter().any(|x| x.text == entry.text && x.provenance == entry.provenance) { return false; }
            s.upgrade_flags.push_back(entry);
            trim(&mut s.upgrade_flags, CAPACITY.max_upgrade_flags);
            added = true;
            true
        }).await?;
        Ok(added)
    }

    #[doc = "Clear upgrade flag."] pub async fn clear_upgrade_flag(&self, flag_text: &str) -> Result<()> {
        self.mutate_and_persist("skyear_continuity_flag_cleared", |s, _| s.upgrade_flags.retain(|f| f.text != flag_text)).await
    }

    #[doc = "Append operator override."] pub async fn append_operator_override(&self, directive: &str, signature: String, operator: String) -> Result<()> {
        self.mutate_and_persist("skyear_continuity_operator_override", |s, now| {
            s.severe_critiques.push_back(Critique {
                ts: now, directive: format!("OPERATOR_OVERRIDE: {directive}"),
                signature: Some(signature), operator: Some(operator),
            });
            trim(&mut s.severe_critiques, CAPACITY.max_critiques);
        }).await
    }

    #[doc = "Get state."] pub async fn get_state(&self) -> Result<Arc<ContinuityState>> {
        let inner = self.inner.lock().await;
        Ok(Arc::new(inner.state.clone().ok_or_else(not_loaded)?))
    }

    #[doc = "Flush."] pub async fn flush(&self) -> Result<()> {
        let mut inner = self.inner.lock().await;
        if inner.state.is_none() { return Ok(()); }
        if let Err(err) = self.persist_locked(&mut inner, "skyear_continuity_flush").await {
            inner.write_errors += 1;
            return Err(err);
        }
        Ok(())
    }

    #[doc = "Destroy."] pub async fn destroy(&self) -> Result<()> {
        self.flush().await?;
        self.inner.lock().await.state = None;
        Ok(())
    }

    #[doc = "Get skye status."] pub async fn get_skye_status(&self) -> SkyeStatus {
        let now = self.clock.now_ms();
        let inner = self.inner.lock().await;
        let state = inner.state.as_ref();
        SkyeStatus {
            component: "SkyeARContinuity".into(), version: SCHEMA_VERSION.into(),
            healthy: state.is_some() && inner.write_errors == 0, loaded: state.is_some(),
            state_path: self.state_path.display().to_string(),
            schema_version: state.map(|s| s.schema_version.clone()),
            bootstrap_version: state.and_then(|s| s.bootstrap_version.clone()),
            boot_seal: state.and_then(|s| s.boot_seal.clone()),
            lessons: state.map_or(0, |s| s.systemic_lessons.len()),
            flags: state.map_or(0, |s| s.upgrade_flags.len()),
            milestones: state.map_or(0, |s| s.milestone_log.len()),
            critiques: state.map_or(0, |s| s.severe_critiques.len()),
            write_count: inner.write_count, write_errors: inner.write_errors,
            capacity: CAPACITY, uptime_ms: now - self.started_at_ms,
            timestamp: now, ts: now, mono: self.monotonic_start.elapsed().as_millis(),
        }
    }

    async fn mutate_and_persist<F>(&self, event: &str, f: F) -> Result<()>
    where F: FnOnce(&mut ContinuityState, i64) {
        self.mutate_and_maybe_persist(event, |s, now| { f(s, now); true }).await
    }

    async fn mutate_and_maybe_persist<F>(&self, event: &str, f: F) -> Result<()>
    where F: FnOnce(&mut ContinuityState, i64) -> bool {
        let mut inner = self.inner.lock().await;
        let now = self.clock.now_ms();
        let state = inner.state.as_mut().ok_or_else(not_loaded)?;
        if !f(state, now) { return Ok(()); }
        if let Err(err) = self.persist_locked(&mut inner, event).await {
            inner.write_errors += 1;
            self.safe_journal("skyear_continuity_enqueue_error", json!({"_ts": now, "error": err.to_string()})).await;
            return Err(err);
        }
        Ok(())
    }

    async fn persist_locked(&self, inner: &mut Inner, evidence_key: &str) -> Result<()> {
        let state = inner.state.as_mut().ok_or_else(not_loaded)?;
        state.last_updated = Some(self.clock.now_ms());
        let json_text = serde_json::to_string_pretty(state)
            .map_err(|e| SkyeArContinuityError::with_source("State serialization failed", e))?;
        let digest = hex::encode(Sha256::digest(json_text.as_bytes()));
        self.safe_journal(evidence_key, json!({
            "_ts": state.last_updated, "path": self.state_path,
            "digest": &digest[..16], "lessons": state.systemic_lessons.len(), "flags": state.upgrade_flags.len()
        })).await;

        let parent = self.state_path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).await.map_err(io_error("Cannot create state directory"))?;
        let tmp_path = append_suffix(&self.state_path, ".tmp");
        let bak_path = append_suffix(&self.state_path, ".bak");

        let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp_path)
            .await.map_err(io_error("Cannot open temporary state file"))?;
        file.write_all(json_text.as_bytes()).await.map_err(io_error("Cannot write state"))?;
        file.sync_data().await.map_err(io_error("Cannot sync state data"))?;
        drop(file);

        if fs::try_exists(&self.state_path).await.unwrap_or(false) {
            let _ = fs::rename(&self.state_path, &bak_path).await;
        }
        fs::rename(&tmp_path, &self.state_path).await.map_err(io_error("Atomic state rename failed"))?;

        // Sync the directory metadata on Unix so the rename is durable.
        #[cfg(unix)]
        tokio::task::spawn_blocking({
            let parent = parent.to_path_buf();
            move || std::fs::File::open(parent).and_then(|f| f.sync_data())
        }).await.map_err(|e| SkyeArContinuityError::with_source("Directory sync task failed", e))?
          .map_err(io_error("Directory sync failed"))?;

        let written = fs::read_to_string(&self.state_path).await.ok();
        if written.as_ref().map_or(true, |s| s.len() < json_text.len()) {
            return Err(SkyeArContinuityError::with_context(
                "Persist verify failed: file shorter than written content",
                json!({"expected": json_text.len(), "actual": written.as_ref().map_or(0, String::len), "path": self.state_path}),
            ));
        }
        let _ = fs::remove_file(&bak_path).await;
        inner.write_count += 1;
        Ok(())
    }
}

fn trim<T>(items: &mut VecDeque<T>, max: usize) {
    while items.len() > max { items.pop_front(); }
}
fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{}", path.display(), suffix))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn existing_temp_symlink_is_not_truncated() {
        let dir = std::env::temp_dir().join(format!(
            "skye-continuity-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.json");
        let temporary = dir.join("state.json.tmp");
        std::fs::write(&target, b"preserve").unwrap();
        symlink(&target, &temporary).unwrap();

        let result = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .await;
        assert!(result.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"preserve");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
fn not_loaded() -> SkyeArContinuityError {
    SkyeArContinuityError::new("SkyeArContinuity.load_state() must be called before accessing state.")
}
fn io_error(message: &'static str) -> impl FnOnce(io::Error) -> SkyeArContinuityError {
    move |e| SkyeArContinuityError::with_source(message, e)
}
