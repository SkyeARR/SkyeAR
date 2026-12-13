//! Baseline signatures.
//!
//! A baseline signature is accepted only when both Ed25519 and ML-DSA-65
//! verify over the same bytes. ML-DSA always receives `DOMAIN_CTX`.
//! `sign_hybrid` and `verify_hybrid` also require `msg` to start with
//! `DOMAIN_CTX`, which is what `build_sign_message` produces.
//!
//! `key_id` is hex of the first 16 bytes of
//! SHA3-256(raw Ed25519 public key || raw ML-DSA-65 public key).
//! It names a key. It is not a signature.
//!
//! The private-key file is a JSON `PrivateBundle` sealed with Argon2id
//! and XChaCha20-Poly1305. The Argon2 costs are the constants below.
//! A file that asks for any other cost is rejected.
//!
//! Ed25519 randomness comes from `rand::rngs::OsRng`. ML-DSA-65 key
//! generation uses the `fips204` crate's own RNG (`default-rng`).
//!
//! Posture: sign_sha256_hybrid signs DOMAIN_CTX, a fixed label, and the 32 digest bytes with Ed25519 and ML-DSA-65. The digest stays SHA-256. Private keys are zeroized on drop and are not logged.

use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::{
    Signature as Ed25519Sig, Signer as _, SigningKey as Ed25519Sk, VerifyingKey as Ed25519Vk,
};
use fips204::ml_dsa_65::{self, PK_LEN, SIG_LEN, SK_LEN};
use fips204::traits::{SerDes, Signer as _, Verifier as _};
use serde::{Deserialize, Serialize};
use sha3::{Digest, Sha3_256};
use std::fs;
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

/// Algorithm name stored in every bundle and baseline.
pub const ALGO_ID: &str = "ed25519+ml-dsa-65";
/// Baseline file format this crate will sign and accept.
pub const BASELINE_VERSION: u32 = 2;
/// Domain-separation prefix required on every signed baseline message.
pub const DOMAIN_CTX: &[u8] = b"codebase-watchdog/baseline/v2";

const ARGON2_M_KIB: u32 = 64 * 1024; // 64 MiB
const ARGON2_T: u32 = 3;
const ARGON2_P: u32 = 1;
const KEY_ID_BYTES: usize = 16;

/// Public half of an Ed25519 + ML-DSA-65 key. This file is what verifiers load.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicBundle {
    /// Bundle format version.
    pub version: u32,
    /// Must be `ALGO_ID`.
    pub algo: String,
    /// Hex of the first 16 bytes of SHA3-256 over the two raw public keys.
    pub key_id: String,
    /// Hex-encoded Ed25519 verifying key.
    pub ed25519: String,
    /// Hex-encoded ML-DSA-65 public key.
    pub ml_dsa_65: String,
}

/// Private half. The seed and ML-DSA secret are zeroized on drop.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivateBundle {
    /// Bundle format version.
    pub version: u32,
    /// Must be `ALGO_ID`.
    pub algo: String,
    /// Hex-encoded Ed25519 seed. Zeroized on drop.
    pub ed25519_seed: String,
    /// Hex-encoded Ed25519 verifying key that matches the seed.
    pub ed25519_pub: String,
    /// Hex-encoded ML-DSA-65 secret key. Zeroized on drop.
    pub ml_dsa_65_sk: String,
    /// Hex-encoded ML-DSA-65 public key.
    pub ml_dsa_65_pk: String,
}

impl Drop for PrivateBundle {
    fn drop(&mut self) {
        self.ed25519_seed.zeroize();
        self.ml_dsa_65_sk.zeroize();
    }
}

/// Private bundle sealed with Argon2id and XChaCha20-Poly1305.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncryptedPrivateBundle {
    /// Sealed-file format version.
    pub version: u32,
    /// Must be `ALGO_ID`.
    pub algo: String,
    /// Must be the Argon2id label this crate accepts.
    pub kdf: String,
    /// Argon2 costs. Any cost other than the crate constants is rejected.
    pub kdf_params: Argon2Params,
    /// Must be the XChaCha20-Poly1305 label this crate accepts.
    pub cipher: String,
    /// Hex-encoded Argon2 salt.
    pub salt: String,
    /// Hex-encoded XChaCha20-Poly1305 nonce.
    pub nonce: String,
    /// Hex-encoded ciphertext of the private bundle.
    pub ct: String,
}

