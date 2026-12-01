//! Regime service implementing command/query split, hysteresis, persistence, and lifecycle.

use crate::command::{RegimeOutcome, UpdateRegime};
use crate::config::RegimeConfig;
use crate::error::RegimeError;
use crate::event::RegimeEvent;
use crate::policy::RegimeRules;
use crate::projection::{RegimeContext, RegimeState, RegimeTransition};
use crate::projection::{RegimeContext, RegimeKind, RegimeState, RegimeTransition};
use crate::snapshot::RegimeSnapshot;
use crate::status::build_status;
use core_journal::{EventEnvelope, Journal, SchemaId};
use core_lifecycle::{Lifecycle, LifecycleError, LifecycleGate, LifecycleState, ShutdownReport, ShutdownRequest};
use core_observability::ComponentStatus;
use core_policy::PolicyDocument;
use core_resilience::{Cancellation, CommandContext};
use core_store::AtomicStore;
use core_time::{BoxFuture, Clock, MonotonicInstant};
use core_types::{EventId, OperationKind};
use std::sync::{Arc, Mutex};

/// Service managing regime detection with hysteresis confirmation and durable state.
pub struct RegimeService<J, S, C>
where
    J: Journal<RegimeEvent>,
    S: AtomicStore<RegimeSnapshot>,
    C: Clock,
{
    config: RegimeConfig,
    journal: Arc<J>,
    store: Arc<S>,
    clock: Arc<C>,
    started_at: MonotonicInstant,
    lifecycle: Arc<LifecycleGate>,
    state: Mutex<RegimeState>,
}

impl<J, S, C> RegimeService<J, S, C>
where
    J: Journal<RegimeEvent>,
    S: AtomicStore<RegimeSnapshot>,
    C: Clock,
{
    /// Constructs a new [`RegimeService`] after validating its policy.
    pub fn new(
        config: RegimeConfig,
        journal: Arc<J>,
        store: Arc<S>,
        clock: Arc<C>,
    ) -> Result<Self, RegimeError> {
        config.policy.validate()?;
        let started_at = clock.now().mono;
        Ok(Self {
            config,
            journal,
            store,
            clock,
            started_at,
            lifecycle: Arc::new(LifecycleGate::new()),
            state: Mutex::new(RegimeState::default()),
        })
    }

    /// Evaluates a pressure reading, persisting snapshots and journaling transitions before publishing.
    pub async fn update(
        &self,
        command: UpdateRegime,
        context: CommandContext,
    ) -> Result<RegimeOutcome, RegimeError> {
        let _guard = self.lifecycle.enter()?;
        if context.cancellation.is_cancelled() {
            return Err(RegimeError::Cancelled);
        }
        let now = self.clock.now();
        if context.deadline.is_expired(now.mono) {
            return Err(RegimeError::Timeout);
        }

        let target = RegimeRules::classify(&self.config.policy, command.pressure_ppm);
        let (previous, next_snapshot, transition_event, outcome) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut next_state = RegimeSnapshot::from_state(&guard).into_state()?;
            next_state.last_pressure_ppm = Some(command.pressure_ppm);
            next_state.last_success = Some(now.wall);

            let previous = next_state.current;
            let mut transitioned = false;

            if target == next_state.current {
                next_state.pending = None;
                next_state.pending_confirmations = 0;
            } else {
                if next_state.pending == Some(target) {
                    next_state.pending_confirmations =
                        next_state.pending_confirmations.saturating_add(1);
                } else {
                    next_state.pending = Some(target);
                    next_state.pending_confirmations = 1;
                }
                if next_state.pending_confirmations >= self.config.policy.confirmation_count {
                    next_state.current = target;
                    next_state.pending = None;
                    next_state.pending_confirmations = 0;
                    transitioned = true;
                    let _ = next_state.history.push_back(RegimeTransition {
                        from: previous,
                        to: target,
                        pressure_ppm: command.pressure_ppm,
                        at: now.wall,
                    });
                }
            }

            let event = if transitioned {
                Some(RegimeEvent::RegimeChanged {
                    from: previous,
                    to: next_state.current,
                    pressure_ppm: command.pressure_ppm,
                    confirmations: self.config.policy.confirmation_count,
                })
            } else {
                None
            };

            let outcome = RegimeOutcome {
                previous,
                current: next_state.current,
                transitioned,
                pending_confirmations: next_state.pending_confirmations,
            };
            (previous, RegimeSnapshot::from_state(&next_state), event, outcome)
        };

        self.store
            .save(&next_snapshot, context.deadline, &context.cancellation)
            .await?;

        if let Some(payload) = transition_event {
            let schema = SchemaId::parse("regime.v1")?;
            let envelope = EventEnvelope {
                schema,
                event_id: EventId::new_generated(),
                operation_id: context.operation_id,
                correlation_id: context.correlation_id,
                component: self.config.component.clone(),
                operation: OperationKind::Assess,
                wall_time: now.wall,
                sequence: None,
                payload,
                commitment: None,
            };
            self.journal
                .append(&envelope, context.deadline, &context.cancellation)
                .await?;
        }

        let committed_state = next_snapshot.into_state()?;
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = committed_state;
        }
        let _ = previous;
        Ok(outcome)
    }

    /// Returns a read-only projection of the current regime state.
    pub fn context(&self) -> RegimeContext {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).context()
    }

    /// Returns a read-only [`ComponentStatus`] projection.
    pub fn status(&self) -> ComponentStatus {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        build_status(
            &self.config.component,
            self.lifecycle.state(),
            self.clock.elapsed(self.started_at),
            self.lifecycle.active_operations(),
            &guard,
        )
    }
}

