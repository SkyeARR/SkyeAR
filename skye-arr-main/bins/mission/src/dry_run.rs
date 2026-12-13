//! Dry-run wiring for the mission process.
//!
//! Builds a [`MissionRunner`] with an operator lock, a verifier that checks the
//! Ed25519 + ML-DSA-65 baseline, and two provider ids. A dry run journals and
//! returns. It does not open a sandbox and it does not construct a chain client.
//! Any other mode is a configuration error.
//!
//! Posture: Verifies an Ed25519 + ML-DSA-65 manifest and journals. The canonical manifest is mission-manifest/v2 and length-prefixed. It does not submit a transaction.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adapter_integrity::{verify_hybrid, HybridSignature, PublicBundle, DOMAIN_CTX};
use domain_mission::{
    Bootstrap, BootstrapServices, DigestProvider, ExitDisposition, FailureClass, IntegrityManifest,
    Journal, JournalEvent, ManifestReceipt, ManifestVerifier, MissionAgent, MissionExecution,
    MissionRequest, MissionRunner, OperatorLockSource, RunnerError, RunnerPolicy,
};
use sha2::{Digest, Sha256};

/// Process-edge configuration. Missing pieces stay exit 2.
pub(crate) struct DryRunConfig {
    pub request: MissionRequest,
    pub manifest_path: Option<String>,
    pub public_key_path: Option<String>,
    pub operator_lock: Option<String>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

const MAX_MANIFEST_FILE_BYTES: u64 = 32 * 1024 * 1024;

fn verify_manifest_contents(
    manifest: &IntegrityManifest,
    root: &File,
) -> Result<(), RunnerError> {
    for (relative, expected) in &manifest.entries {
        let relative_path = Path::new(relative);
        if relative_path.is_absolute()
            || relative_path.components().any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(RunnerError::new(
                FailureClass::Integrity,
                "manifest contains an unsafe resource path",
                false,
            ));
        }

        let components = relative_path.components().collect::<Vec<_>>();
        if components.is_empty() {
            return Err(RunnerError::new(
                FailureClass::Integrity,
                "manifest contains an unsafe resource path",
                false,
            ));
        }

        let mut file = adapter_integrity::watchdog::open_regular_beneath(root, relative_path)
            .map_err(|_| {
                RunnerError::new(
                    FailureClass::Integrity,
                    "manifest resource could not be opened safely",
                    false,
                )
            })?;
        let metadata = file.metadata().map_err(|_| {
            RunnerError::new(FailureClass::Integrity, "manifest resource metadata unavailable", false)
        })?;
        if !metadata.is_file() || metadata.len() > MAX_MANIFEST_FILE_BYTES {
            return Err(RunnerError::new(
                FailureClass::Integrity,
                "manifest resource is not a bounded regular file",
                false,
            ));
        }
        let mut hasher = Sha256::new();
        let mut bytes_read = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer).map_err(|_| {
                RunnerError::new(FailureClass::Integrity, "manifest resource read failed", false)
            })?;
            if count == 0 {
                break;
            }
            bytes_read = bytes_read.saturating_add(count as u64);
            if bytes_read > MAX_MANIFEST_FILE_BYTES {
                return Err(RunnerError::new(
                    FailureClass::Integrity,
                    "manifest resource exceeded the read limit",
                    false,
                ));
            }
            hasher.update(&buffer[..count]);
        }
        let actual = sha256_hex(&hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(RunnerError::new(
                FailureClass::Integrity,
                "manifest resource digest does not match",
                false,
            ));
        }
    }
    Ok(())
}

pub(crate) fn run(config: DryRunConfig) -> i32 {
    if !config.request.dry_run {
        return ExitDisposition::ConfigurationError as i32;
    }

    let manifest_path = match config.manifest_path.as_deref() {
        Some(path) => path,
        None => return ExitDisposition::ConfigurationError as i32,
    };
    let public_key_path = match config.public_key_path.as_deref() {
        Some(path) => path,
        None => return ExitDisposition::ConfigurationError as i32,
    };
    let manifest = match load_manifest(Path::new(manifest_path)) {
        Ok(manifest) => manifest,
        Err(code) => return code,
    };
    let public_key = match adapter_integrity::load_public(Path::new(public_key_path)) {
        Ok(key) => key,
        Err(_) => return ExitDisposition::ConfigurationError as i32,
    };
    dispatch(config.request, manifest, public_key, config.operator_lock, true)
}

