//! Behavioral tests for the sensory desk: journal-before-accept, degraded
//! mode, replay determinism, measured delta, and the operator grant.
//!
//! Posture: Tests journal-before-accept, degraded mode, and replay. They do not open an exchange and they do not broadcast.

#![forbid(unsafe_code)]

use domain_market::regime_detector::{RegimeConfig, RegimeDetector};
use domain_risk::risk_conductor::{RiskConductor, RiskPolicy};
use domain_sensory::support::{
    MemInvariant, MemRegimeJournal, MemRegimeStore, MemRiskJournal, MemRiskStore,
    RecordingJournal, RecordingSink,
};
use domain_sensory::{
    authorize_promotion, DeterministicSensoryPolicy, RegimeRiskGate, SensoryAction, SensoryDesk,
    SensoryOutcome,
};
use port_driving::ProposalSource;
use port_sensory::{DualSigner, HybridSignatureHex, OrderBookSnapshot, RecordedStream, SensoryError};
use std::sync::Arc;

struct TestSigner;

impl DualSigner for TestSigner {
    fn sign(&self, msg: &[u8]) -> Result<HybridSignatureHex, SensoryError> {
        assert!(msg.starts_with(port_sensory::SENSORY_RECORD_DOMAIN));
        Ok(HybridSignatureHex { ed25519: "ed".into(), ml_dsa_65: "ml".into() })
    }
    fn verify(&self, msg: &[u8], sig: &HybridSignatureHex) -> Result<(), SensoryError> {
        if msg.starts_with(port_sensory::SENSORY_RECORD_DOMAIN)
            && sig.ed25519 == "ed"
            && sig.ml_dsa_65 == "ml"
        {
            Ok(())
        } else {
            Err(SensoryError::Signature("test signature rejected".into()))
        }
    }
    fn key_id(&self) -> &str {
        "test-key"
    }
}

type Desk = SensoryDesk<
    MemRegimeStore,
    MemRegimeJournal,
    DeterministicSensoryPolicy,
    RecordingJournal,
    TestSigner,
    RecordingSink,
>;

fn desk() -> Desk {
    let regime = Arc::new(
        RegimeDetector::new(
            Arc::new(MemRegimeStore::default()),
            Arc::new(MemRegimeJournal::default()),
            RegimeConfig::default(),
        )
        .expect("regime detector"),
    );
    let risk = Arc::new(
        RiskConductor::new(
            Arc::new(MemInvariant::default()),
            Arc::new(MemRiskStore::default()),
            Arc::new(MemRiskJournal::default()),
            RiskPolicy::default(),
        )
        .expect("risk conductor"),
    );
    SensoryDesk::new(
        RegimeRiskGate::new(regime, risk),
        DeterministicSensoryPolicy::default(),
        RecordingJournal::default(),
        TestSigner,
        RecordingSink::default(),
    )
}

fn snap(ts: u64, vol_ppm: u32, bid: f64, ask: f64) -> OrderBookSnapshot {
    OrderBookSnapshot {
        symbol: "BTCUSDT".into(),
        bid,
        ask,
        mid: (bid + ask) / 2.0,
        volatility_ppm: vol_ppm,
        timestamp_ms: ts,
    }
}

const T0: u64 = 1_700_000_000_000;

#[test]
fn happy_path_journals_then_signs_then_accepts() {
    let desk = desk();
    let outcome = desk.observe(&snap(T0, 100, 100.0, 100.01)).expect("observe");
    assert_eq!(outcome.decision.action, SensoryAction::Hold);
    assert!(outcome.journal_ack());
    assert!(outcome.dual_signed());
    assert!(!outcome.sensory_degraded());
    assert!(!outcome.journal_id().is_empty());
    assert_eq!(desk.journal().proposals.lock().expect("lock").len(), 1);
    assert_eq!(desk.sink().records.lock().expect("lock").len(), 1);
    let status = desk.status();
    assert_eq!(status.last_action, Some(SensoryAction::Hold));
    assert_eq!(status.records_written, 1);
    assert_eq!(status.signer_key_id, "test-key");
}

#[test]
fn inverted_books_are_halted_and_spread_halt_takes_precedence() {
    let desk = desk();
    let inverted = desk.observe(&snap(T0, 100, 101.0, 99.0)).expect("inverted book");
    assert_eq!(inverted.decision.action, SensoryAction::Halt);

    let both_thresholds = desk.observe(&snap(T0 + 1, 9_000, 100.0, 100.5))
        .expect("both thresholds exceeded");
    assert_eq!(both_thresholds.decision.action, SensoryAction::Halt);
    assert!(both_thresholds.decision.reason.contains("spread"));
}

