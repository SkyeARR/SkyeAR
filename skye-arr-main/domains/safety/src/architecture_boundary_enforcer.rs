//! Runtime-neutral architecture boundary enforcer.
//!
//! Scans configured source units and rejects forbidden dependency directions using
//! pattern-based path rules and forbidden imported symbols. Filesystem traversal,
//! parsing, journaling, and process termination are external adapters.
//!
//! Posture: Rejects forbidden import directions in the sources it is given. skye does not run the scan. A passing scan is not a confinement proof and not a send.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "3.0-rust";

#[derive(Clone, Debug)]
#[doc = "Boundary Policy."] pub struct BoundaryPolicy {
    #[doc = "Strict."] pub strict: bool,
    #[doc = "Protected roots."] pub protected_roots: Vec<String>,
    #[doc = "Forbidden path fragments."] pub forbidden_path_fragments: Vec<String>,
    #[doc = "Forbidden filename patterns."] pub forbidden_filename_patterns: Vec<String>,
    #[doc = "Forbidden symbols."] pub forbidden_symbols: HashSet<String>,
    #[doc = "Maximum file bytes."] pub maximum_file_bytes: usize,
    #[doc = "Maximum violations."] pub maximum_violations: usize,
    #[doc = "Journal timeout."] pub journal_timeout: Duration,
    #[doc = "Max identifier len."] pub max_identifier_len: usize,
}
impl Default for BoundaryPolicy {
    fn default() -> Self {
        Self {
            strict: true,
            protected_roots: vec![
                "domain".into(), "domain/risk".into(), "domain/strategy".into(),
                "domain/metabolic".into(), "domain/yield".into(), "core".into(),
                "fsm".into(), "application".into(), "ports".into(),
            ],
            forbidden_path_fragments: vec!["/infra/".into(), "/adapters/".into()],
            forbidden_filename_patterns: vec![
                "Adapter".into(), "hsm".into(), "wsManager".into(),
                "apilimiter".into(), "registry".into(), "Telemetry".into(),
                "quorum".into(), "Poller".into(), "Guard".into(),
                "database".into(), "schema".into(),
            ],
            forbidden_symbols: ["hsmSigner", "HsmSigner", "Database", "execSync",
                "spawnSync", "createWriteStream", "createReadStream"]
                .into_iter().map(str::to_owned).collect(),
            maximum_file_bytes: 2 * 1024 * 1024,
            maximum_violations: 10_000,
            journal_timeout: Duration::from_secs(2),
            max_identifier_len: 512,
        }
    }
}
impl BoundaryPolicy {
    fn validate(mut self) -> Result<Self, BoundaryError> {
        if self.protected_roots.is_empty() || self.maximum_file_bytes == 0
            || self.maximum_violations == 0 || self.journal_timeout.is_zero() {
            return Err(BoundaryError::invalid("invalid boundary policy"));
        }
        self.maximum_violations = self.maximum_violations.clamp(1, 1_000_000);
        self.max_identifier_len = self.max_identifier_len.clamp(8, 4_096);
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind { #[doc = "Invalid Input."] InvalidInput, #[doc = "Source Read."] SourceRead, #[doc = "Parse."] Parse, #[doc = "Persistence."] Persistence, #[doc = "Strict Violation."] StrictViolation, #[doc = "Poisoned."] Poisoned }
#[derive(Clone, Debug)]
#[doc = "Boundary Error."] pub struct BoundaryError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String }
impl BoundaryError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: bounded(message.into(), 512) }
    }
    fn invalid(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidInput, message) }
}
impl fmt::Display for BoundaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for BoundaryError {}