/// Argon2id costs recorded in a sealed private key.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Argon2Params {
    /// Memory cost in kibibytes.
    pub m_cost_kib: u32,
    /// Time cost.
    pub t_cost: u32,
    /// Parallelism.
    pub p_cost: u32,
}

/// Both signatures over one message. A verifier accepts the message only when both verify.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HybridSignature {
    /// Hex-encoded Ed25519 signature.
    pub ed25519: String,
    /// Hex-encoded ML-DSA-65 signature.
    pub ml_dsa_65: String,
}

fn decode_exact<const N: usize>(label: &str, hex_str: &str) -> Result<[u8; N]> {
    let bytes = hex::decode(hex_str).with_context(|| format!("{label} is not hex"))?;
    bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("{label} is {} bytes, expected {N}", bytes.len()))
}

fn decode_secret<const N: usize>(label: &str, hex_str: &str) -> Result<Zeroizing<[u8; N]>> {
    let mut bytes = hex::decode(hex_str).with_context(|| format!("{label} is not hex"))?;
    if bytes.len() != N {
        let len = bytes.len();
        bytes.zeroize();
        bail!("{label} is {len} bytes, expected {N}");
    }
    let mut out = Zeroizing::new([0u8; N]);
    out.copy_from_slice(&bytes);
    bytes.zeroize();
    Ok(out)
}

fn require_domain(msg: &[u8]) -> Result<()> {
    if !msg.starts_with(DOMAIN_CTX) {
        bail!("refusing a message that does not start with the baseline domain");
    }
    Ok(())
}

/// Generates a new Ed25519 + ML-DSA-65 key pair.
pub fn gen_keypair() -> Result<(PublicBundle, PrivateBundle)> {
    use rand::rngs::OsRng;

    let ed_sk = Ed25519Sk::generate(&mut OsRng);
    let ed_vk = ed_sk.verifying_key();
    let ed_seed = Zeroizing::new(ed_sk.to_bytes());

    let (ml_pk, ml_sk) =
        ml_dsa_65::try_keygen().map_err(|e| anyhow!("ML-DSA-65 key generation failed: {e:?}"))?;
    let ml_sk_bytes = Zeroizing::new(ml_sk.into_bytes());
    let ml_pk_bytes = ml_pk.into_bytes();
    if ml_pk_bytes.len() != PK_LEN || ml_sk_bytes.len() != SK_LEN {
        bail!("ML-DSA-65 key generation returned unexpected lengths");
    }

    let ed_pub_hex = hex::encode(ed_vk.to_bytes());
    let ml_pk_hex = hex::encode(&ml_pk_bytes);
    let key_id = compute_key_id(&ed_pub_hex, &ml_pk_hex)?;

    let pub_bundle = PublicBundle {
        version: BASELINE_VERSION,
        algo: ALGO_ID.into(),
        key_id,
        ed25519: ed_pub_hex,
        ml_dsa_65: ml_pk_hex,
    };
    let priv_bundle = PrivateBundle {
        version: BASELINE_VERSION,
        algo: ALGO_ID.into(),
        ed25519_seed: hex::encode(ed_seed.as_slice()),
        ed25519_pub: pub_bundle.ed25519.clone(),
        ml_dsa_65_sk: hex::encode(ml_sk_bytes.as_slice()),
        ml_dsa_65_pk: pub_bundle.ml_dsa_65.clone(),
    };
    Ok((pub_bundle, priv_bundle))
}

