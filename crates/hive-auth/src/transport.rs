//! `APQT/1` — Pure-Rust Post-Quantum Mutual-Auth Encrypted Transport (ML-KEM-768 + ML-DSA-65 + ChaCha20-Poly1305).
//!
//! Provides:
//! - 1.5-RTT forward-secret mutual-auth handshake with encrypted certificates and automatic CRL sync.
//! - Sync [`PqSyncStream`] (`std::io::Read + Write`) and async [`AsyncPqStream`] (`tokio::io::AsyncRead + AsyncWrite`).
//! - Keep-alive [`PqClientPool`] that amortizes the ~0.8 ms PQ handshake across thousands of HTTP/1.1 requests.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(feature = "tokio")]
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(feature = "tokio")]
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
#[cfg(feature = "tokio")]
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use zeroize::Zeroize;

use crate::acl::VerifiedCaller;
use crate::cert::{
    CertVerifier, NodeCert, NodeIdentity, SignedCrl, SignedPolicy, SignedTrustRing, TrustChain,
    now_unix_secs,
};
use crate::crypto::{
    AuthError, KemKeypair, KemPublicKey, aead_open, aead_seal, ct_eq, hkdf_sha256, random_bytes,
    sha256,
};

/// 5-byte protocol preface identifying an `APQT/1` encrypted connection on `:19001`.
pub const APQT_PREFACE: &[u8; 5] = b"APQT\x01";

const MAX_HANDSHAKE_FRAME_BYTES: usize = 1024 * 1024;
const MAX_RECORD_PLAINTEXT: usize = 32 * 1024;
const AEAD_TAG_LEN: usize = 16;
const MAX_RECORD_CIPHERTEXT: usize = MAX_RECORD_PLAINTEXT + AEAD_TAG_LEN;
const DIR_C2S: u8 = 0x01;
const DIR_S2C: u8 = 0x02;

const DOMAIN_SERVER_AUTH: &[u8] = b"anix-apqt-v1-server-auth";
const DOMAIN_CLIENT_AUTH: &[u8] = b"anix-apqt-v1-client-auth";
const INFO_HS_KEYS: &[u8] = b"anix-apqt-v1-hs-keys";
const INFO_APP_KEYS: &[u8] = b"anix-apqt-v1-app-keys";

/// Callback invoked when a peer handshake delivers a newer valid [`TrustChain`].
pub type RingUpdateCallback = Arc<dyn Fn(&TrustChain) + Send + Sync>;
/// Callback invoked when a peer handshake delivers a newer valid [`SignedPolicy`].
pub type PolicyUpdateCallback = Arc<dyn Fn(&SignedPolicy) + Send + Sync>;

/// Shared node credentials & verifier required by both `APQT/1` servers and clients.
#[derive(Clone)]
pub struct PqServerConfig {
    pub identity: Arc<NodeIdentity>,
    pub cert: Arc<NodeCert>,
    pub verifier: Arc<CertVerifier>,
    /// Optional callback invoked when a peer handshake delivers a newer valid `TrustChain`.
    pub on_ring_updated: Option<RingUpdateCallback>,
    /// Optional callback invoked when a peer handshake delivers a newer valid `SignedPolicy`.
    pub on_policy_updated: Option<PolicyUpdateCallback>,
}

impl std::fmt::Debug for PqServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqServerConfig")
            .field("node_id", &self.cert.payload.node_id)
            .field("role", &self.cert.payload.role)
            .field("ring_epoch", &self.verifier.ring_epoch())
            .field("crl_rev", &self.verifier.crl_rev())
            .field("policy_rev", &self.verifier.policy_rev())
            .finish()
    }
}

impl PqServerConfig {
    pub fn new(
        identity: Arc<NodeIdentity>,
        cert: Arc<NodeCert>,
        verifier: Arc<CertVerifier>,
    ) -> Self {
        Self {
            identity,
            cert,
            verifier,
            on_ring_updated: None,
            on_policy_updated: None,
        }
    }

    pub fn with_ring_callback<F>(mut self, f: F) -> Self
    where
        F: Fn(&TrustChain) + Send + Sync + 'static,
    {
        self.on_ring_updated = Some(Arc::new(f));
        self
    }

    pub fn with_policy_callback<F>(mut self, f: F) -> Self
    where
        F: Fn(&SignedPolicy) + Send + Sync + 'static,
    {
        self.on_policy_updated = Some(Arc::new(f));
        self
    }

    fn apply_ring_updates(&self, updates: &[SignedTrustRing]) -> Result<(), AuthError> {
        if !updates.is_empty()
            && self.verifier.update_trust_ring(updates)?
            && let Some(ref cb) = self.on_ring_updated
        {
            cb(&self.verifier.trust_chain());
        }
        Ok(())
    }

    fn apply_crl_update(&self, candidate: Option<SignedCrl>) -> Result<(), AuthError> {
        if let Some(crl) = candidate {
            self.verifier.update_crl(crl)?;
        }
        Ok(())
    }

    fn apply_policy_update(&self, candidate: Option<SignedPolicy>) -> Result<(), AuthError> {
        if let Some(pol) = candidate
            && self.verifier.update_policy(pol.clone())?
            && let Some(ref cb) = self.on_policy_updated
        {
            cb(&pol);
        }
        Ok(())
    }
}

/// Metadata returned upon completing an `APQT/1` handshake.
#[derive(Debug, Clone)]
pub struct PqHandshakeResult {
    pub caller: VerifiedCaller,
    pub peer_cert: NodeCert,
    verifier: Arc<CertVerifier>,
    last_checked_crl_gen: Arc<AtomicUsize>,
}

impl PqHandshakeResult {
    fn new(caller: VerifiedCaller, peer_cert: NodeCert, verifier: Arc<CertVerifier>) -> Self {
        let checked_gen = verifier.crl_generation();
        Self {
            caller,
            peer_cert,
            verifier,
            last_checked_crl_gen: Arc::new(AtomicUsize::new(checked_gen)),
        }
    }

