#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn main() {
    let signaled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&signaled);
    let _ = ctrlc::set_handler(move || {
        flag.store(true, Ordering::SeqCst);
    });
    let code = match parse_request() {
        Err(code) => code,
        Ok(request) => {
            if signaled.load(Ordering::SeqCst) {
                domain_mission::ExitDisposition::RuntimeCrash as i32
            } else {
                dispatch(request, None, None)
            }
        }
    };
    std::process::exit(code);
}

fn parse_request() -> Result<domain_mission::MissionRequest, i32> {
    let mut args = std::env::args().skip(1);
    let mission_id = args.next().ok_or(domain_mission::ExitDisposition::ConfigurationError as i32)?;
    let objective = args.next().ok_or(domain_mission::ExitDisposition::ConfigurationError as i32)?;
    let environment = args.next().unwrap_or_else(|| "operator".into());
    let executor_provider_id = args.next().unwrap_or_default();
    let observer_provider_id = args.next().unwrap_or_default();
    let dry_run = args.any(|arg| arg == "--dry-run");
    Ok(domain_mission::MissionRequest {
        mission_id,
        objective,
        environment,
        executor_provider_id,
        observer_provider_id,
        maximum_turns: None,
        dry_run,
    })
}

fn dispatch(
    request: domain_mission::MissionRequest,
    runner: Option<&domain_mission::MissionRunner>,
    manifest: Option<domain_mission::IntegrityManifest>,
) -> i32 {
    match (runner, manifest) {
        (Some(runner), Some(manifest)) => process_exit(runner, request, manifest),
        _ => domain_mission::ExitDisposition::ConfigurationError as i32,
    }
}

fn process_exit(
    runner: &domain_mission::MissionRunner,
    request: domain_mission::MissionRequest,
    manifest: domain_mission::IntegrityManifest,
) -> i32 {
    match runner.run(request, manifest) {
        Ok(report) => report.disposition as i32,
        Err(error) => error.disposition() as i32,
    }
}