#[test]
fn journal_failure_halts_decision_and_preserves_prior_state() {
    let desk = desk();
    let first = desk.observe(&snap(T0, 100, 100.0, 100.01)).expect("observe");
    assert_eq!(first.decision.action, SensoryAction::Hold);

    desk.journal().set_fail(true);
    let outcome = desk.observe(&snap(T0 + 1, 9_000, 100.0, 100.01)).expect("observe");
    assert_eq!(outcome.decision.action, SensoryAction::Halt);
    assert!(!outcome.journal_ack());
    assert!(!outcome.dual_signed());
    assert!(outcome.sensory_degraded());
    // Prior accepted state unchanged; no new record written.
    let status = desk.status();
    assert_eq!(status.last_action, Some(SensoryAction::Hold));
    assert_eq!(status.records_written, 1);
    assert!(status.sensory_degraded);
    assert_eq!(desk.sink().records.lock().expect("lock").len(), 1);
}

#[test]
fn sink_failure_is_fail_closed_and_degraded() {
    let desk = desk();
    desk.sink().set_fail(true);
    let outcome = desk.observe(&snap(T0, 100, 100.0, 100.01)).expect("observe");
    assert_eq!(outcome.decision.action, SensoryAction::Halt);
    assert!(outcome.journal_ack());
    assert!(!outcome.dual_signed());
    assert!(outcome.sensory_degraded());
    assert!(desk.status().last_action.is_none());
}

#[test]
fn source_outage_sets_degraded_without_inventing_a_halt() {
    let desk = desk();
    desk.mark_source_degraded();
    assert!(desk.status().sensory_degraded);
    assert!(desk.status().last_action.is_none());
}

#[test]
fn alert_above_volatility_threshold() {
    let desk = desk();
    let outcome = desk.observe(&snap(T0, 6_000, 100.0, 100.01)).expect("observe");
    assert_eq!(outcome.decision.action, SensoryAction::Alert);
    assert_eq!(outcome.decision.score_ppm, 6_000);
}

#[test]
fn halt_above_spread_threshold() {
    let desk = desk();
    let outcome = desk.observe(&snap(T0, 100, 100.0, 101.0)).expect("observe");
    assert_eq!(outcome.decision.action, SensoryAction::Halt);
}

#[test]
fn replay_is_deterministic_for_the_same_stream() {
    let stream = RecordedStream {
        snapshots: vec![
            snap(T0, 100, 100.0, 100.01),
            snap(T0 + 1_000, 6_000, 100.0, 100.01),
            snap(T0 + 2_000, 100, 100.0, 101.0),
            snap(T0 + 3_000, 250, 100.0, 100.02),
        ],
    };
    let run = || {
        desk()
            .replay(&stream)
            .expect("replay")
            .iter()
            .map(|o| (o.decision.symbol.clone(), o.decision.action, o.decision.score_ppm, o.journal_id().to_owned()))
            .collect::<Vec<_>>()
    };
    let first = run();
    let second = run();
    assert_eq!(first, second);
    assert_eq!(first[1].1, SensoryAction::Alert);
    assert_eq!(first[2].1, SensoryAction::Halt);
}

#[test]
fn measured_delta_is_journaled_and_signed() {
    let desk = desk();
    let stream = RecordedStream {
        snapshots: vec![
            snap(T0, 100, 100.0, 100.01),
            snap(T0 + 1_000, 100, 100.0, 101.0),
        ],
    };
    let (outcomes, report) = desk.measure_delta(&stream).expect("delta");
    assert_eq!(report.stream_len, 2);
    assert_eq!(outcomes.len(), 2);
    assert_eq!(report.sensory_halts, 1);
    // Baseline (existing gates only) never halted here; nothing was avoided.
    assert_eq!(report.unnecessary_halts_avoided, 0);
    // Two decision records plus one delta record, all journaled and signed.
    assert_eq!(desk.sink().records.lock().expect("lock").len(), 3);
    let journal = desk.journal().proposals.lock().expect("lock");
    assert_eq!(journal.len(), 3);
    assert!(journal.iter().any(|p| p.id.starts_with("sensory-delta:v1:")));
}

#[test]
fn operator_grant_required_for_alert_and_halt() {
    assert!(authorize_promotion(SensoryAction::Hold, None, "grant").is_ok());
    assert!(authorize_promotion(SensoryAction::Alert, None, "grant").is_err());
    assert!(authorize_promotion(SensoryAction::Halt, Some("wrong"), "grant").is_err());
    assert!(authorize_promotion(SensoryAction::Alert, Some("grant"), "grant").is_ok());
    assert!(authorize_promotion(SensoryAction::Halt, Some("grant"), "grant").is_ok());
}

