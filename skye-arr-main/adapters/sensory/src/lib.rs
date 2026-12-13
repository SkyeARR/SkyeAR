//! Exchange sensory adapter.
//!
//! Real exchange client over rustls TLS 1.3 (TLS 1.2 is refused by the
//! client configuration). The venue's rate-limit headers and depth sequence
//! numbers are honored; the caller-side limiter ([`RateLimitedSource`]) is
//! kept. Secrets load from the environment into [`Zeroizing`]; nothing is
//! hardcoded. Signed evidence uses the existing Ed25519 + ML-DSA-65 scheme
//! from `adapter-integrity` — no new key, process, or trust root.
//!
//! This adapter never calls a chain method. It observes, and it hands
//! snapshots to the domain; execution stays behind `safety_pipeline`.
//!
//! Posture: Exchange client over rustls. Signing uses the existing Ed25519 + ML-DSA-65 bundle. skye does not open this socket. Sensory must not call a chain send from the domain.

#![forbid(unsafe_code)]

use adapter_integrity::{
    decrypt_private, load_public, sign_hybrid, verify_hybrid, EncryptedPrivateBundle,
    PrivateBundle, PublicBundle,
};
use port_sensory::{
    AppendOnlySink, ArtifactVerifier, DualSigner, HybridSignatureHex, OrderBookSnapshot,
    SensoryError, SensorySource,
};
use std::collections::{HashMap, HashSet};
use std::env;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Rate-limit state learned from venue headers.
#[derive(Default)]
struct RateState {
    used_weight_1m: Option<u32>,
    penalty_until: Option<Instant>,
    last_sequence: HashMap<String, u64>,
    /// Symbols whose read has been reserved but not finished. The reservation
    /// is taken before the network read, so a second caller cannot observe
    /// the same book before the first one marks its sequence.
    in_flight: HashSet<String>,
}

/// Environment configuration. Secrets are zeroized on drop. Note: values in
/// the environment are visible to the host process list; prefer injecting
/// them from a sealed store (see `policy/sensory.md`).
pub struct EnvConfig {
    #[doc = "Api key."] pub api_key: Zeroizing<String>,
    #[doc = "Api secret."] pub api_secret: Option<Zeroizing<String>>,
    #[doc = "Exchange."] pub exchange: String,
    #[doc = "Base url."] pub base_url: String,
}

impl EnvConfig {
    #[doc = "Load."] pub fn load() -> Result<Self, SensoryError> {
        let api_key = env::var("SKYE_API_KEY")
            .map(Zeroizing::new)
            .map_err(|_| SensoryError::Config("SKYE_API_KEY required".into()))?;
        if api_key.is_empty() {
            return Err(SensoryError::Config("SKYE_API_KEY empty".into()));
        }
        let api_secret = env::var("SKYE_API_SECRET").ok().map(Zeroizing::new);
        let exchange = env::var("SKYE_EXCHANGE").unwrap_or_else(|_| "binance".into());
        let base_url =
            env::var("SKYE_EXCHANGE_URL").unwrap_or_else(|_| "https://api.binance.com".into());
        Ok(Self { api_key, api_secret, exchange, base_url })
    }
}

/// Caller-side limiter, kept from the original design: a minimum interval
/// between fetches regardless of venue headers.
pub struct RateLimitedSource<S> {
    inner: S,
    min_interval: Duration,
    last: Mutex<Instant>,
}

impl<S: SensorySource> RateLimitedSource<S> {
    #[doc = "New."] pub fn new(inner: S, min_interval: Duration) -> Self {
        Self {
            inner,
            min_interval,
            last: Mutex::new(Instant::now() - min_interval),
        }
    }
}

impl<S: SensorySource> SensorySource for RateLimitedSource<S> {
    fn fetch_order_book(&self, symbol: &str, timeout: Duration) -> Result<OrderBookSnapshot, SensoryError> {
        {
            let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
            let elapsed = last.elapsed();
            if elapsed < self.min_interval {
                std::thread::sleep(self.min_interval - elapsed);
            }
            *last = Instant::now();
        }
        self.inner.fetch_order_book(symbol, timeout)
    }
}

