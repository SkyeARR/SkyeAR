//! Journal contract used before a plan is sealed.
#![forbid(unsafe_code)]

use port_driving::{PipelineError, Proposal};

#[doc = "Contract for execution journal."] pub trait ExecutionJournal {
    #[doc = "Record authorized."] fn record_authorized(&self, proposal: &Proposal) -> Result<(), PipelineError>;
}
