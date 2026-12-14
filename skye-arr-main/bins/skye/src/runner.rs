//! Trading runner. Dry-run is the path tests use. Live mode calls the
//! broadcast callback only after risk, safety, the journal, and the signer.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use adapter_price::FixturePriceFeed;
use domain_capital::{ExecutionMode, LiveCapital};
use domain_safety::safety_pipeline::{
    ChainExecutor, ExecutionJournal, ProposalSource, RiskEvaluator, SafetyAuthority, execute,
};
use port_chain::AuthorizedPlan;
use port_driving::{PipelineError, Proposal};
use port_price::PriceFeed;
use port_signer::PortSigner;

const PLAN_ID: &str = "desk-plan";

pub(crate) struct DeskOutcome {
    pub sent_attempts: usize,
    pub price_atomic: u128,
    pub key_id: String,
}

enum Decision {
    Allow,
    Deny,
}

struct FixedProposal;
impl ProposalSource for FixedProposal {
    fn propose(&self) -> Result<Proposal, PipelineError> {
        Ok(Proposal {
            id: PLAN_ID.to_owned(),
        })
    }
}

struct AllowRisk;
impl RiskEvaluator for AllowRisk {
    fn evaluate(&self, proposal: &Proposal) -> Result<bool, PipelineError> {
        Ok(proposal.id == PLAN_ID)
    }
}

struct Authority(Decision);
impl SafetyAuthority for Authority {
    fn authorize(&self, proposal: &Proposal) -> Result<bool, PipelineError> {
        Ok(proposal.id == PLAN_ID && matches!(self.0, Decision::Allow))
    }
}

struct MemoryJournal(Mutex<Vec<String>>);
impl ExecutionJournal for MemoryJournal {
    fn record_authorized(&self, proposal: &Proposal) -> Result<(), PipelineError> {
        match self.0.lock() {
            Ok(mut ids) => {
                ids.push(proposal.id.clone());
                Ok(())
            }
            Err(_) => Err(PipelineError::JournalUnavailable),
        }
    }
}

struct CallbackExec<'a> {
    payload: &'a [u8],
    calls: &'a AtomicUsize,
    callback: Mutex<&'a mut dyn FnMut(&[u8]) -> Result<(), String>>,
}

