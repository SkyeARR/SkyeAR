//! Chain-neutral execution safety port.
//!
//! Defines fail-closed safety contracts for priority-cost limits, adversarial-ordering
//! threats, ledger lag, venue integrity, and capital reservations. Concrete checks
//! belong in adapters or domain services; callers depend only on this port.
//!
//! Posture: Chain-neutral safety contract. A pass here is not AuthorizedPlan and is not a broadcast. skye does not call this file.

use std::error::Error;
use std::fmt;
use std::time::Duration;

/// Port revision reported by `SafetyPortStatus`.
pub const VERSION: &str = "2.0-rust";
/// One part per million. Thresholds in this port are integer multiples of this scale.
pub const PPM_SCALE: i64 = 1_000_000;

/// Whether a safety check allowed the operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SafetyVerdict {
    /// Every required check passed.
    Approved,
    /// At least one check refused the operation.
    Rejected,
}

/// Why a safety check approved or refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SafetyReason {
    /// No check refused.
    AllPassed,
    /// The proposed priority cost exceeds the allowed ceiling.
    PriorityCostCeilingBreach,
    /// The order of operations looks adversarial.
    AdversarialOrderingThreat,
    /// The local ledger is too far behind the reference.
    LedgerLagExceeded,
    /// The venue failed its integrity check.
    VenueIntegrityFailure,
    /// Not enough capital remains for the reservation.
    CapitalInsufficient,
    /// Another reservation already holds the requested capital.
    ReservationContention,
    /// The request itself is not usable.
    InvalidInput,
    /// A required guard could not be reached.
    GuardUnavailable,
    /// A guard failed and the result is fail-closed.
    GuardError,
    /// The port is shutting down.
    ShuttingDown,
}

/// One safety decision: verdict, reason, and a short detail string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SafetyDecision {
    /// Approved or rejected.
    pub verdict: SafetyVerdict,
    /// The reason that produced `verdict`.
    pub reason: SafetyReason,
    /// A bounded human-readable detail. Empty when approved.
    pub detail: String,
}
impl SafetyDecision {
    /// An approval with an empty detail.
    pub fn approved() -> Self {
        Self { verdict: SafetyVerdict::Approved,
            reason: SafetyReason::AllPassed, detail: String::new() }
    }
    /// A rejection. `detail` is truncated to 256 bytes on a char boundary.
    pub fn rejected(reason: SafetyReason, detail: impl Into<String>) -> Self {
        Self { verdict: SafetyVerdict::Rejected, reason, detail: bounded(detail.into(), 256) }
    }
    /// True when the verdict is `Approved`.
    pub fn is_approved(&self) -> bool { self.verdict == SafetyVerdict::Approved }
}

