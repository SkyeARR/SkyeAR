//! Software signer for the `port_signer` port.
//!
//! No HSM or secure enclave is available to this process. Secrets are sealed
//! on disk with Argon2id and XChaCha20-Poly1305, held in memory only while the
//! signer is open, and zeroized on rotate, destroy, and drop. The KDF cost is
//! fixed so a file cannot ask for a weaker seal.

#![forbid(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use port_signer::{KeyPhase, KeyRecord, PortSigner, SignerError};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const VERSION: u32 = 1;
const KDF: &str = "argon2id";
const AEAD: &str = "xchacha20poly1305";
const M_KIB: u32 = 8 * 1024;
const T_COST: u32 = 1;
const P_COST: u32 = 1;
const MAX_MESSAGE: usize = 64 * 1024;

/// Domain the desk uses when the runner signs an authorized plan id.
pub const TRADING_DOMAIN: &[u8] = b"skye-arr/trading/v1";

/// Software signer. One sealed file, one active secret.
pub struct SoftwareSigner {
    path: PathBuf,
    inner: Mutex<Inner>,
}

struct Inner {
    phase: KeyPhase,
    secret: Option<SigningKey>,
    key_id: String,
    public_key: Vec<u8>,
    retired: Vec<KeyRecord>,
}

#[derive(Serialize, Deserialize)]
struct SealFile {
    version: u32,
    kdf: String,
    m_kib: u32,
    t: u32,
    p: u32,
    aead: String,
    salt_hex: String,
    nonce_hex: String,
    public_hex: String,
    key_id: String,
    ciphertext_hex: String,
}

impl SoftwareSigner {
    /// Create a new sealed key. Fails if `dir` already holds a seal.
    pub fn generate(dir: &Path, passphrase: &str) -> Result<Self, SignerError> {
        check_passphrase(passphrase)?;
        fs::create_dir_all(dir).map_err(|err| SignerError::Seal(err.to_string()))?;
        set_dir_mode(dir);
        let path = seal_path(dir);
        if path.exists() {
            return Err(SignerError::Refused("seal already exists"));
        }
        let secret = SigningKey::generate(&mut rand::rngs::OsRng);
        write_seal(&path, passphrase, &secret)?;
        Ok(Self::from_loaded(path, secret))
    }

    /// Unseal an existing key. A wrong passphrase or a tampered file fails closed.
    pub fn open(dir: &Path, passphrase: &str) -> Result<Self, SignerError> {
        check_passphrase(passphrase)?;
        let path = seal_path(dir);
        let secret = read_seal(&path, passphrase)?;
        Ok(Self::from_loaded(path, secret))
    }

    fn from_loaded(path: PathBuf, secret: SigningKey) -> Self {
        let public_key = secret.verifying_key().to_bytes().to_vec();
        let key_id = key_id_of(&public_key);
        Self {
            path,
            inner: Mutex::new(Inner {
                phase: KeyPhase::Active,
                secret: Some(secret),
                key_id,
                public_key,
                retired: Vec::new(),
            }),
        }
    }
}

impl PortSigner for SoftwareSigner {
    fn key_id(&self) -> Result<String, SignerError> {
        let guard = self.inner.lock().map_err(|_| SignerError::Locked)?;
        if guard.phase == KeyPhase::Destroyed {
            return Err(SignerError::Destroyed);
        }
        Ok(guard.key_id.clone())
    }

    fn phase(&self) -> Result<KeyPhase, SignerError> {
        let guard = self.inner.lock().map_err(|_| SignerError::Locked)?;
        Ok(guard.phase)
    }

    fn public_key(&self) -> Result<Vec<u8>, SignerError> {
        let guard = self.inner.lock().map_err(|_| SignerError::Locked)?;
        if guard.phase == KeyPhase::Destroyed {
            return Err(SignerError::Destroyed);
        }
        Ok(guard.public_key.clone())
    }

