//! Hardened Rust rewrite of `SolanaShredAdapter.js` v0.1.0.
//!
//! Ingest-only Solana shred adapter. The UDP producer copies exactly one 1228-byte
//! datagram into a preallocated power-of-two ring and stamps monotonic/wall clocks.
//! Parsing, program scanning, reconstruction, health reporting, evidence emission,
//! and provenance hashing are deferred to a consumer.
//!
//! Hardening changes: sequence-numbered slots prevent unread-overwrite ambiguity;
//! malformed packets and overwrite loss are counted separately; slot/index parsing is
//! explicit big-endian and bounds checked; watched programs and result counts are
//! bounded; lag and drop thresholds are enforced; journaling is no longer silently
//! discarded; provider degradation is typed; external callers never receive mutable
//! ring storage; lifecycle is terminal and idempotent; and UDP transport, hashing,
//! reconstruction, evidence, and journaling are injected rather than hidden globals.
//!
//! Posture: Ingest only. One 1228-byte datagram, loopback by default, wildcard bind refused. Leader signatures are not checked. skye does not bind this socket. The historical module name stays.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[doc = "VERSION."] pub const VERSION: &str = "0.1.0-rust";
#[doc = "SHRED SIZE."] pub const SHRED_SIZE: usize = 1_228;
#[doc = "PROGRAM ID SIZE."] pub const PROGRAM_ID_SIZE: usize = 32;
const SLOT_OFFSET: usize = 72;
const INDEX_OFFSET: usize = 76;

#[derive(Clone, Debug)]
#[doc = "Shred Config."] pub struct ShredConfig {
    #[doc = "Host."] pub host: String,
    #[doc = "Port."] pub port: u16,
    #[doc = "Ring capacity."] pub ring_capacity: usize,
    #[doc = "Loss threshold ppm."] pub loss_threshold_ppm: u32,
    #[doc = "Lag threshold."] pub lag_threshold: Duration,
    #[doc = "Sample every."] pub sample_every: u64,
    #[doc = "Max watched programs."] pub max_watched_programs: usize,
    #[doc = "Max hits per consume."] pub max_hits_per_consume: usize,
    #[doc = "Emergency capacity."] pub emergency_capacity: usize,
    #[doc = "Io timeout."] pub io_timeout: Duration,
}
impl Default for ShredConfig {
    fn default() -> Self {
        Self { host: "127.0.0.1".into(), port: 0, ring_capacity: 8_192,
            loss_threshold_ppm: 20_000, lag_threshold: Duration::from_millis(150),
            sample_every: 1_024, max_watched_programs: 256,
            max_hits_per_consume: 4_096, emergency_capacity: 512,
            io_timeout: Duration::from_secs(2) }
    }
}
impl ShredConfig {
    fn validate(mut self) -> Result<Self, ShredError> {
        if self.host.is_empty() || self.host.len() > 255 || self.host.bytes().any(|b| b.is_ascii_control()) {
            return Err(ShredError::invalid("invalid bind host"));
        }
        if self.host == "0.0.0.0" || self.host == "::" || self.host == "::0" {
            return Err(ShredError::invalid("wildcard bind is not allowed"));
        }
        if self.ring_capacity < 2 || !self.ring_capacity.is_power_of_two() {
            return Err(ShredError::invalid("ring capacity must be a power of two >= 2"));
        }
        self.ring_capacity = self.ring_capacity.min(1 << 20);
        self.max_watched_programs = self.max_watched_programs.clamp(1, 16_384);
        self.max_hits_per_consume = self.max_hits_per_consume.clamp(1, 1_000_000);
        self.emergency_capacity = self.emergency_capacity.clamp(1, 100_000);
        if self.loss_threshold_ppm > 1_000_000 || self.lag_threshold.is_zero()
            || self.sample_every == 0 || self.io_timeout.is_zero() {
            return Err(ShredError::invalid("invalid thresholds or timeout"));
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc = "Error Kind."] pub enum ErrorKind { #[doc = "Invalid Input."] InvalidInput, #[doc = "Capacity."] Capacity, #[doc = "Transport."] Transport, #[doc = "Persistence."] Persistence, #[doc = "Shutting Down."] ShuttingDown, #[doc = "Poisoned."] Poisoned }
#[derive(Clone, Debug)]
#[doc = "Shred Error."] pub struct ShredError { #[doc = "Kind."] pub kind: ErrorKind, #[doc = "Message."] pub message: String, #[doc = "Retryable."] pub retryable: bool }
impl ShredError {
    #[doc = "New."] pub fn new(kind: ErrorKind, message: impl Into<String>, retryable: bool) -> Self {
        let mut message = message.into();
        if message.len() > 512 { message.truncate(boundary(&message, 512)); }
        Self { kind, message, retryable }
    }
    fn invalid(message: impl Into<String>) -> Self { Self::new(ErrorKind::InvalidInput, message, false) }
}
impl fmt::Display for ShredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}: {}", self.kind, self.message) }
}
impl Error for ShredError {}

