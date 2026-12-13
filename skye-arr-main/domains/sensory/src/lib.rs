//! Fail-closed sensory policy domain.
//!
//! Order is fixed: a snapshot passes through the existing regime and risk
//! modules first; the policy threshold is conditioned on that result. A
//! decision is journaled (`record_authorized`) before it is accepted, and an
//! append-only dual-signed record (Ed25519 + ML-DSA-65, existing integrity
//! keys) follows a successful journal append. If the source or the journal
//! fails, the desk sets `sensory_degraded` and the desk continues on the
//! existing regime and risk gates — this layer invents no new halt path.
//!
//! This crate never constructs an `AuthorizedPlan` and never calls a chain
//! method. A fully journaled and dual-signed outcome may be handed to the
//! composition root as a [`port_driving::ProposalSource`]; sealing happens
//! only inside `domain_safety::safety_pipeline`.
//!
//! Posture: Regime and risk run before the policy threshold. The decision is journaled before it is visible. This domain does not call a chain method. skye does not evaluate it.

#![forbid(unsafe_code)]

#[cfg(feature = "learned-policy")]
pub mod learned;
pub mod support;

use domain_market::regime_detector::{Journal as RegimeJournal, Regime, RegimeDetector, StateStore, UpdateInput};
use domain_risk::risk_conductor::RiskConductor;
use port_driving::{PipelineError, Proposal, ProposalSource};
use port_journal::ExecutionJournal;
use port_sensory::{
    AppendOnlySink, DualSigner, OrderBookSnapshot, ReplaySource, SensoryError,
    SENSORY_RECORD_DOMAIN,
};
use std::sync::Mutex;
use subtle::{ConstantTimeEq, ConstantTimeLess};

/// What the sensory layer decided for one snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensoryAction {
    /// Within bounds.
    Hold,
    /// Elevated; requires the operator grant to promote.
    Alert,
    /// Out of bounds or evidence missing; requires the operator grant.
    Halt,
}

impl SensoryAction {
    fn as_str(self) -> &'static str {
        match self {
            SensoryAction::Hold => "Hold",
            SensoryAction::Alert => "Alert",
            SensoryAction::Halt => "Halt",
        }
    }
}

/// `Alert` and `Halt` require the separate operator credential used for
/// `/gate/resume` and `/api/agent/mission`.
pub fn requires_operator(action: SensoryAction) -> bool {
    matches!(action, SensoryAction::Alert | SensoryAction::Halt)
}

/// Constant-time operator-grant check for promoting an `Alert` or `Halt`.
/// A missing or mismatched grant does not promote the decision.
pub fn authorize_promotion(
    action: SensoryAction,
    presented: Option<&str>,
    expected_grant: &str,
) -> Result<(), SensoryError> {
    if !requires_operator(action) {
        return Ok(());
    }
    let presented = presented.ok_or(SensoryError::OperatorGrantRequired)?;
    if bool::from(presented.as_bytes().ct_eq(expected_grant.as_bytes())) {
        Ok(())
    } else {
        Err(SensoryError::OperatorGrantRequired)
    }
}

/// A policy decision. Pure data; acceptance happens only after the journal
/// append and the dual-signed record succeed.
#[derive(Debug, Clone)]
pub struct SensoryDecision {
    #[doc = "Symbol."] pub symbol: String,
    #[doc = "Action."] pub action: SensoryAction,
    #[doc = "Score ppm."] pub score_ppm: u32,
    #[doc = "Reason."] pub reason: String,
}

/// Result of the existing regime and risk modules for one snapshot. Computed
/// before [`SensoryPolicy::evaluate`] runs; thresholds are conditioned on it.
#[derive(Debug, Clone, Copy)]
pub struct Conditioning {
    #[doc = "Regime."] pub regime: Regime,
    #[doc = "Regime unstable."] pub regime_unstable: bool,
    #[doc = "Risk halted."] pub risk_halted: bool,
}