impl PrivateBundle {
    /// Rebuild the public bundle.
    ///
    /// Rejects a seed that does not produce the stored Ed25519 public key,
    /// and rejects ML-DSA key material that `fips204` will not parse.
    /// This checks the bundle's own fields. It does not verify a signature.
    pub fn to_public(&self) -> Result<PublicBundle> {
        if self.version != BASELINE_VERSION {
            bail!("private key version {} is not {BASELINE_VERSION}", self.version);
        }
        if self.algo != ALGO_ID {
            bail!("private key algorithm {} is not {ALGO_ID}", self.algo);
        }

        let seed = decode_secret::<32>("Ed25519 seed", &self.ed25519_seed)?;
        let derived_hex = hex::encode(
            Ed25519Sk::from_bytes(&*seed)
                .verifying_key()
                .to_bytes(),
        );
        if derived_hex != self.ed25519_pub {
            bail!("stored Ed25519 public key does not match the stored seed");
        }

        let ml_sk = decode_secret::<SK_LEN>("ML-DSA-65 secret key", &self.ml_dsa_65_sk)?;
        ml_dsa_65::PrivateKey::try_from_bytes(*ml_sk)
            .map_err(|e| anyhow!("ML-DSA-65 secret key rejected: {e:?}"))?;
        let ml_pk = decode_exact::<PK_LEN>("ML-DSA-65 public key", &self.ml_dsa_65_pk)?;
        ml_dsa_65::PublicKey::try_from_bytes(ml_pk)
            .map_err(|e| anyhow!("ML-DSA-65 public key rejected: {e:?}"))?;

        Ok(PublicBundle {
            version: self.version,
            algo: self.algo.clone(),
            key_id: compute_key_id(&self.ed25519_pub, &self.ml_dsa_65_pk)?,
            ed25519: self.ed25519_pub.clone(),
            ml_dsa_65: self.ml_dsa_65_pk.clone(),
        })
    }
}

/// Hex key id from the two raw public keys. This names a key. It is not a signature.
pub fn compute_key_id(ed_pk_hex: &str, ml_pk_hex: &str) -> Result<String> {
    let ed = decode_exact::<32>("Ed25519 public key", ed_pk_hex)?;
    let ml = decode_exact::<PK_LEN>("ML-DSA-65 public key", ml_pk_hex)?;
    let mut hasher = Sha3_256::new();
    hasher.update(ed);
    hasher.update(ml);
    let digest = hasher.finalize();
    Ok(hex::encode(&digest[..KEY_ID_BYTES]))
}

/// Signs `msg` with both algorithms. `msg` must already start with `DOMAIN_CTX`.
pub fn sign_hybrid(pb: &PrivateBundle, msg: &[u8]) -> Result<HybridSignature> {
    require_domain(msg)?;
    let derived = pb.to_public()?;

    let seed = decode_secret::<32>("Ed25519 seed", &pb.ed25519_seed)?;
    let ed_sig = Ed25519Sk::from_bytes(&*seed).sign(msg);

    let ml_sk_bytes = decode_secret::<SK_LEN>("ML-DSA-65 secret key", &pb.ml_dsa_65_sk)?;
    let ml_sk = ml_dsa_65::PrivateKey::try_from_bytes(*ml_sk_bytes)
        .map_err(|e| anyhow!("ML-DSA-65 secret key rejected: {e:?}"))?;
    let ml_sig_bytes = ml_sk
        .try_sign(msg, DOMAIN_CTX)
        .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e:?}"))?;
    if ml_sig_bytes.len() != SIG_LEN {
        bail!("ML-DSA-65 signature length is {}, expected {SIG_LEN}", ml_sig_bytes.len());
    }

    let signature = HybridSignature {
        ed25519: hex::encode(ed_sig.to_bytes()),
        ml_dsa_65: hex::encode(ml_sig_bytes),
    };
    verify_hybrid(&derived, msg, &signature)?;
    Ok(signature)
}

/// Binds a SHA-256 digest to Ed25519 and ML-DSA-65.
///
/// The digest stays SHA-256. It is not an authenticity check by itself.
/// The signed message is `DOMAIN_CTX`, a fixed label, and the 32 raw digest
/// bytes. A different digest does not verify under the same signature.
pub fn sign_sha256_hybrid(pb: &PrivateBundle, digest_hex: &str) -> Result<HybridSignature> {
    sign_hybrid(pb, &sha256_hybrid_message(digest_hex)?)
}

