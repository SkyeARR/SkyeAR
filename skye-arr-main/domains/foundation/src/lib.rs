//! Shared identity, buffers, and numeric helpers. This crate does not open a socket or sign a transaction.
//!
//! Posture: No socket and no signature. lineage uses WelfordAccumulator and StateSpaceWorker from this crate. skyebase and the ring buffer are not called by skye.
#![forbid(unsafe_code)]

pub mod skyebase;
pub mod ring_buffer;
pub mod welford_accumulator;
pub mod state_space_worker;

pub use skyebase::SCHEMA_VERSION;
pub use skyebase::ConfigValue;
pub use skyebase::BaseLimits;
pub use skyebase::BaseError;
pub use skyebase::Port;
pub use skyebase::ConfigSource;
pub use skyebase::WiringStatus;
pub use skyebase::SkyeStatus;
pub use skyebase::SkyeBase;
pub use skyebase::AdaptiveResult;
pub use skyebase::AdaptiveAssessment;
pub use skyebase::resolve_config;
pub use ring_buffer::next_power_of_two;
pub use ring_buffer::RingBuffer;
pub use ring_buffer::BooleanRingBuffer;
pub use ring_buffer::IntRingBuffer;
pub use ring_buffer::MetricBuffers;
pub use ring_buffer::create_metric_buffers;
pub use ring_buffer::RingBufferStatus;
pub use welford_accumulator::WelfordSnapshot;
pub use welford_accumulator::WelfordErrorKind;
pub use welford_accumulator::WelfordError;
pub use welford_accumulator::WelfordAccumulator;
pub use state_space_worker::WorkerPolicy;
pub use state_space_worker::WorkerStatus;
pub use state_space_worker::StateReadiness;
pub use state_space_worker::WorkerError;
pub use state_space_worker::Matrix;
pub use state_space_worker::Model;
pub use state_space_worker::FilterState;
pub use state_space_worker::TickInput;
pub use state_space_worker::TickOutput;
pub use state_space_worker::WorkerTelemetry;
pub use state_space_worker::WorkerSnapshot;
pub use state_space_worker::StateSpaceWorker;
