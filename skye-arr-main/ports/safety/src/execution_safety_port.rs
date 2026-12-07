//! Chain-neutral execution safety port.
//!
//! Defines fail-closed safety contracts for priority-cost limits, adversarial-ordering
//! threats, ledger lag, venue integrity, and capital reservations. Concrete checks
//! belong in adapters or domain services; callers depend only on this port.

use std::error::Error;
use std::fmt;
use std::time::Duration;

pub const VERSION: &str = "2.0-rust";
pub const PPM_SCALE: i64 = 1_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SafetyVerdict { Approved, Rejected }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SafetyReason {
    AllPassed,
    PriorityCostCeilingBreach,
    AdversarialOrderingThreat,
    LedgerLagExceeded,
    VenueIntegrityFailure,
    CapitalInsufficient,
    ReservationContention,
    InvalidInput,
    GuardUnavailable,
    GuardError,
    ShuttingDown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SafetyDecision {
    pub verdict: SafetyVerdict,
    pub reason: SafetyReason,
    pub detail: String,
}
impl SafetyDecision {
    pub fn approved() -> Self {
        Self { verdict: SafetyVerdict::Approved,
            reason: SafetyReason::AllPassed, detail: String::new() }
    }
    pub fn rejected(reason: SafetyReason, detail: impl Into<String>) -> Self {
        Self { verdict: SafetyVerdict::Rejected, reason, detail: bounded(detail.into(), 256) }
    }
    pub fn is_approved(&self) -> bool { self.verdict == SafetyVerdict::Approved }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind { InvalidInput, Dependency, Capacity, ShuttingDown, Internal }
#[derive(Clone, Debug)]
pub struct SafetyError {
    pub kind: ErrorKind,
    pub message: String,
    pub retryable: bool,
}
impl SafetyError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        Self { kind, message: bounded(message.into(), 512), retryable }
    }
}
impl fmt::Display for SafetyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}
impl Error for SafetyError {}

#[derive(Clone, Debug)]
pub struct PriorityCostCheck {
    pub proposed_cost_atomic: u128,
    pub available_capital_atomic: u128,
    pub operation_id: String,
}
#[derive(Clone, Debug)]
pub struct OrderingThreatCheck {
    pub asset_id: String,
    pub ledger_position: u64,
    pub venue_id: Option<String>,
    pub operation_id: String,
}
#[derive(Clone, Debug)]
pub struct LedgerLagCheck {
    pub local_position: u64,
    pub reference_position: u64,
    pub observed_elapsed: Option<Duration>,
}
#[derive(Clone, Debug)]
pub struct VenueIntegrityCheck {
    pub venue_id: String,
    pub asset_id: String,
    pub operation_id: String,
}
#[derive(Clone, Debug)]
pub struct CapitalReservationRequest {
    pub operation_id: String,
    pub amount_atomic: u128,
    pub available_capital_atomic: u128,
    pub ttl: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ReservationId(String);
impl ReservationId {
    pub fn parse(value: impl Into<String>) -> Result<Self, SafetyError> {
        let value = value.into();
        if value.trim().is_empty() || value.len() > 256
            || value.bytes().any(|byte| byte.is_ascii_control()) {
            Err(SafetyError::new(ErrorKind::InvalidInput,
                "reservation identifier is invalid", false))
        } else { Ok(Self(value)) }
    }
    pub fn as_str(&self) -> &str { &self.0 }
}

#[derive(Clone, Debug)]
pub struct CapitalReservation {
    pub reservation_id: ReservationId,
    pub operation_id: String,
    pub amount_atomic: u128,
}
#[derive(Clone, Debug)]
pub struct ReservationDecision {
    pub decision: SafetyDecision,
    pub reservation: Option<CapitalReservation>,
}
impl ReservationDecision {
    pub fn approved(reservation: CapitalReservation) -> Self {
        Self { decision: SafetyDecision::approved(), reservation: Some(reservation) }
    }
    pub fn rejected(reason: SafetyReason, detail: impl Into<String>) -> Self {
        Self { decision: SafetyDecision::rejected(reason, detail), reservation: None }
    }
}

#[derive(Clone, Debug)]
pub struct AvailableCapital {
    pub wallet_balance_atomic: u128,
    pub reserved_atomic: u128,
    pub available_atomic: u128,
}
#[derive(Clone, Debug)]
pub struct SafetyPortStatus {
    pub component: String,
    pub version: String,
    pub healthy: bool,
    pub shutting_down: bool,
    pub active_reservations: usize,
    pub reserved_atomic: u128,
    pub ledger_lag_threshold_ms: u64,
    pub checks_total: u64,
    pub rejections_total: u64,
    pub wall_ms: u64,
}

pub trait ExecutionSafetyPort: Send + Sync + 'static {
    /// Validates that a proposed priority or auction cost is acceptable.
    ///
    /// Implementations must fail closed: uncertainty returns `Rejected` or `Err`.
    fn validate_priority_cost(
        &self,
        request: &PriorityCostCheck,
    ) -> Result<SafetyDecision, SafetyError>;