fn map_io(e: std::io::Error) -> SensoryError {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => SensoryError::Timeout,
        _ => SensoryError::Unavailable(format!("io: {e}")),
    }
}

fn parse_https_base(base_url: &str) -> Result<(String, u16, String), SensoryError> {
    let rest = base_url
        .strip_prefix("https://")
        .ok_or_else(|| SensoryError::Config("SKYE_EXCHANGE_URL must be https".into()))?;
    let (authority, prefix) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{}", p.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (
            h.to_owned(),
            p.parse::<u16>()
                .map_err(|_| SensoryError::Config("invalid port in SKYE_EXCHANGE_URL".into()))?,
        ),
        None => (authority.to_owned(), 443),
    };
    if host.is_empty() {
        return Err(SensoryError::Config("empty host in SKYE_EXCHANGE_URL".into()));
    }
    Ok((host, port, prefix))
}

/// Binance spot symbols are ASCII uppercase letters and digits, 2–24 chars.
/// Anything else is rejected before it can reach a request line.
fn checked_symbol(symbol: &str) -> Result<&str, SensoryError> {
    let ok = (2..=24).contains(&symbol.len())
        && symbol
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    if ok {
        Ok(symbol)
    } else {
        Err(SensoryError::Config("invalid symbol".into()))
    }
}

/// Percent-encode every byte that is not an unreserved URL character.
/// Accepted symbols are unchanged. A later widening of [`checked_symbol`]
/// still cannot turn `&`, space, or CR/LF into request structure.
fn encode_query_value(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        let unreserved =
            b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn depth_path(symbol: &str, limit: u32) -> Result<String, SensoryError> {
    let symbol = checked_symbol(symbol)?;
    let symbol_enc = encode_query_value(symbol);
    let path = format!("/api/v3/depth?symbol={symbol_enc}&limit={limit}");
    reject_request_text("path", &path)?;
    Ok(path)
}

/// Refuse CR, LF, NUL, or space in a value that is written onto the request
/// that carries `X-MBX-APIKEY`. This crate does not depend on `http::Uri`.
fn reject_request_text(what: &str, value: &str) -> Result<(), SensoryError> {
    if value
        .bytes()
        .any(|b| matches!(b, b'\r' | b'\n' | 0 | b' '))
    {
        return Err(SensoryError::Config(format!(
            "{what} breaks the request line"
        )));
    }
    Ok(())
}

/// Real exchange client: rustls, TLS 1.3 only, system roots from
/// `webpki-roots`. Fetches the venue's top-of-book depth, tracks depth
/// sequence numbers (a regressing sequence is rejected), and honors the
/// venue's rate-limit headers (`Retry-After`, `X-MBX-USED-WEIGHT-*`).
pub struct RustlsExchangeClient {
    config: EnvConfig,
    tls: std::sync::Arc<rustls::ClientConfig>,
    rate: Mutex<RateState>,
    rate_cv: Condvar,
    /// Budget for the venue's published per-minute weight limit. Requests
    /// pause (via a penalty window) once observed weight reaches this.
    pub weight_budget: u32,
    /// Depth levels fetched per snapshot.
    pub depth_limit: u32,
}

impl RustlsExchangeClient {
    #[doc = "New."] pub fn new(config: EnvConfig) -> Result<Self, SensoryError> {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let tls = rustls::ClientConfig::builder_with_provider(provider.into())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| SensoryError::Config(format!("TLS 1.3 unavailable: {e}")))?
            .with_root_certificates(rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
            .with_no_client_auth();
        Ok(Self {
            config,
            tls: std::sync::Arc::new(tls),
            rate: Mutex::new(RateState::default()),
            rate_cv: Condvar::new(),
            weight_budget: 5_500,
            depth_limit: 5,
        })
    }

    fn http_get(&self, path: &str, timeout: Duration) -> Result<(u16, HashMap<String, String>, Vec<u8>), SensoryError> {
        let (host, port, prefix) = parse_https_base(&self.config.base_url)?;
        let deadline = Instant::now() + timeout;
        let addr = format!("{host}:{port}");
        use std::net::ToSocketAddrs;
        let resolved = addr
            .to_socket_addrs()
            .map_err(map_io)?
            .next()
            .ok_or_else(|| SensoryError::Unavailable(format!("dns: {addr}")))?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut tcp = TcpStream::connect_timeout(&resolved, remaining).map_err(map_io)?;
        tcp.set_read_timeout(Some(remaining)).map_err(map_io)?;
        tcp.set_write_timeout(Some(remaining)).map_err(map_io)?;

        let server_name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| SensoryError::Config(format!("invalid dns name: {host}")))?;
        reject_request_text("path", path)?;
        reject_request_text("prefix", &prefix)?;
        reject_request_text("host", &host)?;
        reject_request_text("api key", self.config.api_key.as_str())?;
        let mut conn = rustls::ClientConnection::new(self.tls.clone(), server_name)
            .map_err(|e| SensoryError::Unavailable(format!("tls init: {e}")))?;
        let mut stream = rustls::Stream::new(&mut conn, &mut tcp);

        let request = format!(
            "GET {prefix}{path} HTTP/1.1\r\nHost: {host}\r\nX-MBX-APIKEY: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
            self.config.api_key.as_str()
        );
        stream.write_all(request.as_bytes()).map_err(map_io)?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 16_384];
        loop {
            if Instant::now() >= deadline {
                return Err(SensoryError::Timeout);
            }
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() > 1_048_576 {
                        return Err(SensoryError::Exchange("response too large".into()));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(SensoryError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(map_io(e)),
            }
        }
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| SensoryError::Exchange("malformed response".into()))?;
        let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let body = raw[header_end + 4..].to_vec();
        let mut lines = head.lines();
        let status: u16 = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| SensoryError::Exchange("malformed status line".into()))?;
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        // Decode chunked bodies (sent despite `Connection: close` by some edges).
        let body = if headers.get("transfer-encoding").map(|v| v.contains("chunked")).unwrap_or(false) {
            dechunk(&body)?
        } else {
            body
        };
        Ok((status, headers, body))
    }

    fn note_headers(&self, headers: &HashMap<String, String>) {
        let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = headers
            .get("x-mbx-used-weight-1m")
            .and_then(|v| v.parse::<u32>().ok())
        {
            rate.used_weight_1m = Some(w);
            if w >= self.weight_budget {
                rate.penalty_until = Some(Instant::now() + Duration::from_secs(10));
            }
        }
    }
}

