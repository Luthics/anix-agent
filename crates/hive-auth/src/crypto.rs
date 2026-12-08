//! Pure-Rust Post-Quantum cryptographic primitives (ML-DSA-65, ML-KEM-768, ChaCha20-Poly1305, HKDF-SHA256).

use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit as AeadKeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key as AeadKey, Nonce as AeadNonce};
use hkdf::Hkdf;
use ml_dsa::{
    EncodedSignature, EncodedVerifyingKey, KeyExport as DsaKeyExport, Keypair as _, MlDsa65,
    Seed as DsaSeed, Signature as DsaSignature, Signer, SigningKey, Verifier, VerifyingKey,
};
use ml_kem::{
    Ciphertext as KemCiphertext, Decapsulate, DecapsulationKey, Encapsulate, EncapsulationKey,
    KeyExport as KemKeyExport, MlKem768, Seed as KemSeed,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Errors produced by `hive-auth`.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("cryptographic operation failed: {0}")]
    Crypto(String),
    #[error("invalid key or encoding: {0}")]
    InvalidEncoding(String),
    #[error("certificate rejected: {0}")]
    CertRejected(String),
    #[error("certificate revoked: {0}")]
    CertRevoked(String),
    #[error("ticket rejected: {0}")]
    TicketRejected(String),
    #[error("CRL rejected: {0}")]
    CrlRejected(String),
    #[error("handshake failed: {0}")]
    Handshake(String),
    #[error("transport I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(String),
}

/// Algorithm agility tag embedded in all wire certificates, keys, and envelopes.
///
/// Explicitly excludes Ed25519 / 256-bit ECC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyAlg {
    /// NIST FIPS 204 ML-DSA-65 digital signature algorithm.
    MlDsa65,
    /// NIST FIPS 203 ML-KEM-768 key encapsulation mechanism.
    MlKem768,
}

impl KeyAlg {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MlDsa65 => "ml-dsa-65",
            Self::MlKem768 => "ml-kem-768",
        }
    }
}

/// Fill a fixed-size array with OS CSPRNG bytes.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).expect("OS CSPRNG unavailable");
    buf
}

/// Compute SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let out = hasher.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// Encode bytes as lowercase hex string.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode a lowercase/uppercase hex string into bytes.
pub fn hex_decode(s: &str) -> Result<Vec<u8>, AuthError> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(AuthError::InvalidEncoding("odd hex length".into()));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, AuthError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(AuthError::InvalidEncoding(format!(
            "invalid hex byte 0x{b:02x}"
        ))),
    }
}

/// Compute full lowercase SHA-256 hex digest (`sha256:<64 hex>`).
pub fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256(data))
}

/// Short human-readable fingerprint (`sha256:<first 16 hex chars>`).
pub fn short_fp(full_hex: &str) -> String {
    let clean = full_hex.strip_prefix("sha256:").unwrap_or(full_hex);
    let prefix: String = clean.chars().take(16).collect();
    format!("sha256:{prefix}")
}

/// Base64url (no padding) encode helper.
pub fn b64_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Base64url (no padding) decode helper.
pub fn b64_decode(s: &str) -> Result<Vec<u8>, AuthError> {
    URL_SAFE_NO_PAD
        .decode(s.trim())
        .map_err(|e| AuthError::InvalidEncoding(format!("base64url decode: {e}")))
}

/// Constant-time equality comparison for secrets, digests, and tokens.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

/// Derive `out.len()` bytes using HKDF-SHA256.
pub fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8], out: &mut [u8]) -> Result<(), AuthError> {
    let hk = Hkdf::<Sha256>::new(Some(salt), ikm);
    hk.expand(info, out)
        .map_err(|e| AuthError::Crypto(format!("HKDF-SHA256 expand failed: {e}")))
}

/// Encrypt and authenticate `plaintext` with ChaCha20-Poly1305 (RFC 8439).
pub fn aead_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, AuthError> {
    let cipher = ChaCha20Poly1305::new(&AeadKey::from(*key));
    let nonce_arr = AeadNonce::from(*nonce);
    cipher
        .encrypt(
            &nonce_arr,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| AuthError::Crypto("ChaCha20-Poly1305 seal failed".into()))
}

