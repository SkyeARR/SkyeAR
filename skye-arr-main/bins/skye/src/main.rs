mod adapter_registry;
mod app;
mod bootstrap;
mod integration_manager;
mod memory;
mod runner;

use std::collections::HashMap;
use std::sync::Arc;

fn main() {
    let mut args = std::env::args().skip(1);
    let code = match args.next().as_deref() {
        None => match compose() {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("[skye] {message}");
                2
            }
        },
        Some("--dry-run") => runner_exit(domain_capital::ExecutionMode::DryRun),
        Some("--live") => runner_exit(domain_capital::ExecutionMode::Live),
        Some("--confine-self-test") => confine_exit(&mut args),
        Some(other) => {
            eprintln!("[skye] unknown command {other}");
            2
        }
    };
    std::process::exit(code);
}

fn compose() -> Result<(), String> {
    name_adapters();
    pass_adapters(&integration_manager::ServiceRegistry::new());
    memory::boot()
}

fn pass_adapters(services: &integration_manager::ServiceRegistry) {
    let _ = services.len();
}

fn wire(
    app_parts: Option<(
        Arc<dyn app::Journal>,
        HashMap<String, Arc<dyn app::AdapterFactory>>,
    )>,
    registry_parts: Option<(
        Arc<dyn adapter_registry::Journal>,
        adapter_registry::RegistryPolicy,
    )>,
    adapters: Vec<(String, Arc<dyn adapter_registry::ManagedAdapter>)>,
) -> Option<()> {
    let (journal, factories) = app_parts?;
    let app = app::App::new(journal, factories).ok()?;
    let (registry_journal, policy) = registry_parts?;
    let registry = adapter_registry::AdapterRegistry::new(registry_journal, policy).ok()?;
    registry.boot(adapters).ok()?;
    app.create_all_adapters().ok()?;
    let _ = bootstrap::BOOTSTRAP_VERSION;
    Some(())
}

fn name_adapters() {
    let _ = (
        chain_adapters::Bitcoinchainadapter::SCHEMA_VERSION,
        chain_adapters::ChainExecutionAdapter::SCHEMA_VERSION,
        chain_adapters::EthChainAdapter::VERSION,
        chain_adapters::priority_lane_strategy_v2::VERSION,
        adapter_ethereum::Etherumadapter::SCHEMA_VERSION,
        adapter_solana::SolanaChainAdapter::SCHEMA_VERSION,
        adapter_solana::SolanaShredAdapter::VERSION,
        adapter_utxo::utxo_rpc_adapter::VERSION,
        adapter_rpc::rpc_selector::VERSION,
        adapter_rpc::high_quality_chain_connection::VERSION,
        std::any::type_name::<adapter_jsonrpc::HttpJsonRpc>(),
        std::any::type_name::<adapter_model::mind_adapter::AdapterConfig>(),
        adapter_observe::core_mcp_adapter::VERSION,
        adapter_observe::redteam_mcp_adapter::VERSION,
        adapter_integrity::crypto::ALGO_ID,
    );
}