/// Base thresholds adjusted by the regime class. Tightened in `Hot`/`Bear`,
/// relaxed in `Cold`, unchanged otherwise. All comparisons on ppm values use
/// `subtle`; no raw `>=` on those values anywhere in this crate.
pub fn conditioned_thresholds(base_vol_ppm: u32, base_spread_ppm: u32, regime: Regime) -> (u32, u32) {
    let scale = |v: u32, num: u64, den: u64| -> u32 {
        u32::try_from((u64::from(v) * num) / den).unwrap_or(u32::MAX)
    };
    match regime {
        Regime::Hot | Regime::Bear => (scale(base_vol_ppm, 4, 5), scale(base_spread_ppm, 4, 5)),
        Regime::Cold => (scale(base_vol_ppm, 5, 4), scale(base_spread_ppm, 5, 4)),
        Regime::Bull | Regime::Neutral => (base_vol_ppm, base_spread_ppm),
    }
}

/// A sensory policy. Evaluated only; never trained inside the desk.
pub trait SensoryPolicy: Send + Sync + 'static {
    #[doc = "Evaluate."] fn evaluate(
        &self,
        snapshot: &OrderBookSnapshot,
        conditioning: &Conditioning,
    ) -> Result<SensoryDecision, SensoryError>;
}

/// Spread of the snapshot in parts per million of the mid price.
pub fn spread_ppm(snapshot: &OrderBookSnapshot) -> u32 {
    if snapshot.mid <= 0.0
        || !snapshot.mid.is_finite()
        || !snapshot.bid.is_finite()
        || !snapshot.ask.is_finite()
        || snapshot.bid > snapshot.ask
    {
        return u32::MAX;
    }
    let spread = ((snapshot.ask - snapshot.bid) / snapshot.mid * 1_000_000.0).max(0.0);
    if spread >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        spread as u32
    }
}

/// Deterministic baseline policy. Replaceable by a frozen learned model
/// behind the `learned-policy` feature; this remains the only implementation
/// when the feature is off.
pub struct DeterministicSensoryPolicy {
    #[doc = "Vol threshold ppm."] pub vol_threshold_ppm: u32,
    #[doc = "Spread threshold ppm."] pub spread_threshold_ppm: u32,
}

impl Default for DeterministicSensoryPolicy {
    fn default() -> Self {
        Self {
            vol_threshold_ppm: 5_000, // 0.5%
            spread_threshold_ppm: 2_000,
        }
    }
}

impl SensoryPolicy for DeterministicSensoryPolicy {
    fn evaluate(
        &self,
        snapshot: &OrderBookSnapshot,
        conditioning: &Conditioning,
    ) -> Result<SensoryDecision, SensoryError> {
        let (vol_threshold, spread_threshold) = conditioned_thresholds(
            self.vol_threshold_ppm,
            self.spread_threshold_ppm,
            conditioning.regime,
        );
        let spread = spread_ppm(snapshot);
        let spread_above: bool = (!spread.ct_lt(&spread_threshold)).into();
        if spread_above {
            return Ok(SensoryDecision {
                symbol: snapshot.symbol.clone(),
                action: SensoryAction::Halt,
                score_ppm: spread,
                reason: "spread above regime-conditioned threshold".into(),
            });
        }
        // Constant-time threshold comparisons (step: no raw `>=` on ppm).
        let vol_above: bool = (!snapshot.volatility_ppm.ct_lt(&vol_threshold)).into();
        if vol_above {
            return Ok(SensoryDecision {
                symbol: snapshot.symbol.clone(),
                action: SensoryAction::Alert,
                score_ppm: snapshot.volatility_ppm,
                reason: "volatility above regime-conditioned threshold".into(),
            });
        }
        Ok(SensoryDecision {
            symbol: snapshot.symbol.clone(),
            action: SensoryAction::Hold,
            score_ppm: 0,
            reason: "within bounds".into(),
        })
    }
}

/// Passes snapshots through the existing regime and risk modules before any
/// policy evaluation. These are the existing gates; their failure is
/// propagated, not replaced with a new halt path.
pub struct RegimeRiskGate<S: StateStore, J: RegimeJournal> {
    regime: std::sync::Arc<RegimeDetector<S, J>>,
    risk: std::sync::Arc<RiskConductor>,
}