#[test]
fn proposal_source_only_from_fully_evidenced_outcomes() {
    let desk1 = desk();
    let outcome = desk1.observe(&snap(T0, 100, 100.0, 100.01)).expect("observe");
    let source = outcome.into_proposal_source().expect("source");
    let proposal = source.propose().expect("proposal");
    assert!(proposal.id.starts_with("sensory:v1:"));
    assert!(source.propose().is_err());

    let degraded: SensoryOutcome = {
        let desk2 = desk();
        desk2.journal().set_fail(true);
        desk2.observe(&snap(T0, 100, 100.0, 100.01)).expect("observe")
    };
    assert!(degraded.into_proposal_source().is_none());

    let desk3 = desk();
    let first = desk3.observe(&snap(T0, 100, 100.0, 100.01)).expect("observe");
    assert!(first.into_proposal_source().is_some());
    desk3.journal().set_fail(true);
    let failed = desk3.observe(&snap(T0 + 1, 100, 100.0, 100.01)).expect("observe");
    assert!(failed.into_proposal_source().is_none());
    desk3.journal().set_fail(false);
    let later = desk3.observe(&snap(T0 + 2, 6_000, 100.0, 100.01)).expect("observe");
    assert!(later.journal_ack() && later.dual_signed() && later.sensory_degraded());
    assert!(later.into_proposal_source().is_none());
    assert_eq!(desk3.status().last_action, Some(SensoryAction::Hold));

    let desk4 = desk();
    desk4.mark_source_degraded();
    let marked = desk4.observe(&snap(T0, 100, 100.0, 100.01)).expect("observe");
    assert!(marked.into_proposal_source().is_none());
    assert!(desk4.status().last_action.is_none());
}

#[cfg(feature = "learned-policy")]
mod learned {
    use super::*;
    use domain_market::regime_detector::Regime;
    use domain_sensory::learned::LearnedSensoryPolicy;
    use domain_sensory::{Conditioning, SensoryPolicy};
    use port_sensory::ArtifactVerifier;

    struct Verifier {
        accept: bool,
        saw_domain_prefix: std::sync::Mutex<bool>,
    }

    impl ArtifactVerifier for Verifier {
        fn verify(&self, msg: &[u8], _sig: &HybridSignatureHex) -> Result<(), SensoryError> {
            *self.saw_domain_prefix.lock().expect("lock") =
                msg.starts_with(port_sensory::SENSORY_MODEL_DOMAIN);
            if self.accept {
                Ok(())
            } else {
                Err(SensoryError::Signature("rejected".into()))
            }
        }
    }

    fn artifact() -> (Vec<u8>, HybridSignatureHex) {
        let mut bytes = port_sensory::SENSORY_MODEL_DOMAIN.to_vec();
        bytes.extend_from_slice(
            &serde_json::to_vec(&serde_json::json!({
                "version": 1u32,
                "weights_ppm": [1_000_000i64, 0i64],
                "bias_ppm": 0i64,
                "vol_threshold_ppm": 5_000u32,
                "spread_threshold_ppm": 2_000u32,
            }))
            .expect("json"),
        );
        (bytes, HybridSignatureHex { ed25519: "ed".into(), ml_dsa_65: "ml".into() })
    }

    #[test]
    fn unsigned_artifact_never_loads() {
        let (bytes, sig) = artifact();
        let verifier = Verifier { accept: false, saw_domain_prefix: std::sync::Mutex::new(false) };
        assert!(LearnedSensoryPolicy::load(&verifier, &bytes, &sig).is_err());
    }

    #[test]
    fn frozen_model_evaluates_with_conditioned_thresholds() {
        let (bytes, sig) = artifact();
        let verifier = Verifier { accept: true, saw_domain_prefix: std::sync::Mutex::new(false) };
        let policy = LearnedSensoryPolicy::load(&verifier, &bytes, &sig).expect("load");
        assert!(*verifier.saw_domain_prefix.lock().expect("lock"));
        let conditioning =
            Conditioning { regime: Regime::Neutral, regime_unstable: false, risk_halted: false };
        let calm = policy.evaluate(&snap(T0, 100, 100.0, 100.01), &conditioning).expect("eval");
        assert_eq!(calm.action, SensoryAction::Hold);
        let hot = policy.evaluate(&snap(T0, 9_000, 100.0, 100.01), &conditioning).expect("eval");
        assert_eq!(hot.action, SensoryAction::Alert);
    }
}