/// Accepts `digest_hex` only when both signatures verify over [`sign_sha256_hybrid`]'s message.
pub fn verify_sha256_hybrid(pk: &PublicBundle, digest_hex: &str, sig: &HybridSignature) -> Result<()> {
    verify_hybrid(pk, &sha256_hybrid_message(digest_hex)?, sig)
}

fn sha256_hybrid_message(digest_hex: &str) -> Result<Vec<u8>> {
    let digest = decode_exact::<32>("SHA-256 digest", digest_hex)?;
    let mut message = Vec::with_capacity(DOMAIN_CTX.len() + 18 + 32);
    message.extend_from_slice(DOMAIN_CTX);
    message.extend_from_slice(b"\nsha256-hybrid/v1\n");
    message.extend_from_slice(&digest);
    Ok(message)
}

/// Accepts `msg` only when both signatures verify and `msg` starts with `DOMAIN_CTX`.
pub fn verify_hybrid(pk: &PublicBundle, msg: &[u8], sig: &HybridSignature) -> Result<()> {
    require_domain(msg)?;
    if pk.version != BASELINE_VERSION {
        bail!("public key version {} is not {BASELINE_VERSION}", pk.version);
    }
    if pk.algo != ALGO_ID {
        bail!("public key algorithm {} is not {ALGO_ID}", pk.algo);
    }
    let expect_id = compute_key_id(&pk.ed25519, &pk.ml_dsa_65)?;
    if expect_id != pk.key_id {
        bail!("key_id does not match the public key bytes");
    }

    let pk_arr = decode_exact::<32>("Ed25519 public key", &pk.ed25519)?;
    let ed_vk = Ed25519Vk::from_bytes(&pk_arr)?;
    let sig_arr = decode_exact::<64>("Ed25519 signature", &sig.ed25519)?;
    ed_vk
        .verify_strict(msg, &Ed25519Sig::from_bytes(&sig_arr))
        .map_err(|_| anyhow!("Ed25519 signature did not verify"))?;

    let ml_vk = ml_dsa_65::PublicKey::try_from_bytes(decode_exact::<PK_LEN>(
        "ML-DSA-65 public key",
        &pk.ml_dsa_65,
    )?)
    .map_err(|e| anyhow!("ML-DSA-65 public key rejected: {e:?}"))?;
    let ml_sig = decode_exact::<SIG_LEN>("ML-DSA-65 signature", &sig.ml_dsa_65)?;
    if !ml_vk.verify(msg, &ml_sig, DOMAIN_CTX) {
        bail!("ML-DSA-65 signature did not verify");
    }
    Ok(())
}

/// Builds the exact bytes a baseline signature covers.
///
/// `created`, `seq`, and `prev` are inside those bytes. `prev` is the
/// digest of the previous chain record, or the genesis digest for the
/// first record. A signature does not by itself prove this baseline is
/// the tip of the chain.
pub fn build_sign_message(
    created: &str,
    seq: u64,
    prev: &str,
    algorithm: &str,
    key_id: &str,
    files_hash: &str,
) -> Vec<u8> {
    format!(
        "codebase-watchdog/baseline/v2\n\
         created={created}\n\
         seq={seq}\n\
         prev={prev}\n\
         algorithm={algorithm}\n\
         key_id={key_id}\n\
         files_sha3_512={files_hash}\n"
    )
    .into_bytes()
}