#[derive(Clone)]
struct SlotData {
    bytes: [u8; SHRED_SIZE],
    sequence: u64,
    wall_ms: u64,
    mono_ns: u64,
}
impl Default for SlotData {
    fn default() -> Self { Self { bytes: [0; SHRED_SIZE], sequence: 0, wall_ms: 0, mono_ns: 0 } }
}
struct RingSlot { data: Mutex<SlotData> }

#[doc = "Contract for udp transport."] pub trait UdpTransport: Send + Sync + 'static {
    #[doc = "Bind."] fn bind(&self, host: &str, port: u16) -> Result<(), ShredError>;
    #[doc = "Close."] fn close(&self) -> Result<(), ShredError>;
}
#[doc = "Contract for reconstructor."] pub trait Reconstructor: Send + Sync + 'static {
    #[doc = "Reconstruct signature count."] fn reconstruct_signature_count(&self, shred: &[u8; SHRED_SIZE]) -> Option<u32>;
}
#[doc = "Contract for evidence sink."] pub trait EvidenceSink: Send + Sync + 'static { #[doc = "Ingest."] fn ingest(&self, evidence: ProgramIntent) -> Result<(), ShredError>; }
#[doc = "Contract for health sink."] pub trait HealthSink: Send + Sync + 'static {
    #[doc = "Report."] fn report(&self, report: HealthReport);
    #[doc = "Degrade."] fn degrade(&self, reason: DegradationReason);
}
#[doc = "Contract for provenance hasher."] pub trait ProvenanceHasher: Send + Sync + 'static { #[doc = "Digest hex."] fn digest_hex(&self, bytes: &[u8]) -> Result<String, ShredError>; }
#[doc = "Contract for journal."] pub trait Journal: Send + Sync + 'static {
    #[doc = "Log."] fn log(&self, event: &JournalEvent, timeout: Duration) -> Result<(), ShredError>;
    #[doc = "Persist emergency atomic."] fn persist_emergency_atomic(&self, events: &[JournalEvent], timeout: Duration) -> Result<(), ShredError>;
}