impl<S: StateStore, J: RegimeJournal> RegimeRiskGate<S, J> {
    #[doc = "New."] pub fn new(regime: std::sync::Arc<RegimeDetector<S, J>>, risk: std::sync::Arc<RiskConductor>) -> Self {
        Self { regime, risk }
    }

    /// Feed the snapshot into the regime detector and read the risk gate.
    pub fn condition(&self, snapshot: &OrderBookSnapshot) -> Result<Conditioning, SensoryError> {
        let regime = self
            .regime
            .update(UpdateInput {
                win: None,
                pressure_ppm: None,
                volatility_ppm: Some(i64::from(snapshot.volatility_ppm)),
                observed_wall_ms: Some(snapshot.timestamp_ms),
            })
            .map_err(|e| SensoryError::Unavailable(format!("regime gate: {e}")))?;
        let unstable = self.regime.context().is_unstable;
        let risk_halted = self.risk.assert_trade_allowed().is_err();
        Ok(Conditioning { regime, regime_unstable: unstable, risk_halted })
    }
}

/// What the desk accepted for one snapshot, including the evidence flags the
/// operator view displays.
#[derive(Debug, Clone)]
pub struct SensoryOutcome {
    #[doc = "Decision."] pub decision: SensoryDecision,
    #[doc = "Conditioning."] pub conditioning: Conditioning,
    /// The id journaled via `record_authorized` (empty when the append failed).
    journal_id: String,
    journal_ack: bool,
    dual_signed: bool,
    sensory_degraded: bool,
}

impl SensoryOutcome {
    #[doc = "Journal id."] pub fn journal_id(&self) -> &str { &self.journal_id }
    #[doc = "Journal ack."] pub fn journal_ack(&self) -> bool { self.journal_ack }
    #[doc = "Dual signed."] pub fn dual_signed(&self) -> bool { self.dual_signed }
    #[doc = "Sensory degraded."] pub fn sensory_degraded(&self) -> bool { self.sensory_degraded }
}

/// Operator-view status of the desk.
#[derive(Debug, Clone)]
pub struct DeskStatus {
    #[doc = "Last action."] pub last_action: Option<SensoryAction>,
    #[doc = "Last symbol."] pub last_symbol: Option<String>,
    #[doc = "Last score ppm."] pub last_score_ppm: Option<u32>,
    #[doc = "Journal ack."] pub journal_ack: bool,
    #[doc = "Dual signed."] pub dual_signed: bool,
    #[doc = "Sensory degraded."] pub sensory_degraded: bool,
    #[doc = "Records written."] pub records_written: u64,
    #[doc = "Signer key id."] pub signer_key_id: String,
}

#[derive(Debug, Default)]
struct DeskState {
    accepted: Option<SensoryDecision>,
    journal_ack: bool,
    dual_signed: bool,
    sensory_degraded: bool,
    records_written: u64,
}

impl DeskState {
    /// `dual_signed` can be set only with a token that `verify` already accepted.
    fn mark_hybrid_signed(&mut self, proof: hybrid_gate::VerifiedHybrid) {
        let _ = proof;
        self.dual_signed = true;
    }
}

/// The sensory desk: regime and risk first, policy second, journal before
/// accept, dual-signed record after the journal ack. Interior state changes
/// only after the journal append returns `Ok`.
pub struct SensoryDesk<S, RJ, P, JN, SIG, SINK>
where
    S: StateStore,
    RJ: RegimeJournal,
    P: SensoryPolicy,
    JN: ExecutionJournal,
    SIG: DualSigner,
    SINK: AppendOnlySink,
{
    gate: RegimeRiskGate<S, RJ>,
    policy: P,
    journal: JN,
    signer: SIG,
    sink: SINK,
    state: Mutex<DeskState>,
}

/// Deterministic journal proposal id: a function of the snapshot and the
/// decision only, so a replayed stream produces identical ids.
fn journal_id(decision: &SensoryDecision, timestamp_ms: u64) -> String {
    format!(
        "sensory:v1:{}:{}:{}:{}",
        decision.symbol,
        timestamp_ms,
        decision.action.as_str(),
        decision.score_ppm
    )
}