/// Class of a port error. Callers use this to decide retry and fail-closed mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// The caller sent a request the port will not interpret.
    InvalidInput,
    /// A dependency the check needs did not answer.
    Dependency,
    /// A bounded table or reservation set is full.
    Capacity,
    /// The port is shutting down.
    ShuttingDown,
    /// An internal failure. Treat as fail-closed.
    Internal,
}
/// A port error with a class, a bounded message, and a retry flag.
#[derive(Clone, Debug)]
pub struct SafetyError {
    /// Why the call failed.
    pub kind: ErrorKind,
    /// Bounded description of the failure.
    pub message: String,
    /// True when the same call may succeed later.
    pub retryable: bool,
}
impl SafetyError {
    /// Builds an error and truncates `message` to 512 bytes on a char boundary.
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

/// Inputs for the priority-cost ceiling check.
#[derive(Clone, Debug)]
pub struct PriorityCostCheck {
    /// Cost the caller wants to pay, in atomic units.
    pub proposed_cost_atomic: u128,
    /// Capital the caller believes is free, in atomic units.
    pub available_capital_atomic: u128,
    /// Caller-chosen id for this check. Not a secret.
    pub operation_id: String,
}
/// Inputs for the adversarial-ordering check.
#[derive(Clone, Debug)]
pub struct OrderingThreatCheck {
    /// Asset the ordering applies to.
    pub asset_id: String,
    /// Position in the local ledger the caller wants to act at.
    pub ledger_position: u64,
    /// Venue, when the check is venue-specific.
    pub venue_id: Option<String>,
    /// Caller-chosen id for this check.
    pub operation_id: String,
}
/// Inputs for the ledger-lag check.
#[derive(Clone, Debug)]
pub struct LedgerLagCheck {
    /// The local ledger position.
    pub local_position: u64,
    /// The trusted reference position.
    pub reference_position: u64,
    /// Time since the reference was observed, when known.
    pub observed_elapsed: Option<Duration>,
}
/// Inputs for the venue-integrity check.
#[derive(Clone, Debug)]
pub struct VenueIntegrityCheck {
    /// Venue being checked.
    pub venue_id: String,
    /// Asset on that venue.
    pub asset_id: String,
    /// Caller-chosen id for this check.
    pub operation_id: String,
}
/// Request to hold capital for one operation.
#[derive(Clone, Debug)]
pub struct CapitalReservationRequest {
    /// Operation that will own the reservation.
    pub operation_id: String,
    /// Amount to hold, in atomic units.
    pub amount_atomic: u128,
    /// Capital the caller believes is free.
    pub available_capital_atomic: u128,
    /// How long the hold may last.
    pub ttl: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
/// Opaque id of one capital reservation. Release uses this, not the amount.
pub struct ReservationId(String);
impl ReservationId {
    /// Accepts a non-empty id of at most 256 bytes with no ASCII controls.
    pub fn parse(value: impl Into<String>) -> Result<Self, SafetyError> {
        let value = value.into();
        if value.trim().is_empty() || value.len() > 256
            || value.bytes().any(|byte| byte.is_ascii_control()) {
            Err(SafetyError::new(ErrorKind::InvalidInput,
                "reservation identifier is invalid", false))
        } else { Ok(Self(value)) }
    }
    /// The id text.
    pub fn as_str(&self) -> &str { &self.0 }
}

/// A capital hold that was accepted.
#[derive(Clone, Debug)]
pub struct CapitalReservation {
    /// Id to pass to `release_capital`.
    pub reservation_id: ReservationId,
    /// Operation that owns the hold.
    pub operation_id: String,
    /// Amount held, in atomic units.
    pub amount_atomic: u128,
}
/// Result of `reserve_capital`.
#[derive(Clone, Debug)]
pub struct ReservationDecision {
    /// Whether the hold was accepted.
    pub decision: SafetyDecision,
    /// Present only when `decision` is approved.
    pub reservation: Option<CapitalReservation>,
}
impl ReservationDecision {
    /// An approval that carries the hold.
    pub fn approved(reservation: CapitalReservation) -> Self {
        Self { decision: SafetyDecision::approved(), reservation: Some(reservation) }
    }
    /// A rejection with no hold.
    pub fn rejected(reason: SafetyReason, detail: impl Into<String>) -> Self {
        Self { decision: SafetyDecision::rejected(reason, detail), reservation: None }
    }
}

/// Capital figures after reservations.
#[derive(Clone, Debug)]
pub struct AvailableCapital {
    /// Balance before reservations.
    pub wallet_balance_atomic: u128,
    /// Sum of active holds.
    pub reserved_atomic: u128,
    /// Balance minus holds. This is what a new reservation may use.
    pub available_atomic: u128,
}
/// Point-in-time status of a safety port.
#[derive(Clone, Debug)]
pub struct SafetyPortStatus {
    /// Implementation name.
    pub component: String,
    /// `VERSION` of the port the implementation speaks.
    pub version: String,
    /// False when the implementation cannot serve checks.
    pub healthy: bool,
    /// True after shutdown has started.
    pub shutting_down: bool,
    /// Number of holds still outstanding.
    pub active_reservations: usize,
    /// Sum of outstanding holds, in atomic units.
    pub reserved_atomic: u128,
    /// Configured maximum ledger lag, in milliseconds.
    pub ledger_lag_threshold_ms: u64,
    /// Checks served since start.
    pub checks_total: u64,
    /// Checks that returned a rejection.
    pub rejections_total: u64,
    /// Wall-clock milliseconds when this status was taken.
    pub wall_ms: u64,
}

/// Fail-closed execution checks. A missing dependency is a rejection or an error, never an approval.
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

    /// Current counters and health. Must not fail open by omitting a field.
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