    fn check_revocation(&self) -> io::Result<()> {
        let cur_gen = self.verifier.crl_generation();
        if !self.verifier.is_crl_poisoned()
            && cur_gen == self.last_checked_crl_gen.load(Ordering::Acquire)
        {
            return Ok(());
        }
        if self
            .verifier
            .session_revoked(&self.caller, &self.peer_cert.payload.issuer_key_fp)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "APQT/1 peer revoked",
            ));
        }
        self.last_checked_crl_gen.store(cur_gen, Ordering::Release);
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ClientHello {
    client_nonce: [u8; 32],
    ephem_kem_ek: Vec<u8>,
    cluster_fp: String,
    #[serde(default)]
    ring_epoch: u64,
    crl_rev: u64,
    #[serde(default)]
    policy_rev: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct ServerHelloClear {
    server_nonce: [u8; 32],
    kem_ct: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AuthFlight {
    cert: NodeCert,
    #[serde(default)]
    ring_epoch: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ring_updates: Vec<SignedTrustRing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crl_update: Option<SignedCrl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy_update: Option<SignedPolicy>,
    sig_b64: String,
}

#[derive(Zeroize)]
struct DirectionalKeys {
    c2s_key: [u8; 32],
    c2s_iv: [u8; 12],
    s2c_key: [u8; 32],
    s2c_iv: [u8; 12],
}

impl Drop for DirectionalKeys {
    fn drop(&mut self) {
        self.zeroize();
    }
}

fn derive_directional_keys(
    ss: &[u8; 32],
    transcript_hash: &[u8; 32],
    info: &[u8],
) -> Result<DirectionalKeys, AuthError> {
    let mut material = [0u8; 88];
    hkdf_sha256(ss, transcript_hash, info, &mut material)?;
    let mut c2s_key = [0u8; 32];
    let mut c2s_iv = [0u8; 12];
    let mut s2c_key = [0u8; 32];
    let mut s2c_iv = [0u8; 12];
    c2s_key.copy_from_slice(&material[0..32]);
    c2s_iv.copy_from_slice(&material[32..44]);
    s2c_key.copy_from_slice(&material[44..76]);
    s2c_iv.copy_from_slice(&material[76..88]);
    material.zeroize();
    Ok(DirectionalKeys {
        c2s_key,
        c2s_iv,
        s2c_key,
        s2c_iv,
    })
}

fn build_nonce(iv: &[u8; 12], seq: u64) -> [u8; 12] {
    let mut nonce = *iv;
    let seq_bytes = seq.to_be_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= seq_bytes[i];
    }
    nonce
}

fn build_record_aad(dir: u8, seq: u64, ct_len: u32) -> [u8; 13] {
    let mut aad = [0u8; 13];
    aad[0] = dir;
    aad[1..9].copy_from_slice(&seq.to_be_bytes());
    aad[9..13].copy_from_slice(&ct_len.to_be_bytes());
    aad
}

fn build_server_auth_digest(
    hs_transcript: &[u8; 32],
    cert: &NodeCert,
    crl_update: Option<&SignedCrl>,
) -> Result<[u8; 32], AuthError> {
    let mut buf = Vec::new();
    buf.extend_from_slice(hs_transcript);
    buf.extend_from_slice(
        &serde_json::to_vec(cert).map_err(|e| AuthError::Handshake(e.to_string()))?,
    );
    if let Some(crl) = crl_update {
        buf.extend_from_slice(
            &serde_json::to_vec(crl).map_err(|e| AuthError::Handshake(e.to_string()))?,
        );
    }
    Ok(sha256(&buf))
}

fn build_client_auth_digest(
    hs_transcript: &[u8; 32],
    flight2b_plain: &[u8],
    cert: &NodeCert,
    crl_update: Option<&SignedCrl>,
) -> Result<[u8; 32], AuthError> {
    let mut buf = Vec::new();
    buf.extend_from_slice(hs_transcript);
    buf.extend_from_slice(flight2b_plain);
    buf.extend_from_slice(
        &serde_json::to_vec(cert).map_err(|e| AuthError::Handshake(e.to_string()))?,
    );
    if let Some(crl) = crl_update {
        buf.extend_from_slice(
            &serde_json::to_vec(crl).map_err(|e| AuthError::Handshake(e.to_string()))?,
        );
    }
    Ok(sha256(&buf))
}

#[derive(Zeroize)]
struct RecordCipherState {
    write_key: [u8; 32],
    write_iv: [u8; 12],
    write_dir: u8,
    write_seq: u64,
    read_key: [u8; 32],
    read_iv: [u8; 12],
    read_dir: u8,
    read_seq: u64,
}

impl Drop for RecordCipherState {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl std::fmt::Debug for RecordCipherState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordCipherState")
            .field("write_seq", &self.write_seq)
            .field("read_seq", &self.read_seq)
            .finish()
    }
}

impl RecordCipherState {
    fn for_client(keys: &DirectionalKeys) -> Self {
        Self {
            write_key: keys.c2s_key,
            write_iv: keys.c2s_iv,
            write_dir: DIR_C2S,
            write_seq: 0,
            read_key: keys.s2c_key,
            read_iv: keys.s2c_iv,
            read_dir: DIR_S2C,
            read_seq: 0,
        }
    }

    fn for_server(keys: &DirectionalKeys) -> Self {
        Self {
            write_key: keys.s2c_key,
            write_iv: keys.s2c_iv,
            write_dir: DIR_S2C,
            write_seq: 0,
            read_key: keys.c2s_key,
            read_iv: keys.c2s_iv,
            read_dir: DIR_C2S,
            read_seq: 0,
        }
    }

    fn seal_frame(&mut self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
        if self.write_seq >= u64::MAX - 1 {
            return Err(io::Error::other("APQT/1 write sequence exhausted"));
        }
        let seq = self.write_seq;
        self.write_seq += 1;
        let nonce = build_nonce(&self.write_iv, seq);
        let ct_len = (plaintext.len() + AEAD_TAG_LEN) as u32;
        let aad = build_record_aad(self.write_dir, seq, ct_len);
        let ct = aead_seal(&self.write_key, &nonce, &aad, plaintext)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut framed = Vec::with_capacity(4 + ct.len());
        framed.extend_from_slice(&(ct.len() as u32).to_be_bytes());
        framed.extend_from_slice(&ct);
        Ok(framed)
    }

    fn open_ciphertext(&mut self, ciphertext: &[u8]) -> io::Result<Vec<u8>> {
        if self.read_seq >= u64::MAX - 1 {
            return Err(io::Error::other("APQT/1 read sequence exhausted"));
        }
        let seq = self.read_seq;
        self.read_seq += 1;
        let nonce = build_nonce(&self.read_iv, seq);
        let aad = build_record_aad(self.read_dir, seq, ciphertext.len() as u32);
        aead_open(&self.read_key, &nonce, &aad, ciphertext)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }
}

// ─────────────────────────────── Sync Handshake & Stream ───────────────────────────────

fn write_sync_frame<W: Write>(w: &mut W, payload: &[u8]) -> Result<(), AuthError> {
    if payload.len() > MAX_HANDSHAKE_FRAME_BYTES {
        return Err(AuthError::Handshake("handshake frame too large".into()));
    }
    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(payload)?;
    w.flush()?;
    Ok(())
}

