#![forbid(unsafe_code)]

use port_driving::{PipelineError, Proposal};

pub trait ExecutionJournal {
    fn record_authorized(&self, proposal: &Proposal) -> Result<(), PipelineError>;
}
