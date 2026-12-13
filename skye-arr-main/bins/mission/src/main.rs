//! Mission process. --dry-run verifies a dual-signed manifest, journals, and returns. Any other mode is a configuration error.
//!
//! Posture: Any invocation that is not dry-run with a manifest and a public key exits 2 before a sandbox or a chain client.
#![forbid(unsafe_code)]

mod dry_run;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use domain_mission::{ExitDisposition, MissionRequest};
use dry_run::DryRunConfig;

fn main() {
    let signaled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&signaled);
    let _ = ctrlc::set_handler(move || {
        flag.store(true, Ordering::SeqCst);
    });
    let code = match parse_request() {
        Err(code) => code,
        Ok(config) => {
            if signaled.load(Ordering::SeqCst) {
                ExitDisposition::RuntimeCrash as i32
            } else {
                dry_run::run(config)
            }
        }
    };
    std::process::exit(code);
}

fn parse_request() -> Result<DryRunConfig, i32> {
    let mut positionals = Vec::new();
    let mut dry_run = false;
    let mut manifest_path = None;
    let mut public_key_path = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--manifest" => {
                manifest_path = Some(args.next().ok_or(ExitDisposition::ConfigurationError as i32)?);
            }
            "--public-key" => {
                public_key_path = Some(args.next().ok_or(ExitDisposition::ConfigurationError as i32)?);
            }
            other if other.starts_with('-') => return Err(ExitDisposition::ConfigurationError as i32),
            other => positionals.push(other.to_owned()),
        }
    }
    let mission_id = positionals.first().cloned().ok_or(ExitDisposition::ConfigurationError as i32)?;
    let objective = positionals.get(1).cloned().ok_or(ExitDisposition::ConfigurationError as i32)?;
    let environment = positionals.get(2).cloned().unwrap_or_else(|| "operator".into());
    let executor_provider_id = positionals.get(3).cloned().unwrap_or_default();
    let observer_provider_id = positionals.get(4).cloned().unwrap_or_default();
    let operator_lock = std::env::var("SKYE_OPERATOR_LOCK").ok().filter(|value| !value.trim().is_empty());
    Ok(DryRunConfig {
        request: MissionRequest {
            mission_id,
            objective,
            environment,
            executor_provider_id,
            observer_provider_id,
            maximum_turns: None,
            dry_run,
        },
        manifest_path,
        public_key_path,
        operator_lock,
    })
}