fn read_sync_frame<R: Read>(r: &mut R) -> Result<Vec<u8>, AuthError> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_HANDSHAKE_FRAME_BYTES {
        return Err(AuthError::Handshake(format!(
            "invalid handshake frame length {len}"
        )));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Synchronous `APQT/1` encrypted stream wrapping a `Read + Write` transport (e.g. `TcpStream`).
#[derive(Debug)]
pub struct PqSyncStream<S> {
    inner: S,
    cipher: RecordCipherState,
    read_buf: Vec<u8>,
    read_pos: usize,
    peer: PqHandshakeResult,
}

impl<S> PqSyncStream<S> {
    pub fn peer(&self) -> &PqHandshakeResult {
        &self.peer
    }

    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: Read> Read for PqSyncStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.peer.check_revocation()?;
        if self.read_pos < self.read_buf.len() {
            let n = (self.read_buf.len() - self.read_pos).min(buf.len());
            buf[..n].copy_from_slice(&self.read_buf[self.read_pos..self.read_pos + n]);
            self.read_pos += n;
            if self.read_pos >= self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
            }
            return Ok(n);
        }
        let mut len_buf = [0u8; 4];
        match self.inner.read_exact(&mut len_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
            Err(e) => return Err(e),
        }
        let ct_len = u32::from_be_bytes(len_buf) as usize;
        if !(AEAD_TAG_LEN..=MAX_RECORD_CIPHERTEXT).contains(&ct_len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("APQT/1 invalid record length {ct_len}"),
            ));
        }
        let mut ct = vec![0u8; ct_len];
        self.inner.read_exact(&mut ct)?;
        self.peer.check_revocation()?;
        let pt = self.cipher.open_ciphertext(&ct)?;
        let n = pt.len().min(buf.len());
        buf[..n].copy_from_slice(&pt[..n]);
        if n < pt.len() {
            self.read_buf = pt;
            self.read_pos = n;
        }
        Ok(n)
    }
}

impl<S: Write> Write for PqSyncStream<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk = &buf[..buf.len().min(MAX_RECORD_PLAINTEXT)];
        self.peer.check_revocation()?;
        let framed = self.cipher.seal_frame(chunk)?;
        self.inner.write_all(&framed)?;
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Perform synchronous client-side `APQT/1` mutual-auth PQ handshake.
pub fn connect_pq_sync<S: Read + Write>(
    mut stream: S,
    cfg: &PqServerConfig,
) -> Result<PqSyncStream<S>, AuthError> {
    let ephem_kem = KemKeypair::generate();
    let client_hello = ClientHello {
        client_nonce: random_bytes::<32>(),
        ephem_kem_ek: ephem_kem.public_key().to_bytes().to_vec(),
        cluster_fp: cfg.verifier.cluster_fp(),
        ring_epoch: cfg.verifier.ring_epoch(),
        crl_rev: cfg.verifier.crl_rev(),
        policy_rev: cfg.verifier.policy_rev(),
    };
    let f1_bytes = serde_json::to_vec(&client_hello)
        .map_err(|e| AuthError::Handshake(format!("encode client hello: {e}")))?;

    stream.write_all(APQT_PREFACE)?;
    write_sync_frame(&mut stream, &f1_bytes)?;

    // Flight 2a (cleartext server nonce + ML-KEM-768 ciphertext)
    let f2a_bytes = read_sync_frame(&mut stream)?;
    let server_hello: ServerHelloClear = serde_json::from_slice(&f2a_bytes)
        .map_err(|e| AuthError::Handshake(format!("decode server hello: {e}")))?;

    let mut ss = ephem_kem.decapsulate(&server_hello.kem_ct)?;
    let mut hs_input = Vec::with_capacity(f1_bytes.len() + f2a_bytes.len());
    hs_input.extend_from_slice(&f1_bytes);
    hs_input.extend_from_slice(&f2a_bytes);
    let hs_transcript = sha256(&hs_input);
    let hs_keys = derive_directional_keys(&ss, &hs_transcript, INFO_HS_KEYS)?;

    // Flight 2b (encrypted ServerAuth)
    let f2b_ct = read_sync_frame(&mut stream)?;
    let f2b_plain = aead_open(
        &hs_keys.s2c_key,
        &build_nonce(&hs_keys.s2c_iv, 0),
        b"apqt-f2b",
        &f2b_ct,
    )?;
    let server_auth: AuthFlight = serde_json::from_slice(&f2b_plain)
        .map_err(|e| AuthError::Handshake(format!("decode server auth: {e}")))?;
    cfg.apply_ring_updates(&server_auth.ring_updates)?;
    cfg.apply_crl_update(server_auth.crl_update.clone())?;
    cfg.apply_policy_update(server_auth.policy_update.clone())?;

    let verified_server = cfg
        .verifier
        .verify_cert(&server_auth.cert, now_unix_secs())?;
    let server_digest = build_server_auth_digest(
        &hs_transcript,
        &server_auth.cert,
        server_auth.crl_update.as_ref(),
    )?;
    verified_server.sign_pk.verify_domain_b64(
        DOMAIN_SERVER_AUTH,
        &server_digest,
        &server_auth.sig_b64,
    )?;

    // Flight 3 (encrypted ClientAuth)
    let client_crl_update = if server_auth
        .crl_update
        .as_ref()
        .map(|c| c.payload.rev)
        .unwrap_or(0)
        < cfg.verifier.crl_rev()
    {
        Some(cfg.verifier.current_crl())
    } else {
        None
    };
    let client_digest = build_client_auth_digest(
        &hs_transcript,
        &f2b_plain,
        &cfg.cert,
        client_crl_update.as_ref(),
    )?;
    let client_sig = cfg
        .identity
        .signing
        .sign_domain_b64(DOMAIN_CLIENT_AUTH, &client_digest);
    let client_policy_update = if server_auth
        .policy_update
        .as_ref()
        .map(|p| p.payload.rev)
        .unwrap_or(0)
        < cfg.verifier.policy_rev()
    {
        cfg.verifier.current_policy()
    } else {
        None
    };
    let client_ring_updates = if cfg.verifier.ring_epoch() > server_auth.ring_epoch {
        cfg.verifier.ring_updates_since(server_auth.ring_epoch)
    } else {
        Vec::new()
    };
    let client_auth = AuthFlight {
        cert: (*cfg.cert).clone(),
        ring_epoch: cfg.verifier.ring_epoch(),
        ring_updates: client_ring_updates,
        crl_update: client_crl_update,
        policy_update: client_policy_update,
        sig_b64: client_sig,
    };
    let f3_plain = serde_json::to_vec(&client_auth)
        .map_err(|e| AuthError::Handshake(format!("encode client auth: {e}")))?;
    let f3_ct = aead_seal(
        &hs_keys.c2s_key,
        &build_nonce(&hs_keys.c2s_iv, 0),
        b"apqt-f3",
        &f3_plain,
    )?;
    write_sync_frame(&mut stream, &f3_ct)?;

    let mut final_in = Vec::with_capacity(32 + f2b_plain.len() + f3_plain.len());
    final_in.extend_from_slice(&hs_transcript);
    final_in.extend_from_slice(&f2b_plain);
    final_in.extend_from_slice(&f3_plain);
    let final_transcript = sha256(&final_in);
    let app_keys = derive_directional_keys(&ss, &final_transcript, INFO_APP_KEYS)?;
    ss.zeroize();

    Ok(PqSyncStream {
        inner: stream,
        cipher: RecordCipherState::for_client(&app_keys),
        read_buf: Vec::new(),
        read_pos: 0,
        peer: PqHandshakeResult::new(
            verified_server.caller,
            server_auth.cert,
            Arc::clone(&cfg.verifier),
        ),
    })
}