fn dispatch(
    request: MissionRequest,
    manifest: IntegrityManifest,
    public_key: PublicBundle,
    operator_lock: Option<String>,
    count_execution: bool,
) -> i32 {
    let root = match File::open(".") {
        Ok(root) if root.metadata().map(|metadata| metadata.is_dir()).unwrap_or(false) => root,
        Err(_) => return ExitDisposition::ConfigurationError as i32,
        _ => return ExitDisposition::ConfigurationError as i32,
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let runner = match MissionRunner::new(
        Arc::new(OperatorLock { reason: operator_lock }),
        Arc::new(DualSignedVerifier { public_key, root }),
        Arc::new(DryBootstrap { calls: Arc::clone(&calls) }),
        Arc::new(Sha256Digest),
        Arc::new(MemoryJournal::default()),
        RunnerPolicy::default(),
    ) {
        Ok(runner) => runner,
        Err(error) => return error.disposition() as i32,
    };
    match runner.run(request, manifest) {
        Ok(report) => {
            if count_execution && calls.load(Ordering::SeqCst) != 0 {
                return ExitDisposition::RuntimeCrash as i32;
            }
            report.disposition as i32
        }
        Err(error) => error.disposition() as i32,
    }
}

pub(crate) fn load_manifest(path: &Path) -> Result<IntegrityManifest, i32> {
    let bytes = std::fs::read(path).map_err(|_| ExitDisposition::ConfigurationError as i32)?;
    parse_manifest(&bytes)
}

pub(crate) fn parse_manifest(bytes: &[u8]) -> Result<IntegrityManifest, i32> {
    let file: ManifestFile = serde_json::from_slice(bytes)
        .map_err(|_| ExitDisposition::ConfigurationError as i32)?;
    Ok(IntegrityManifest {
        entries: file.entries,
        ed25519_signature: file.ed25519_signature,
        ml_dsa_65_signature: file.ml_dsa_65_signature,
    })
}

/// Bytes the dual signature covers. Starts with the watchdog domain so
/// `verify_hybrid` will accept the message.
pub(crate) fn canonical_manifest(manifest: &IntegrityManifest) -> Vec<u8> {
    let mut message = Vec::new();
    message.extend_from_slice(DOMAIN_CTX);
    message.extend_from_slice(b"\nmission-manifest/v2\n");
    for (path, digest) in &manifest.entries {
        push_len(&mut message, path.as_bytes());
        push_len(&mut message, digest.as_bytes());
    }
    message
}

fn push_len(message: &mut Vec<u8>, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    message.extend_from_slice(&len.to_be_bytes());
    message.extend_from_slice(bytes);
}

#[derive(serde::Deserialize)]
struct ManifestFile {
    entries: BTreeMap<String, String>,
    ed25519_signature: String,
    ml_dsa_65_signature: String,
}

struct OperatorLock {
    reason: Option<String>,
}

impl OperatorLockSource for OperatorLock {
    fn lock_reason(&self) -> Result<Option<String>, RunnerError> {
        Ok(self.reason.clone())
    }
}

struct DualSignedVerifier {
    public_key: PublicBundle,
    root: File,
}

impl ManifestVerifier for DualSignedVerifier {
    fn verify(&self, manifest: &IntegrityManifest) -> Result<ManifestReceipt, RunnerError> {
        let message = canonical_manifest(manifest);
        let signature = HybridSignature {
            ed25519: manifest.ed25519_signature.clone(),
            ml_dsa_65: manifest.ml_dsa_65_signature.clone(),
        };
        verify_hybrid(&self.public_key, &message, &signature).map_err(|_| {
            RunnerError::new(
                FailureClass::Integrity,
                "manifest dual signature did not verify",
                false,
            )
        })?;
        verify_manifest_contents(manifest, &self.root)?;
        let digest = Sha256::digest(&message);
        let mut manifest_digest = [0u8; 32];
        manifest_digest.copy_from_slice(&digest);
        Ok(ManifestReceipt { manifest_digest, dual_signed: true })
    }

    fn verifies_dual_signed_baseline(&self) -> bool {
        true
    }
}

struct DryBootstrap {
    calls: Arc<AtomicUsize>,
}

impl Bootstrap for DryBootstrap {
    fn initialize(
        &self,
        _manifest: &IntegrityManifest,
        _request: &MissionRequest,
    ) -> Result<BootstrapServices, RunnerError> {
        Ok(BootstrapServices {
            agent: Arc::new(RefusingAgent { calls: Arc::clone(&self.calls) }),
            boot_seal: None,
        })
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), RunnerError> {
        Ok(())
    }
}

struct RefusingAgent {
    calls: Arc<AtomicUsize>,
}

impl MissionAgent for RefusingAgent {
    fn execute(&self, _objective: &str, _maximum_turns: u32) -> Result<MissionExecution, RunnerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(RunnerError::new(
            FailureClass::Sandbox,
            "dry-run does not execute",
            false,
        ))
    }
}