fn dechunk(body: &[u8]) -> Result<Vec<u8>, SensoryError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = body[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| SensoryError::Exchange("bad chunk".into()))?
            + pos;
        let size_str = std::str::from_utf8(&body[pos..line_end])
            .map_err(|_| SensoryError::Exchange("bad chunk size".into()))?;
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| SensoryError::Exchange("bad chunk size".into()))?;
        pos = line_end + 2;
        if size == 0 {
            break;
        }
        let data_end = pos.checked_add(size)
            .ok_or_else(|| SensoryError::Exchange("chunk size overflow".into()))?;
        let next = data_end.checked_add(2)
            .ok_or_else(|| SensoryError::Exchange("chunk size overflow".into()))?;
        if next > body.len() || &body[data_end..next] != b"\r\n" {
            return Err(SensoryError::Exchange("truncated chunk".into()));
        }
        out.extend_from_slice(&body[pos..data_end]);
        pos = next;
    }
    Ok(out)
}

impl SensorySource for RustlsExchangeClient {
    fn fetch_order_book(&self, symbol: &str, timeout: Duration) -> Result<OrderBookSnapshot, SensoryError> {
        let symbol = checked_symbol(symbol)?;
        self.reserve(symbol)?;
        let result = self.fetch_reserved(symbol, timeout);
        self.release(symbol);
        result
    }
}