impl<J, S, C> Lifecycle for RegimeService<J, S, C>
where
    J: Journal<RegimeEvent>,
    S: AtomicStore<RegimeSnapshot>,
    C: Clock,
{
    fn state(&self) -> LifecycleState {
        self.lifecycle.state()
    }

    fn start<'a>(
        &'a self,
        cancellation: &'a Cancellation,
    ) -> BoxFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(LifecycleError::Cancelled);
            }
            self.lifecycle.mark_running()
        })
    }

    fn shutdown(
        &self,
        request: ShutdownRequest,
    ) -> BoxFuture<'_, Result<ShutdownReport, LifecycleError>> {
    fn shutdown<'a>(
        &'a self,
        request: ShutdownRequest,
    ) -> BoxFuture<'a, Result<ShutdownReport, LifecycleError>> {
        Box::pin(async move {
            self.lifecycle
                .shutdown_with(request, || async { Ok(()) })
                .await
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::projection::RegimeKind;
    use core_fixed::Ppm;
    use core_journal::{BatchReceipt, JournalError, JournalQuery, JournalReceipt};
    use core_policy::{PolicyVersion, RegimePolicy};
    use core_resilience::Deadline;
    use core_store::{LoadedSnapshot, SnapshotOrigin, SnapshotReceipt, StoreError};
    use core_time::{ManualClock, TimePoint};
    use core_types::{ComponentId, OperationId, WallTimeMs};
    use std::time::Duration;

    struct MemJournal(Mutex<Vec<EventEnvelope<RegimeEvent>>>);
    impl Journal<RegimeEvent> for MemJournal {
        fn append<'a>(
            &'a self,
            event: &'a EventEnvelope<RegimeEvent>,
            _deadline: Deadline,
            _cancellation: &'a Cancellation,
        ) -> BoxFuture<'a, Result<JournalReceipt, JournalError>> {
            Box::pin(async move {
                let mut g = self.0.lock().unwrap();
                let seq = (g.len() as u64) + 1;
                g.push(event.clone());
                Ok(JournalReceipt {
                    event_id: event.event_id.clone(),
                    sequence: seq,
                })
            })
        }
        fn append_batch<'a>(
            &'a self,
            _events: &'a [EventEnvelope<RegimeEvent>],
            _deadline: Deadline,
            _cancellation: &'a Cancellation,
        ) -> BoxFuture<'a, Result<BatchReceipt, JournalError>> {
            Box::pin(async move {
                Ok(BatchReceipt {
                    count: 0,
                    first_sequence: None,
                    last_sequence: None,
                })
            })
        }
        fn query<'a>(
            &'a self,
            _query: JournalQuery,
            _deadline: Deadline,
            _cancellation: &'a Cancellation,
        ) -> BoxFuture<'a, Result<Vec<EventEnvelope<RegimeEvent>>, JournalError>> {
            Box::pin(async move { Ok(self.0.lock().unwrap().clone()) })
        }
    }

    struct MemStore(Mutex<Option<RegimeSnapshot>>);
    impl AtomicStore<RegimeSnapshot> for MemStore {
        fn load<'a>(
            &'a self,
            _deadline: Deadline,
            _cancellation: &'a Cancellation,
        ) -> BoxFuture<'a, Result<Option<LoadedSnapshot<RegimeSnapshot>>, StoreError>> {
            Box::pin(async move {
                Ok(self.0.lock().unwrap().clone().map(|snapshot| LoadedSnapshot {
                    snapshot,
                    origin: SnapshotOrigin::Primary,
                    version: 1,
                }))
            })
        }
        fn save<'a>(
            &'a self,
            snapshot: &'a RegimeSnapshot,
            _deadline: Deadline,
            _cancellation: &'a Cancellation,
        ) -> BoxFuture<'a, Result<SnapshotReceipt, StoreError>> {
            Box::pin(async move {
                *self.0.lock().unwrap() = Some(snapshot.clone());
                Ok(SnapshotReceipt {
                    version: 1,
                    bytes_written: 64,
                })
            })
        }
    }

    #[tokio::test]
    async fn hysteresis_requires_configured_confirmations() {
        let clock = Arc::new(ManualClock::new(TimePoint {
            wall: WallTimeMs::new(1_000),
            mono: MonotonicInstant::from_nanos(0),
        }));
        let journal = Arc::new(MemJournal(Mutex::new(Vec::new())));
        let store = Arc::new(MemStore(Mutex::new(None)));
        let svc = RegimeService::new(
            RegimeConfig {
                component: ComponentId::parse("regime").unwrap(),
                policy: RegimePolicy {
                    version: PolicyVersion(1),
                    confirmation_count: 2,
                    elevated_pressure_ppm: Ppm::new(600_000).unwrap(),
                },
                persistence_timeout: Duration::from_secs(2),
                journal_timeout: Duration::from_secs(2),
            },
            Arc::clone(&journal),
            store,
            Arc::clone(&clock),
        )
        .unwrap();

        let cancel = Cancellation::new();
        svc.start(&cancel).await.unwrap();

        let ctx = || CommandContext {
            operation_id: OperationId::new_generated(),
            correlation_id: None,
            deadline: Deadline::after(clock.as_ref(), Duration::from_secs(5)),
            cancellation: cancel.clone(),
        };

        let first = svc
            .update(
                UpdateRegime {
                    pressure_ppm: Ppm::new(700_000).unwrap(),
                },
                ctx(),
            )
            .await
            .unwrap();
        assert!(!first.transitioned);
        assert_eq!(first.current, RegimeKind::Calm);
        assert_eq!(first.pending_confirmations, 1);

        let second = svc
            .update(
                UpdateRegime {
                    pressure_ppm: Ppm::new(700_000).unwrap(),
                },
                ctx(),
            )
            .await
            .unwrap();
        assert!(second.transitioned);
        assert_eq!(second.current, RegimeKind::Elevated);
        assert_eq!(journal.0.lock().unwrap().len(), 1);
    }
}