    fn sign(&self, domain: &[u8], message: &[u8]) -> Result<Vec<u8>, SignerError> {
        let signed = domain_message(domain, message)?;
        let guard = self.inner.lock().map_err(|_| SignerError::Locked)?;
        let Some(secret) = guard.secret.as_ref() else {
            return Err(match guard.phase {
                KeyPhase::Destroyed => SignerError::Destroyed,
                KeyPhase::Retired | KeyPhase::Active => SignerError::Refused("no active secret"),
            });
        };
        if guard.phase != KeyPhase::Active {
            return Err(SignerError::Refused("key is not active"));
        }
        let signature = secret.sign(&signed);
        Ok(signature.to_bytes().to_vec())
    }

    fn rotate(&self, passphrase: &str) -> Result<KeyRecord, SignerError> {
        check_passphrase(passphrase)?;
        let mut guard = self.inner.lock().map_err(|_| SignerError::Locked)?;
        if guard.phase != KeyPhase::Active || guard.secret.is_none() {
            return Err(SignerError::Refused("rotate requires an active key"));
        }
        let next = SigningKey::generate(&mut rand::rngs::OsRng);
        write_seal(&self.path, passphrase, &next)?;
        if let Some(previous) = guard.secret.take() {
            let public_key = previous.verifying_key().to_bytes().to_vec();
            let key_id = key_id_of(&public_key);
            guard.retired.push(KeyRecord {
                key_id,
                phase: KeyPhase::Retired,
                public_key,
            });
            // Drop zeroizes via ed25519-dalek's ZeroizeOnDrop (zeroize feature).
            drop(previous);
        }
        let public_key = next.verifying_key().to_bytes().to_vec();
        let key_id = key_id_of(&public_key);
        guard.secret = Some(next);
        guard.public_key = public_key.clone();
        guard.key_id = key_id.clone();
        guard.phase = KeyPhase::Active;
        Ok(KeyRecord {
            key_id,
            phase: KeyPhase::Active,
            public_key,
        })
    }

    fn destroy(&self) -> Result<(), SignerError> {
        let mut guard = self.inner.lock().map_err(|_| SignerError::Locked)?;
        if guard.phase == KeyPhase::Destroyed {
            return Ok(());
        }
        if let Some(secret) = guard.secret.take() {
            drop(secret);
        }
        erase_file(&self.path)?;
        guard.public_key.clear();
        guard.key_id.clear();
        guard.phase = KeyPhase::Destroyed;
        Ok(())
    }
}

impl Drop for SoftwareSigner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(secret) = guard.secret.take() {
                drop(secret);
            }
            guard.phase = KeyPhase::Destroyed;
        }
    }
}

/// Verify a signature produced by [`PortSigner::sign`]. Public only.
pub fn verify(
    public_key: &[u8],
    domain: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), SignerError> {
    let signed = domain_message(domain, message)?;
    let public_bytes: [u8; 32] = public_key
        .try_into()
        .map_err(|_| SignerError::Refused("public key must be 32 bytes"))?;
    let key = VerifyingKey::from_bytes(&public_bytes)
        .map_err(|_| SignerError::Refused("public key rejected"))?;
    let sig =
        Signature::from_slice(signature).map_err(|_| SignerError::Refused("signature rejected"))?;
    key.verify(&signed, &sig)
        .map_err(|_| SignerError::Refused("signature did not verify"))
}

fn check_passphrase(passphrase: &str) -> Result<(), SignerError> {
    if passphrase.len() < 8 || passphrase.len() > 256 {
        return Err(SignerError::Refused(
            "passphrase must be between 8 and 256 bytes",
        ));
    }
    Ok(())
}

fn domain_message(domain: &[u8], message: &[u8]) -> Result<Vec<u8>, SignerError> {
    if domain.is_empty() || message.is_empty() {
        return Err(SignerError::Refused("domain and message are required"));
    }
    if domain.len() > 128 || message.len() > MAX_MESSAGE {
        return Err(SignerError::Refused("domain or message is too long"));
    }
    let mut out = Vec::with_capacity(domain.len() + 1 + message.len());
    out.extend_from_slice(domain);
    out.push(0xff);
    out.extend_from_slice(message);
    Ok(out)
}