fn runner_exit(mode: domain_capital::ExecutionMode) -> i32 {
    if mode == domain_capital::ExecutionMode::Live
        && std::env::var("SKYE_LIVE_CONFIRM").ok().as_deref() != Some("yes")
    {
        eprintln!("[skye] live mode requires SKYE_LIVE_CONFIRM=yes");
        return 2;
    }
    let passphrase = match std::env::var("SKYE_SIGNER_PASSPHRASE") {
        Ok(value) if value.len() >= 8 => value,
        _ => {
            eprintln!("[skye] SKYE_SIGNER_PASSPHRASE is required");
            return 2;
        }
    };
    let key_dir = match env_path("SKYE_KEY_DIR") {
        Some(path) => path,
        None => {
            eprintln!("[skye] SKYE_KEY_DIR is required");
            return 2;
        }
    };
    let read_dir = env_path("SKYE_READ_ROOT").unwrap_or_else(|| key_dir.clone());
    let journal = match env_path("SKYE_JOURNAL_DIR") {
        Some(path) => path,
        None => {
            eprintln!("[skye] SKYE_JOURNAL_DIR is required");
            return 2;
        }
    };
    if std::fs::create_dir_all(&journal).is_err() || std::fs::create_dir_all(&key_dir).is_err() {
        eprintln!("[skye] could not create the key or journal directory");
        return 2;
    }
    let payload = if mode == domain_capital::ExecutionMode::Live {
        match std::env::var("SKYE_RAW_TX_HEX") {
            Ok(value) => value.into_bytes(),
            Err(_) => {
                eprintln!("[skye] live mode requires SKYE_RAW_TX_HEX");
                return 2;
            }
        }
    } else {
        Vec::new()
    };
    if mode == domain_capital::ExecutionMode::Live && std::env::var("SKYE_RPC_URL").is_err() {
        eprintln!("[skye] live mode requires SKYE_RPC_URL");
        return 2;
    }
    let signer = match adapter_signer::SoftwareSigner::open(&key_dir, &passphrase) {
        Ok(signer) => signer,
        Err(_) => match adapter_signer::SoftwareSigner::generate(&key_dir, &passphrase) {
            Ok(signer) => signer,
            Err(err) => {
                eprintln!("[skye] signer refused: {err:?}");
                return 2;
            }
        },
    };
    let ports = connect_ports(mode);
    let confined = adapter_integrity::trading_sandbox::confine_trading(
        &adapter_integrity::trading_sandbox::TradingPaths {
            read_dir: &read_dir,
            journal_dir: &journal,
            connect_ports: &ports,
        },
    );
    if let Err(err) = confined {
        eprintln!("[skye] {}", err.diagnostic);
        return err.code;
    }
    let price = runner::eth_fixture();
    let mut broadcast = |bytes: &[u8]| match mode {
        domain_capital::ExecutionMode::DryRun => Err("dry-run does not broadcast".into()),
        domain_capital::ExecutionMode::Live => live_send(bytes),
    };
    match runner::run_desk(mode, signer, &price, &payload, true, &mut broadcast) {
        Ok(outcome) => {
            println!(
                "mode={:?} sent_attempts={} price_atomic={} key_id={}",
                mode, outcome.sent_attempts, outcome.price_atomic, outcome.key_id
            );
            0
        }
        Err(err) => {
            eprintln!("[skye] {err}");
            2
        }
    }
}

fn live_send(bytes: &[u8]) -> Result<(), String> {
    let url = std::env::var("SKYE_RPC_URL").map_err(|_| "SKYE_RPC_URL is required".to_owned())?;
    let text = std::str::from_utf8(bytes).map_err(|_| "payload is not utf-8".to_owned())?;
    let rpc = adapter_jsonrpc::HttpJsonRpc::connect(&url).map_err(|err| format!("{err:?}"))?;
    let hash = rpc
        .send_raw_transaction(text)
        .map_err(|err| format!("{err:?}"))?;
    println!("broadcast {hash}");
    Ok(())
}

fn connect_ports(mode: domain_capital::ExecutionMode) -> Vec<u16> {
    if mode != domain_capital::ExecutionMode::Live {
        return Vec::new();
    }
    let mut ports = Vec::new();
    if let Ok(url) = std::env::var("SKYE_RPC_URL") {
        if let Some((_, port_text)) = url.rsplit_once(':') {
            if let Ok(port) = port_text.parse::<u16>() {
                if port != 0 {
                    ports.push(port);
                }
            }
        }
    }
    if let Ok(list) = std::env::var("SKYE_CONNECT_PORTS") {
        for part in list.split(',') {
            if let Ok(port) = part.trim().parse::<u16>() {
                if port != 0 && !ports.contains(&port) {
                    ports.push(port);
                }
            }
        }
    }
    if ports.is_empty() {
        ports.push(443);
    }
    ports
}

fn env_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::var(name).ok().map(std::path::PathBuf::from)
}

fn confine_exit(args: &mut impl Iterator<Item = String>) -> i32 {
    let Some(read) = args.next() else {
        eprintln!("[skye] confine-self-test needs a read dir and a journal dir");
        return 2;
    };
    let Some(journal) = args.next() else {
        eprintln!("[skye] confine-self-test needs a journal dir");
        return 2;
    };
    let read = std::path::PathBuf::from(read);
    let journal = std::path::PathBuf::from(journal);
    match adapter_integrity::trading_sandbox::confine_trading(
        &adapter_integrity::trading_sandbox::TradingPaths {
            read_dir: &read,
            journal_dir: &journal,
            connect_ports: &[],
        },
    ) {
        Ok(()) => match std::fs::write(journal.join("confined.txt"), b"confined\n") {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("[skye] journal write failed after confine: {err}");
                adapter_integrity::EX_SANDBOX_MISCONFIGURED
            }
        },
        Err(err) => {
            eprintln!("[skye] {}", err.diagnostic);
            err.code
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn memory_boot_runs_the_pipeline() {
        assert!(crate::memory::boot().is_ok());
    }

    #[test]
    fn an_empty_composition_still_refuses() {
        assert!(super::wire(None, None, Vec::new()).is_none());
    }
}