#[derive(Clone, Copy, Debug)]
#[doc = "Degradation Reason."] pub enum DegradationReason { #[doc = "High Drop Rate."] HighDropRate, #[doc = "High Lag."] HighLag, #[doc = "Transport Error."] TransportError }
#[derive(Clone, Debug)]
#[doc = "Health Report."] pub struct HealthReport {
    #[doc = "Drop rate ppm."] pub drop_rate_ppm: u32, #[doc = "Last slot."] pub last_slot: u64, #[doc = "Last index."] pub last_index: u32,
    #[doc = "Lag ms."] pub lag_ms: u64, #[doc = "Total received."] pub total_received: u64, #[doc = "Total dropped."] pub total_dropped: u64,
}
#[derive(Clone, Debug)]
#[doc = "Program Intent."] pub struct ProgramIntent {
    #[doc = "Program id."] pub program_id: [u8; 32], #[doc = "Position."] pub position: usize, #[doc = "Slot."] pub slot: u64,
    #[doc = "Shred index."] pub shred_index: u32, #[doc = "Wall ms."] pub wall_ms: u64, #[doc = "Mono ns."] pub mono_ns: u64,
    #[doc = "Reconstructed signatures."] pub reconstructed_signatures: Option<u32>, #[doc = "Correlation id."] pub correlation_id: String,
}
#[derive(Clone, Debug)]
#[doc = "Shred Snapshot."] pub struct ShredSnapshot {
    #[doc = "Bytes."] pub bytes: Box<[u8; SHRED_SIZE]>, #[doc = "Slot."] pub slot: u64, #[doc = "Shred index."] pub shred_index: u32,
    #[doc = "Wall ms."] pub wall_ms: u64, #[doc = "Mono ns."] pub mono_ns: u64, #[doc = "Sequence."] pub sequence: u64,
}
#[derive(Clone, Debug)]
#[doc = "Journal Event."] pub enum JournalEvent {
    #[doc = "Bound."] Bound { #[doc = "Host."] host: String, #[doc = "Port."] port: u16, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Gap."] Gap { #[doc = "Expected sequence."] expected_sequence: u64, #[doc = "Observed sequence."] observed_sequence: u64, #[doc = "Wall ms."] wall_ms: u64 },
    #[doc = "Provenance."] Provenance { #[doc = "Sequence."] sequence: u64, #[doc = "Slot."] slot: u64, #[doc = "Digest hex."] digest_hex: String, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
    #[doc = "Flushed."] Flushed { #[doc = "Received."] received: u64, #[doc = "Dropped."] dropped: u64, #[doc = "Wall ms."] wall_ms: u64, #[doc = "Mono ms."] mono_ms: u64 },
}
#[derive(Clone, Debug)]
#[doc = "Shred Status."] pub struct ShredStatus {
    #[doc = "Component."] pub component: &'static str, #[doc = "Version."] pub version: &'static str, #[doc = "Chain."] pub chain: &'static str,
    #[doc = "Healthy."] pub healthy: bool, #[doc = "Bound."] pub bound: bool, #[doc = "Host."] pub host: String, #[doc = "Port."] pub port: u16,
    #[doc = "Last slot."] pub last_slot: u64, #[doc = "Last index."] pub last_index: u32, #[doc = "Total received."] pub total_received: u64,
    #[doc = "Total dropped."] pub total_dropped: u64, #[doc = "Malformed dropped."] pub malformed_dropped: u64, #[doc = "Overwritten dropped."] pub overwritten_dropped: u64,
    #[doc = "Drop rate ppm."] pub drop_rate_ppm: u32, #[doc = "Last ingest latency ms."] pub last_ingest_latency_ms: Option<u64>,
    #[doc = "Emergency depth."] pub emergency_depth: usize, #[doc = "Uptime ms."] pub uptime_ms: u64, #[doc = "Wall ms."] pub wall_ms: u64,
}

struct State {
    healthy: bool, bound: bool, shutting_down: bool, flushed: bool,
    last_slot: u64, last_index: u32, last_wall_ms: u64, last_mono_ns: u64,
    emergency: VecDeque<JournalEvent>,
}

#[doc = "Solana Shred Adapter."] pub struct SolanaShredAdapter<T, R, E, H, P, J>
where T: UdpTransport, R: Reconstructor, E: EvidenceSink, H: HealthSink,
      P: ProvenanceHasher, J: Journal
{
    config: ShredConfig, transport: Arc<T>, reconstructor: Arc<R>, evidence: Arc<E>,
    health: Arc<H>, hasher: Arc<P>, journal: Arc<J>,
    ring: Box<[RingSlot]>, mask: usize, head: AtomicUsize, consumer_sequence: AtomicU64,
    total_received: AtomicU64, malformed_dropped: AtomicU64, overwritten_dropped: AtomicU64,
    watched: RwLock<Vec<[u8; 32]>>, state: Mutex<State>, cv: Condvar,
    started: Instant, started_wall_ms: u64, bound: AtomicBool,
}