/// Decrypt and verify `ciphertext` with ChaCha20-Poly1305 (RFC 8439).
pub fn aead_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, AuthError> {
    let cipher = ChaCha20Poly1305::new(&AeadKey::from(*key));
    let nonce_arr = AeadNonce::from(*nonce);
    cipher
        .decrypt(
            &nonce_arr,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| AuthError::Crypto("ChaCha20-Poly1305 authentication failed".into()))
}

// ─────────────────────────────── ML-DSA-65 Signing Keys ───────────────────────────────

/// Post-Quantum ML-DSA-65 public verifying key (precomputes NTT matrix on construction).
#[derive(Clone)]
pub struct SigningPublicKey {
    inner: VerifyingKey<MlDsa65>,
    raw: Vec<u8>,
    fp_hex: String,
}

impl fmt::Debug for SigningPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningPublicKey")
            .field("alg", &KeyAlg::MlDsa65)
            .field("fp", &short_fp(&self.fp_hex))
            .finish()
    }
}

impl PartialEq for SigningPublicKey {
    fn eq(&self, other: &Self) -> bool {
        ct_eq(&self.raw, &other.raw)
    }
}

impl Eq for SigningPublicKey {}

impl SigningPublicKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AuthError> {
        let enc = EncodedVerifyingKey::<MlDsa65>::try_from(bytes).map_err(|_| {
            AuthError::InvalidEncoding(format!(
                "invalid ML-DSA-65 public key length: got {}",
                bytes.len()
            ))
        })?;
        let inner = VerifyingKey::<MlDsa65>::new(&enc);
        let fp_hex = sha256_hex(bytes);
        Ok(Self {
            inner,
            raw: bytes.to_vec(),
            fp_hex,
        })
    }

    pub fn from_b64(s: &str) -> Result<Self, AuthError> {
        let bytes = b64_decode(s)?;
        Self::from_bytes(&bytes)
    }

    pub fn to_bytes(&self) -> &[u8] {
        &self.raw
    }

    pub fn to_b64(&self) -> String {
        b64_encode(&self.raw)
    }

    /// Full 64-char lowercase hex SHA-256 fingerprint of this public key.
    pub fn fingerprint_hex(&self) -> &str {
        &self.fp_hex
    }

    /// Verify a domain-separated ML-DSA-65 signature (`domain || 0x00 || msg`).
    pub fn verify_domain(
        &self,
        domain: &[u8],
        msg: &[u8],
        sig_bytes: &[u8],
    ) -> Result<(), AuthError> {
        let sig = DsaSignature::<MlDsa65>::try_from(sig_bytes)
            .map_err(|_| AuthError::InvalidEncoding("invalid ML-DSA-65 signature bytes".into()))?;
        let mut framed = Vec::with_capacity(domain.len() + 1 + msg.len());
        framed.extend_from_slice(domain);
        framed.push(0);
        framed.extend_from_slice(msg);
        self.inner
            .verify(&framed, &sig)
            .map_err(|_| AuthError::Crypto("ML-DSA-65 signature verification failed".into()))
    }

    pub fn verify_domain_b64(
        &self,
        domain: &[u8],
        msg: &[u8],
        sig_b64: &str,
    ) -> Result<(), AuthError> {
        let sig = b64_decode(sig_b64)?;
        self.verify_domain(domain, msg, &sig)
    }
}

/// Post-Quantum ML-DSA-65 signing keypair (32-byte FIPS 204 seed, zeroized on drop).
#[derive(Clone, ZeroizeOnDrop)]
pub struct SigningKeypair {
    seed: [u8; 32],
    #[zeroize(skip)]
    sk: SigningKey<MlDsa65>,
    #[zeroize(skip)]
    pk: SigningPublicKey,
}

impl fmt::Debug for SigningKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKeypair")
            .field("alg", &KeyAlg::MlDsa65)
            .field("fp", &short_fp(self.pk.fingerprint_hex()))
            .field("seed", &"[REDACTED]")
            .finish()
    }
}

impl SigningKeypair {
    /// Generate a fresh ML-DSA-65 keypair from OS CSPRNG.
    pub fn generate() -> Self {
        let seed = random_bytes::<32>();
        Self::from_seed(seed)
    }