impl RustlsExchangeClient {
    /// Reserve `symbol` before any network read. A second caller waits until
    /// the first releases, so it cannot accept a book the first has not marked.
    fn reserve(&self, symbol: &str) -> Result<(), SensoryError> {
        let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(until) = rate.penalty_until {
                if Instant::now() < until {
                    return Err(SensoryError::RateLimited);
                }
            }
            if rate.in_flight.insert(symbol.to_owned()) {
                return Ok(());
            }
            rate = self.rate_cv.wait(rate).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn release(&self, symbol: &str) {
        let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
        rate.in_flight.remove(symbol);
        self.rate_cv.notify_all();
    }

    fn fetch_reserved(&self, symbol: &str, timeout: Duration) -> Result<OrderBookSnapshot, SensoryError> {
        let path = depth_path(symbol, self.depth_limit)?;
        let (status, headers, body) = self.http_get(&path, timeout)?;
        self.note_headers(&headers);
        if status == 429 || status == 418 {
            let retry = headers
                .get("retry-after")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(1)
                .min(60);
            self.rate.lock().unwrap_or_else(|e| e.into_inner()).penalty_until =
                Some(Instant::now() + Duration::from_secs(retry));
            return Err(SensoryError::RateLimited);
        }
        if status != 200 {
            return Err(SensoryError::Exchange(format!("http {status}")));
        }
        let json: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|e| SensoryError::Exchange(format!("json: {e}")))?;
        let seq = json
            .get("lastUpdateId")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| SensoryError::Exchange("missing lastUpdateId".into()))?;
        let level = |key: &str, idx: usize| -> Result<f64, SensoryError> {
            json.get(key)
                .and_then(|v| v.get(idx))
                .and_then(|pair| pair.get(0))
                .and_then(serde_json::Value::as_str)
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| SensoryError::Exchange(format!("bad {key}[{idx}]")))
        };
        let bid = level("bids", 0)?;
        let ask = level("asks", 0)?;
        let far_bid = level("bids", (self.depth_limit as usize).saturating_sub(1))?;
        let far_ask = level("asks", (self.depth_limit as usize).saturating_sub(1))?;
        validate_order_book(bid, ask, far_bid, far_ask)?;
        {
            let mut rate = self.rate.lock().unwrap_or_else(|e| e.into_inner());
            commit_sequence(&mut rate, symbol, seq)?;
        }
        let mid = (bid + ask) / 2.0;
        if !mid.is_finite() || mid <= 0.0 {
            return Err(SensoryError::Exchange("invalid order-book midpoint".into()));
        }
        let volatility_ppm = if mid > 0.0 {
            let width = ((far_ask - far_bid) / mid * 1_000_000.0).max(0.0);
            if width >= f64::from(u32::MAX) { u32::MAX } else { width as u32 }
        } else {
            u32::MAX
        };
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Ok(OrderBookSnapshot {
            symbol: symbol.into(),
            bid,
            ask,
            mid,
            volatility_ppm,
            timestamp_ms,
        })
    }
}

fn validate_order_book(bid: f64, ask: f64, far_bid: f64, far_ask: f64) -> Result<(), SensoryError> {
    if bid > ask || far_bid > far_ask {
        Err(SensoryError::Exchange("inverted order book".into()))
    } else {
        Ok(())
    }
}

fn commit_sequence(rate: &mut RateState, symbol: &str, seq: u64) -> Result<(), SensoryError> {
    if let Some(last) = rate.last_sequence.get(symbol) {
        if seq <= *last {
            return Err(SensoryError::SequenceGap { expected: last.saturating_add(1), got: seq });
        }
    }
    rate.last_sequence.insert(symbol.to_owned(), seq);
    Ok(())
}

/// Dual signer over the existing integrity key bundle. The private bundle is
/// sealed at rest (Argon2id + XChaCha20-Poly1305 by `adapter-integrity`) and
/// zeroized on drop there.
pub struct IntegrityDualSigner {
    bundle: PrivateBundle,
    key_id: String,
}