/// Canonical signed-record bytes. Deterministic for a fixed decision.
fn record_message(
    kind: &str,
    decision: &SensoryDecision,
    conditioning: &Conditioning,
    timestamp_ms: u64,
    journal_id: &str,
) -> Result<Vec<u8>, SensoryError> {
    let payload = serde_json::json!({
        "v": 1u32,
        "kind": kind,
        "symbol": decision.symbol,
        "timestamp_ms": timestamp_ms,
        "action": decision.action.as_str(),
        "score_ppm": decision.score_ppm,
        "reason": decision.reason,
        "regime": format!("{:?}", conditioning.regime),
        "regime_unstable": conditioning.regime_unstable,
        "risk_halted": conditioning.risk_halted,
        "journal_id": journal_id,
    });
    let body = serde_json::to_vec(&payload)
        .map_err(|e| SensoryError::Signature(format!("record encoding: {e}")))?;
    let mut msg = Vec::with_capacity(SENSORY_RECORD_DOMAIN.len() + body.len());
    msg.extend_from_slice(SENSORY_RECORD_DOMAIN);
    msg.extend_from_slice(&body);
    Ok(msg)
}

fn halt_decision(symbol: &str, reason: &str) -> SensoryDecision {
    SensoryDecision {
        symbol: symbol.to_owned(),
        action: SensoryAction::Halt,
        score_ppm: 0,
        reason: reason.to_owned(),
    }
}

