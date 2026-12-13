//! In-memory implementations of the port traits the desk consumes. Used by
//! replay, tests, and as reference wiring for the composition root. A
//! recording journal/sink keeps every event so replay runs are inspectable;
//! nothing is silently dropped.
//!
//! Posture: In-memory port fakes for replay and tests. They are not the composition root skye uses. A recording journal keeps events; it does not send.

#![forbid(unsafe_code)]

use domain_market::regime_detector::{
    Journal as RegimeJournal, JournalEvent as RegimeEvent, StateStore, StoredRegimeState,
};
use domain_risk::risk_conductor::{
    Journal as RiskJournal, JournalEvent as RiskEvent, RiskError, RiskStateStore,
    StoredRiskState, TradeInvariantPort,
};
use port_driving::Proposal;
use port_journal::ExecutionJournal;
use port_sensory::{AppendOnlySink, SensoryError};
use std::sync::Mutex;
use std::time::Duration;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// In-memory regime state store.
#[derive(Default)]
pub struct MemRegimeStore {
    state: Mutex<Option<StoredRegimeState>>,
}

impl StateStore for MemRegimeStore {
    fn load_primary_or_backup(
        &self,
        _timeout: Duration,
    ) -> Result<Option<StoredRegimeState>, domain_market::regime_detector::RegimeError> {
        Ok(lock(&self.state).clone())
    }
    fn save_atomic(
        &self,
        state: &StoredRegimeState,
        _timeout: Duration,
    ) -> Result<(), domain_market::regime_detector::RegimeError> {
        *lock(&self.state) = Some(state.clone());
        Ok(())
    }
}

/// Recording regime journal.
#[derive(Default)]
pub struct MemRegimeJournal {
    #[doc = "Events."] pub events: Mutex<Vec<RegimeEvent>>,
}

impl RegimeJournal for MemRegimeJournal {
    fn log(
        &self,
        event: &RegimeEvent,
        _timeout: Duration,
    ) -> Result<(), domain_market::regime_detector::RegimeError> {
        lock(&self.events).push(event.clone());
        Ok(())
    }
    fn persist_emergency_atomic(
        &self,
        events: &[RegimeEvent],
        _timeout: Duration,
    ) -> Result<(), domain_market::regime_detector::RegimeError> {
        lock(&self.events).extend(events.iter().cloned());
        Ok(())
    }
}

/// In-memory risk state store.
#[derive(Default)]
pub struct MemRiskStore {
    state: Mutex<Option<StoredRiskState>>,
}

impl RiskStateStore for MemRiskStore {
    fn load(&self, _timeout: Duration) -> Result<Option<StoredRiskState>, RiskError> {
        Ok(lock(&self.state).clone())
    }
    fn save_atomic(&self, state: &StoredRiskState, _timeout: Duration) -> Result<(), RiskError> {
        *lock(&self.state) = Some(state.clone());
        Ok(())
    }
}

/// Recording risk journal.
#[derive(Default)]
pub struct MemRiskJournal {
    #[doc = "Events."] pub events: Mutex<Vec<RiskEvent>>,
}

impl RiskJournal for MemRiskJournal {
    fn append(&self, event: &RiskEvent, _timeout: Duration) -> Result<(), RiskError> {
        lock(&self.events).push(event.clone());
        Ok(())
    }
}

/// Records the global-halt flag instead of touching a live executor.
#[derive(Default)]
pub struct MemInvariant {
    #[doc = "Halted."] pub halted: Mutex<(bool, String)>,
}

impl TradeInvariantPort for MemInvariant {
    fn set_global_halt(&self, halted: bool, reason: &str) -> Result<(), RiskError> {
        *lock(&self.halted) = (halted, reason.to_owned());
        Ok(())
    }
}

/// Recording execution journal. Fails on demand to exercise the
/// journal-before-accept failure path.
#[derive(Default)]
pub struct RecordingJournal {
    #[doc = "Proposals."] pub proposals: Mutex<Vec<Proposal>>,
    #[doc = "Fail."] pub fail: Mutex<bool>,
}

impl RecordingJournal {
    #[doc = "Set fail."] pub fn set_fail(&self, fail: bool) {
        *lock(&self.fail) = fail;
    }
}

impl ExecutionJournal for RecordingJournal {
    fn record_authorized(&self, proposal: &Proposal) -> Result<(), port_driving::PipelineError> {
        if *lock(&self.fail) {
            return Err(port_driving::PipelineError::JournalUnavailable);
        }
        lock(&self.proposals).push(proposal.clone());
        Ok(())
    }
}

/// Recording append-only sink. Fails on demand to exercise the
/// dual-signed-record failure path.
#[derive(Default)]
pub struct RecordingSink {
    #[doc = "Records."] pub records: Mutex<Vec<Vec<u8>>>,
    #[doc = "Fail."] pub fail: Mutex<bool>,
}

impl RecordingSink {
    #[doc = "Set fail."] pub fn set_fail(&self, fail: bool) {
        *lock(&self.fail) = fail;
    }
}

impl AppendOnlySink for RecordingSink {
    fn append(&self, record: &[u8]) -> Result<(), SensoryError> {
        if *lock(&self.fail) {
            return Err(SensoryError::Sink("recording sink forced failure".into()));
        }
        lock(&self.records).push(record.to_vec());
        Ok(())
    }
}
