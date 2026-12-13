//! Every artifact this layer writes must verify with the existing integrity
//! watchdog scheme and its existing keys. These tests sign with the existing
//! `adapter-integrity` hybrid scheme and verify with `verify_hybrid` — the
//! same function the codebase watchdog uses — including negative cases.
//!
//! Posture: Signs with sign_hybrid and verifies with verify_hybrid. A tampered artifact must fail. This test does not contact an exchange.

#![forbid(unsafe_code)]

use adapter_integrity::{gen_keypair, sign_hybrid, verify_hybrid, DOMAIN_CTX};
use adapter_sensory::{AppendOnlyFileSink, IntegrityArtifactVerifier, IntegrityDualSigner};
use port_sensory::{
    AppendOnlySink, ArtifactVerifier, DualSigner, HybridSignatureHex, SENSORY_MODEL_DOMAIN,
    SENSORY_RECORD_DOMAIN,
};

#[test]
fn sensory_domains_extend_the_watchdog_domain() {
    assert!(SENSORY_RECORD_DOMAIN.starts_with(DOMAIN_CTX));
    assert!(SENSORY_MODEL_DOMAIN.starts_with(DOMAIN_CTX));
}

#[test]
fn signed_record_verifies_with_existing_scheme_and_keys() {
    let (public, private) = gen_keypair().expect("keypair");
    let signer = IntegrityDualSigner::new(private).expect("signer");
    assert_eq!(signer.key_id(), public.key_id);

    let mut msg = SENSORY_RECORD_DOMAIN.to_vec();
    msg.extend_from_slice(br#"{"v":1,"kind":"sensory-decision"}"#);
    let sig = signer.sign(&msg).expect("sign");

    // The watchdog's own verifier accepts the record.
    let hybrid = adapter_integrity::HybridSignature {
        ed25519: sig.ed25519.clone(),
        ml_dsa_65: sig.ml_dsa_65.clone(),
    };
    verify_hybrid(&public, &msg, &hybrid).expect("verify with existing scheme");

    // And so does the artifact verifier used for frozen models.
    let verifier = IntegrityArtifactVerifier::new(public.clone());
    verifier.verify(&msg, &sig).expect("artifact verifier");

    // Tampered bytes must not verify.
    let mut tampered = msg.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert!(verify_hybrid(&public, &tampered, &hybrid).is_err());
    assert!(verifier.verify(&tampered, &sig).is_err());
}

#[test]
fn signer_refuses_messages_outside_the_domain() {
    let (_public, private) = gen_keypair().expect("keypair");
    let signer = IntegrityDualSigner::new(private).expect("signer");
    assert!(signer.sign(b"no domain prefix").is_err());
}

#[test]
fn frozen_model_artifact_verifies_before_load() {
    let (public, private) = gen_keypair().expect("keypair");
    let mut artifact = SENSORY_MODEL_DOMAIN.to_vec();
    artifact.extend_from_slice(
        br#"{"version":1,"weights_ppm":[1000000,0],"bias_ppm":0,"vol_threshold_ppm":5000,"spread_threshold_ppm":2000}"#,
    );
    let sig = sign_hybrid(&private, &artifact).expect("sign");
    let verifier = IntegrityArtifactVerifier::new(public);
    verifier
        .verify(
            &artifact,
            &HybridSignatureHex { ed25519: sig.ed25519, ml_dsa_65: sig.ml_dsa_65 },
        )
        .expect("model artifact verifies with existing keys");
}

#[test]
fn append_only_sink_durably_appends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("records.log");
    let sink = AppendOnlyFileSink::open(&path).expect("open");
    sink.append(b"first\n").expect("append");
    sink.append(b"second\n").expect("append");
    let contents = std::fs::read_to_string(&path).expect("read");
    assert_eq!(contents, "first\nsecond\n");
}
