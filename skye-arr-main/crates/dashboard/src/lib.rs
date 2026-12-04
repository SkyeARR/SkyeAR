//! SkyeAR dashboard aggregation crate.
//!
//! Rust port of the v1.5 JS dashboard (`SkyeARDashboard.js`), extended with
//! the post-quantum verification surface required by
//! `policies/post-quantum-mandate.md`.
//!
//! ## Modules
//!
//! - [`skye_ar_dashboard`] — the aggregator, snapshot types, trait seams,
//!   and fail-closed health logic.
//! - [`core_pq_adapter`] — bridges `core_pq::SignedChain` into the
//!   dashboard's `PqcVerifier` trait.
//!
//! ## Public surface
//!
//! ```
//! use dashboard::{SkyeArDashboard, SnapshotOpts, PqcStatus};
//!
//! # async fn _doc() {
//! let dashboard = SkyeArDashboard::builder().build();
//! let snapshot = dashboard.get_dashboard_snapshot(SnapshotOpts::default()).await;
//! // With no PqcVerifier injected, snapshot.pqc_status.status == PqcStatus::Unchecked.
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod core_pq_adapter;
pub mod skye_ar_dashboard;

// ── Re-exports for ergonomic consumer imports ────────────────────────────────

pub use core_pq_adapter::CorePqVerifier;

pub use skye_ar_dashboard::{
    // Status / regime enums
    AlertLevel, HealthRegime, HealthTrend, IntegrityStatus, MarketRegime, ObserverStatus,
    PqcStatus, SystemStatus,
    // Alert + section types
    Alert, AgentHealth, CyberneticOverview, ExecutionArbitration, MarketIntelligence,
    OverallHealth, PqcStatusSection, Snapshot,
    // Convenience views
    ExecutionReadiness, HealthSummary, SkyeStatus,
    // Traits (the injection seams)
    Auditor, Clock, DualFilter, Filter, Integrity, Journal, MetricsEngine, PqcVerifier,
    Symbiote,
    // Dependency errors and reports
    DepError, IntegrityReport, PqcVerificationReport, SymbioteStatus,
    // Dashboard + builder
    SkyeArDashboard, SkyeArDashboardBuilder, SnapshotOpts,
    // Free functions
    fallback_snapshot, get_dashboard_snapshot, global, init_global,
    // Constants
    AUTO_INVALIDATE_OFF, DEP_TIMEOUT_MS, SCHEMA_VERSION,
};
