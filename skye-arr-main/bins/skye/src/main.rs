//! Desk process. It boots in-memory Solana, Bitcoin, and Ethereum factories, runs one safety-pipeline pass, and refuses broadcast and execute on those adapters.
mod adapter_registry;
mod app;
mod bootstrap;
mod integration_manager;
mod memory;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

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
    lineage()?;
    memory::boot()
}

/// Runs the historical bootstrap, adapter registry, and integration manager.
///
/// Those three files were the composition root and were not being called.
/// They stay in place. This function is the call. The hybrid check is a
/// self-test of Ed25519 + ML-DSA-65 through `CorePqVerifier`. It is not an
/// operator baseline and it does not authorize a send.
fn lineage() -> Result<(), String> {
    let bootstrap = bootstrap::Bootstrap::new(
        Arc::new(QuietBootJournal),
        Arc::new(NameFold),
        bootstrap::BootstrapPolicy::default(),
    )
    .map_err(|error| error.message)?;
    let wired = bootstrap
        .initialize_system("memory", vec![Arc::new(HybridModule)])
        .map_err(|error| error.message)?;
    if wired.len() != 1 || bootstrap.get_module("hybrid-pqc").is_none() {
        return Err("bootstrap did not keep the hybrid module".into());
    }

    let registry = adapter_registry::AdapterRegistry::new(
        Arc::new(QuietRegistryJournal),
        adapter_registry::RegistryPolicy {
            required_adapters: vec!["solana".into(), "bitcoin".into(), "ethereum".into()],
            ..adapter_registry::RegistryPolicy::default()
        },
    )
    .map_err(|error| error.0)?;
    registry
        .boot(vec![
            refusing("solana"),
            refusing("bitcoin"),
            refusing("ethereum"),
        ])
        .map_err(|error| error.0)?;
    if !registry.status().booted || registry.keys().len() != 3 {
        return Err("adapter registry did not boot the three memory chains".into());
    }

    let mut services = integration_manager::ServiceRegistry::new();
    services
        .register(
            "hybrid-pqc",
            Arc::new(bootstrap.get_skye_status()),
        )
        .map_err(|error| error.message)?;
    let manager = integration_manager::IntegrationManager::new(
        vec![Arc::new(HybridStep)],
        Arc::new(QuietIntegrationJournal),
        integration_manager::IntegrationPolicy::default(),
    )
    .map_err(|error| error.message)?;
    let report = manager.wire(&services).map_err(|error| error.message)?;
    if report.failed != 0 || report.skipped != 0 || report.wired != 1 {
        return Err(format!(
            "hybrid integration did not wire (wired {}, skipped {}, failed {})",
            report.wired, report.skipped, report.failed
        ));
    }
    Ok(())
}

fn refusing(name: &'static str) -> (String, Arc<dyn adapter_registry::ManagedAdapter>) {
    (name.to_owned(), Arc::new(RefusingChain { name }))
}

fn hybrid_self_check() -> Result<(), String> {
    let (public, private) = adapter_integrity::gen_keypair().map_err(|error| error.to_string())?;
    let mut message = adapter_integrity::DOMAIN_CTX.to_vec();
    message.extend_from_slice(b"\nskye-boot/v1\nsolana\nbitcoin\nethereum\n");
    let signature = adapter_integrity::sign_hybrid(&private, &message).map_err(|error| error.to_string())?;
    drop(private);
    let good = adapter_observe::CorePqVerifier::new(
        public.clone(),
        vec![adapter_integrity::HybridSeal { message: message.clone(), signature: signature.clone() }],
    );
    let report = good.check().map_err(|error| error.to_string())?;
    if report.verified != 1 || report.failed != 0 {
        return Err("hybrid boot seal did not verify".into());
    }
    message.push(b'x');
    let bad = adapter_observe::CorePqVerifier::new(
        public,
        vec![adapter_integrity::HybridSeal { message, signature }],
    );
    let bad_report = bad.check().map_err(|error| error.to_string())?;
    if bad_report.failed == 0 {
        return Err("a tampered hybrid seal was accepted".into());
    }
    Ok(())
}

