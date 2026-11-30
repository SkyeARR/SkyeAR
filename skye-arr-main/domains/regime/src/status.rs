//! Read-only status projection for [`crate::RegimeService`].

use crate::projection::RegimeState;
use core_lifecycle::LifecycleState;
use core_observability::{ComponentStatus, Health, StatusValue};
use core_types::ComponentId;
use std::collections::BTreeMap;
use std::time::Duration;

pub(crate) fn build_status(
    component: &ComponentId,
    lifecycle: LifecycleState,
    uptime: Duration,
    active_operations: u64,
    state: &RegimeState,
) -> ComponentStatus {
    let health = match lifecycle {
        LifecycleState::Draining | LifecycleState::Flushing => Health::Stopping,
        LifecycleState::Stopped => Health::Stopped,
        LifecycleState::Failed => Health::Unhealthy,
        _ => Health::Healthy,
    };

    let mut details = BTreeMap::new();
    details.insert(
        "regime".to_owned(),
        StatusValue::Text(format!("{:?}", state.current)),
    );
    details.insert(
        "pending_confirmations".to_owned(),
        StatusValue::Uint(u64::from(state.pending_confirmations)),
    );
    details.insert(
        "history_len".to_owned(),
        StatusValue::Uint(state.history.len() as u64),
    );

    ComponentStatus {
        component: component.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        health,
        lifecycle,
        uptime,
        active_operations,
        queue_depth: None,
        last_success: state.last_success,
        last_failure: state.last_failure,
        details,
    }
}