/// Perform synchronous server-side `APQT/1` mutual-auth PQ handshake.
///
/// Set `preface_already_consumed = true` if the caller already read/peaked [`APQT_PREFACE`].
pub fn accept_pq_sync<S: Read + Write>(
    mut stream: S,
    cfg: &PqServerConfig,
    preface_already_consumed: bool,
) -> Result<PqSyncStream<S>, AuthError> {
    if !preface_already_consumed {
        let mut pref = [0u8; 5];
        stream.read_exact(&mut pref)?;
        if &pref != APQT_PREFACE {
            return Err(AuthError::Handshake("invalid APQT/1 preface".into()));
        }
    }

    let f1_bytes = read_sync_frame(&mut stream)?;
    let client_hello: ClientHello = serde_json::from_slice(&f1_bytes)
        .map_err(|e| AuthError::Handshake(format!("decode client hello: {e}")))?;
    let local_cluster_fp = cfg.verifier.cluster_fp();
    if !ct_eq(
        client_hello.cluster_fp.as_bytes(),
        local_cluster_fp.as_bytes(),
    ) {
        return Err(AuthError::CertRejected("cluster_fp mismatch".into()));
    }
    let client_ek = KemPublicKey::from_bytes(&client_hello.ephem_kem_ek)?;
    let (kem_ct, mut ss) = client_ek.encapsulate();

    let server_hello = ServerHelloClear {
        server_nonce: random_bytes::<32>(),
        kem_ct,
    };
    let f2a_bytes = serde_json::to_vec(&server_hello)
        .map_err(|e| AuthError::Handshake(format!("encode server hello: {e}")))?;

    let mut hs_input = Vec::with_capacity(f1_bytes.len() + f2a_bytes.len());
    hs_input.extend_from_slice(&f1_bytes);
    hs_input.extend_from_slice(&f2a_bytes);
    let hs_transcript = sha256(&hs_input);
    let hs_keys = derive_directional_keys(&ss, &hs_transcript, INFO_HS_KEYS)?;

    let ring_updates = if cfg.verifier.ring_epoch() > client_hello.ring_epoch {
        cfg.verifier.ring_updates_since(client_hello.ring_epoch)
    } else {
        Vec::new()
    };
    let crl_update = if cfg.verifier.crl_rev() > client_hello.crl_rev {
        Some(cfg.verifier.current_crl())
    } else {
        None
    };
    let policy_update = if cfg.verifier.policy_rev() > client_hello.policy_rev {
        cfg.verifier.current_policy()
    } else {
        None
    };
    let server_digest = build_server_auth_digest(&hs_transcript, &cfg.cert, crl_update.as_ref())?;
    let server_sig = cfg
        .identity
        .signing
        .sign_domain_b64(DOMAIN_SERVER_AUTH, &server_digest);
    let server_auth = AuthFlight {
        cert: (*cfg.cert).clone(),
        ring_epoch: cfg.verifier.ring_epoch(),
        ring_updates,
        crl_update,
        policy_update,
        sig_b64: server_sig,
    };
    let f2b_plain = serde_json::to_vec(&server_auth)
        .map_err(|e| AuthError::Handshake(format!("encode server auth: {e}")))?;
    let f2b_ct = aead_seal(
        &hs_keys.s2c_key,
        &build_nonce(&hs_keys.s2c_iv, 0),
        b"apqt-f2b",
        &f2b_plain,
    )?;

    write_sync_frame(&mut stream, &f2a_bytes)?;
    write_sync_frame(&mut stream, &f2b_ct)?;

    // Flight 3 (encrypted ClientAuth)
    let f3_ct = read_sync_frame(&mut stream)?;
    let f3_plain = aead_open(
        &hs_keys.c2s_key,
        &build_nonce(&hs_keys.c2s_iv, 0),
        b"apqt-f3",
        &f3_ct,
    )?;
    let client_auth: AuthFlight = serde_json::from_slice(&f3_plain)
        .map_err(|e| AuthError::Handshake(format!("decode client auth: {e}")))?;
    cfg.apply_ring_updates(&client_auth.ring_updates)?;
    cfg.apply_crl_update(client_auth.crl_update.clone())?;
    cfg.apply_policy_update(client_auth.policy_update.clone())?;

    let verified_client = cfg
        .verifier
        .verify_cert(&client_auth.cert, now_unix_secs())?;
    let client_digest = build_client_auth_digest(
        &hs_transcript,
        &f2b_plain,
        &client_auth.cert,
        client_auth.crl_update.as_ref(),
    )?;
    verified_client.sign_pk.verify_domain_b64(
        DOMAIN_CLIENT_AUTH,
        &client_digest,
        &client_auth.sig_b64,
    )?;

    let mut final_in = Vec::with_capacity(32 + f2b_plain.len() + f3_plain.len());
    final_in.extend_from_slice(&hs_transcript);
    final_in.extend_from_slice(&f2b_plain);
    final_in.extend_from_slice(&f3_plain);
    let final_transcript = sha256(&final_in);
    let app_keys = derive_directional_keys(&ss, &final_transcript, INFO_APP_KEYS)?;
    ss.zeroize();

    Ok(PqSyncStream {
        inner: stream,
        cipher: RecordCipherState::for_server(&app_keys),
        read_buf: Vec::new(),
        read_pos: 0,
        peer: PqHandshakeResult::new(
            verified_client.caller,
            client_auth.cert,
            Arc::clone(&cfg.verifier),
        ),
    })
}

// ─────────────────────────────── Async Handshake & Stream ───────────────────────────────

#[cfg(feature = "tokio")]
mod async_pq {
    use super::*;

    async fn write_async_frame<W: AsyncWrite + Unpin>(
        w: &mut W,
        payload: &[u8],
    ) -> Result<(), AuthError> {
        if payload.len() > MAX_HANDSHAKE_FRAME_BYTES {
            return Err(AuthError::Handshake("handshake frame too large".into()));
        }
        w.write_all(&(payload.len() as u32).to_be_bytes()).await?;
        w.write_all(payload).await?;
        w.flush().await?;
        Ok(())
    }

    async fn read_async_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Vec<u8>, AuthError> {
        let mut len_buf = [0u8; 4];
        r.read_exact(&mut len_buf).await?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_HANDSHAKE_FRAME_BYTES {
            return Err(AuthError::Handshake(format!(
                "invalid handshake frame length {len}"
            )));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).await?;
        Ok(buf)
    }

    #[derive(Debug)]
    enum ReadPhase {
        Header { buf: [u8; 4], filled: usize },
        Body { buf: Vec<u8>, filled: usize },
    }

    /// Asynchronous `APQT/1` encrypted stream implementing `tokio::io::AsyncRead + AsyncWrite`.
    ///
    /// Works directly with `hyper`, `axum`, and `tokio-tungstenite` (WebSockets)!
    #[derive(Debug)]
    pub struct AsyncPqStream<S> {
        inner: S,
        cipher: RecordCipherState,
        read_phase: ReadPhase,
        plain_buf: Vec<u8>,
        plain_pos: usize,
        write_buf: Vec<u8>,
        write_pos: usize,
        peer: PqHandshakeResult,
    }

    impl<S> AsyncPqStream<S> {
        pub fn peer(&self) -> &PqHandshakeResult {
            &self.peer
        }
    }