impl<T, R, E, H, P, J> SolanaShredAdapter<T, R, E, H, P, J>
where T: UdpTransport, R: Reconstructor, E: EvidenceSink, H: HealthSink,
      P: ProvenanceHasher, J: Journal
{
    #[doc = "New."] pub fn new(config: ShredConfig, transport: Arc<T>, reconstructor: Arc<R>, evidence: Arc<E>,
        health: Arc<H>, hasher: Arc<P>, journal: Arc<J>) -> Result<Self, ShredError> {
        let config = config.validate()?;
        let ring = (0..config.ring_capacity).map(|_| RingSlot { data: Mutex::new(SlotData::default()) })
            .collect::<Vec<_>>().into_boxed_slice();
        Ok(Self { mask: config.ring_capacity - 1, config, transport, reconstructor, evidence,
            health, hasher, journal, ring, head: AtomicUsize::new(0),
            consumer_sequence: AtomicU64::new(1), total_received: AtomicU64::new(0),
            malformed_dropped: AtomicU64::new(0), overwritten_dropped: AtomicU64::new(0),
            watched: RwLock::new(Vec::new()), state: Mutex::new(State { healthy: false,
                bound: false, shutting_down: false, flushed: false, last_slot: 0,
                last_index: 0, last_wall_ms: 0, last_mono_ns: 0, emergency: VecDeque::new() }),
            cv: Condvar::new(), started: Instant::now(), started_wall_ms: unix_ms(),
            bound: AtomicBool::new(false) })
    }

    #[doc = "Set watched programs."] pub fn set_watched_programs(&self, programs: Vec<[u8; 32]>) -> Result<(), ShredError> {
        if programs.len() > self.config.max_watched_programs {
            return Err(ShredError::new(ErrorKind::Capacity, "too many watched programs", false));
        }
        let mut output = Vec::with_capacity(programs.len());
        for program in programs { if program != [0; 32] && !output.contains(&program) { output.push(program); } }
        *self.watched.write().map_err(poison)? = output;
        Ok(())
    }

    #[doc = "Start."] pub fn start(&self) -> Result<(), ShredError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.shutting_down { return Err(ShredError::new(ErrorKind::ShuttingDown, "adapter is shut down", false)); }
        if self.config.port == 0 { state.healthy = false; return Ok(()); }
        if state.bound { return Ok(()); }
        drop(state);
        self.transport.bind(&self.config.host, self.config.port)?;
        self.bound.store(true, Ordering::Release);
        let mut state = self.state.lock().map_err(poison)?;
        state.bound = true; state.healthy = true;
        drop(state);
        self.journal_or_buffer(JournalEvent::Bound { host: self.config.host.clone(), port: self.config.port,
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) })
    }

    /// UDP hot path: fixed-size check, one bounded copy, two timestamps, atomics.
    pub fn receive_datagram(&self, packet: &[u8]) {
        if packet.len() != SHRED_SIZE || !self.bound.load(Ordering::Acquire) {
            self.malformed_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let sequence = self.total_received.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        let index = self.head.fetch_add(1, Ordering::Relaxed) & self.mask;
        if let Ok(mut slot) = self.ring[index].data.lock() {
            slot.bytes.copy_from_slice(packet);
            slot.wall_ms = unix_ms();
            slot.mono_ns = nanos(self.started.elapsed());
            slot.sequence = sequence;
        } else {
            self.malformed_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[doc = "Consume new shreds."] pub fn consume_new_shreds(&self) -> Result<Vec<ProgramIntent>, ShredError> {
        let target = self.total_received.load(Ordering::Acquire);
        let mut expected = self.consumer_sequence.load(Ordering::Acquire);
        let minimum = target.saturating_sub(self.config.ring_capacity as u64).saturating_add(1);
        if expected < minimum {
            self.overwritten_dropped.fetch_add(minimum - expected, Ordering::Relaxed);
            self.journal_or_buffer(JournalEvent::Gap { expected_sequence: expected,
                observed_sequence: minimum, wall_ms: unix_ms() })?;
            expected = minimum;
        }
        let watched = self.watched.read().map_err(poison)?.clone();
        let mut hits = Vec::new();
        while expected <= target {
            let index = (expected.saturating_sub(1) as usize) & self.mask;
            let slot = self.ring[index].data.lock().map_err(poison)?.clone();
            if slot.sequence != expected {
                self.overwritten_dropped.fetch_add(1, Ordering::Relaxed);
                expected = expected.saturating_add(1);
                continue;
            }
            let (sol_slot, shred_index) = parse_header(&slot.bytes);
            for program in &watched {
                if hits.len() >= self.config.max_hits_per_consume { break; }
                if let Some(position) = find_program(&slot.bytes, program) {
                    let hit = ProgramIntent { program_id: *program, position, slot: sol_slot,
                        shred_index, wall_ms: slot.wall_ms, mono_ns: slot.mono_ns,
                        reconstructed_signatures: self.reconstructor.reconstruct_signature_count(&slot.bytes),
                        correlation_id: format!("shred_{sol_slot}_{shred_index}_{}", slot.sequence) };
                    self.evidence.ingest(hit.clone())?;
                    hits.push(hit);
                }
            }
            if expected == target || expected % self.config.sample_every == 0 {
                let digest = self.hasher.digest_hex(&slot.bytes)?;
                self.journal_or_buffer(JournalEvent::Provenance { sequence: slot.sequence,
                    slot: sol_slot, digest_hex: digest, wall_ms: slot.wall_ms,
                    mono_ms: slot.mono_ns / 1_000_000 })?;
            }
            let mut state = self.state.lock().map_err(poison)?;
            state.last_slot = sol_slot; state.last_index = shred_index;
            state.last_wall_ms = slot.wall_ms; state.last_mono_ns = slot.mono_ns;
            state.healthy = true;
            expected = expected.saturating_add(1);
        }
        self.consumer_sequence.store(expected, Ordering::Release);
        self.report_health()?;
        Ok(hits)
    }

    #[doc = "Recent shreds."] pub fn recent_shreds(&self, count: usize) -> Result<Vec<ShredSnapshot>, ShredError> {
        let total = self.total_received.load(Ordering::Acquire);
        let count = count.min(self.config.ring_capacity).min(total as usize);
        let start = total.saturating_sub(count as u64).saturating_add(1);
        let mut output = Vec::with_capacity(count);
        for sequence in start..=total {
            let slot = self.ring[(sequence.saturating_sub(1) as usize) & self.mask]
                .data.lock().map_err(poison)?.clone();
            if slot.sequence != sequence { continue; }
            let (sol_slot, shred_index) = parse_header(&slot.bytes);
            output.push(ShredSnapshot { bytes: Box::new(slot.bytes), slot: sol_slot,
                shred_index, wall_ms: slot.wall_ms, mono_ns: slot.mono_ns, sequence });
        }
        Ok(output)
    }

    #[doc = "Status."] pub fn status(&self) -> ShredStatus {
        let state = match self.state.lock() { Ok(v) => v, Err(e) => e.into_inner() };
        let received = self.total_received.load(Ordering::Relaxed);
        let malformed = self.malformed_dropped.load(Ordering::Relaxed);
        let overwritten = self.overwritten_dropped.load(Ordering::Relaxed);
        let dropped = malformed.saturating_add(overwritten);
        let wall = unix_ms();
        let clock_ok = wall >= self.started_wall_ms;
        ShredStatus { component: "SolanaShredAdapter", version: VERSION, chain: "solana",
            healthy: state.healthy && state.bound && !state.shutting_down && clock_ok,
            bound: state.bound, host: self.config.host.clone(), port: self.config.port,
            last_slot: state.last_slot, last_index: state.last_index,
            total_received: received, total_dropped: dropped,
            malformed_dropped: malformed, overwritten_dropped: overwritten,
            drop_rate_ppm: drop_rate_ppm(received, dropped),
            last_ingest_latency_ms: (state.last_wall_ms > 0).then(|| unix_ms().saturating_sub(state.last_wall_ms)),
            emergency_depth: state.emergency.len(), uptime_ms: millis(self.started.elapsed()),
            wall_ms: wall }
    }

    #[doc = "Report degradation."] pub fn report_degradation(&self, reason: DegradationReason) {
        if let Ok(mut state) = self.state.lock() { state.healthy = false; }
        self.health.degrade(reason);
    }

    #[doc = "Flush."] pub fn flush(&self) -> Result<(), ShredError> {
        let mut state = self.state.lock().map_err(poison)?;
        if state.flushed { return Ok(()); }
        state.shutting_down = true; state.healthy = false;
        drop(state);
        if self.bound.swap(false, Ordering::AcqRel) { self.transport.close()?; }
        let batch: Vec<_> = self.state.lock().map_err(poison)?.emergency.iter().cloned().collect();
        if !batch.is_empty() { self.journal.persist_emergency_atomic(&batch, self.config.io_timeout)?; }
        self.journal.log(&JournalEvent::Flushed { received: self.total_received.load(Ordering::Relaxed),
            dropped: self.malformed_dropped.load(Ordering::Relaxed)
                .saturating_add(self.overwritten_dropped.load(Ordering::Relaxed)),
            wall_ms: unix_ms(), mono_ms: millis(self.started.elapsed()) }, self.config.io_timeout)?;
        let mut state = self.state.lock().map_err(poison)?;
        state.bound = false; state.emergency.clear(); state.flushed = true;
        self.cv.notify_all();
        Ok(())
    }

    fn report_health(&self) -> Result<(), ShredError> {
        let status = self.status();
        let lag = status.last_ingest_latency_ms.unwrap_or(u64::MAX);
        let report = HealthReport { drop_rate_ppm: status.drop_rate_ppm,
            last_slot: status.last_slot, last_index: status.last_index, lag_ms: lag,
            total_received: status.total_received, total_dropped: status.total_dropped };
        self.health.report(report);
        if status.drop_rate_ppm > self.config.loss_threshold_ppm {
            self.report_degradation(DegradationReason::HighDropRate);
        } else if lag > millis(self.config.lag_threshold) {
            self.report_degradation(DegradationReason::HighLag);
        }
        Ok(())
    }

    fn journal_or_buffer(&self, event: JournalEvent) -> Result<(), ShredError> {
        match self.journal.log(&event, self.config.io_timeout) {
            Ok(()) => Ok(()),
            Err(error) => {
                let mut state = self.state.lock().map_err(poison)?;
                if state.emergency.len() == self.config.emergency_capacity {
                    state.healthy = false;
                    return Err(ShredError::new(ErrorKind::Capacity, "emergency journal full", false));
                }
                state.emergency.push_back(event);
                Err(error)
            }
        }
    }
}