    /// Detects probable adversarial ordering around the requested asset and position.
    fn detect_ordering_threat(
        &self,
        request: &OrderingThreatCheck,
    ) -> Result<SafetyDecision, SafetyError>;

    /// Validates local ledger freshness against a trusted reference.
    fn validate_ledger_lag(
        &self,
        request: &LedgerLagCheck,
    ) -> Result<SafetyDecision, SafetyError>;

    /// Validates venue/pool integrity for the requested asset.
    fn validate_venue_integrity(
        &self,
        request: &VenueIntegrityCheck,
    ) -> Result<SafetyDecision, SafetyError>;

    /// Reserves capital atomically for one operation.
    ///
    /// The returned reservation ID, not an amount, must be used for release. This
    /// prevents unrelated operations with equal amounts from unlocking each other.
    fn reserve_capital(
        &self,
        request: &CapitalReservationRequest,
    ) -> Result<ReservationDecision, SafetyError>;

    /// Releases an existing capital reservation. Implementations should be idempotent.
    fn release_capital(
        &self,
        reservation_id: &ReservationId,
    ) -> Result<(), SafetyError>;

    /// Updates the configured lag threshold through a validated control-plane call.
    fn update_ledger_lag_threshold(
        &self,
        threshold: Duration,
    ) -> Result<(), SafetyError>;

    /// Computes available capital after active reservations and safety reserves.
    fn available_capital(
        &self,
        wallet_balance_atomic: u128,
    ) -> Result<AvailableCapital, SafetyError>;

    fn status(&self) -> SafetyPortStatus;
}

/// Runs the four stateless guards in deterministic fail-closed order.
pub fn evaluate_all<P: ExecutionSafetyPort + ?Sized>(
    port: &P,
    priority: &PriorityCostCheck,
    ordering: &OrderingThreatCheck,
    lag: &LedgerLagCheck,
    venue: &VenueIntegrityCheck,
) -> Result<SafetyDecision, SafetyError> {
    for result in [
        port.validate_priority_cost(priority),
        port.detect_ordering_threat(ordering),
        port.validate_ledger_lag(lag),
        port.validate_venue_integrity(venue),
    ] {
        let decision = result?;
        if !decision.is_approved() { return Ok(decision); }
    }
    Ok(SafetyDecision::approved())
}

/// Converts implementation errors into an explicit fail-closed rejection when a
/// command path requires a decision rather than propagating infrastructure errors.
pub fn fail_closed(result: Result<SafetyDecision, SafetyError>) -> SafetyDecision {
    match result {
        Ok(decision) => decision,
        Err(error) => SafetyDecision::rejected(
            if error.kind == ErrorKind::ShuttingDown {
                SafetyReason::ShuttingDown
            } else {
                SafetyReason::GuardError
            },
            error.to_string(),
        ),
    }
}

fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max { return value; }
    let mut end = max;
    while !value.is_char_boundary(end) { end = end.saturating_sub(1); }
    value.truncate(end);
    value
}