    impl<S: AsyncRead + Unpin> AsyncRead for AsyncPqStream<S> {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            out: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            this.peer.check_revocation()?;
            loop {
                if this.plain_pos < this.plain_buf.len() {
                    let n = (this.plain_buf.len() - this.plain_pos).min(out.remaining());
                    out.put_slice(&this.plain_buf[this.plain_pos..this.plain_pos + n]);
                    this.plain_pos += n;
                    if this.plain_pos >= this.plain_buf.len() {
                        this.plain_buf.clear();
                        this.plain_pos = 0;
                    }
                    return Poll::Ready(Ok(()));
                }

                match &mut this.read_phase {
                    ReadPhase::Header { buf, filled } => {
                        let mut rb = ReadBuf::new(&mut buf[*filled..]);
                        match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Ready(Ok(())) => {
                                let n = rb.filled().len();
                                if n == 0 {
                                    if *filled == 0 {
                                        // Clean EOF at record boundary
                                        return Poll::Ready(Ok(()));
                                    }
                                    return Poll::Ready(Err(io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "truncated APQT/1 record header",
                                    )));
                                }
                                *filled += n;
                                if *filled == 4 {
                                    let ct_len = u32::from_be_bytes(*buf) as usize;
                                    if !(AEAD_TAG_LEN..=MAX_RECORD_CIPHERTEXT).contains(&ct_len) {
                                        return Poll::Ready(Err(io::Error::new(
                                            io::ErrorKind::InvalidData,
                                            format!("APQT/1 invalid record length {ct_len}"),
                                        )));
                                    }
                                    this.read_phase = ReadPhase::Body {
                                        buf: vec![0u8; ct_len],
                                        filled: 0,
                                    };
                                }
                            }
                        }
                    }
                    ReadPhase::Body { buf, filled } => {
                        let mut rb = ReadBuf::new(&mut buf[*filled..]);
                        match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                            Poll::Ready(Ok(())) => {
                                let n = rb.filled().len();
                                if n == 0 {
                                    return Poll::Ready(Err(io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "truncated APQT/1 record body",
                                    )));
                                }
                                *filled += n;
                                if *filled == buf.len() {
                                    let pt = match this.cipher.open_ciphertext(buf) {
                                        Ok(pt) => pt,
                                        Err(e) => return Poll::Ready(Err(e)),
                                    };
                                    this.read_phase = ReadPhase::Header {
                                        buf: [0u8; 4],
                                        filled: 0,
                                    };
                                    this.plain_buf = pt;
                                    this.plain_pos = 0;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for AsyncPqStream<S> {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            this.peer.check_revocation()?;
            // Drain any previously sealed ciphertext first for backpressure correctness.
            while this.write_pos < this.write_buf.len() {
                match Pin::new(&mut this.inner).poll_write(cx, &this.write_buf[this.write_pos..]) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "APQT/1 underlying write returned 0",
                        )));
                    }
                    Poll::Ready(Ok(n)) => this.write_pos += n,
                }
            }
            this.write_buf.clear();
            this.write_pos = 0;

            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }

            let chunk = &buf[..buf.len().min(MAX_RECORD_PLAINTEXT)];
            this.write_buf = match this.cipher.seal_frame(chunk) {
                Ok(f) => f,
                Err(e) => return Poll::Ready(Err(e)),
            };
            this.write_pos = 0;

            // Best-effort immediate write of the newly sealed frame.
            while this.write_pos < this.write_buf.len() {
                match Pin::new(&mut this.inner).poll_write(cx, &this.write_buf[this.write_pos..]) {
                    Poll::Pending => break,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "APQT/1 underlying write returned 0",
                        )));
                    }
                    Poll::Ready(Ok(n)) => this.write_pos += n,
                }
            }
            if this.write_pos >= this.write_buf.len() {
                this.write_buf.clear();
                this.write_pos = 0;
            }
            Poll::Ready(Ok(chunk.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            this.peer.check_revocation()?;
            while this.write_pos < this.write_buf.len() {
                match Pin::new(&mut this.inner).poll_write(cx, &this.write_buf[this.write_pos..]) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "APQT/1 flush write returned 0",
                        )));
                    }
                    Poll::Ready(Ok(n)) => this.write_pos += n,
                }
            }
            this.write_buf.clear();
            this.write_pos = 0;
            Pin::new(&mut this.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match self.as_mut().poll_flush(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
            Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
        }
    }

    /// Perform asynchronous client-side `APQT/1` mutual-auth PQ handshake.
    pub async fn connect_pq_async<S: AsyncRead + AsyncWrite + Unpin>(
        mut stream: S,
        cfg: &PqServerConfig,
    ) -> Result<AsyncPqStream<S>, AuthError> {
        let ephem_kem = KemKeypair::generate();
        let client_hello = ClientHello {
            client_nonce: random_bytes::<32>(),
            ephem_kem_ek: ephem_kem.public_key().to_bytes().to_vec(),
            cluster_fp: cfg.verifier.cluster_fp(),
            ring_epoch: cfg.verifier.ring_epoch(),
            crl_rev: cfg.verifier.crl_rev(),
            policy_rev: cfg.verifier.policy_rev(),
        };
        let f1_bytes = serde_json::to_vec(&client_hello)
            .map_err(|e| AuthError::Handshake(format!("encode client hello: {e}")))?;

        stream.write_all(APQT_PREFACE).await?;
        write_async_frame(&mut stream, &f1_bytes).await?;

        let f2a_bytes = read_async_frame(&mut stream).await?;
        let server_hello: ServerHelloClear = serde_json::from_slice(&f2a_bytes)
            .map_err(|e| AuthError::Handshake(format!("decode server hello: {e}")))?;

        let mut ss = ephem_kem.decapsulate(&server_hello.kem_ct)?;
        let mut hs_input = Vec::with_capacity(f1_bytes.len() + f2a_bytes.len());
        hs_input.extend_from_slice(&f1_bytes);
        hs_input.extend_from_slice(&f2a_bytes);
        let hs_transcript = sha256(&hs_input);
        let hs_keys = derive_directional_keys(&ss, &hs_transcript, INFO_HS_KEYS)?;

        let f2b_ct = read_async_frame(&mut stream).await?;
        let f2b_plain = aead_open(
            &hs_keys.s2c_key,
            &build_nonce(&hs_keys.s2c_iv, 0),
            b"apqt-f2b",
            &f2b_ct,
        )?;
        let server_auth: AuthFlight = serde_json::from_slice(&f2b_plain)
            .map_err(|e| AuthError::Handshake(format!("decode server auth: {e}")))?;
        cfg.apply_ring_updates(&server_auth.ring_updates)?;
        cfg.apply_crl_update(server_auth.crl_update.clone())?;
        cfg.apply_policy_update(server_auth.policy_update.clone())?;

        let verified_server = cfg
            .verifier
            .verify_cert(&server_auth.cert, now_unix_secs())?;
        let server_digest = build_server_auth_digest(
            &hs_transcript,
            &server_auth.cert,
            server_auth.crl_update.as_ref(),
        )?;
        verified_server.sign_pk.verify_domain_b64(
            DOMAIN_SERVER_AUTH,
            &server_digest,
            &server_auth.sig_b64,
        )?;

        let client_crl_update = if server_auth
            .crl_update
            .as_ref()
            .map(|c| c.payload.rev)
            .unwrap_or(0)
            < cfg.verifier.crl_rev()
        {
            Some(cfg.verifier.current_crl())
        } else {
            None
        };
        let client_digest = build_client_auth_digest(
            &hs_transcript,
            &f2b_plain,
            &cfg.cert,
            client_crl_update.as_ref(),
        )?;
        let client_sig = cfg
            .identity
            .signing
            .sign_domain_b64(DOMAIN_CLIENT_AUTH, &client_digest);
        let client_policy_update = if server_auth
            .policy_update
            .as_ref()
            .map(|p| p.payload.rev)
            .unwrap_or(0)
            < cfg.verifier.policy_rev()
        {
            cfg.verifier.current_policy()
        } else {
            None
        };
        let client_ring_updates = if cfg.verifier.ring_epoch() > server_auth.ring_epoch {
            cfg.verifier.ring_updates_since(server_auth.ring_epoch)
        } else {
            Vec::new()
        };
        let client_auth = AuthFlight {
            cert: (*cfg.cert).clone(),
            ring_epoch: cfg.verifier.ring_epoch(),
            ring_updates: client_ring_updates,
            crl_update: client_crl_update,
            policy_update: client_policy_update,
            sig_b64: client_sig,
        };
        let f3_plain = serde_json::to_vec(&client_auth)
            .map_err(|e| AuthError::Handshake(format!("encode client auth: {e}")))?;
        let f3_ct = aead_seal(
            &hs_keys.c2s_key,
            &build_nonce(&hs_keys.c2s_iv, 0),
            b"apqt-f3",
            &f3_plain,
        )?;
        write_async_frame(&mut stream, &f3_ct).await?;

        let mut final_in = Vec::with_capacity(32 + f2b_plain.len() + f3_plain.len());
        final_in.extend_from_slice(&hs_transcript);
        final_in.extend_from_slice(&f2b_plain);
        final_in.extend_from_slice(&f3_plain);
        let final_transcript = sha256(&final_in);
        let app_keys = derive_directional_keys(&ss, &final_transcript, INFO_APP_KEYS)?;
        ss.zeroize();

        Ok(AsyncPqStream {
            inner: stream,
            cipher: RecordCipherState::for_client(&app_keys),
            read_phase: ReadPhase::Header {
                buf: [0u8; 4],
                filled: 0,
            },
            plain_buf: Vec::new(),
            plain_pos: 0,
            write_buf: Vec::new(),
            write_pos: 0,
            peer: PqHandshakeResult::new(
                verified_server.caller,
                server_auth.cert,
                Arc::clone(&cfg.verifier),
            ),
        })
    }

    /// Perform asynchronous server-side `APQT/1` mutual-auth PQ handshake.
    pub async fn accept_pq_async<S: AsyncRead + AsyncWrite + Unpin>(
        mut stream: S,
        cfg: &PqServerConfig,
        preface_already_consumed: bool,
    ) -> Result<AsyncPqStream<S>, AuthError> {
        if !preface_already_consumed {
            let mut pref = [0u8; 5];
            stream.read_exact(&mut pref).await?;
            if &pref != APQT_PREFACE {
                return Err(AuthError::Handshake("invalid APQT/1 preface".into()));
            }
        }

        let f1_bytes = read_async_frame(&mut stream).await?;
        let client_hello: ClientHello = serde_json::from_slice(&f1_bytes)
            .map_err(|e| AuthError::Handshake(format!("decode client hello: {e}")))?;
        let local_cluster_fp = cfg.verifier.cluster_fp();
        if !ct_eq(
            client_hello.cluster_fp.as_bytes(),
            local_cluster_fp.as_bytes(),
        ) {
            return Err(AuthError::CertRejected("cluster_fp mismatch".into()));
        }
        let client_ek = KemPublicKey::from_bytes(&client_hello.ephem_kem_ek)?;
        let (kem_ct, mut ss) = client_ek.encapsulate();

        let server_hello = ServerHelloClear {
            server_nonce: random_bytes::<32>(),
            kem_ct,
        };
        let f2a_bytes = serde_json::to_vec(&server_hello)
            .map_err(|e| AuthError::Handshake(format!("encode server hello: {e}")))?;

        let mut hs_input = Vec::with_capacity(f1_bytes.len() + f2a_bytes.len());
        hs_input.extend_from_slice(&f1_bytes);
        hs_input.extend_from_slice(&f2a_bytes);
        let hs_transcript = sha256(&hs_input);
        let hs_keys = derive_directional_keys(&ss, &hs_transcript, INFO_HS_KEYS)?;

        let ring_updates = if cfg.verifier.ring_epoch() > client_hello.ring_epoch {
            cfg.verifier.ring_updates_since(client_hello.ring_epoch)
        } else {
            Vec::new()
        };
        let crl_update = if cfg.verifier.crl_rev() > client_hello.crl_rev {
            Some(cfg.verifier.current_crl())
        } else {
            None
        };
        let policy_update = if cfg.verifier.policy_rev() > client_hello.policy_rev {
            cfg.verifier.current_policy()
        } else {
            None
        };
        let server_digest =
            build_server_auth_digest(&hs_transcript, &cfg.cert, crl_update.as_ref())?;
        let server_sig = cfg
            .identity
            .signing
            .sign_domain_b64(DOMAIN_SERVER_AUTH, &server_digest);
        let server_auth = AuthFlight {
            cert: (*cfg.cert).clone(),
            ring_epoch: cfg.verifier.ring_epoch(),
            ring_updates,
            crl_update,
            policy_update,
            sig_b64: server_sig,
        };
        let f2b_plain = serde_json::to_vec(&server_auth)
            .map_err(|e| AuthError::Handshake(format!("encode server auth: {e}")))?;
        let f2b_ct = aead_seal(
            &hs_keys.s2c_key,
            &build_nonce(&hs_keys.s2c_iv, 0),
            b"apqt-f2b",
            &f2b_plain,
        )?;

        write_async_frame(&mut stream, &f2a_bytes).await?;
        write_async_frame(&mut stream, &f2b_ct).await?;

        let f3_ct = read_async_frame(&mut stream).await?;
        let f3_plain = aead_open(
            &hs_keys.c2s_key,
            &build_nonce(&hs_keys.c2s_iv, 0),
            b"apqt-f3",
            &f3_ct,
        )?;
        let client_auth: AuthFlight = serde_json::from_slice(&f3_plain)
            .map_err(|e| AuthError::Handshake(format!("decode client auth: {e}")))?;
        cfg.apply_ring_updates(&client_auth.ring_updates)?;
        cfg.apply_crl_update(client_auth.crl_update.clone())?;
        cfg.apply_policy_update(client_auth.policy_update.clone())?;

        let verified_client = cfg
            .verifier
            .verify_cert(&client_auth.cert, now_unix_secs())?;
        let client_digest = build_client_auth_digest(
            &hs_transcript,
            &f2b_plain,
            &client_auth.cert,
            client_auth.crl_update.as_ref(),
        )?;
        verified_client.sign_pk.verify_domain_b64(
            DOMAIN_CLIENT_AUTH,
            &client_digest,
            &client_auth.sig_b64,
        )?;

        let mut final_in = Vec::with_capacity(32 + f2b_plain.len() + f3_plain.len());
        final_in.extend_from_slice(&hs_transcript);
        final_in.extend_from_slice(&f2b_plain);
        final_in.extend_from_slice(&f3_plain);
        let final_transcript = sha256(&final_in);
        let app_keys = derive_directional_keys(&ss, &final_transcript, INFO_APP_KEYS)?;
        ss.zeroize();

        Ok(AsyncPqStream {
            inner: stream,
            cipher: RecordCipherState::for_server(&app_keys),
            read_phase: ReadPhase::Header {
                buf: [0u8; 4],
                filled: 0,
            },
            plain_buf: Vec::new(),
            plain_pos: 0,
            write_buf: Vec::new(),
            write_pos: 0,
            peer: PqHandshakeResult::new(
                verified_client.caller,
                client_auth.cert,
                Arc::clone(&cfg.verifier),
            ),
        })
    }
}