fn parse_header(bytes: &[u8; SHRED_SIZE]) -> (u64, u32) {
    let slot = u32::from_be_bytes(bytes[SLOT_OFFSET..SLOT_OFFSET + 4].try_into().unwrap()) as u64;
    let index = u32::from_be_bytes(bytes[INDEX_OFFSET..INDEX_OFFSET + 4].try_into().unwrap());
    (slot, index)
}
fn find_program(bytes: &[u8; SHRED_SIZE], program: &[u8; 32]) -> Option<usize> {
    bytes.windows(PROGRAM_ID_SIZE).position(|window| window == program)
}
fn drop_rate_ppm(received: u64, dropped: u64) -> u32 {
    let total = received.saturating_add(dropped);
    if total == 0 { 0 } else { ((u128::from(dropped) * 1_000_000) / u128::from(total)).min(1_000_000) as u32 }
}
fn boundary(value: &str, max: usize) -> usize {
    let mut end = max.min(value.len()); while !value.is_char_boundary(end) { end -= 1; } end
}
fn poison<X>(_error: std::sync::PoisonError<X>) -> ShredError {
    ShredError::new(ErrorKind::Poisoned, "shred adapter lock poisoned", false)
}
fn millis(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }
fn nanos(duration: Duration) -> u64 { u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX) }
fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or(0) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_listener_is_loopback_only() {
        assert_eq!(ShredConfig::default().host, "127.0.0.1");
    }
}