impl IntegrityDualSigner {
    #[doc = "New."] pub fn new(bundle: PrivateBundle) -> Result<Self, SensoryError> {
        let key_id = bundle
            .to_public()
            .map_err(|e| SensoryError::Signature(format!("key bundle: {e}")))?
            .key_id;
        Ok(Self { bundle, key_id })
    }

    /// Load a sealed private bundle from disk and open it with a passphrase
    /// supplied via the environment (zeroized after use).
    pub fn from_encrypted_file(path: &Path) -> Result<Self, SensoryError> {
        let passphrase = env::var("SKYE_SIGN_PASSPHRASE")
            .map(Zeroizing::new)
            .map_err(|_| SensoryError::Config("SKYE_SIGN_PASSPHRASE required".into()))?;
        let bytes = std::fs::read(path)
            .map_err(|e| SensoryError::Config(format!("key file: {e}")))?;
        let enc: EncryptedPrivateBundle = serde_json::from_slice(&bytes)
            .map_err(|e| SensoryError::Config(format!("key file json: {e}")))?;
        let bundle = decrypt_private(&enc, &passphrase)
            .map_err(|e| SensoryError::Signature(format!("key open: {e}")))?;
        Self::new(bundle)
    }
}

impl DualSigner for IntegrityDualSigner {
    fn sign(&self, msg: &[u8]) -> Result<HybridSignatureHex, SensoryError> {
        let sig = sign_hybrid(&self.bundle, msg)
            .map_err(|e| SensoryError::Signature(format!("{e}")))?;
        Ok(HybridSignatureHex { ed25519: sig.ed25519, ml_dsa_65: sig.ml_dsa_65 })
    }
    fn verify(&self, msg: &[u8], sig: &HybridSignatureHex) -> Result<(), SensoryError> {
        let public = self
            .bundle
            .to_public()
            .map_err(|e| SensoryError::Signature(format!("key bundle: {e}")))?;
        let hybrid = adapter_integrity::HybridSignature {
            ed25519: sig.ed25519.clone(),
            ml_dsa_65: sig.ml_dsa_65.clone(),
        };
        verify_hybrid(&public, msg, &hybrid).map_err(|e| SensoryError::Signature(format!("{e}")))
    }
    fn key_id(&self) -> &str {
        &self.key_id
    }
}

/// Verifies frozen artifacts against the existing integrity public bundle
/// (the same keys the codebase watchdog uses).
pub struct IntegrityArtifactVerifier {
    public: PublicBundle,
}

impl IntegrityArtifactVerifier {
    #[doc = "New."] pub fn new(public: PublicBundle) -> Self {
        Self { public }
    }

    #[doc = "From file."] pub fn from_file(path: &Path) -> Result<Self, SensoryError> {
        let public = load_public(path)
            .map_err(|e| SensoryError::Config(format!("public key: {e}")))?;
        Ok(Self::new(public))
    }
}

impl ArtifactVerifier for IntegrityArtifactVerifier {
    fn verify(&self, msg: &[u8], sig: &HybridSignatureHex) -> Result<(), SensoryError> {
        let hybrid = adapter_integrity::HybridSignature {
            ed25519: sig.ed25519.clone(),
            ml_dsa_65: sig.ml_dsa_65.clone(),
        };
        verify_hybrid(&self.public, msg, &hybrid)
            .map_err(|e| SensoryError::Signature(format!("{e}")))
    }
}

/// Append-only record sink over a write-only, `O_APPEND` file. The desk holds
/// no readable or seekable handle, so prior records cannot be rewritten
/// through this object.
pub struct AppendOnlyFileSink {
    file: Mutex<std::fs::File>,
}

impl AppendOnlyFileSink {
    /// Open (creating if needed) in append-only, write-only mode.
    pub fn open(path: &Path) -> Result<Self, SensoryError> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .append(true)
            .create(true)
            .open(path)
            .map_err(|e| SensoryError::Sink(format!("open: {e}")))?;
        Ok(Self { file: Mutex::new(file) })
    }

    /// Wrap an already-open descriptor (for example one passed in with
    /// `O_APPEND` by the launcher before Landlock-style confinement).
    pub fn from_file(file: std::fs::File) -> Self {
        Self { file: Mutex::new(file) }
    }
}