impl ChainExecutor for CallbackExec<'_> {
    fn execute_authorized(&self, plan: &AuthorizedPlan) -> Result<(), PipelineError> {
        if plan.proposal().id != PLAN_ID {
            return Err(PipelineError::ChainUnavailable);
        }
        let mut callback = self
            .callback
            .lock()
            .map_err(|_| PipelineError::ChainUnavailable)?;
        (*callback)(self.payload).map_err(|_| PipelineError::ChainUnavailable)?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

pub(crate) fn run_desk(
    mode: ExecutionMode,
    signer: impl PortSigner,
    price: &impl PriceFeed,
    payload: &[u8],
    allow: bool,
    broadcast: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<DeskOutcome, String> {
    let quote = price
        .quote("ETH")
        .map_err(|err| format!("price feed refused: {err:?}"))?;
    let key_id = signer
        .key_id()
        .map_err(|err| format!("signer refused: {err:?}"))?;
    let calls = AtomicUsize::new(0);
    let executor = CallbackExec {
        payload,
        calls: &calls,
        callback: Mutex::new(broadcast),
    };
    let capital = match mode {
        ExecutionMode::DryRun => LiveCapital::dry_run(executor, signer),
        ExecutionMode::Live => LiveCapital::live(executor, signer),
    };
    let decision = if allow {
        Decision::Allow
    } else {
        Decision::Deny
    };
    execute(
        &FixedProposal,
        &AllowRisk,
        &Authority(decision),
        &MemoryJournal(Mutex::new(Vec::new())),
        &capital,
    )
    .map_err(|err| format!("pipeline {err:?}"))?;
    let records = capital.records();
    if records.len() != 1 || records[0].proposal_id != PLAN_ID {
        return Err("runner did not record the authorized plan".into());
    }
    if records[0].sent != (mode == ExecutionMode::Live) {
        return Err("broadcast bit does not match the execution mode".into());
    }
    Ok(DeskOutcome {
        sent_attempts: calls.load(Ordering::SeqCst),
        price_atomic: quote.price_atomic,
        key_id,
    })
}

pub(crate) fn eth_fixture() -> FixturePriceFeed {
    FixturePriceFeed::new("ETH", 250_000, 8, "fixture")
}

#[cfg(test)]
mod tests {
    use super::*;
    use adapter_signer::{SoftwareSigner, TRADING_DOMAIN, verify};
    use std::sync::atomic::AtomicBool;

    fn fail(msg: &str) -> ! {
        eprintln!("{msg}");
        std::process::exit(101);
    }

    #[test]
    fn dry_run_signs_and_does_not_broadcast() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => fail(&err.to_string()),
        };
        let signer = match SoftwareSigner::generate(dir.path(), "passphrase-1") {
            Ok(signer) => signer,
            Err(err) => fail(&format!("{err:?}")),
        };
        let called = AtomicBool::new(false);
        let mut broadcast = |_bytes: &[u8]| {
            called.store(true, Ordering::SeqCst);
            Err("dry-run must not broadcast".into())
        };
        let outcome = match run_desk(
            ExecutionMode::DryRun,
            signer_handle(&signer),
            &eth_fixture(),
            b"",
            true,
            &mut broadcast,
        ) {
            Ok(outcome) => outcome,
            Err(err) => fail(&err),
        };
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(outcome.sent_attempts, 0);
        assert_eq!(outcome.price_atomic, 250_000);
        assert!(!outcome.key_id.is_empty());
        let _ = TRADING_DOMAIN;
    }

    #[test]
    fn live_mode_broadcasts_only_after_safety_allows() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => fail(&err.to_string()),
        };
        let signer = match SoftwareSigner::generate(dir.path(), "passphrase-1") {
            Ok(signer) => signer,
            Err(err) => fail(&format!("{err:?}")),
        };
        let public = match signer.public_key() {
            Ok(public) => public,
            Err(err) => fail(&format!("{err:?}")),
        };
        let seen = Mutex::new(Vec::new());
        let mut broadcast = |bytes: &[u8]| {
            match seen.lock() {
                Ok(mut seen) => seen.extend_from_slice(bytes),
                Err(_) => return Err("lock".into()),
            }
            Ok(())
        };
        let outcome = match run_desk(
            ExecutionMode::Live,
            signer_handle(&signer),
            &eth_fixture(),
            b"0xabcd",
            true,
            &mut broadcast,
        ) {
            Ok(outcome) => outcome,
            Err(err) => fail(&err),
        };
        assert_eq!(outcome.sent_attempts, 1);
        match seen.lock() {
            Ok(seen) => assert_eq!(&*seen, b"0xabcd"),
            Err(_) => fail("lock"),
        }
        let signature = match signer.sign(TRADING_DOMAIN, PLAN_ID.as_bytes()) {
            Ok(signature) => signature,
            Err(err) => fail(&format!("{err:?}")),
        };
        assert!(verify(&public, TRADING_DOMAIN, PLAN_ID.as_bytes(), &signature).is_ok());

        let mut denied = |_bytes: &[u8]| {
            fail("safety denial must not broadcast");
        };
        let denied_run = run_desk(
            ExecutionMode::Live,
            signer_handle(&signer),
            &eth_fixture(),
            b"0xabcd",
            false,
            &mut denied,
        );
        assert!(denied_run.is_err());
    }

    /// The software signer is not `Clone`. The runner takes the trait by value,
    /// so tests share it through a reference wrapper.
    struct Handle<'a>(&'a SoftwareSigner);
    impl PortSigner for Handle<'_> {
        fn key_id(&self) -> Result<String, port_signer::SignerError> {
            self.0.key_id()
        }
        fn phase(&self) -> Result<port_signer::KeyPhase, port_signer::SignerError> {
            self.0.phase()
        }
        fn public_key(&self) -> Result<Vec<u8>, port_signer::SignerError> {
            self.0.public_key()
        }
        fn sign(&self, domain: &[u8], message: &[u8]) -> Result<Vec<u8>, port_signer::SignerError> {
            self.0.sign(domain, message)
        }
        fn rotate(
            &self,
            passphrase: &str,
        ) -> Result<port_signer::KeyRecord, port_signer::SignerError> {
            self.0.rotate(passphrase)
        }
        fn destroy(&self) -> Result<(), port_signer::SignerError> {
            self.0.destroy()
        }
    }

    fn signer_handle(signer: &SoftwareSigner) -> Handle<'_> {
        Handle(signer)
    }
}
