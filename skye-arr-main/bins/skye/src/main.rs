//! Desk process. It boots in-memory Solana, Bitcoin, and Ethereum factories, runs one safety-pipeline pass, and refuses broadcast and execute on those adapters.
//!
//! Posture: compose calls lineage then memory::boot and exits. lineage runs the historical bootstrap and the named intelligence once. wire(None) still returns None. Nothing in this function stays up or broadcasts.
mod adapter_registry;
mod app;
mod bootstrap;
mod integration_manager;
mod memory;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    legacy()
}

/// Calls the historical intelligence that `name_adapters` only named.
///
/// No new module. Consciousness is `CoreMcpAdapter::assess_signal`. The
/// emotion engine records a flat outcome and does not size an order. The
/// backtest is one `SelfEvolutionLoop::run_cycle` (not `start`) that must
/// not apply a parameter. Red team runs with `dry_run = true` only.
/// Welford and the state-space worker are the math. None of this sends.
fn legacy() -> Result<(), String> {
    let mut welford = domain_foundation::WelfordAccumulator::new();
    welford.push(1.0).map_err(|error| error.to_string())?;
    welford.push(3.0).map_err(|error| error.to_string())?;
    if welford.count() != 2 || (welford.mean() - 2.0).abs() > 1e-9 || !welford.variance().is_finite() {
        return Err("welford mean is not the two-sample mean".into());
    }

    let model = domain_foundation::Model {
        a: domain_foundation::Matrix::identity(1),
        b: domain_foundation::Matrix::new(1, 1, vec![0.0]).map_err(|error| error.to_string())?,
        c: domain_foundation::Matrix::new(1, 1, vec![1.0]).map_err(|error| error.to_string())?,
        d: domain_foundation::Matrix::new(1, 1, vec![0.0]).map_err(|error| error.to_string())?,
        q: domain_foundation::Matrix::new(1, 1, vec![0.01]).map_err(|error| error.to_string())?,
        r: domain_foundation::Matrix::new(1, 1, vec![0.01]).map_err(|error| error.to_string())?,
    };
    let worker = domain_foundation::StateSpaceWorker::new(
        model,
        domain_foundation::FilterState {
            estimate: vec![0.0],
            covariance: domain_foundation::Matrix::identity(1),
        },
        domain_foundation::WorkerPolicy::default(),
    )
    .map_err(|error| error.to_string())?;
    let tick = worker
        .process_tick(&domain_foundation::TickInput {
            tick_id: 1,
            control: vec![0.0],
            observation: vec![0.1],
            wall_ms: 1,
        })
        .map_err(|error| error.to_string())?;
    if !tick.innovation_norm.is_finite() {
        return Err("state-space innovation was not finite".into());
    }
    worker.flush().map_err(|error| error.to_string())?;

    let core_dep = Arc::new(CoreRefusing);
    if adapter_observe::core_mcp_adapter::Dependency::invoke(
        core_dep.as_ref(),
        "send",
        adapter_observe::core_mcp_adapter::Value::Null,
        Duration::from_secs(1),
    )
    .is_ok()
    {
        return Err("core dependency accepted a send".into());
    }
    let mut core_deps = HashMap::new();
    for name in adapter_observe::core_mcp_adapter::CoreMcpAdapter::REQUIRED_DEPS {
        core_deps.insert((*name).to_owned(), core_dep.clone() as Arc<dyn adapter_observe::core_mcp_adapter::Dependency>);
    }
    let core = adapter_observe::CoreMcpAdapter::new(Arc::new(CoreJournal { events: Mutex::new(Vec::new()) }))
        .map_err(|error| error.0)?;
    core.wire(core_deps).map_err(|error| error.0)?;
    let assessed = core.assess_signal(
        adapter_observe::core_mcp_adapter::Value::Text("memory".into()),
        None,
    );
    let conscious = core.get_consciousness_status(None);
    let health = core.get_system_health(None);
    if !assessed.ok || !conscious.ok || !health.ok || !core.get_skye_status().wired {
        return Err("core mcp did not assess consciousness in memory".into());
    }

    let red_dep = Arc::new(RedRefusing);
    if adapter_observe::redteam_mcp_adapter::Dependency::invoke(
        red_dep.as_ref(),
        "broadcast",
        adapter_observe::redteam_mcp_adapter::Value::Null,
        Duration::from_secs(1),
    )
    .is_ok()
    {
        return Err("red-team dependency accepted a broadcast".into());
    }
    let mut red_deps = HashMap::new();
    for name in adapter_observe::redteam_mcp_adapter::RedteamMcpAdapter::REQUIRED_DEPS {
        red_deps.insert((*name).to_owned(), red_dep.clone() as Arc<dyn adapter_observe::redteam_mcp_adapter::Dependency>);
    }
    let red_grant = "memory-redteam-grant-not-a-live-key!";
    let red = adapter_observe::RedteamMcpAdapter::new(
        Arc::new(RedJournal { events: Mutex::new(Vec::new()) }),
        red_grant,
    )
        .map_err(|error| error.0)?;
    red.wire(red_deps).map_err(|error| error.0)?;
    red.enable_simulation(red_grant).map_err(|error| error.0)?;
    let shadow = red.submit_shadow_signal(
        None,
        adapter_observe::redteam_mcp_adapter::Value::Text("memory".into()),
        true,
        None,
    );
    let evidence = red.query_consciousness_evidence("mcp_redteam_init", 4, None);
    if !shadow.ok || !evidence.ok || !red.get_skye_status().simulation_active {
        return Err("red team did not stay in dry-run simulation".into());
    }
    red.disable_simulation();
    if red.simulation_status().active {
        return Err("red-team simulation stayed on".into());
    }

    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1);
    let ran = Arc::new(AtomicBool::new(false));
    let applied = Arc::new(AtomicBool::new(false));
    let loop_ = domain_advisory::SelfEvolutionLoop::new(
        Arc::new(RefuseProposal),
        Arc::new(FlatBacktest { ran: Arc::clone(&ran) }),
        Arc::new(TenTrades { now }),
        Arc::new(FrozenConfig { applied: Arc::clone(&applied) }),
        domain_advisory::EvolutionConfig::default(),
    )
    .map_err(|error| error.to_string())?;
    let disposition = loop_.run_cycle().map_err(|error| error.to_string())?;
    let refused = !matches!(disposition, domain_advisory::CycleDisposition::ProposalUnavailable)
        || !ran.load(Ordering::Acquire)
        || applied.load(Ordering::Acquire)
        || loop_.status().total_applied != 0;
    if refused {
        return Err("backtest applied a parameter or never ran".into());
    }

    let emotion = domain_advisory::EmotionEngine::new(
        Arc::new(EmotionMemory),
        Arc::new(EmotionQuiet),
        domain_advisory::EmotionConfig::default(),
    )
    .map_err(|error| error.to_string())?;
    let state = emotion.update(0).map_err(|error| error.to_string())?;
    if state != domain_advisory::EmotionState::Neutral {
        return Err("a flat outcome moved the emotion state".into());
    }
    emotion.flush().map_err(|error| error.to_string())?;
    Ok(())
}

