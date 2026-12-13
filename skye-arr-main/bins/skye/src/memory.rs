//! In-memory chain factories and the port-backed pipeline.
//!
//! These types do not open a socket. `send_transaction` and the boot adapter's
//! `execute` refuse. The only chain call that succeeds is
//! [`port_chain::ChainExecutor::execute_authorized`], and the safety pipeline
//! is the only producer of that plan.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use domain_safety::safety_pipeline::{
    execute, ChainExecutor, ExecutionJournal, ProposalSource, RiskEvaluator, SafetyAuthority,
};

use crate::app::{self, AdapterFactory, AdapterSet, AppError, ChainAdapter, JournalEvent, RpcProvider};

pub struct BootJournal;

impl app::Journal for BootJournal {
    fn append(&self, _event: &JournalEvent, _timeout: Duration) -> Result<(), AppError> {
        Ok(())
    }
}

struct MemoryRpc {
    chain: String,
}

impl RpcProvider for MemoryRpc {
    fn get_balance(&self, _address: &str) -> Result<u128, AppError> {
        let _ = &self.chain;
        Ok(0)
    }

    fn get_block_height(&self) -> Result<u64, AppError> {
        Ok(0)
    }

    fn send_transaction(&self, _bytes: &[u8]) -> Result<String, AppError> {
        Err(refused("memory rpc does not broadcast"))
    }

    fn confirm_transaction(&self, _id: &str) -> Result<bool, AppError> {
        Ok(false)
    }
}

struct MemoryChainAdapter {
    chain: String,
}

impl ChainAdapter for MemoryChainAdapter {
    fn health(&self) -> Result<app::Value, AppError> {
        Ok(app::Value::Text(self.chain.clone()))
    }

    fn capabilities(&self) -> Result<app::Value, AppError> {
        Ok(app::Value::Text("memory".to_owned()))
    }

    fn execute(&self, _order: app::Value) -> Result<app::Value, AppError> {
        Err(refused("memory chain adapter does not execute"))
    }

    fn native_symbol(&self) -> Option<String> {
        Some(match self.chain.as_str() {
            "solana" => "SOL",
            "bitcoin" => "BTC",
            "ethereum" => "ETH",
            _ => "NativeUnit",
        }
        .into())
    }
}

struct MemoryFactory;

impl AdapterFactory for MemoryFactory {
    fn create(&self, chain: &str) -> Result<AdapterSet, AppError> {
        Ok(AdapterSet {
            rpc: Arc::new(MemoryRpc { chain: chain.to_owned() }),
            chain: Arc::new(MemoryChainAdapter { chain: chain.to_owned() }),
        })
    }
}

pub fn factories() -> HashMap<String, Arc<dyn AdapterFactory>> {
    ["solana", "bitcoin", "ethereum"]
        .into_iter()
        .map(|chain| (chain.to_owned(), Arc::new(MemoryFactory) as Arc<dyn AdapterFactory>))
        .collect()
}

struct FixedProposer;

impl ProposalSource for FixedProposer {
    fn propose(&self) -> Result<port_driving::Proposal, port_driving::PipelineError> {
        Ok(port_driving::Proposal { id: "memory-plan".into() })
    }
}

struct Allow;

impl RiskEvaluator for Allow {
    fn evaluate(&self, _proposal: &port_driving::Proposal) -> Result<bool, port_driving::PipelineError> {
        Ok(true)
    }
}

impl SafetyAuthority for Allow {
    fn authorize(&self, _proposal: &port_driving::Proposal) -> Result<bool, port_driving::PipelineError> {
        Ok(true)
    }
}

struct PipelineJournal {
    recorded: Mutex<Vec<String>>,
}

impl ExecutionJournal for PipelineJournal {
    fn record_authorized(&self, proposal: &port_driving::Proposal) -> Result<(), port_driving::PipelineError> {
        match self.recorded.lock() {
            Ok(mut recorded) => {
                recorded.push(proposal.id.clone());
                Ok(())
            }
            Err(_) => Err(port_driving::PipelineError::JournalUnavailable),
        }
    }
}

struct MemoryExecutor {
    seen: Mutex<Vec<String>>,
}

impl ChainExecutor for MemoryExecutor {
    fn execute_authorized(
        &self,
        plan: &port_chain::AuthorizedPlan,
    ) -> Result<(), port_driving::PipelineError> {
        match self.seen.lock() {
            Ok(mut seen) => {
                seen.push(plan.proposal().id.clone());
                Ok(())
            }
            Err(_) => Err(port_driving::PipelineError::ChainUnavailable),
        }
    }
}

/// Boots the three in-memory chain factories and runs one authorized pipeline pass.
pub fn boot() -> Result<(), String> {
    let app = app::App::new(Arc::new(BootJournal), factories()).map_err(|error| error.message)?;
    let loaded = app.create_all_adapters().map_err(|error| error.message)?;
    if loaded.len() != 3 {
        return Err("memory factories did not load solana, bitcoin, and ethereum".into());
    }
    for set in loaded.values() {
        set.chain.health().map_err(|error| error.message)?;
        if set.chain.native_symbol().is_none() {
            return Err("memory adapter missing a native symbol".into());
        }
        if set.rpc.send_transaction(&[]).is_ok() {
            return Err("memory rpc must refuse to broadcast".into());
        }
        if set.chain.execute(app::Value::Null).is_ok() {
            return Err("memory chain adapter must refuse to execute".into());
        }
    }
    let journal = PipelineJournal { recorded: Mutex::new(Vec::new()) };
    let chain = MemoryExecutor { seen: Mutex::new(Vec::new()) };
    execute(&FixedProposer, &Allow, &Allow, &journal, &chain)
        .map_err(|error| format!("pipeline {error:?}"))?;
    let seen = match chain.seen.lock() {
        Ok(seen) => seen.clone(),
        Err(_) => return Err("pipeline chain lock poisoned".into()),
    };
    if seen != ["memory-plan"] {
        return Err("pipeline did not hand the journaled plan to the chain".into());
    }
    Ok(())
}

fn refused(message: &str) -> AppError {
    AppError { message: message.into(), context: BTreeMap::new() }
}