impl AppendOnlySink for AppendOnlyFileSink {
    fn append(&self, record: &[u8]) -> Result<(), SensoryError> {
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        file.write_all(record)
            .and_then(|()| file.sync_data())
            .map_err(|e| SensoryError::Sink(format!("append: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingSource {
        active: AtomicUsize,
        peak: AtomicUsize,
    }

    impl SensorySource for CountingSource {
        fn fetch_order_book(&self, symbol: &str, _: Duration) -> Result<OrderBookSnapshot, SensoryError> {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30));
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(OrderBookSnapshot {
                symbol: symbol.into(), bid: 1.0, ask: 1.0, mid: 1.0,
                volatility_ppm: 0, timestamp_ms: 0,
            })
        }
    }

    #[test]
    fn the_limiter_marks_the_slot_before_the_inner_read() {
        let inner = CountingSource { active: AtomicUsize::new(0), peak: AtomicUsize::new(0) };
        let limited = RateLimitedSource::new(inner, Duration::from_millis(80));
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    limited.fetch_order_book("BTCUSDT", Duration::from_secs(1)).unwrap();
                });
            }
        });
        assert_eq!(limited.inner.peak.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_book_does_not_advance_the_sequence_and_a_duplicate_is_rejected() {
        let mut rate = RateState::default();
        commit_sequence(&mut rate, "BTCUSDT", 10).unwrap();
        let err = commit_sequence(&mut rate, "BTCUSDT", 10).unwrap_err();
        assert!(matches!(err, SensoryError::SequenceGap { expected: 11, got: 10 }));
        assert_eq!(rate.last_sequence.get("BTCUSDT"), Some(&10));
        commit_sequence(&mut rate, "BTCUSDT", 11).unwrap();
    }

    #[test]
    fn inverted_top_or_depth_book_is_rejected() {
        assert!(validate_order_book(101.0, 100.0, 99.0, 102.0).is_err());
        assert!(validate_order_book(99.0, 101.0, 103.0, 102.0).is_err());
        assert!(validate_order_book(99.0, 101.0, 99.5, 100.5).is_ok());
    }


    #[test]
    fn a_truncated_chunk_is_an_error_not_a_panic() {
        assert!(dechunk(b"1\r\na").is_err());
        assert_eq!(dechunk(b"1\r\na\r\n0\r\n\r\n").unwrap(), b"a");
    }

    #[test]
    fn the_symbol_is_reserved_before_a_second_caller_can_read() {
        let client = RustlsExchangeClient::new(EnvConfig {
            api_key: Zeroizing::new("test-key".into()),
            api_secret: None,
            exchange: "binance".into(),
            base_url: "https://api.binance.com".into(),
        }).unwrap();
        client.reserve("BTCUSDT").unwrap();
        let entered = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                client.reserve("BTCUSDT").unwrap();
                entered.fetch_add(1, Ordering::SeqCst);
                client.release("BTCUSDT");
            });
            std::thread::sleep(Duration::from_millis(40));
            assert_eq!(entered.load(Ordering::SeqCst), 0);
            client.release("BTCUSDT");
        });
        assert_eq!(entered.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn symbol_injection_is_rejected() {
        for bad in [
            "BTC&USDT",
            "BTC USDT",
            "BTC\r\nX-Evil: 1",
            "BTC\nUSDT",
            "BTC\x00USDT",
            "btcusdt",
            "../BTC",
        ] {
            assert!(checked_symbol(bad).is_err(), "{bad:?} was accepted");
            assert!(depth_path(bad, 5).is_err(), "{bad:?} became a path");
        }
        assert_eq!(checked_symbol("BTCUSDT").unwrap(), "BTCUSDT");
        assert_eq!(
            depth_path("BTCUSDT", 5).unwrap(),
            "/api/v3/depth?symbol=BTCUSDT&limit=5"
        );
        let encoded = encode_query_value("A& B\r\n");
        assert_eq!(encoded, "A%26%20B%0D%0A");
        assert!(encoded
            .bytes()
            .all(|b| !matches!(b, b'&' | b' ' | b'\r' | b'\n')));
    }
}