struct CoreRefusing;
impl adapter_observe::core_mcp_adapter::Dependency for CoreRefusing {
    fn invoke(
        &self,
        method: &str,
        _input: adapter_observe::core_mcp_adapter::Value,
        _timeout: Duration,
    ) -> Result<adapter_observe::core_mcp_adapter::Value, adapter_observe::core_mcp_adapter::AdapterError> {
        let folded = method.to_ascii_lowercase();
        if folded.contains("send") || folded.contains("execute") || folded.contains("broadcast") {
            return Err(adapter_observe::core_mcp_adapter::AdapterError("refused broadcast".into()));
        }
        Ok(adapter_observe::core_mcp_adapter::Value::Object(BTreeMap::from([
            ("refusedBroadcast".into(), adapter_observe::core_mcp_adapter::Value::Bool(true)),
            ("method".into(), adapter_observe::core_mcp_adapter::Value::Text(method.to_owned())),
        ])))
    }
    fn status(&self) -> adapter_observe::core_mcp_adapter::Value {
        adapter_observe::core_mcp_adapter::Value::Text("memory".into())
    }
}

struct CoreJournal {
    events: Mutex<Vec<adapter_observe::core_mcp_adapter::Evidence>>,
}
impl adapter_observe::core_mcp_adapter::EvidenceJournal for CoreJournal {
    fn log(&self, event: &adapter_observe::core_mcp_adapter::Evidence) -> Result<(), adapter_observe::core_mcp_adapter::AdapterError> {
        self.events.lock().map_err(|_| adapter_observe::core_mcp_adapter::AdapterError("poison".into()))?.push(event.clone());
        Ok(())
    }
    fn recent_by_type(&self, kind: &str, limit: usize) -> Result<Vec<adapter_observe::core_mcp_adapter::Value>, adapter_observe::core_mcp_adapter::AdapterError> {
        let events = self.events.lock().map_err(|_| adapter_observe::core_mcp_adapter::AdapterError("poison".into()))?;
        Ok(events.iter().filter(|event| event.kind == kind).take(limit).map(|event| {
            adapter_observe::core_mcp_adapter::Value::Text(event.kind.clone())
        }).collect())
    }
}

struct RedRefusing;
impl adapter_observe::redteam_mcp_adapter::Dependency for RedRefusing {
    fn invoke(
        &self,
        method: &str,
        _input: adapter_observe::redteam_mcp_adapter::Value,
        _timeout: Duration,
    ) -> Result<adapter_observe::redteam_mcp_adapter::Value, adapter_observe::redteam_mcp_adapter::RedteamError> {
        let folded = method.to_ascii_lowercase();
        if folded.contains("send") || folded.contains("execute") || folded.contains("broadcast") {
            return Err(adapter_observe::redteam_mcp_adapter::RedteamError("refused broadcast".into()));
        }
        Ok(adapter_observe::redteam_mcp_adapter::Value::Object(BTreeMap::from([
            ("dryRun".into(), adapter_observe::redteam_mcp_adapter::Value::Bool(true)),
            ("method".into(), adapter_observe::redteam_mcp_adapter::Value::Text(method.to_owned())),
        ])))
    }
    fn status(&self) -> adapter_observe::redteam_mcp_adapter::Value {
        adapter_observe::redteam_mcp_adapter::Value::Text("simulation".into())
    }
}