#[cfg(feature = "tokio")]
pub use async_pq::{AsyncPqStream, accept_pq_async, connect_pq_async};

// ─────────────────────────────── Keep-Alive HTTP/1.1 PQ Pool ───────────────────────────────

const POOL_IDLE_TTL: Duration = Duration::from_secs(60);
const MAX_IDLE_PER_HOST: usize = 4;

#[derive(Debug)]
struct PooledConn {
    stream: PqSyncStream<TcpStream>,
    last_used: Instant,
}

/// Thread-safe HTTP/1.1 Keep-Alive connection pool over `APQT/1` encrypted streams.
///
/// Reuses authenticated PQ streams across requests, reducing steady-state per-request
/// cryptographic cost to **0 ML-DSA / 0 ML-KEM ops** and **< 0.01 ms** AEAD.
#[derive(Debug, Default)]
pub struct PqClientPool {
    idle: Mutex<HashMap<String, VecDeque<PooledConn>>>,
}

impl PqClientPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.idle.lock() {
            guard.clear();
        }
    }

    pub fn evict_revoked(&self, crl: &SignedCrl) {
        if let Ok(mut guard) = self.idle.lock() {
            guard.retain(|_, queue| {
                queue.retain(|conn| {
                    let peer = conn.stream.peer();
                    !crl.revokes_caller(&peer.caller)
                        && !crl.is_key_revoked(&peer.peer_cert.payload.issuer_key_fp)
                });
                !queue.is_empty()
            });
        }
    }

    fn take(&self, host_port: &str) -> Option<PqSyncStream<TcpStream>> {
        let mut guard = self.idle.lock().ok()?;
        let queue = guard.get_mut(host_port)?;
        while let Some(conn) = queue.pop_front() {
            if conn.last_used.elapsed() < POOL_IDLE_TTL {
                return Some(conn.stream);
            }
        }
        None
    }

    fn put(&self, host_port: &str, stream: PqSyncStream<TcpStream>) {
        let Ok(mut guard) = self.idle.lock() else {
            return;
        };
        // An in-flight request may have been checked out during eviction.
        if stream.peer.check_revocation().is_err() {
            return;
        }
        let queue = guard.entry(host_port.to_owned()).or_default();
        queue.retain(|c| c.last_used.elapsed() < POOL_IDLE_TTL);
        if queue.len() < MAX_IDLE_PER_HOST {
            queue.push_back(PooledConn {
                stream,
                last_used: Instant::now(),
            });
        }
    }

    fn dial(
        host_port: &str,
        cfg: &PqServerConfig,
        timeout: Duration,
    ) -> Result<PqSyncStream<TcpStream>, String> {
        let addr = host_port
            .to_socket_addrs()
            .map_err(|e| format!("failed resolving `{host_port}`: {e}"))?
            .next()
            .ok_or_else(|| format!("no socket address resolved for `{host_port}`"))?;
        let tcp = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("failed connecting to `{host_port}`: {e}"))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(timeout));
        let _ = tcp.set_write_timeout(Some(timeout));
        connect_pq_sync(tcp, cfg)
            .map_err(|e| format!("APQT/1 handshake with `{host_port}` failed: {e}"))
    }

    /// Execute an HTTP/1.1 `POST` or `GET` over a pooled `APQT/1` encrypted keep-alive stream.
    pub fn request_json(
        &self,
        host_port: &str,
        method: &str,
        path: &str,
        body: &[u8],
        cfg: &PqServerConfig,
        timeout: Duration,
    ) -> Result<(u16, Vec<u8>), String> {
        // Attempt once on a pooled keep-alive connection if available.
        if let Some(mut stream) = self.take(host_port) {
            let _ = stream.inner.set_read_timeout(Some(timeout));
            let _ = stream.inner.set_write_timeout(Some(timeout));
            if let Ok((status, resp_body, keep_alive)) =
                send_http1_keepalive(&mut stream, host_port, method, path, body)
            {
                if keep_alive {
                    self.put(host_port, stream);
                }
                return Ok((status, resp_body));
            }
            // Stale idle connection -> fall through and dial fresh PQ stream.
        }

        let mut stream = Self::dial(host_port, cfg, timeout)?;
        let (status, resp_body, keep_alive) =
            send_http1_keepalive(&mut stream, host_port, method, path, body)
                .map_err(|e| format!("PQ HTTP request `{method} {host_port}{path}` failed: {e}"))?;
        if keep_alive {
            self.put(host_port, stream);
        }
        Ok((status, resp_body))
    }
}

