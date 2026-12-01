//! Component lifecycle state machine, operation gating, and coordinated shutdown.

#![forbid(unsafe_code)]

use core_error::{ClassifiedError, FailureClass};
use core_time::{BoxFuture, Cancellation};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{Notify, watch};
use serde::{Deserialize, Serialize};

/// Lifecycle state of a managed component.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LifecycleState {
    /// Constructed, not yet started.
    Created,
    /// Startup sequence in progress.
    Starting,
    /// Ready and accepting operations.
    Running,
    /// Rejecting new operations and waiting for in-flight work.
    Draining,
    /// Flushing buffers and persisting final state.
    Flushing,
    /// Cleanly stopped; terminal state.
    Stopped,
    /// Failed during startup, runtime, or shutdown; terminal state.
    Failed,
}

/// Request parameters for coordinated shutdown.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShutdownRequest {
    /// Human-readable reason for shutdown.
    pub reason: String,
    /// Maximum duration to wait for in-flight operations to drain.
    pub drain_timeout: Duration,
}

/// Summary produced once shutdown completes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShutdownReport {
    /// Number of operations still active when drain finished or timed out.
    pub remaining_operations: u64,
    /// Whether all in-flight operations drained before the timeout.
    pub drained_cleanly: bool,
}

/// Errors returned by [`Lifecycle`] and [`LifecycleGate`].
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum LifecycleError {
    /// Component is not in [`LifecycleState::Running`] and cannot accept new work.
    #[error("component is shutting down or not running (state: {state:?})")]
    NotRunning {
        /// Current lifecycle state.
        state: LifecycleState,
    },
    /// Invalid state transition was attempted.
    #[error("invalid lifecycle transition from {from:?}")]
    InvalidTransition {
        /// State prior to the attempted transition.
        from: LifecycleState,
    },
    /// Operation was cancelled during startup or shutdown.
    #[error("lifecycle operation cancelled")]
    Cancelled,
}

impl ClassifiedError for LifecycleError {
    fn class(&self) -> FailureClass {
        match self {
            Self::NotRunning { .. } => FailureClass::ShuttingDown,
            Self::InvalidTransition { .. } => FailureClass::Conflict,
            Self::Cancelled => FailureClass::Cancelled,
        }
    }

    fn retryable(&self) -> bool {
        false
    }
}

/// Managed component lifecycle contract.
pub trait Lifecycle: Send + Sync {
    /// Returns the current [`LifecycleState`].
    fn state(&self) -> LifecycleState;

    /// Transitions the component from `Created` to `Running`.
    fn start<'a>(
        &'a self,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<(), LifecycleError>>;

    /// Performs idempotent coordinated shutdown, awaiting active operations.
    fn shutdown(
        &self,
        request: ShutdownRequest,
    ) -> BoxFuture<'_, Result<ShutdownReport, LifecycleError>>;
}

/// Coordinates operation admission, active-operation counting, and idempotent shutdown.
#[derive(Debug)]
pub struct LifecycleGate {
    state: Mutex<LifecycleState>,
    active_operations: AtomicU64,
    drained_notify: Notify,
    shutdown_tx: watch::Sender<Option<Result<ShutdownReport, LifecycleError>>>,
    shutdown_rx: watch::Receiver<Option<Result<ShutdownReport, LifecycleError>>>,
}

impl Default for LifecycleGate {
    fn default() -> Self {
        Self::new()
    }
}

impl LifecycleGate {
    /// Creates a new gate in [`LifecycleState::Created`].
    pub fn new() -> Self {
        let (shutdown_tx, shutdown_rx) = watch::channel(None);
        Self {
            state: Mutex::new(LifecycleState::Created),
            active_operations: AtomicU64::new(0),
            drained_notify: Notify::new(),
            shutdown_tx,
            shutdown_rx,
        }
    }

    /// Returns the current [`LifecycleState`].
    pub fn state(&self) -> LifecycleState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the number of currently active operations.
    pub fn active_operations(&self) -> u64 {
        self.active_operations.load(Ordering::Acquire)
    }

    /// Marks the gate as [`LifecycleState::Running`].
    pub fn mark_running(&self) -> Result<(), LifecycleError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match *guard {
            LifecycleState::Created | LifecycleState::Starting => {
                *guard = LifecycleState::Running;
                Ok(())
            }
            other => Err(LifecycleError::InvalidTransition { from: other }),
        }
    }

    /// Enters an operation if the gate is [`LifecycleState::Running`].
    pub fn enter(self: &Arc<Self>) -> Result<OperationGuard, LifecycleError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != LifecycleState::Running {
            return Err(LifecycleError::NotRunning { state: *guard });
        }
        self.active_operations.fetch_add(1, Ordering::AcqRel);
        drop(guard);
        Ok(OperationGuard {
            gate: Arc::clone(self),
        })
    }

    /// Drains active operations, runs `flush`, and stores one terminal shutdown result.
    /// Concurrent callers await the same terminal result; once stopped, the gate never reopens.
    pub async fn shutdown_with<F, Fut>(
        &self,
        request: ShutdownRequest,
        flush: F,
    ) -> Result<ShutdownReport, LifecycleError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), LifecycleError>>,
    {
        let is_leader = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match *guard {
                LifecycleState::Created
                | LifecycleState::Starting
                | LifecycleState::Running => {
                    *guard = LifecycleState::Draining;
                    true
                }
                LifecycleState::Draining
                | LifecycleState::Flushing
                | LifecycleState::Stopped
                | LifecycleState::Failed => false,
            }
        };

        if !is_leader {
            let mut rx = self.shutdown_rx.clone();
            loop {
                if let Some(result) = rx.borrow().clone() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return Err(LifecycleError::Cancelled);
                }
            }
        }

        let drained_cleanly = tokio::time::timeout(request.drain_timeout, async {
            while self.active_operations.load(Ordering::Acquire) > 0 {
                self.drained_notify.notified().await;
            }
        })
        .await
        .is_ok();

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = LifecycleState::Flushing;
        }

        let remaining = self.active_operations.load(Ordering::Acquire);
        let final_result = match flush().await {
            Ok(()) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                *guard = LifecycleState::Stopped;
                Ok(ShutdownReport {
                    remaining_operations: remaining,
                    drained_cleanly,
                })
            }
            Err(err) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                *guard = LifecycleState::Failed;
                Err(err)
            }
        };

        let _ = self.shutdown_tx.send(Some(final_result.clone()));
        final_result
    }
}

/// RAII guard tracking an in-flight operation.
#[derive(Debug)]
pub struct OperationGuard {
    gate: Arc<LifecycleGate>,
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if self.gate.active_operations.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.gate.drained_notify.notify_waiters();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gate_rejects_after_drain_and_is_idempotent() {
        let gate = Arc::new(LifecycleGate::new());
        gate.mark_running().unwrap();
        let op = gate.enter().unwrap();
        assert_eq!(gate.active_operations(), 1);
        drop(op);
        assert_eq!(gate.active_operations(), 0);

        let report = gate
            .shutdown_with(
                ShutdownRequest {
                    reason: "test".to_owned(),
                    drain_timeout: Duration::from_millis(50),
                },
                || async { Ok(()) },
            )
            .await
            .unwrap();
        assert!(report.drained_cleanly);
        assert_eq!(gate.state(), LifecycleState::Stopped);
        assert!(gate.enter().is_err());
        assert!(gate.mark_running().is_err());
    }
}