struct RedJournal {
    events: Mutex<Vec<adapter_observe::redteam_mcp_adapter::Evidence>>,
}
impl adapter_observe::redteam_mcp_adapter::EvidenceJournal for RedJournal {
    fn log(&self, event: &adapter_observe::redteam_mcp_adapter::Evidence) -> Result<(), adapter_observe::redteam_mcp_adapter::RedteamError> {
        self.events.lock().map_err(|_| adapter_observe::redteam_mcp_adapter::RedteamError("poison".into()))?.push(event.clone());
        Ok(())
    }
    fn recent_by_type(&self, kind: &str, limit: usize) -> Result<Vec<adapter_observe::redteam_mcp_adapter::Value>, adapter_observe::redteam_mcp_adapter::RedteamError> {
        let events = self.events.lock().map_err(|_| adapter_observe::redteam_mcp_adapter::RedteamError("poison".into()))?;
        Ok(events.iter().filter(|event| event.kind == kind).take(limit).map(|event| {
            adapter_observe::redteam_mcp_adapter::Value::Text(event.kind.clone())
        }).collect())
    }
}

struct RefuseProposal;
impl domain_advisory::ProposalAgent for RefuseProposal {
    fn propose(&self, _request: domain_advisory::ProposalRequest, _timeout: Duration) -> Result<String, domain_advisory::EvolutionError> {
        Err(domain_advisory::EvolutionError::new(
            domain_advisory::selfelvloop::ErrorKind::Proposal,
            "no proposal without a capacity edge",
            false,
        ))
    }
}

struct FlatBacktest {
    ran: Arc<AtomicBool>,
}
impl domain_advisory::BacktestHarness for FlatBacktest {
    fn run(&self, _request: domain_advisory::BacktestRequest, _timeout: Duration) -> Result<domain_advisory::BacktestResult, domain_advisory::EvolutionError> {
        self.ran.store(true, Ordering::Release);
        Ok(domain_advisory::BacktestResult { sharpe_ratio: 0.0 })
    }
}

struct TenTrades {
    now: u64,
}
impl domain_advisory::TradeJournal for TenTrades {
    fn recent_trade_outcomes(&self, limit: usize, _timeout: Duration) -> Result<Vec<domain_advisory::TradeOutcome>, domain_advisory::EvolutionError> {
        Ok((0..limit.min(10)).map(|_| domain_advisory::TradeOutcome {
            timestamp_ms: self.now,
            won: false,
            pnl: 0.0,
        }).collect())
    }
    fn log(&self, _event: &domain_advisory::EvolutionEvent, _timeout: Duration) -> Result<(), domain_advisory::EvolutionError> {
        Ok(())
    }
}

struct FrozenConfig {
    applied: Arc<AtomicBool>,
}
impl domain_advisory::ConfigStore for FrozenConfig {
    fn parameter_policies(&self) -> Result<HashMap<String, domain_advisory::ParameterPolicy>, domain_advisory::EvolutionError> {
        Ok(HashMap::new())
    }
    fn current_value(&self, _key: &str) -> Result<f64, domain_advisory::EvolutionError> {
        Ok(0.0)
    }
    fn compare_and_set(&self, _key: &str, _expected: f64, _next: f64) -> Result<(), domain_advisory::EvolutionError> {
        self.applied.store(true, Ordering::Release);
        Err(domain_advisory::EvolutionError::new(
            domain_advisory::selfelvloop::ErrorKind::Conflict,
            "configuration is frozen",
            false,
        ))
    }
}

struct EmotionMemory;
impl domain_advisory::StateStore for EmotionMemory {
    fn load_primary_or_backup(&self, _timeout: Duration) -> Result<Option<domain_advisory::StoredEmotionState>, domain_advisory::EmotionError> {
        Ok(None)
    }
    fn save_atomic(&self, _state: &domain_advisory::StoredEmotionState, _timeout: Duration) -> Result<(), domain_advisory::EmotionError> {
        Ok(())
    }
}

struct EmotionQuiet;
impl domain_advisory::emotion_engine::Journal for EmotionQuiet {
    fn log(&self, _event: &domain_advisory::emotion_engine::JournalEvent, _timeout: Duration) -> Result<(), domain_advisory::EmotionError> {
        Ok(())
    }
    fn persist_emergency_atomic(&self, _events: &[domain_advisory::emotion_engine::JournalEvent], _timeout: Duration) -> Result<(), domain_advisory::EmotionError> {
        Ok(())
    }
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
