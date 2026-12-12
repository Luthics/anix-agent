//! Owner approval v1 for a sealed, node-pinned `cap://hitl.<node_id>` exchange.
//! Receipt byte strings are JSON arrays of octets. Only the binary transcript is signed.
//! The phone must verify the expected cluster and host, check the deadline and
//! SHA-256 of the exact UTF-8 payload, then display it in full before signing.
//! Render the complete signed JSON in monospace with visible escapes, including
//! LF and TAB. Never trim, truncate, normalize, or interpret terminal escapes.
//! Reject hidden controls in decoded fields. The phone may tolerate a clock
//! up to 30 seconds fast for display. The host never extends the signed deadline.

use alloc::{string::String, vec::Vec};
use serde::{Deserialize, Serialize};

/// Display tolerance only. The host enforces both wall and monotonic time.
pub const DISPLAY_CLOCK_SKEW_SECS: u64 = 30;

/// LF and TAB are represented visibly by the JSON encoder. Reject all other
/// control characters, direction overrides, invisible separators and tags.
pub fn display_safe(value: &str) -> bool {
    value.chars().all(|ch| matches!(ch, '\n' | '\t') || !(ch.is_control() || matches!(ch,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' |
        '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' |
        '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' |
        '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' |
        '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}'
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitlDecision {
    AllowOnce,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HitlApprovalChallenge {
    pub cluster_fp: String,
    pub host_node_id: String,
    pub approval_id: String,
    pub challenge_nonce: [u8; 32],
    /// Complete action JSON, including execution context. Never reserialize to hash.
    pub raw_payload: String,
    pub raw_payload_sha256: [u8; 32],
    /// Exclusive deadline in Unix seconds.
    pub expires_at: u64,
}

impl HitlApprovalChallenge {
    pub fn display_expired(&self, phone_unix_secs: u64) -> bool {
        phone_unix_secs.saturating_sub(DISPLAY_CLOCK_SKEW_SECS) >= self.expires_at
    }

    /// Domain separator, three length-prefixed UTF-8 identifiers (u64 byte counts),
    /// fixed-width nonce and digest, one decision byte, then u64 expiry. All integers
    /// are big-endian. No Unicode normalization, JSON formatting or delimiters.
    pub fn signing_transcript(&self, decision: HitlDecision) -> Vec<u8> {
        let mut bytes = self.transcript(b"anix-hitl-v1\0".to_vec());
        bytes.push(match decision {
            HitlDecision::AllowOnce => 1,
            HitlDecision::Deny => 0,
        });
        bytes.extend_from_slice(&self.expires_at.to_be_bytes());
        bytes
    }

    /// Host ML-DSA-65 signs DOMAIN || 0x00 || this transcript. Verify the
    /// digest of raw_payload independently before displaying the prompt.
    pub fn host_transcript(&self, device_node_id: &str) -> Vec<u8> {
        let mut bytes = self.transcript(Vec::new());
        bytes.extend_from_slice(&self.expires_at.to_be_bytes());
        bytes.extend_from_slice(device_node_id.as_bytes());
        bytes
    }

    fn transcript(&self, mut bytes: Vec<u8>) -> Vec<u8> {
        for id in [&self.cluster_fp, &self.host_node_id, &self.approval_id] {
            bytes.extend_from_slice(&(id.len() as u64).to_be_bytes());
            bytes.extend_from_slice(id.as_bytes());
        }
        bytes.extend_from_slice(&self.challenge_nonce);
        bytes.extend_from_slice(&self.raw_payload_sha256);
        bytes
    }
}

/// Body of a sealed Maildir request addressed to cap://hitl.<device_node_id>.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HitlSignedChallenge {
    pub challenge: HitlApprovalChallenge,
    pub signature_b64: String,
}

impl HitlSignedChallenge {
    pub const DOMAIN: &'static [u8] = b"anix-hitl-host-v1";
}

/// Host reconstructs the transcript using its stored challenge, including expiry.
/// The signer ID is SHA-256 of the paired uncompressed SEC1 public key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HitlSignedReceipt {
    pub approval_id: String,
    pub challenge_nonce: [u8; 32],
    pub raw_payload_sha256: [u8; 32],
    pub decision: HitlDecision,
    pub signer_key_id: [u8; 32],
    /// Android SHA256withECDSA, P-256, ASN.1 DER signature.
    pub signature_der: Vec<u8>,
}

/// To be accepted only during explicit host-authorized pairing. This public key
/// is separate from any transport credential and requires its own revocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HitlPairingRegistration {
    pub public_key_sec1: Vec<u8>,
}