fn send_http1_keepalive<S: Read + Write>(
    stream: &mut S,
    host_port: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> io::Result<(u16, Vec<u8>, bool)> {
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: keep-alive\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    head.extend_from_slice(body);
    stream.write_all(&head)?;
    stream.flush()?;

    // Read HTTP response header byte-by-byte / small buffer until `\r\n\r\n`.
    let mut raw = Vec::with_capacity(512);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP response header too large",
            ));
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before HTTP response headers",
            ));
        }
        raw.extend_from_slice(&tmp[..n]);
    };

    let head_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head_str.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status"))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut server_close = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().to_ascii_lowercase();
            if kl == "content-length" {
                content_length = vl.parse::<usize>().ok();
            } else if kl == "transfer-encoding" && vl.contains("chunked") {
                chunked = true;
            } else if kl == "connection" && vl.contains("close") {
                server_close = true;
            }
        }
    }

    let mut leftover = raw[header_end + 4..].to_vec();
    let body_out = if let Some(cl) = content_length {
        while leftover.len() < cl {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF reading Content-Length body",
                ));
            }
            leftover.extend_from_slice(&tmp[..n]);
        }
        leftover.truncate(cl);
        leftover
    } else if chunked {
        decode_chunked_body(stream, leftover)?
    } else {
        // Connection-delimited response (cannot keep alive)
        server_close = true;
        loop {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            leftover.extend_from_slice(&tmp[..n]);
        }
        leftover
    };

    Ok((status, body_out, !server_close))
}