#[derive(Clone, Debug)]
#[doc = "Source Unit."] pub struct SourceUnit { #[doc = "Path."] pub path: String, #[doc = "Content."] pub content: String }
#[doc = "Contract for source inventory."] pub trait SourceInventory: Send + Sync + 'static {
    #[doc = "Source units."] fn source_units(&self, roots: &[String], maximum_file_bytes: usize)
        -> Result<Vec<SourceUnit>, BoundaryError>;
}
#[derive(Clone, Debug)]
#[doc = "Import Reference."] pub struct ImportReference {
    #[doc = "Source path."] pub source_path: String,
    #[doc = "Imported path."] pub imported_path: Option<String>,
    #[doc = "Imported symbols."] pub imported_symbols: Vec<String>,
    #[doc = "Line."] pub line: usize,
}
#[doc = "Contract for import parser."] pub trait ImportParser: Send + Sync + 'static {
    #[doc = "Parse."] fn parse(&self, unit: &SourceUnit) -> Result<Vec<ImportReference>, BoundaryError>;
}
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Append."] fn append(&self, event: &JournalEvent, timeout: Duration) -> Result<(), BoundaryError>;
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[doc = "Violation Kind."] pub enum ViolationKind { #[doc = "Forbidden Path."] ForbiddenPath, #[doc = "Forbidden Filename."] ForbiddenFilename, #[doc = "Forbidden Symbol."] ForbiddenSymbol }
#[derive(Clone, Debug)]
#[doc = "Boundary Violation."] pub struct BoundaryViolation {
    #[doc = "File."] pub file: String,
    #[doc = "Line."] pub line: usize,
    #[doc = "Imported."] pub imported: String,
    #[doc = "Kind."] pub kind: ViolationKind,
    #[doc = "Hint."] pub hint: String,
}
#[derive(Clone, Debug)]
#[doc = "Scan Report."] pub struct ScanReport {
    #[doc = "Passed."] pub passed: bool,
    #[doc = "Strict."] pub strict: bool,
    #[doc = "Units scanned."] pub units_scanned: usize,
    #[doc = "Roots scanned."] pub roots_scanned: usize,
    #[doc = "Patterns active."] pub patterns_active: usize,
    #[doc = "Violations."] pub violations: Vec<BoundaryViolation>,
    #[doc = "Scan micros."] pub scan_micros: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Check Passed."] CheckPassed { #[doc = "Units scanned."] units_scanned: usize, #[doc = "Roots scanned."] roots_scanned: usize,
        #[doc = "Scan micros."] scan_micros: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Violations Found."] ViolationsFound { #[doc = "Violations Found."] violations: Vec<BoundaryViolation>,
        #[doc = "Scan micros."] scan_micros: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[derive(Clone, Debug)]
#[doc = "Boundary Status."] pub struct BoundaryStatus {
    #[doc = "Component."] pub component: &'static str,
    #[doc = "Version."] pub version: &'static str,
    #[doc = "Healthy."] pub healthy: bool,
    #[doc = "Strict."] pub strict: bool,
    #[doc = "Violations."] pub violations: usize,
    #[doc = "Scan micros."] pub scan_micros: u64,
    #[doc = "Last scan wall ms."] pub last_scan_wall_ms: Option<u64>,
    #[doc = "Roots scanned."] pub roots_scanned: usize,
    #[doc = "Patterns active."] pub patterns_active: usize,
    #[doc = "Uptime ms."] pub uptime_ms: u64,
    #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State { violations: Vec<BoundaryViolation>, scan_micros: u64, last_scan_wall_ms: Option<u64> }