struct Sha256Digest;

impl DigestProvider for Sha256Digest {
    fn digest(&self, domain: &'static str, fields: &[&[u8]]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update((domain.len() as u64).to_be_bytes());
        hasher.update(domain.as_bytes());
        for field in fields {
            hasher.update((field.len() as u64).to_be_bytes());
            hasher.update(field);
        }
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }
}

#[derive(Default)]
struct MemoryJournal {
    events: Mutex<Vec<JournalEvent>>,
}

impl Journal for MemoryJournal {
    fn append(&self, event: &JournalEvent, _timeout: Duration) -> Result<(), RunnerError> {
        match self.events.lock() {
            Ok(mut events) => {
                events.push(event.clone());
                Ok(())
            }
            Err(_) => Err(RunnerError::new(FailureClass::Runtime, "mission journal poisoned", false)),
        }
    }

    fn flush(&self, _timeout: Duration) -> Result<(), RunnerError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_bytes_do_not_alias_across_a_delimiter() {
        let left = IntegrityManifest {
            entries: BTreeMap::from([("a".into(), "b\nc=d".into())]),
            ed25519_signature: String::new(),
            ml_dsa_65_signature: String::new(),
        };
        let right = IntegrityManifest {
            entries: BTreeMap::from([("a=b".into(), "c=d".into())]),
            ed25519_signature: String::new(),
            ml_dsa_65_signature: String::new(),
        };
        assert_ne!(canonical_manifest(&left), canonical_manifest(&right));
    }