/// Seals a private bundle with Argon2id and XChaCha20-Poly1305.
pub fn encrypt_private(pb: &PrivateBundle, passphrase: &str) -> Result<EncryptedPrivateBundle> {
    use argon2::{Algorithm, Argon2, Params, Version};
    use chacha20poly1305::{
        aead::{Aead, AeadCore, KeyInit},
        XChaCha20Poly1305, XNonce,
    };
    use rand::rngs::OsRng;
    use rand::RngCore;

    let _ = pb.to_public()?;

    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);

    let params = Params::new(ARGON2_M_KIB, ARGON2_T, ARGON2_P, Some(32))
        .map_err(|e| anyhow!("Argon2 parameters rejected: {e}"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(passphrase.as_bytes(), &salt, key.as_mut())
        .map_err(|e| anyhow!("Argon2id key derivation failed: {e}"))?;

    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref())
        .map_err(|_| anyhow!("XChaCha20-Poly1305 rejected the derived key"))?;
    let pt = Zeroizing::new(serde_json::to_vec(pb)?);
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce), pt.as_slice())
        .map_err(|e| anyhow!("XChaCha20-Poly1305 encryption failed: {e}"))?;

    Ok(EncryptedPrivateBundle {
        version: BASELINE_VERSION,
        algo: ALGO_ID.into(),
        kdf: "argon2id".into(),
        kdf_params: Argon2Params {
            m_cost_kib: ARGON2_M_KIB,
            t_cost: ARGON2_T,
            p_cost: ARGON2_P,
        },
        cipher: "xchacha20poly1305".into(),
        salt: hex::encode(salt),
        nonce: hex::encode(nonce),
        ct: hex::encode(ct),
    })
}

/// Opens a sealed private bundle. The passphrase is not retained.
pub fn decrypt_private(enc: &EncryptedPrivateBundle, passphrase: &str) -> Result<PrivateBundle> {
    use argon2::{Algorithm, Argon2, Params, Version};
    use chacha20poly1305::{
        aead::{Aead, KeyInit},
        XChaCha20Poly1305, XNonce,
    };

    if enc.version != BASELINE_VERSION {
        bail!("encrypted key version {} is not {BASELINE_VERSION}", enc.version);
    }
    if enc.algo != ALGO_ID {
        bail!("encrypted key algorithm {} is not {ALGO_ID}", enc.algo);
    }
    if enc.kdf != "argon2id" {
        bail!("unsupported key derivation: {}", enc.kdf);
    }
    if enc.cipher != "xchacha20poly1305" {
        bail!("unsupported cipher: {}", enc.cipher);
    }
    let p = &enc.kdf_params;
    if p.m_cost_kib != ARGON2_M_KIB || p.t_cost != ARGON2_T || p.p_cost != ARGON2_P {
        bail!("rejecting Argon2 parameters that differ from the fixed costs");
    }

    let salt = hex::decode(&enc.salt).context("salt is not hex")?;
    let nonce = hex::decode(&enc.nonce).context("nonce is not hex")?;
    if salt.len() != 16 {
        bail!("salt is {} bytes, expected 16", salt.len());
    }
    if nonce.len() != 24 {
        bail!("nonce is {} bytes, expected 24", nonce.len());
    }

    let params = Params::new(ARGON2_M_KIB, ARGON2_T, ARGON2_P, Some(32))
        .map_err(|e| anyhow!("Argon2 parameters rejected: {e}"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(passphrase.as_bytes(), &salt, key.as_mut())
        .map_err(|e| anyhow!("Argon2id key derivation failed: {e}"))?;

    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref())
        .map_err(|_| anyhow!("XChaCha20-Poly1305 rejected the derived key"))?;
    let ct = hex::decode(&enc.ct).context("ciphertext is not hex")?;
    let pt = Zeroizing::new(
        cipher
            .decrypt(XNonce::from_slice(&nonce), ct.as_slice())
            .map_err(|_| anyhow!("private key decryption failed"))?,
    );
    let pb: PrivateBundle = serde_json::from_slice(pt.as_slice())?;
    let _ = pb.to_public()?;
    Ok(pb)
}

/// Loads a public bundle from a JSON file.
pub fn load_public(path: &Path) -> Result<PublicBundle> {
    let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let pb: PublicBundle = serde_json::from_slice(&bytes)?;
    if pb.version != BASELINE_VERSION {
        bail!(
            "public key {} has version {} (need {BASELINE_VERSION})",
            path.display(),
            pb.version
        );
    }
    if pb.algo != ALGO_ID {
        bail!(
            "public key {} uses {} (need {ALGO_ID})",
            path.display(),
            pb.algo
        );
    }
    let expect_id = compute_key_id(&pb.ed25519, &pb.ml_dsa_65)?;
    if expect_id != pb.key_id {
        bail!("public key {} key_id does not match its key bytes", path.display());
    }
    Ok(pb)
}