#[doc = "Architecture Boundary Enforcer."] pub struct ArchitectureBoundaryEnforcer {
    inventory: Arc<dyn SourceInventory>,
    parser: Arc<dyn ImportParser>,
    journal: Arc<dyn Journal>,
    policy: BoundaryPolicy,
    state: Mutex<State>,
    started: Instant,
}
impl ArchitectureBoundaryEnforcer {
    #[doc = "New."] pub fn new(inventory: Arc<dyn SourceInventory>, parser: Arc<dyn ImportParser>,
        journal: Arc<dyn Journal>, policy: BoundaryPolicy) -> Result<Self, BoundaryError> {
        Ok(Self { inventory, parser, journal, policy: policy.validate()?,
            state: Mutex::new(State { violations: Vec::new(), scan_micros: 0,
                last_scan_wall_ms: None }), started: Instant::now() })
    }

    #[doc = "Check boundaries."] pub fn check_boundaries(&self) -> Result<ScanReport, BoundaryError> {
        let started = Instant::now();
        let units = self.inventory.source_units(&self.policy.protected_roots,
            self.policy.maximum_file_bytes)?;
        let mut violations = Vec::new();
        for unit in &units {
            validated(&unit.path, self.policy.max_identifier_len)?;
            for reference in self.parser.parse(unit)? {
                if let Some(imported) = &reference.imported_path {
                    if let Some(fragment) = self.policy.forbidden_path_fragments.iter()
                        .find(|fragment| normalize(imported).contains(&normalize(fragment))) {
                        violations.push(violation(&reference, imported,
                            ViolationKind::ForbiddenPath,
                            format!("dependency path contains forbidden fragment {fragment}")));
                    }
                    let basename = imported.rsplit(['/', '\\']).next().unwrap_or(imported);
                    if let Some(pattern) = self.policy.forbidden_filename_patterns.iter()
                        .find(|pattern| basename.to_ascii_lowercase()
                            .contains(&pattern.to_ascii_lowercase())) {
                        violations.push(violation(&reference, imported,
                            ViolationKind::ForbiddenFilename, hint_for(pattern)));
                    }
                }
                for symbol in &reference.imported_symbols {
                    if self.policy.forbidden_symbols.contains(symbol) {
                        violations.push(violation(&reference, symbol,
                            ViolationKind::ForbiddenSymbol,
                            format!("{symbol} must be injected through a port at composition time")));
                    }
                }
                if violations.len() >= self.policy.maximum_violations { break; }
            }
            if violations.len() >= self.policy.maximum_violations { break; }
        }
        deduplicate(&mut violations);
        let report = ScanReport { passed: violations.is_empty(), strict: self.policy.strict,
            units_scanned: units.len(), roots_scanned: self.policy.protected_roots.len(),
            patterns_active: self.policy.forbidden_filename_patterns.len()
                + self.policy.forbidden_path_fragments.len()
                + self.policy.forbidden_symbols.len(),
            violations: violations.clone(), scan_micros: micros(started.elapsed()),
            wall_ms: unix_ms() };
        {
            let mut state = self.state.lock().map_err(poison)?;
            state.violations = violations;
            state.scan_micros = report.scan_micros;
            state.last_scan_wall_ms = Some(report.wall_ms);
        }
        let event = if report.passed {
            JournalEvent::CheckPassed { units_scanned: report.units_scanned,
                roots_scanned: report.roots_scanned, scan_micros: report.scan_micros,
                wall_ms: report.wall_ms, mono_ms: millis(self.started.elapsed()) }
        } else {
            JournalEvent::ViolationsFound { violations: report.violations.clone(),
                scan_micros: report.scan_micros, wall_ms: report.wall_ms,
                mono_ms: millis(self.started.elapsed()) }
        };
        self.journal.append(&event, self.policy.journal_timeout)?;
        Ok(report)
    }

    /// In strict mode, a violation is returned as an error. Process termination is
    /// intentionally left to the application runtime.
    pub fn enforce_at_boot(&self) -> Result<ScanReport, BoundaryError> {
        let report = self.check_boundaries()?;
        if self.policy.strict && !report.passed {
            Err(BoundaryError::new(ErrorKind::StrictViolation,
                format!("{} architecture boundary violation(s)", report.violations.len())))
        } else { Ok(report) }
    }
    #[doc = "Violations."] pub fn violations(&self) -> Vec<BoundaryViolation> {
        self.state.lock().map(|state| state.violations.clone()).unwrap_or_default()
    }
    #[doc = "Status."] pub fn status(&self) -> BoundaryStatus {
        let state = match self.state.lock() { Ok(value) => value, Err(error) => error.into_inner() };
        BoundaryStatus { component: "ArchitectureBoundaryEnforcer", version: VERSION,
            healthy: state.violations.is_empty(), strict: self.policy.strict,
            violations: state.violations.len(), scan_micros: state.scan_micros,
            last_scan_wall_ms: state.last_scan_wall_ms,
            roots_scanned: self.policy.protected_roots.len(),
            patterns_active: self.policy.forbidden_filename_patterns.len()
                + self.policy.forbidden_path_fragments.len()
                + self.policy.forbidden_symbols.len(),
            uptime_ms: millis(self.started.elapsed()), wall_ms: unix_ms() }
    }
    #[doc = "Flush."] pub fn flush(&self) -> Result<(), BoundaryError> { Ok(()) }
}

fn violation(reference: &ImportReference, imported: &str,
    kind: ViolationKind, hint: String) -> BoundaryViolation {
    BoundaryViolation { file: reference.source_path.clone(), line: reference.line,
        imported: imported.to_owned(), kind, hint }
}
fn normalize(value: &str) -> String { value.replace('\\', "/").to_ascii_lowercase() }
fn hint_for(pattern: &str) -> String {
    let value = pattern.to_ascii_lowercase();
    if value.contains("hsm") { "inject signing capability through a bootstrap port".into() }
    else if value.contains("adapter") { "register adapters at composition time and inject ports".into() }
    else if value.contains("quorum") { "inject quorum capability through a port".into() }
    else if value.contains("telemetry") { "emit through the domain telemetry port".into() }
    else if value.contains("registry") { "do not access the adapter registry from protected code".into() }
    else { "depend only on domain ports supplied by bootstrap".into() }
}
fn deduplicate(values: &mut Vec<BoundaryViolation>) {
    let mut seen = HashSet::new();
    values.retain(|value| seen.insert((value.file.clone(), value.line,
        value.imported.clone(), value.kind)));
}
fn validated(value: &str, max: usize) -> Result<(), BoundaryError> {
    let value = value.trim();
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| byte.is_ascii_control()) {
        Err(BoundaryError::invalid("source path is empty, oversized, or contains controls"))
    } else { Ok(()) }
}
fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max; while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end); value
}
fn poison<T>(_error: std::sync::PoisonError<T>) -> BoundaryError {
    BoundaryError::new(ErrorKind::Poisoned, "boundary-enforcer lock poisoned")
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn micros(duration: Duration) -> u64 { u64::try_from(duration.as_micros()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }
