//! Desk process. It boots in-memory Solana, Bitcoin, and Ethereum factories, runs one safety-pipeline pass, and refuses broadcast and execute on those adapters.
mod adapter_registry;
mod app;
mod bootstrap;
mod integration_manager;
mod memory;

use std::collections::HashMap;
use std::sync::Arc;

fn main() {
    let code = match compose() {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("[skye] {message}");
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
        std::any::type_name::<adapter_model::mind_adapter::AdapterConfig>(),
        adapter_observe::core_mcp_adapter::VERSION,
        adapter_observe::redteam_mcp_adapter::VERSION,
        adapter_integrity::crypto::ALGO_ID,
    );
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