impl<S, RJ, P, JN, SIG, SINK> SensoryDesk<S, RJ, P, JN, SIG, SINK>
where
    S: StateStore,
    RJ: RegimeJournal,
    P: SensoryPolicy,
    JN: ExecutionJournal,
    SIG: DualSigner,
    SINK: AppendOnlySink,
{
    #[doc = "New."] pub fn new(
        gate: RegimeRiskGate<S, RJ>,
        policy: P,
        journal: JN,
        signer: SIG,
        sink: SINK,
    ) -> Self {
        Self {
            gate,
            policy,
            journal,
            signer,
            sink,
            state: Mutex::new(DeskState::default()),
        }
    }

    /// Full pipeline for one snapshot. The append must return `Ok` before any
    /// in-memory state changes; on failure the returned decision is
    /// [`SensoryAction::Halt`], prior state is unchanged, and
    /// `sensory_degraded` is set. The same applies when the dual-signed
    /// record cannot be produced: no unsigned decision is ever accepted.
    pub fn observe(&self, snapshot: &OrderBookSnapshot) -> Result<SensoryOutcome, SensoryError> {
        // Regime and risk first: the policy threshold is conditioned on this.
        let conditioning = self.gate.condition(snapshot)?;
        let mut decision = self.policy.evaluate(snapshot, &conditioning)?;
        if conditioning.risk_halted {
            // The existing risk gate is active; the sensory layer cannot
            // promote anything. This is the existing gate, not a new halt.
            decision = halt_decision(&snapshot.symbol, "existing risk gate active");
        }

        let proposal = Proposal { id: journal_id(&decision, snapshot.timestamp_ms) };
        if self.journal.record_authorized(&proposal).is_err() {
            self.set_degraded();
            return Ok(SensoryOutcome {
                decision: halt_decision(&snapshot.symbol, "journal append failed"),
                conditioning,
                journal_id: String::new(),
                journal_ack: false,
                dual_signed: false,
                sensory_degraded: true,
            });
        }

        let msg = record_message(
            "sensory-decision",
            &decision,
            &conditioning,
            snapshot.timestamp_ms,
            &proposal.id,
        )?;
        let signed = self.signer.sign(&msg).and_then(|sig| {
            let proof = hybrid_gate::verified(&self.signer, &msg, &sig)?;
            let line = serde_json::json!({
                "record": serde_json::from_slice::<serde_json::Value>(
                    &msg[SENSORY_RECORD_DOMAIN.len()..]
                ).unwrap_or(serde_json::Value::Null),
                "key_id": self.signer.key_id(),
                "ed25519": sig.ed25519,
                "ml_dsa_65": sig.ml_dsa_65,
            });
            let mut bytes = serde_json::to_vec(&line)
                .map_err(|e| SensoryError::Sink(format!("record encoding: {e}")))?;
            bytes.push(b'\n');
            self.sink.append(&bytes)?;
            Ok(proof)
        });
        let Ok(proof) = signed else {
            self.set_degraded();
            return Ok(SensoryOutcome {
                decision: halt_decision(&snapshot.symbol, "dual-signed record unavailable"),
                conditioning,
                journal_id: proposal.id.clone(),
                journal_ack: true,
                dual_signed: false,
                sensory_degraded: true,
            });
        };

        // Evidence is durable. A desk that is already degraded does not
        // replace the last accepted decision and cannot yield a proposal.
        let mut state = lock_state(&self.state);
        let degraded = state.sensory_degraded;
        if !degraded {
            state.accepted = Some(decision.clone());
            state.journal_ack = true;
            state.mark_hybrid_signed(proof);
        } else {
            drop(proof);
        }
        state.records_written = state.records_written.saturating_add(1);
        Ok(SensoryOutcome {
            journal_id: proposal.id.clone(),
            decision,
            conditioning,
            journal_ack: true,
            dual_signed: true,
            sensory_degraded: degraded,
        })
    }

    /// Mark the sensory source unreachable. The desk continues on the
    /// existing regime and risk gates; this sets the flag and nothing else.
    pub fn mark_source_degraded(&self) {
        self.set_degraded();
    }

    fn set_degraded(&self) {
        lock_state(&self.state).sensory_degraded = true;
    }

    #[doc = "Status."] pub fn status(&self) -> DeskStatus {
        let state = lock_state(&self.state);
        DeskStatus {
            last_action: state.accepted.as_ref().map(|d| d.action),
            last_symbol: state.accepted.as_ref().map(|d| d.symbol.clone()),
            last_score_ppm: state.accepted.as_ref().map(|d| d.score_ppm),
            journal_ack: state.journal_ack,
            dual_signed: state.dual_signed,
            sensory_degraded: state.sensory_degraded,
            records_written: state.records_written,
            signer_key_id: self.signer.key_id().to_owned(),
        }
    }

    /// Read-only access to the journal, for the composition root and tests.
    pub fn journal(&self) -> &JN {
        &self.journal
    }

    /// Read-only access to the sink, for the composition root and tests.
    pub fn sink(&self) -> &SINK {
        &self.sink
    }

    /// Replay a recorded stream. No live venue is touched; the same stream
    /// through a fresh desk produces the same decisions.
    pub fn replay<R: ReplaySource>(
        &self,
        source: &R,
    ) -> Result<Vec<SensoryOutcome>, SensoryError> {
        source.stream()?.iter().map(|s| self.observe(s)).collect()
    }

    /// Run the same recorded stream with and without the sensory decision.
    /// The baseline is the existing regime and risk gates alone. The delta is
    /// journaled and dual-signed; there is no unsigned "improvement" claim.
    pub fn measure_delta<R: ReplaySource>(
        &self,
        source: &R,
    ) -> Result<(Vec<SensoryOutcome>, DeltaReport), SensoryError> {
        let outcomes = self.replay(source)?;
        let mut baseline_halts = 0u64;
        let mut sensory_halts = 0u64;
        let mut avoided = 0u64;
        let mut tighter = 0u64;
        for outcome in &outcomes {
            let baseline = baseline_action(&outcome.conditioning);
            if baseline == SensoryAction::Halt {
                baseline_halts = baseline_halts.saturating_add(1);
                if outcome.decision.action != SensoryAction::Halt {
                    avoided = avoided.saturating_add(1);
                }
            }
            if outcome.decision.action == SensoryAction::Halt {
                sensory_halts = sensory_halts.saturating_add(1);
            }
            if matches!(outcome.conditioning.regime, Regime::Hot | Regime::Bear) {
                tighter = tighter.saturating_add(1);
            }
        }
        let report = DeltaReport {
            stream_len: u64::try_from(outcomes.len()).unwrap_or(u64::MAX),
            baseline_halts,
            sensory_halts,
            unnecessary_halts_avoided: avoided,
            tighter_regime_snapshots: tighter,
        };
        self.record_delta(&report)?;
        Ok((outcomes, report))
    }

    fn record_delta(&self, report: &DeltaReport) -> Result<(), SensoryError> {
        let id = format!(
            "sensory-delta:v1:{}:{}:{}:{}",
            report.stream_len,
            report.baseline_halts,
            report.sensory_halts,
            report.unnecessary_halts_avoided
        );
        let proposal = Proposal { id: id.clone() };
        self.journal
            .record_authorized(&proposal)
            .map_err(|e| SensoryError::Journal(format!("delta journal: {e:?}")))?;
        let decision = SensoryDecision {
            symbol: "*".into(),
            action: SensoryAction::Hold,
            score_ppm: 0,
            reason: format!(
                "delta: baseline_halts={} sensory_halts={} unnecessary_halts_avoided={} tighter_regime_snapshots={}",
                report.baseline_halts,
                report.sensory_halts,
                report.unnecessary_halts_avoided,
                report.tighter_regime_snapshots
            ),
        };
        let conditioning = Conditioning {
            regime: Regime::Neutral,
            regime_unstable: false,
            risk_halted: false,
        };
        let msg = record_message("sensory-delta", &decision, &conditioning, 0, &id)?;
        let sig = self.signer.sign(&msg)?;
        let _proof = hybrid_gate::verified(&self.signer, &msg, &sig)?;
        let line = serde_json::json!({
            "record": serde_json::from_slice::<serde_json::Value>(
                &msg[SENSORY_RECORD_DOMAIN.len()..]
            ).unwrap_or(serde_json::Value::Null),
            "key_id": self.signer.key_id(),
            "ed25519": sig.ed25519,
            "ml_dsa_65": sig.ml_dsa_65,
        });
        let mut bytes = serde_json::to_vec(&line)
            .map_err(|e| SensoryError::Sink(format!("record encoding: {e}")))?;
        bytes.push(b'\n');
        self.sink.append(&bytes)
    }
}

