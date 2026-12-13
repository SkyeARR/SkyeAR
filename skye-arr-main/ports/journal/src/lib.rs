//! Journal contract used before a plan is sealed.
//!
//! Posture: The journal must accept the plan before seal. A journal implementation that drops the record is a failed boot, not a silent send.
#![forbid(unsafe_code)]

use port_driving::{PipelineError, Proposal};

#[doc = "Contract for execution journal."] pub trait ExecutionJournal {
    #[doc = "Record authorized."] fn record_authorized(&self, proposal: &Proposal) -> Result<(), PipelineError>;
}