fn key_id_of(public_key: &[u8]) -> String {
    let digest = Sha256::digest(public_key);
    hex::encode(&digest[..16])
}

fn seal_path(dir: &Path) -> PathBuf {
    dir.join("trading.seal")
}

fn write_seal(path: &Path, passphrase: &str, secret: &SigningKey) -> Result<(), SignerError> {
    let seed = Zeroizing::new(secret.to_bytes());
    let public_key = secret.verifying_key().to_bytes();
    let sealed = seal_bytes(passphrase, seed.as_ref())?;
    let file = SealFile {
        version: VERSION,
        kdf: KDF.to_owned(),
        m_kib: M_KIB,
        t: T_COST,
        p: P_COST,
        aead: AEAD.to_owned(),
        salt_hex: hex::encode(sealed.salt),
        nonce_hex: hex::encode(sealed.nonce),
        public_hex: hex::encode(public_key),
        key_id: key_id_of(&public_key),
        ciphertext_hex: hex::encode(sealed.ciphertext),
    };
    let json =
        serde_json::to_vec_pretty(&file).map_err(|err| SignerError::Seal(err.to_string()))?;
    atomic_write(path, &json)
}

struct SealedBytes {
    salt: [u8; 16],
    nonce: [u8; 24],
    ciphertext: Vec<u8>,
}

fn seal_bytes(passphrase: &str, plaintext: &[u8]) -> Result<SealedBytes, SignerError> {
    let mut salt = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let key = derive_key(passphrase, &salt)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref())
        .map_err(|_| SignerError::Seal("aead key rejected".into()))?;
    let mut nonce_bytes = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = XNonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: b"skye-arr/signer/v1",
            },
        )
        .map_err(|_| SignerError::Seal("seal failed".into()))?;
    Ok(SealedBytes {
        salt,
        nonce: nonce_bytes,
        ciphertext,
    })
}

fn read_seal(path: &Path, passphrase: &str) -> Result<SigningKey, SignerError> {
    let bytes = fs::read(path).map_err(|err| SignerError::Seal(err.to_string()))?;
    let file: SealFile = serde_json::from_slice(&bytes)
        .map_err(|_| SignerError::Seal("seal file is not a signer record".into()))?;
    if file.version != VERSION
        || file.kdf != KDF
        || file.aead != AEAD
        || file.m_kib != M_KIB
        || file.t != T_COST
        || file.p != P_COST
    {
        return Err(SignerError::Refused(
            "refusing a seal with unexpected costs",
        ));
    }
    let salt = decode_array::<16>(&file.salt_hex, "salt")?;
    let nonce = decode_array::<24>(&file.nonce_hex, "nonce")?;
    let ciphertext = hex::decode(&file.ciphertext_hex)
        .map_err(|_| SignerError::Seal("ciphertext is not hex".into()))?;
    let key = derive_key(passphrase, &salt)?;
    let cipher = XChaCha20Poly1305::new_from_slice(key.as_ref())
        .map_err(|_| SignerError::Seal("aead key rejected".into()))?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad: b"skye-arr/signer/v1",
                },
            )
            .map_err(|_| SignerError::Seal("seal did not open".into()))?,
    );
    let seed: [u8; 32] = plaintext
        .as_slice()
        .try_into()
        .map_err(|_| SignerError::Seal("unsealed key has the wrong length".into()))?;
    let secret = SigningKey::from_bytes(&seed);
    let public_key = secret.verifying_key().to_bytes();
    if hex::encode(public_key) != file.public_hex || key_id_of(&public_key) != file.key_id {
        return Err(SignerError::Seal(
            "unsealed key does not match the public record".into(),
        ));
    }
    Ok(secret)
}

