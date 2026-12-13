//! The ABI control registry loaded from [`abi_controls.yaml`](../abi_controls.yaml).
//!
//! Startup, the lane self-test, and the audit lines all read this table.
//! A feature is never left as an untested branch: a missing required ABI
//! hard-exits, and every other row names the control that must fire.
//!
//! Posture: Rows come from abi_controls.yaml. A required row without on_missing does not load. This table does not send and does not sign.

use anyhow::{Context, Result, bail};
use landlock_abi::ProbeError;
use std::fmt;

/// Process exits because Landlock is not in the kernel (`ENOSYS`).
pub const EX_SANDBOX_UNAVAILABLE: i32 = 3;
/// Process exits because a required ABI (signal scope, abstract unix) is absent,
/// or Landlock is compiled in and disabled (`EOPNOTSUPP`).
pub const EX_SANDBOX_TOO_OLD: i32 = 4;
/// Process exits because a ruleset, canary, thread count, or compensating
/// control did not match the registry. This is a bug or a tampered runtime,
/// not a missing kernel.
pub const EX_SANDBOX_MISCONFIGURED: i32 = 5;
/// The requested CI lane does not match this kernel. Not a success.
pub const EX_LANE_KERNEL_MISMATCH: i32 = 6;

const REGISTRY_YAML: &str = include_str!("../abi_controls.yaml");

/// `ENOSYS` diagnostic. The DENY lane greps this exact sentence.
pub(crate) const ENOSYS_DIAGNOSTIC: &str =
    "landlock: ENOSYS: CONFIG_SECURITY_LANDLOCK is not enabled; refusing to run unprotected";

/// Required-scope diagnostic. The too-old path greps this phrase.
pub(crate) const TOO_OLD_DIAGNOSTIC: &str =
    "landlock: kernel too old for signal scope; refusing to run unprotected";

/// Which kernel matrix lane this process is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lane {
    /// Landlock is present and every required ABI is present.
    Enforce,
    /// Landlock returned `ENOSYS` (or the preload shim did).
    Deny,
    /// Required ABI is present and at least one optional numeric ABI is not.
    Degrade,
}

impl fmt::Display for Lane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Lane::Enforce => "enforce",
            Lane::Deny => "deny",
            Lane::Degrade => "degrade",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AbiReq {
    Number(u32),
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowStatus {
    Required,
    Optional,
}

#[derive(Debug, Clone)]
struct Row {
    feature: String,
    abi: AbiReq,
    status: RowStatus,
    enforced_by: String,
    on_missing: Option<String>,
    control_test: Option<String>,
}

#[derive(Debug)]
struct File {
    abi_controls: Vec<Row>,
}

/// What the process must do for one registry row on this kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FeatureEvidence {
    /// Registry feature name.
    pub feature: String,
    /// `landlock`, a control id, or `hard_exit`.
    pub result: String,
}

/// The startup decision derived only from the registry and the probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Matrix lane. A hard exit still names the lane that was attempted.
    pub lane: Lane,
    /// `Some` means the process must not continue.
    pub exit_code: Option<i32>,
    /// Operator-facing sentence. Empty when the plan continues.
    pub diagnostic: String,
    /// Compensating controls that must be active if the plan continues.
    pub controls: Vec<String>,
    /// True when a numeric optional ABI is above the probed version.
    pub optional_gap: bool,
    /// One line of audit evidence per registry row.
    pub evidence: Vec<FeatureEvidence>,
    /// Probed ABI, if the syscall returned a version.
    pub abi: Option<u32>,
}

/// Loads the embedded registry. A malformed file is a build bug.
fn load() -> Result<File> {
    parse_registry(REGISTRY_YAML).context("parse abi_controls.yaml")
}