fn decode_chunked_body<R: Read>(stream: &mut R, mut buf: Vec<u8>) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut cursor = 0usize;
    loop {
        // Ensure chunk size line `\r\n` is in `buf[cursor..]`.
        let crlf = loop {
            if let Some(pos) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + pos;
            }
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in chunked header",
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size_line = String::from_utf8_lossy(&buf[cursor..crlf]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
        cursor = crlf + 2;
        if chunk_len == 0 {
            // Consume trailing `\r\n`
            while buf.len() < cursor + 2 {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            break;
        }
        while buf.len() < cursor + chunk_len + 2 {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in chunked payload",
                ));
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&buf[cursor..cursor + chunk_len]);
        cursor += chunk_len + 2;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cert::{AdminAuthority, DEFAULT_CERT_TTL_SECS, IdentityStore, NodeRole};
    use std::net::TcpListener;

    fn make_cluster_pair() -> (AdminAuthority, PqServerConfig, PqServerConfig) {
        let dir = std::env::temp_dir().join(format!(
            "hive-apqt-test-{}",
            crate::crypto::hex_encode(&random_bytes::<8>())
        ));
        let store = IdentityStore::new(&dir);
        let (mut auth, id_a, cert_a) = store
            .bootstrap_or_load_admin("node-a", Some("pq-test"))
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let id_b = Arc::new(NodeIdentity::generate());
        let (cert_b, _) = auth
            .issue_node_cert(
                "node-b",
                NodeRole::Worker,
                vec!["gpu".into()],
                id_b.signing.public_key(),
                id_b.kem.public_key(),
                DEFAULT_CERT_TTL_SECS,
            )
            .unwrap();
        let ver_a = Arc::clone(auth.verifier());
        let ver_b = Arc::new(CertVerifier::new(auth.trust_chain(), auth.crl()).unwrap());
        let cfg_a = PqServerConfig::new(id_a, Arc::new(cert_a), ver_a);
        let cfg_b = PqServerConfig::new(id_b, Arc::new(cert_b), ver_b);
        (auth, cfg_a, cfg_b)
    }

    #[test]
    fn idle_pool_evicts_only_revoked_peers() {
        let (mut ca, a, b) = make_cluster_pair();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            accept_pq_sync(socket, &a, false).unwrap()
        });
        let client = connect_pq_sync(TcpStream::connect(addr).unwrap(), &b).unwrap();
        let pool = PqClientPool::new();
        pool.put("a", client);
        pool.put("b", server.join().unwrap());
        let revoked = ca.revoke_node("node-b").unwrap();
        pool.evict_revoked(&revoked.crl);
        assert!(pool.take("b").is_none());
        assert!(pool.take("a").is_some());
    }

    #[test]
    fn apqt_sync_mutual_auth_stream_and_crl_gossip() {
        let (mut ca, cfg_server, cfg_client) = make_cluster_pair();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let srv_cfg = cfg_server.clone();
        let handle = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut pq = accept_pq_sync(sock, &srv_cfg, false).unwrap();
            assert_eq!(pq.peer().caller.display_id(), "node-b");
            let mut buf = [0u8; 64];
            let n = pq.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"ping over PQ");
            pq.write_all(b"pong over PQ").unwrap();
            pq.flush().unwrap();
        });

        let sock = TcpStream::connect(addr).unwrap();
        let mut pq = connect_pq_sync(sock, &cfg_client).unwrap();
        assert_eq!(pq.peer().caller.display_id(), "node-a");
        pq.write_all(b"ping over PQ").unwrap();
        pq.flush().unwrap();
        let mut resp = [0u8; 64];
        let n = pq.read(&mut resp).unwrap();
        assert_eq!(&resp[..n], b"pong over PQ");
        handle.join().unwrap();

        // Now revoke `node-b` on server and verify next handshake is rejected!
        let rev = ca.revoke_node("node-b").unwrap();
        let _ = cfg_server.verifier.update_crl(rev.crl);

        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv_cfg2 = cfg_server.clone();
        let h2 = std::thread::spawn(move || {
            let (sock, _) = listener2.accept().unwrap();
            let res = accept_pq_sync(sock, &srv_cfg2, false);
            assert!(matches!(res, Err(AuthError::CertRevoked(_))));
        });
        let sock2 = TcpStream::connect(addr2).unwrap();
        let _ = connect_pq_sync(sock2, &cfg_client);
        h2.join().unwrap();
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn apqt_async_stream_roundtrip_large_payload() {
        let (_ca, cfg_server, cfg_client) = make_cluster_pair();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let payload: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();

        let srv_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut pq = accept_pq_async(sock, &cfg_server, false).await.unwrap();
            assert_eq!(pq.peer().caller.display_id(), "node-b");
            let mut recv = vec![0u8; expected.len()];
            pq.read_exact(&mut recv).await.unwrap();
            assert_eq!(recv, expected);
            pq.write_all(b"async-ok").await.unwrap();
            pq.flush().await.unwrap();
        });

        let sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut pq = connect_pq_async(sock, &cfg_client).await.unwrap();
        assert_eq!(pq.peer().caller.display_id(), "node-a");
        pq.write_all(&payload).await.unwrap();
        pq.flush().await.unwrap();
        let mut ack = [0u8; 8];
        pq.read_exact(&mut ack).await.unwrap();
        assert_eq!(&ack, b"async-ok");
        srv_task.await.unwrap();
    }

    #[test]
    fn pq_crypto_microbenchmark_sanity() {
        // Measures actual local latency for #5 performance validation.
        let (_ca, cfg_a, cfg_b) = make_cluster_pair();
        let t0 = Instant::now();
        let sig = cfg_a.identity.signing.sign_domain(b"bench", b"payload");
        let sign_us = t0.elapsed().as_micros();

        let t1 = Instant::now();
        cfg_a
            .identity
            .signing
            .public_key()
            .verify_domain(b"bench", b"payload", &sig)
            .unwrap();
        let verify_us = t1.elapsed().as_micros();

        let t2 = Instant::now();
        let (ct, ss1) = cfg_b.identity.kem.public_key().encapsulate();
        let encaps_us = t2.elapsed().as_micros();

        let t3 = Instant::now();
        let ss2 = cfg_b.identity.kem.decapsulate(&ct).unwrap();
        let decaps_us = t3.elapsed().as_micros();
        assert_eq!(ss1, ss2);

        let key = random_bytes::<32>();
        let nonce = random_bytes::<12>();
        let msg = vec![42u8; 4096];
        let t4 = Instant::now();
        let sealed = aead_seal(&key, &nonce, b"aad", &msg).unwrap();
        let opened = aead_open(&key, &nonce, b"aad", &sealed).unwrap();
        let aead_4k_us = t4.elapsed().as_micros();
        assert_eq!(opened, msg);

        eprintln!(
            "[PQ-BENCH] ML-DSA-65 sign={sign_us}us verify={verify_us}us | ML-KEM-768 encaps={encaps_us}us decaps={decaps_us}us | ChaCha20-Poly1305 4KB roundtrip={aead_4k_us}us"
        );
    }
}