    /// Reconstruct deterministically from a 32-byte FIPS 204 seed.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let dsa_seed: DsaSeed = seed.into();
        let sk = SigningKey::<MlDsa65>::from_seed(&dsa_seed);
        let vk = sk.verifying_key();
        let raw = DsaKeyExport::to_bytes(&vk).to_vec();
        let fp_hex = sha256_hex(&raw);
        let pk = SigningPublicKey {
            inner: vk,
            raw,
            fp_hex,
        };
        Self { seed, sk, pk }
    }

    pub fn from_seed_b64(s: &str) -> Result<Self, AuthError> {
        let mut bytes = b64_decode(s)?;
        if bytes.len() != 32 {
            bytes.zeroize();
            return Err(AuthError::InvalidEncoding(format!(
                "invalid ML-DSA-65 seed length: expected 32, got {}",
                bytes.len()
            )));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes);
        bytes.zeroize();
        Ok(Self::from_seed(seed))
    }

    pub fn seed_b64(&self) -> String {
        b64_encode(&self.seed)
    }

    pub fn public_key(&self) -> &SigningPublicKey {
        &self.pk
    }

    pub fn alg(&self) -> KeyAlg {
        KeyAlg::MlDsa65
    }

    /// Sign `domain || 0x00 || msg` using ML-DSA-65.
    pub fn sign_domain(&self, domain: &[u8], msg: &[u8]) -> Vec<u8> {
        let mut framed = Vec::with_capacity(domain.len() + 1 + msg.len());
        framed.extend_from_slice(domain);
        framed.push(0);
        framed.extend_from_slice(msg);
        let sig = self.sk.sign(&framed);
        let enc: EncodedSignature<MlDsa65> = sig.encode();
        enc.to_vec()
    }

    pub fn sign_domain_b64(&self, domain: &[u8], msg: &[u8]) -> String {
        b64_encode(&self.sign_domain(domain, msg))
    }
}

// ─────────────────────────────── ML-KEM-768 Key Exchange ───────────────────────────────

/// Post-Quantum ML-KEM-768 public encapsulation key (1184 bytes).
#[derive(Clone)]
pub struct KemPublicKey {
    inner: EncapsulationKey<MlKem768>,
    raw: Vec<u8>,
    fp_hex: String,
}

impl fmt::Debug for KemPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KemPublicKey")
            .field("alg", &KeyAlg::MlKem768)
            .field("fp", &short_fp(&self.fp_hex))
            .finish()
    }
}

impl PartialEq for KemPublicKey {
    fn eq(&self, other: &Self) -> bool {
        ct_eq(&self.raw, &other.raw)
    }
}

impl Eq for KemPublicKey {}

impl KemPublicKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AuthError> {
        let arr = ml_kem::Key::<EncapsulationKey<MlKem768>>::try_from(bytes).map_err(|_| {
            AuthError::InvalidEncoding(format!(
                "invalid ML-KEM-768 public key length: got {}",
                bytes.len()
            ))
        })?;
        let inner = EncapsulationKey::<MlKem768>::new(&arr)
            .map_err(|_| AuthError::InvalidEncoding("malformed ML-KEM-768 public key".into()))?;
        let fp_hex = sha256_hex(bytes);
        Ok(Self {
            inner,
            raw: bytes.to_vec(),
            fp_hex,
        })
    }

    pub fn from_b64(s: &str) -> Result<Self, AuthError> {
        let bytes = b64_decode(s)?;
        Self::from_bytes(&bytes)
    }

    pub fn to_bytes(&self) -> &[u8] {
        &self.raw
    }

    pub fn to_b64(&self) -> String {
        b64_encode(&self.raw)
    }

    pub fn fingerprint_hex(&self) -> &str {
        &self.fp_hex
    }

    /// Encapsulate a fresh 32-byte shared secret to this public key.
    ///
    /// Returns `(ciphertext_1088_bytes, shared_secret_32_bytes)`.
    pub fn encapsulate(&self) -> (Vec<u8>, [u8; 32]) {
        let (ct, ss) = self.inner.encapsulate();
        let mut secret = [0u8; 32];
        secret.copy_from_slice(ss.as_slice());
        (ct.as_slice().to_vec(), secret)
    }
}

/// Post-Quantum ML-KEM-768 keypair (64-byte FIPS 203 seed, zeroized on drop).
#[derive(Clone, ZeroizeOnDrop)]
pub struct KemKeypair {
    seed: [u8; 64],
    #[zeroize(skip)]
    dk: DecapsulationKey<MlKem768>,
    #[zeroize(skip)]
    ek: KemPublicKey,
}