fn parse_registry(text: &str) -> Result<File> {
    let mut rows = Vec::new();
    let mut cur: Option<Row> = None;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() || line == "abi_controls:" {
            continue;
        }
        if let Some(name) = line.strip_prefix("- feature:") {
            if let Some(row) = cur.take() {
                rows.push(finish_row(row)?);
            }
            cur = Some(Row {
                feature: unquote(name.trim()),
                abi: AbiReq::Number(0),
                status: RowStatus::Required,
                enforced_by: String::new(),
                on_missing: None,
                control_test: None,
            });
            continue;
        }
        let Some(row) = cur.as_mut() else {
            bail!("registry key outside a feature row: {line}");
        };
        let (key, value) = line
            .split_once(':')
            .with_context(|| format!("registry line has no colon: {line}"))?;
        let value = unquote(value.trim());
        match key.trim() {
            "abi" => {
                row.abi = if value == "n/a" {
                    AbiReq::NotApplicable
                } else {
                    AbiReq::Number(
                        value
                            .parse::<u32>()
                            .with_context(|| format!("abi {value}"))?,
                    )
                };
            }
            "status" => {
                row.status = match value.as_str() {
                    "required" => RowStatus::Required,
                    "optional" => RowStatus::Optional,
                    other => bail!("unknown status {other}"),
                };
            }
            "enforced_by" => row.enforced_by = value,
            "on_missing" => row.on_missing = Some(value),
            "control_test" => row.control_test = Some(value),
            other => bail!("unknown registry key {other}"),
        }
    }
    if let Some(row) = cur.take() {
        rows.push(finish_row(row)?);
    }
    if rows.is_empty() {
        bail!("abi_controls.yaml has no rows");
    }
    Ok(File { abi_controls: rows })
}

fn finish_row(row: Row) -> Result<Row> {
    if row.feature.is_empty() || row.enforced_by.is_empty() {
        bail!(
            "registry row {} is missing feature or enforced_by",
            row.feature
        );
    }
    if row.status == RowStatus::Required {
        let clause = row.on_missing.as_deref().unwrap_or("");
        let code = hard_exit_code(clause).with_context(|| {
            format!(
                "{} is required and has no hard_exit on_missing",
                row.feature
            )
        })?;
        if code != EX_SANDBOX_TOO_OLD {
            bail!(
                "{} on_missing must be hard_exit(code=EX_SANDBOX_TOO_OLD)",
                row.feature
            );
        }
    }
    Ok(row)
}

/// Exit code named by `hard_exit(code=EX_SANDBOX_TOO_OLD)`.
/// Anything else is a registry bug, not a quieter lane.
fn hard_exit_code(on_missing: &str) -> Result<i32> {
    let Some(rest) = on_missing.strip_prefix("hard_exit(code=") else {
        bail!("on_missing {on_missing:?} is not hard_exit(code=...)");
    };
    let Some(name) = rest.strip_suffix(')') else {
        bail!("on_missing {on_missing:?} is not hard_exit(code=...)");
    };
    match name {
        "EX_SANDBOX_TOO_OLD" => Ok(EX_SANDBOX_TOO_OLD),
        other => bail!("unknown hard_exit code {other}"),
    }
}

fn unquote(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string()
}