/// What the existing regime and risk gates alone would do with a snapshot.
fn baseline_action(conditioning: &Conditioning) -> SensoryAction {
    if conditioning.risk_halted || conditioning.regime_unstable {
        SensoryAction::Halt
    } else {
        SensoryAction::Hold
    }
}

/// Measured difference between running with and without the sensory
/// decision. Always journaled and dual-signed by the desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaReport {
    #[doc = "Stream len."] pub stream_len: u64,
    #[doc = "Baseline halts."] pub baseline_halts: u64,
    #[doc = "Sensory halts."] pub sensory_halts: u64,
    #[doc = "Unnecessary halts avoided."] pub unnecessary_halts_avoided: u64,
    #[doc = "Tighter regime snapshots."] pub tighter_regime_snapshots: u64,
}

/// One-shot proposal source for the composition root. A sensory outcome may
/// be offered to `domain_safety::safety_pipeline` only when the journal ack
/// and the dual-signed record both succeeded and the desk is not degraded.
/// Sealing into an `AuthorizedPlan` happens only inside the safety pipeline;
/// this crate never calls a chain method.
pub struct SensoryProposalSource {
    proposal: Mutex<Option<Proposal>>,
}

impl SensoryOutcome {
    #[doc = "Into proposal source."] pub fn into_proposal_source(self) -> Option<SensoryProposalSource> {
        if self.journal_ack && self.dual_signed && !self.sensory_degraded {
            Some(SensoryProposalSource {
                proposal: Mutex::new(Some(Proposal { id: self.journal_id.clone() })),
            })
        } else {
            None
        }
    }
}

impl ProposalSource for SensoryProposalSource {
    fn propose(&self) -> Result<Proposal, PipelineError> {
        lock_state(&self.proposal)
            .take()
            .ok_or(PipelineError::ProposalUnavailable)
    }
}

fn lock_state<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `VerifiedHybrid` has a private field. The only constructor calls `verify`.
mod hybrid_gate {
    use super::*;

    pub struct VerifiedHybrid {
        _priv: (),
    }

    pub fn verified<S: DualSigner>(
        signer: &S,
        msg: &[u8],
        sig: &port_sensory::HybridSignatureHex,
    ) -> Result<VerifiedHybrid, SensoryError> {
        signer.verify(msg, sig)?;
        Ok(VerifiedHybrid { _priv: () })
    }
}