    #[cfg(unix)]
    #[test]
    fn signed_manifest_resources_must_match_their_content() {
        let dir = std::env::temp_dir().join(format!(
            "skye-mission-content-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let resource = dir.join("program.bin");
        std::fs::write(&resource, b"signed content").unwrap();
        let manifest = IntegrityManifest {
            entries: BTreeMap::from([(
                "program.bin".into(),
                sha256_hex(&Sha256::digest(b"signed content")),
            )]),
            ed25519_signature: String::new(),
            ml_dsa_65_signature: String::new(),
        };
        let root = File::open(&dir).unwrap();
        assert!(verify_manifest_contents(&manifest, &root).is_ok());
        std::fs::write(&resource, b"tampered content").unwrap();
        assert!(verify_manifest_contents(&manifest, &root).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn signed_manifest_resources_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "skye-mission-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let external = dir.join("external.bin");
        let resource = dir.join("resource.bin");
        std::fs::write(&external, b"signed content").unwrap();
        symlink(&external, &resource).unwrap();
        let manifest = IntegrityManifest {
            entries: BTreeMap::from([(
                "resource.bin".into(),
                sha256_hex(&Sha256::digest(b"signed content")),
            )]),
            ed25519_signature: String::new(),
            ml_dsa_65_signature: String::new(),
        };
        let root = File::open(&dir).unwrap();
        assert!(verify_manifest_contents(&manifest, &root).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_entries() -> BTreeMap<String, String> {
        BTreeMap::from([(
            "src/dry_run.rs".into(),
            sha256_hex(&Sha256::digest(include_bytes!("dry_run.rs"))),
        )])
    }

    fn request(dry_run: bool) -> MissionRequest {
        MissionRequest {
            mission_id: "m1".into(),
            objective: "observe".into(),
            environment: "operator".into(),
            executor_provider_id: "exec".into(),
            observer_provider_id: "watch".into(),
            maximum_turns: None,
            dry_run,
        }
    }

    fn signed(entries: BTreeMap<String, String>) -> Option<(IntegrityManifest, PublicBundle)> {
        let unsigned = IntegrityManifest {
            entries,
            ed25519_signature: String::new(),
            ml_dsa_65_signature: String::new(),
        };
        let message = canonical_manifest(&unsigned);
        let (public_key, private_key) = adapter_integrity::gen_keypair().ok()?;
        let signature = adapter_integrity::sign_hybrid(&private_key, &message).ok()?;
        Some((
            IntegrityManifest {
                ed25519_signature: signature.ed25519,
                ml_dsa_65_signature: signature.ml_dsa_65,
                ..unsigned
            },
            public_key,
        ))
    }

    #[test]
    fn dry_run_journals_and_does_not_execute() {
        let (manifest, public_key) = match signed(sample_entries()) {
            Some(pair) => pair,
            None => unreachable!("test keygen must succeed"),
        };
        let dir = std::env::temp_dir().join(format!("skye-mission-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let manifest_path = dir.join("manifest.json");
        let key_path = dir.join("key.pub");
        let body = serde_json::json!({
            "entries": manifest.entries,
            "ed25519_signature": manifest.ed25519_signature,
            "ml_dsa_65_signature": manifest.ml_dsa_65_signature,
        });
        assert!(std::fs::write(&manifest_path, body.to_string()).is_ok());
        assert!(std::fs::write(&key_path, serde_json::to_vec(&public_key).unwrap_or_default()).is_ok());
        let code = run(DryRunConfig {
            request: request(true),
            manifest_path: manifest_path.to_str().map(str::to_owned),
            public_key_path: key_path.to_str().map(str::to_owned),
            operator_lock: None,
        });
        assert_eq!(code, ExitDisposition::Success as i32);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_mission_is_not_wired() {
        let code = run(DryRunConfig {
            request: request(false),
            manifest_path: Some("unused".into()),
            public_key_path: Some("unused".into()),
            operator_lock: None,
        });
        assert_eq!(code, ExitDisposition::ConfigurationError as i32);
    }

    #[test]
    fn a_bad_signature_is_an_integrity_failure() {
        let (mut manifest, public_key) = match signed(sample_entries()) {
            Some(pair) => pair,
            None => unreachable!("test keygen must succeed"),
        };
        manifest.entries.insert("src/lib.rs".into(), "ff".repeat(32));
        let code = dispatch(request(true), manifest, public_key, None, true);
        assert_eq!(code, ExitDisposition::IntegrityFailure as i32);
    }

    #[test]
    fn an_operator_lock_stops_the_dry_run() {
        let (manifest, public_key) = match signed(sample_entries()) {
            Some(pair) => pair,
            None => unreachable!("test keygen must succeed"),
        };
        let code = dispatch(
            request(true),
            manifest,
            public_key,
            Some("desk halted".into()),
            true,
        );
        assert_eq!(code, ExitDisposition::OperatorLockout as i32);
    }

    #[test]
    fn the_same_provider_is_rejected() {
        let (manifest, public_key) = match signed(sample_entries()) {
            Some(pair) => pair,
            None => unreachable!("test keygen must succeed"),
        };
        let mut same = request(true);
        same.observer_provider_id = same.executor_provider_id.clone();
        let code = dispatch(same, manifest, public_key, None, true);
        assert_eq!(code, ExitDisposition::ConfigurationError as i32);
    }

    #[test]
    fn transcript_fields_do_not_collide_when_concatenated() {
        let digest = Sha256Digest;
        let split = digest.digest("mission", &[b"ab", b"c"]);
        let joined = digest.digest("mission", &[b"a", b"bc"]);
        assert_ne!(split, joined);
    }
}