fn control_id(row: &Row) -> Option<String> {
    let on_missing = row.on_missing.as_deref().unwrap_or("");
    if let Some(rest) = on_missing.strip_prefix("activate_control(") {
        if let Some(name) = rest.strip_suffix(')') {
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    if row.enforced_by.starts_with("seccomp(connect") {
        return Some("seccomp_unix_path".to_string());
    }
    if row.enforced_by.starts_with("seccomp(socket") {
        return Some("seccomp_udp".to_string());
    }
    if row.enforced_by.starts_with("single_thread") {
        return Some("single_threaded_model".to_string());
    }
    if row.enforced_by.starts_with("append_verifier") {
        return Some("append_verifier".to_string());
    }
    None
}

fn required_met(row: &Row, abi: u32) -> bool {
    match row.abi {
        AbiReq::Number(need) => abi >= need,
        AbiReq::NotApplicable => false,
    }
}

/// Decides the lane from the registry. This function does not call the kernel.
pub(crate) fn plan(probe: Result<u32, ProbeError>) -> Result<Plan> {
    let file = load()?;
    if file.abi_controls.is_empty() {
        bail!("abi_controls.yaml has no rows");
    }
    match probe {
        Err(ProbeError::NotBuilt) => Ok(hard_exit(
            Lane::Deny,
            EX_SANDBOX_UNAVAILABLE,
            ENOSYS_DIAGNOSTIC,
            None,
            &file.abi_controls,
        )),
        Err(ProbeError::NotEnabled) => Ok(hard_exit(
            Lane::Deny,
            EX_SANDBOX_TOO_OLD,
            "landlock: EOPNOTSUPP: Landlock is disabled; refusing to run unprotected",
            None,
            &file.abi_controls,
        )),
        Err(ProbeError::Other(err)) => Ok(hard_exit(
            Lane::Deny,
            EX_SANDBOX_MISCONFIGURED,
            &format!(
                "landlock: policy misconfigured: ABI probe errno {err}; refusing to run unprotected"
            ),
            None,
            &file.abi_controls,
        )),
        Ok(abi) => plan_abi(abi, &file.abi_controls),
    }
}

fn hard_exit(lane: Lane, code: i32, diagnostic: &str, abi: Option<u32>, rows: &[Row]) -> Plan {
    Plan {
        lane,
        exit_code: Some(code),
        diagnostic: diagnostic.to_string(),
        controls: Vec::new(),
        optional_gap: false,
        evidence: rows
            .iter()
            .map(|row| FeatureEvidence {
                feature: row.feature.clone(),
                result: "hard_exit".to_string(),
            })
            .collect(),
        abi,
    }
}

fn plan_abi(abi: u32, rows: &[Row]) -> Result<Plan> {
    let mut missing_required = Vec::new();
    let mut exit_code = None;
    for row in rows {
        if row.status == RowStatus::Required && !required_met(row, abi) {
            let clause = row.on_missing.as_deref().unwrap_or("");
            let code = hard_exit_code(clause)?;
            if let Some(prev) = exit_code {
                if prev != code {
                    bail!("required rows name different hard_exit codes");
                }
            }
            exit_code = Some(code);
            missing_required.push(row.feature.clone());
        }
    }
    if let Some(code) = exit_code {
        let plan = hard_exit(
            Lane::Deny,
            code,
            &format!(
                "{TOO_OLD_DIAGNOSTIC} (missing {})",
                missing_required.join(", ")
            ),
            Some(abi),
            rows,
        );
        return Ok(plan);
    }

    let mut controls = Vec::new();
    let mut optional_gap = false;
    let mut evidence = Vec::new();
    for row in rows {
        if row.enforced_by == "landlock" {
            evidence.push(FeatureEvidence {
                feature: row.feature.clone(),
                result: "landlock".to_string(),
            });
            continue;
        }
        let gap = match row.abi {
            AbiReq::Number(need) => abi < need,
            AbiReq::NotApplicable => true,
        };
        if gap && matches!(row.abi, AbiReq::Number(_)) {
            optional_gap = true;
        }
        let id = control_id(row).with_context(|| format!("no control id for {}", row.feature))?;
        if !controls.contains(&id) {
            controls.push(id.clone());
        }
        evidence.push(FeatureEvidence {
            feature: row.feature.clone(),
            result: id,
        });
    }
    let lane = if optional_gap {
        Lane::Degrade
    } else {
        Lane::Enforce
    };
    Ok(Plan {
        lane,
        exit_code: None,
        diagnostic: String::new(),
        controls,
        optional_gap,
        evidence,
        abi: Some(abi),
    })
}

/// Prints `feature:` evidence lines.
pub(crate) fn write_evidence(plan: &Plan, out: &mut dyn std::io::Write) -> Result<()> {
    for row in &plan.evidence {
        writeln!(out, "feature: {} result={}", row.feature, row.result)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_rows_match_the_yaml_contract() {
        let file = load().unwrap();
        let names: Vec<_> = file
            .abi_controls
            .iter()
            .map(|r| r.feature.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "MAKE_DIR_DENY",
                "SIGNAL_SCOPE",
                "ABSTRACT_UNIX_SCOPE",
                "TSYNC_ALL_THREADS",
                "PATHNAME_UNIX_SOCKETS",
                "UDP_BIND_CONNECT",
                "FCNTL_O_APPEND_IMMUTABLE",
                "SIGNAL_USER_NOTIF",
                "FCNTL_OWNER_ASYNC_DENY",
                "SIGNALFD_COOPERATIVE",
                "PIDFD_RECEIVER_IDENTITY",
                "HEARTBEAT_OOB",
                "BROKER_TAMPER_DENY",
                "USER_NOTIF_LISTENER_CLOSED",
                "USER_NOTIF_STATE_CLOSED",
                "SIGIO_GROUP_ARM_DENY",
                "ARG_TRUNCATION_DENY",
            ]
        );
        let signal = file
            .abi_controls
            .iter()
            .find(|r| r.feature == "SIGNAL_SCOPE")
            .unwrap();
        assert_eq!(
            signal.on_missing.as_deref(),
            Some("hard_exit(code=EX_SANDBOX_TOO_OLD)")
        );
        let mkdir = file
            .abi_controls
            .iter()
            .find(|r| r.feature == "MAKE_DIR_DENY")
            .unwrap();
        assert_eq!(
            mkdir.on_missing.as_deref(),
            Some("hard_exit(code=EX_SANDBOX_TOO_OLD)")
        );
        let udp = file
            .abi_controls
            .iter()
            .find(|r| r.feature == "UDP_BIND_CONNECT")
            .unwrap();
        assert_eq!(
            udp.control_test.as_deref(),
            Some("assert_socket_dgram_EPERM")
        );
        let append = file
            .abi_controls
            .iter()
            .find(|r| r.feature == "FCNTL_O_APPEND_IMMUTABLE")
            .unwrap();
        assert_eq!(append.abi, AbiReq::NotApplicable);
        assert_eq!(
            append.control_test.as_deref(),
            Some("assert_rewrite_attempt_detected")
        );
    }

    #[test]
    fn enosys_is_the_deny_lane_and_names_the_diagnostic() {
        let plan = plan(Err(ProbeError::NotBuilt)).unwrap();
        assert_eq!(plan.lane, Lane::Deny);
        assert_eq!(plan.exit_code, Some(EX_SANDBOX_UNAVAILABLE));
        assert_eq!(plan.diagnostic, ENOSYS_DIAGNOSTIC);
        assert!(plan.controls.is_empty());
        assert!(plan.evidence.iter().all(|e| e.result == "hard_exit"));
    }

    #[test]
    fn abi_below_six_hard_exits_and_names_the_signal_scope() {
        let plan = plan(Ok(5)).unwrap();
        assert_eq!(plan.exit_code, Some(EX_SANDBOX_TOO_OLD));
        assert!(
            plan.diagnostic.contains("kernel too old for signal scope"),
            "{}",
            plan.diagnostic
        );
        assert!(plan.diagnostic.contains("SIGNAL_SCOPE"));
        assert!(plan.diagnostic.contains("ABSTRACT_UNIX_SCOPE"));
        assert!(!plan.diagnostic.contains("MAKE_DIR_DENY"));
        assert!(plan.controls.is_empty());
    }

    #[test]
    fn abi_below_one_names_make_dir_and_uses_the_row_exit() {
        let plan = plan(Ok(0)).unwrap();
        assert_eq!(plan.exit_code, Some(EX_SANDBOX_TOO_OLD));
        assert!(
            plan.diagnostic.contains("MAKE_DIR_DENY"),
            "{}",
            plan.diagnostic
        );
        assert!(plan.controls.is_empty());
    }

    #[test]
    fn required_row_without_on_missing_does_not_load() {
        let text = "\
abi_controls:
  - feature: MAKE_DIR_DENY
    abi: 1
    status: required
    enforced_by: landlock
";
        let err = parse_registry(text).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("MAKE_DIR_DENY"), "{msg}");
        assert!(msg.contains("hard_exit"), "{msg}");
    }

    #[test]
    fn abi_six_is_degrade_and_activates_every_compensating_control() {
        let plan = plan(Ok(6)).unwrap();
        assert_eq!(plan.exit_code, None);
        assert_eq!(plan.lane, Lane::Degrade);
        assert!(plan.optional_gap);
        assert_eq!(
            plan.controls,
            [
                "single_threaded_model",
                "seccomp_unix_path",
                "seccomp_udp",
                "append_verifier",
                "seccomp_user_notif",
                "seccomp_fcntl_owner",
                "signalfd_receiver",
                "pidfd_identity",
                "heartbeat_pipe",
                "seccomp_broker_tamper",
                "seccomp_listener_enosys",
                "seccomp_notif_state",
                "seccomp_sigio_group",
                "seccomp_arg_truncation",
            ]
        );
        assert!(
            plan.evidence
                .iter()
                .any(|e| e.feature == "MAKE_DIR_DENY" && e.result == "landlock")
        );
        assert!(
            plan.evidence
                .iter()
                .any(|e| e.feature == "UDP_BIND_CONNECT" && e.result == "seccomp_udp")
        );
    }

    #[test]
    fn abi_ten_is_enforce_and_does_not_drop_the_seccomp_controls() {
        let plan = plan(Ok(10)).unwrap();
        assert_eq!(plan.lane, Lane::Enforce);
        assert!(!plan.optional_gap);
        assert!(plan.exit_code.is_none());
        assert!(plan.controls.iter().any(|c| c == "seccomp_udp"));
        assert!(plan.controls.iter().any(|c| c == "seccomp_unix_path"));
        assert!(plan.controls.iter().any(|c| c == "single_threaded_model"));
        assert!(plan.controls.iter().any(|c| c == "append_verifier"));
    }
}
