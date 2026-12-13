//! Emit one canonical dual-signed sensory decision record.
//!
//! Usage: emit_signed_record <record-log> <sealed-private-key>
//!
//! The signing key is the existing Argon2id-sealed Ed25519 + ML-DSA-65
//! bundle produced by `codebase-watchdog keygen`; the passphrase comes from
//! SKYE_SIGN_PASSPHRASE. The record is appended through the write-only
//! O_APPEND sink, exactly as the desk writes it.
//!
//! Posture: Writes one dual-signed sensory record from an already sealed private key. It is not called by skye. The key must not be logged.

#![forbid(unsafe_code)]

use adapter_sensory::{AppendOnlyFileSink, IntegrityDualSigner};
use port_sensory::{AppendOnlySink, DualSigner, SENSORY_RECORD_DOMAIN};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(log), Some(key)) = (args.next(), args.next()) else {
        eprintln!("usage: emit_signed_record <record-log> <sealed-private-key>");
        return ExitCode::from(2);
    };
    match run(&log, &key) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(log: &str, key: &str) -> Result<(), String> {
    let signer = IntegrityDualSigner::from_encrypted_file(&PathBuf::from(key)).map_err(|e| e.to_string())?;
    let body = serde_json::json!({
        "v": 1u32,
        "kind": "sensory-decision",
        "symbol": "BTCUSDT",
        "timestamp_ms": 1_700_000_000_000u64,
        "action": "Hold",
        "score_ppm": 0u32,
        "reason": "within bounds",
        "regime": "Neutral",
        "regime_unstable": false,
        "risk_halted": false,
        "journal_id": "sensory:v1:BTCUSDT:1700000000000:Hold:0",
    });
    let body = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
    let mut msg = SENSORY_RECORD_DOMAIN.to_vec();
    msg.extend_from_slice(&body);
    let sig = signer.sign(&msg).map_err(|e| e.to_string())?;
    let line = serde_json::json!({
        "record": serde_json::from_slice::<serde_json::Value>(&body).map_err(|e| e.to_string())?,
        "key_id": signer.key_id(),
        "ed25519": sig.ed25519,
        "ml_dsa_65": sig.ml_dsa_65,
    });
    let mut bytes = serde_json::to_vec(&line).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    let sink = AppendOnlyFileSink::open(&PathBuf::from(log)).map_err(|e| e.to_string())?;
    sink.append(&bytes).map_err(|e| e.to_string())?;
    println!("wrote {} bytes to {}", bytes.len(), log);
    Ok(())
}