fn derive_key(passphrase: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, SignerError> {
    use argon2::{Algorithm, Argon2, Params, Version};
    let params = Params::new(M_KIB, T_COST, P_COST, Some(32))
        .map_err(|err| SignerError::Seal(err.to_string()))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(passphrase.as_bytes(), salt, key.as_mut())
        .map_err(|err| SignerError::Seal(err.to_string()))?;
    Ok(key)
}

fn decode_array<const N: usize>(hex_text: &str, label: &str) -> Result<[u8; N], SignerError> {
    let bytes =
        hex::decode(hex_text).map_err(|_| SignerError::Seal(format!("{label} is not hex")))?;
    bytes
        .try_into()
        .map_err(|_| SignerError::Seal(format!("{label} has the wrong length")))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), SignerError> {
    let tmp = path.with_extension("seal.tmp");
    {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|err| SignerError::Seal(err.to_string()))?;
        file.write_all(bytes)
            .map_err(|err| SignerError::Seal(err.to_string()))?;
        file.sync_all()
            .map_err(|err| SignerError::Seal(err.to_string()))?;
    }
    fs::rename(&tmp, path).map_err(|err| SignerError::Seal(err.to_string()))?;
    Ok(())
}

fn erase_file(path: &Path) -> Result<(), SignerError> {
    if !path.exists() {
        return Ok(());
    }
    let len = match fs::metadata(path) {
        Ok(meta) => usize::try_from(meta.len()).unwrap_or(0),
        Err(_) => 0,
    };
    let zeros = vec![0u8; len];
    atomic_write(path, &zeros)?;
    fs::remove_file(path).map_err(|err| SignerError::Seal(err.to_string()))?;
    Ok(())
}

fn set_dir_mode(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail(msg: &str) -> ! {
        eprintln!("{msg}");
        std::process::exit(101);
    }

    fn ok<T, E: std::fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => fail(&err.to_string()),
        }
    }

    #[test]
    fn sign_rotate_destroy_and_a_tampered_seal_fails() {
        let dir = ok(tempfile::tempdir());
        let signer = ok(SoftwareSigner::generate(dir.path(), "passphrase-1"));
        let first_id = ok(signer.key_id());
        let first_public = ok(signer.public_key());
        let signature = ok(signer.sign(TRADING_DOMAIN, b"plan-1"));
        assert!(verify(&first_public, TRADING_DOMAIN, b"plan-1", &signature).is_ok());
        assert!(verify(&first_public, b"other-domain", b"plan-1", &signature).is_err());
        assert!(signer.sign(b"", b"plan-1").is_err());
        assert!(SoftwareSigner::generate(dir.path(), "passphrase-1").is_err());

        let rotated = ok(signer.rotate("passphrase-2"));
        assert_ne!(rotated.key_id, first_id);
        assert!(verify(&first_public, TRADING_DOMAIN, b"plan-1", &signature).is_ok());
        let second = ok(signer.sign(TRADING_DOMAIN, b"plan-2"));
        assert!(verify(&rotated.public_key, TRADING_DOMAIN, b"plan-2", &second).is_ok());
        assert!(SoftwareSigner::open(dir.path(), "passphrase-1").is_err());
        let reopened = ok(SoftwareSigner::open(dir.path(), "passphrase-2"));
        assert_eq!(ok(reopened.key_id()), rotated.key_id);

        let mode = ok(fs::metadata(seal_path(dir.path()))).permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(mode.mode() & 0o777, 0o600);
        }

        let raw = ok(fs::read(seal_path(dir.path())));
        let mut damaged = raw.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 0x01;
        ok(fs::write(seal_path(dir.path()), &damaged));
        assert!(SoftwareSigner::open(dir.path(), "passphrase-2").is_err());
        ok(fs::write(seal_path(dir.path()), &raw));

        ok(reopened.destroy());
        assert_eq!(ok(reopened.phase()), KeyPhase::Destroyed);
        assert!(reopened.sign(TRADING_DOMAIN, b"plan-3").is_err());
        assert!(!seal_path(dir.path()).exists());
        assert!(SoftwareSigner::generate(dir.path(), "short").is_err());
    }
}
