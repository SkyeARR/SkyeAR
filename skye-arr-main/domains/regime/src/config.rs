//! Runtime configuration for [`crate::RegimeService`].

use core_policy::RegimePolicy;
use core_types::ComponentId;
use std::time::Duration;

/// Configuration combining validated [`RegimePolicy`] with operational timeouts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegimeConfig {
    /// Component identifier for journaling and status projections.
    pub component: ComponentId,
    /// Validated regime policy thresholds and hysteresis rules.
    pub policy: RegimePolicy,
    /// Timeout for snapshot persistence.
    pub persistence_timeout: Duration,
    /// Timeout for journal appends.
    pub journal_timeout: Duration,
}