impl fmt::Debug for KemKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KemKeypair")
            .field("alg", &KeyAlg::MlKem768)
            .field("fp", &short_fp(self.ek.fingerprint_hex()))
            .field("seed", &"[REDACTED]")
            .finish()
    }
}

impl KemKeypair {
    /// Generate a fresh ML-KEM-768 keypair from OS CSPRNG.
    pub fn generate() -> Self {
        let seed = random_bytes::<64>();
        Self::from_seed(seed)
    }

    /// Reconstruct deterministically from a 64-byte FIPS 203 `(d || z)` seed.
    pub fn from_seed(seed: [u8; 64]) -> Self {
        let kem_seed: KemSeed = seed.into();
        let dk = DecapsulationKey::<MlKem768>::from_seed(kem_seed);
        let ek_inner = dk.encapsulation_key().clone();
        let raw = KemKeyExport::to_bytes(&ek_inner).as_slice().to_vec();
        let fp_hex = sha256_hex(&raw);
        let ek = KemPublicKey {
            inner: ek_inner,
            raw,
            fp_hex,
        };
        Self { seed, dk, ek }
    }

    pub fn from_seed_b64(s: &str) -> Result<Self, AuthError> {
        let mut bytes = b64_decode(s)?;
        if bytes.len() != 64 {
            bytes.zeroize();
            return Err(AuthError::InvalidEncoding(format!(
                "invalid ML-KEM-768 seed length: expected 64, got {}",
                bytes.len()
            )));
        }
        let mut seed = [0u8; 64];
        seed.copy_from_slice(&bytes);
        bytes.zeroize();
        Ok(Self::from_seed(seed))
    }

    pub fn seed_b64(&self) -> String {
        b64_encode(&self.seed)
    }

    pub fn public_key(&self) -> &KemPublicKey {
        &self.ek
    }

    pub fn alg(&self) -> KeyAlg {
        KeyAlg::MlKem768
    }

    /// Decapsulate a 1088-byte ML-KEM-768 ciphertext into the 32-byte shared secret.
    pub fn decapsulate(&self, ct_bytes: &[u8]) -> Result<[u8; 32], AuthError> {
        let ct = KemCiphertext::<MlKem768>::try_from(ct_bytes).map_err(|_| {
            AuthError::InvalidEncoding(format!(
                "invalid ML-KEM-768 ciphertext length: got {}",
                ct_bytes.len()
            ))
        })?;
        let ss = self.dk.decapsulate(&ct);
        let mut secret = [0u8; 32];
        secret.copy_from_slice(ss.as_slice());
        Ok(secret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ml_dsa_65_sign_verify_and_seed_roundtrip() {
        let kp = SigningKeypair::generate();
        let kp2 = SigningKeypair::from_seed_b64(&kp.seed_b64()).unwrap();
        assert_eq!(kp.public_key(), kp2.public_key());

        let sig = kp.sign_domain(b"test-domain", b"hello post-quantum world");
        assert!(
            kp2.public_key()
                .verify_domain(b"test-domain", b"hello post-quantum world", &sig)
                .is_ok()
        );
        // Domain separation check
        assert!(
            kp2.public_key()
                .verify_domain(b"other-domain", b"hello post-quantum world", &sig)
                .is_err()
        );
        // Tamper check
        assert!(
            kp2.public_key()
                .verify_domain(b"test-domain", b"tampered", &sig)
                .is_err()
        );
    }

    #[test]
    fn ml_kem_768_encaps_decaps_and_seed_roundtrip() {
        let kp = KemKeypair::generate();
        let kp2 = KemKeypair::from_seed_b64(&kp.seed_b64()).unwrap();
        assert_eq!(kp.public_key(), kp2.public_key());

        let ek = KemPublicKey::from_b64(&kp.public_key().to_b64()).unwrap();
        let (ct, ss_sender) = ek.encapsulate();
        let ss_receiver = kp2.decapsulate(&ct).unwrap();
        assert_eq!(ss_sender, ss_receiver);
    }

    #[test]
    fn aead_seal_open_roundtrip_and_aad_binding() {
        let key = random_bytes::<32>();
        let nonce = random_bytes::<12>();
        let ct = aead_seal(&key, &nonce, b"aad-1", b"secret payload").unwrap();
        let pt = aead_open(&key, &nonce, b"aad-1", &ct).unwrap();
        assert_eq!(pt, b"secret payload");
        assert!(aead_open(&key, &nonce, b"aad-2", &ct).is_err());
    }
}