struct HybridModule;

impl bootstrap::BootModule for HybridModule {
    fn name(&self) -> &str { "hybrid-pqc" }
    fn ready(&self, _timeout: Duration) -> Result<(), bootstrap::BootstrapError> {
        hybrid_self_check().map_err(|message| bootstrap::BootstrapError { message, context: BTreeMap::new() })
    }
    fn status(&self) -> bootstrap::ModuleStatus {
        bootstrap::ModuleStatus {
            name: "hybrid-pqc".into(),
            healthy: true,
            detail: "self-test, not an operator baseline".into(),
        }
    }
    fn flush(&self, _emergency: bool, _timeout: Duration) -> Result<(), bootstrap::BootstrapError> { Ok(()) }
}

struct NameFold;

impl bootstrap::WiringDigest for NameFold {
    fn leaf(&self, name: &str, mono_ms: u64) -> Result<String, bootstrap::BootstrapError> {
        Ok(format!("{name}:{mono_ms}"))
    }
    fn fold(&self, previous: Option<&str>, leaf: &str) -> Result<String, bootstrap::BootstrapError> {
        Ok(match previous {
            Some(previous) => format!("{previous}|{leaf}"),
            None => leaf.to_owned(),
        })
    }
}

struct QuietBootJournal;
impl bootstrap::Journal for QuietBootJournal {
    fn append(&self, _event: &bootstrap::JournalEvent, _timeout: Duration) -> Result<(), bootstrap::BootstrapError> { Ok(()) }
}

struct RefusingChain { name: &'static str }
impl adapter_registry::ManagedAdapter for RefusingChain {
    fn name(&self) -> &str { self.name }
    fn wait_ready(&self, _timeout: Duration) -> Result<(), adapter_registry::RegistryError> { Ok(()) }
    fn health(&self, _timeout: Duration) -> Result<adapter_registry::AdapterHealth, adapter_registry::RegistryError> {
        Ok(adapter_registry::AdapterHealth {
            name: self.name.into(),
            healthy: true,
            equity_atomic: 0,
            detail: "memory adapter refuses broadcast".into(),
        })
    }
    fn flush(&self, _timeout: Duration) -> Result<(), adapter_registry::RegistryError> { Ok(()) }
}

struct QuietRegistryJournal;
impl adapter_registry::Journal for QuietRegistryJournal {
    fn append(&self, _event: &adapter_registry::JournalEvent, _timeout: Duration) -> Result<(), adapter_registry::RegistryError> { Ok(()) }
}

struct HybridStep;
impl integration_manager::IntegrationStep for HybridStep {
    fn name(&self) -> &'static str { "hybrid-pqc" }
    fn dependencies(&self) -> &'static [&'static str] { &["hybrid-pqc"] }
    fn wire(&self, context: &integration_manager::IntegrationContext<'_>) -> Result<integration_manager::StepResult, integration_manager::IntegrationError> {
        if !context.services.contains("hybrid-pqc") {
            return Err(integration_manager::IntegrationError::new(
                integration_manager::ErrorKind::Dependency,
                "hybrid verifier was not registered",
                false,
            ));
        }
        Ok(integration_manager::StepResult::Wired {
            detail: "Ed25519+ML-DSA-65 self-test passed; not an operator baseline".into(),
        })
    }
}

struct QuietIntegrationJournal;
impl integration_manager::Journal for QuietIntegrationJournal {
    fn append(&self, _event: &integration_manager::JournalEvent, _timeout: Duration) -> Result<(), integration_manager::IntegrationError> { Ok(()) }
    fn persist_emergency_atomic(&self, _events: &[integration_manager::JournalEvent], _timeout: Duration) -> Result<(), integration_manager::IntegrationError> { Ok(()) }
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
        std::any::type_name::<adapter_observe::CorePqVerifier>(),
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
    fn lineage_runs_the_historical_wiring_and_the_hybrid_self_test() {
        assert!(crate::lineage().is_ok());
    }

    #[test]
    fn an_empty_composition_still_refuses() {
        assert!(super::wire(None, None, Vec::new()).is_none());
    }
}
