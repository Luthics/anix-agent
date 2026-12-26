//! Unified Principal Identity & Signed-Proxy Header Authentication.
//!
//! Unifies local single-machine ownership, ML-DSA-65 Hive peer nodes, and human/federated
//! users (from pluggable Auth Providers such as OIDC/Feishu/GitHub or reverse proxies) under
//! one canonical `Principal` abstraction carrying explicit `trust_domain` isolation.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::acl::VerifiedCaller;
use crate::cert::NodeRole;
use crate::crypto::{ct_eq, hex_encode};

/// Default trust domain for single-machine local owner & local Hive cluster nodes.
pub const TRUST_DOMAIN_LOCAL: &str = "local";
/// Default trust domain for authenticated external/federated users when unspecified.
pub const TRUST_DOMAIN_FEDERATED: &str = "federated";
/// Canonical HTTP header carrying base64url-encoded JSON [`ProxyPrincipalClaim`].
pub const HEADER_PROXY_PRINCIPAL: &str = "x-anix-principal";
/// Canonical HTTP header carrying `<unix_ts_secs>.<hex_hmac_sha256>` over `<unix_ts_secs>.<b64_payload>`.
pub const HEADER_PROXY_PRINCIPAL_SIG: &str = "x-anix-principal-sig";
/// Default maximum allowed clock skew for signed proxy headers (seconds).
pub const DEFAULT_PROXY_MAX_SKEW_SECS: u64 = 60;
/// Maximum raw JSON byte size accepted for a proxy or plugin Principal claim.
pub const MAX_PRINCIPAL_CLAIM_BYTES: usize = 8 * 1024;

fn default_local_trust_domain() -> String {
    TRUST_DOMAIN_LOCAL.to_owned()
}

fn default_federated_trust_domain() -> String {
    TRUST_DOMAIN_FEDERATED.to_owned()
}

/// Canonical authenticated caller identity across HTTP, WebSocket, Bot, Workflow, and Hive APIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Principal {
    /// Single-machine owner (local Unix IPC socket, CLI, or built-in local device pairing).
    LocalOwner,
    /// Cryptographically verified Hive cluster peer (`APQT/1` mAuth / Relay E2E).
    Node {
        node_id: String,
        role: NodeRole,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
        #[serde(default = "default_local_trust_domain")]
        trust_domain: String,
    },
    /// Authenticated human or federated user from an enabled Auth Provider (OIDC/Feishu/GitHub
    /// plugin, forward-auth plugin, or HMAC-signed reverse proxy).
    User {
        issuer: String,
        subject: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        display_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        email: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        roles: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        org: Option<String>,
        #[serde(default = "default_federated_trust_domain")]
        trust_domain: String,
        /// Host-stamped Auth Provider ID that authenticated this user (e.g. `oidc`, `signed-proxy`).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        provider: String,
    },
}

impl Default for Principal {
    fn default() -> Self {
        Self::LocalOwner
    }
}

impl From<&VerifiedCaller> for Principal {
    fn from(caller: &VerifiedCaller) -> Self {
        match caller {
            VerifiedCaller::LocalAdmin => Self::LocalOwner,
            VerifiedCaller::RemoteNode {
                node_id,
                role,
                tags,
                ..
            } => Self::Node {
                node_id: node_id.clone(),
                role: *role,
                tags: tags.clone(),
                trust_domain: TRUST_DOMAIN_LOCAL.to_owned(),
            },
        }
    }
}

impl Principal {
    pub fn local_owner() -> Self {
        Self::LocalOwner
    }

    pub fn is_local_owner(&self) -> bool {
        matches!(self, Self::LocalOwner)
    }

    pub fn is_admin(&self) -> bool {
        match self {
            Self::LocalOwner => true,
            Self::Node { role, .. } => *role == NodeRole::Admin,
            Self::User { roles, .. } => roles
                .iter()
                .any(|r| r.eq_ignore_ascii_case("admin") || r.eq_ignore_ascii_case("owner")),
        }
    }

    pub fn trust_domain(&self) -> &str {
        match self {
            Self::LocalOwner => TRUST_DOMAIN_LOCAL,
            Self::Node { trust_domain, .. } | Self::User { trust_domain, .. } => {
                if trust_domain.trim().is_empty() {
                    TRUST_DOMAIN_FEDERATED
                } else {
                    trust_domain.as_str()
                }
            }
        }
    }

    /// Stable machine-readable principal identifier (never empty).
    pub fn canonical_id(&self) -> String {
        match self {
            Self::LocalOwner => "local:owner".to_owned(),
            Self::Node { node_id, .. } => format!("node:{node_id}"),
            Self::User {
                issuer, subject, ..
            } => {
                let iss = issuer.trim();
                let sub = subject.trim();
                if iss.is_empty() {
                    format!("user:{sub}")
                } else {
                    format!("{iss}#{sub}")
                }
            }
        }
    }

    /// Authoritative human-readable label persisted in `resolved_by` audit logs.
    pub fn audit_label(&self) -> String {
        match self {
            Self::LocalOwner => "local:owner".to_owned(),
            Self::Node { node_id, .. } => format!("node:{node_id}"),
            Self::User {
                display_name,
                email,
                subject,
                ..
            } => {
                let name = display_name.trim();
                let sub = subject.trim();
                if !name.is_empty() && !name.eq_ignore_ascii_case(sub) {
                    format!("{name} ({sub})")
                } else if let Some(em) = email.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    em.to_owned()
                } else {
                    format!("user:{sub}")
                }
            }
        }
    }

    /// Display label suitable for UI headers and active-session lists.
    pub fn display_label(&self) -> String {
        match self {
            Self::LocalOwner => "Local Owner".to_owned(),
            Self::Node { node_id, .. } => format!("Node {node_id}"),
            Self::User {
                display_name,
                email,
                subject,
                ..
            } => {
                if !display_name.trim().is_empty() {
                    display_name.trim().to_owned()
                } else if let Some(em) = email.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    em.to_owned()
                } else {
                    subject.trim().to_owned()
                }
            }
        }
    }

    /// Evaluate a declarative allowlist rule (used for `BotSpec.approvers` and `allowed_members`).
    ///
    /// Supported rule patterns:
    /// - `*`: any authenticated Principal
    /// - `owner`: `LocalOwner` only
    /// - `admin` / `role:admin`: any admin Principal (`LocalOwner`, `Node(Admin)`, or `User` with role `admin`/`owner`)
    /// - `role:<name>`: `User` holding `<name>` (case-insensitive) or `Node` with matching role
    /// - `user:<id>`: `User` matching `subject`, `email`, or `display_name` (case-insensitive)
    /// - `<issuer>#<subject>`: exact `User` issuer + subject match
    /// - `org:<org>`: `User` matching `org` (case-insensitive)
    /// - `domain:<trust_domain>`: Principal matching `trust_domain` (case-insensitive)
    /// - `node:<id>` / `tag:<tag>`: matching Hive `Node`
    pub fn matches_rule(&self, raw_rule: &str) -> bool {
        let rule = raw_rule.trim();
        if rule.is_empty() {
            return false;
        }
        if rule == "*" {
            return true;
        }
        if rule.eq_ignore_ascii_case("owner") {
            return self.is_local_owner();
        }
        if rule.eq_ignore_ascii_case("admin") {
            return self.is_admin();
        }
        if let Some(role) = rule.strip_prefix("role:") {
            let wanted = role.trim();
            if wanted.is_empty() {
                return false;
            }
            if wanted.eq_ignore_ascii_case("admin") && self.is_admin() {
                return true;
            }
            return match self {
                Self::LocalOwner => wanted.eq_ignore_ascii_case("owner"),
                Self::Node { role, .. } => role.as_str().eq_ignore_ascii_case(wanted),
                Self::User { roles, .. } => roles.iter().any(|r| r.eq_ignore_ascii_case(wanted)),
            };
        }
        if let Some(u) = rule.strip_prefix("user:") {
            let wanted = u.trim();
            if wanted.is_empty() {
                return false;
            }
            return match self {
                Self::User {
                    subject,
                    email,
                    display_name,
                    ..
                } => {
                    subject.eq_ignore_ascii_case(wanted)
                        || email
                            .as_deref()
                            .is_some_and(|e| e.eq_ignore_ascii_case(wanted))
                        || (!display_name.is_empty() && display_name.eq_ignore_ascii_case(wanted))
                }
                _ => false,
            };
        }
        if let Some(org_wanted) = rule.strip_prefix("org:") {
            let wanted = org_wanted.trim();
            return match self {
                Self::User { org, .. } => org
                    .as_deref()
                    .is_some_and(|o| !wanted.is_empty() && o.eq_ignore_ascii_case(wanted)),
                _ => false,
            };
        }
        if let Some(dom) = rule.strip_prefix("domain:") {
            let wanted = dom.trim();
            return !wanted.is_empty() && self.trust_domain().eq_ignore_ascii_case(wanted);
        }
        if let Some(nid) = rule.strip_prefix("node:") {
            let wanted = nid.trim();
            return match self {
                Self::Node { node_id, .. } => !wanted.is_empty() && node_id == wanted,
                _ => false,
            };
        }
        if let Some(tag) = rule.strip_prefix("tag:") {
            let wanted = tag.trim();
            return match self {
                Self::Node { tags, .. } => {
                    !wanted.is_empty() && tags.iter().any(|t| t.eq_ignore_ascii_case(wanted))
                }
                _ => false,
            };
        }
        if let Some((iss, sub)) = rule.split_once('#') {
            return match self {
                Self::User {
                    issuer, subject, ..
                } => issuer == iss.trim() && subject == sub.trim(),
                _ => false,
            };
        }
        // Bare fallback: exact match against canonical_id or User subject/email.
        match self {
            Self::User { subject, email, .. } => {
                subject.eq_ignore_ascii_case(rule)
                    || email
                        .as_deref()
                        .is_some_and(|e| e.eq_ignore_ascii_case(rule))
            }
            _ => self.canonical_id().eq_ignore_ascii_case(rule),
        }
    }
}

/// Wire claim submitted by an external Auth Plugin callback, forward-auth verifier, or signed proxy.
///
/// SECURITY INVARIANT: External claims are ALWAYS clamped via [`ProxyPrincipalClaim::into_clamped_principal`]
/// and can NEVER produce `Principal::LocalOwner`, `Principal::Node`, or roles outside the host-configured
/// `allowed_roles` ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyPrincipalClaim {
    #[serde(default)]
    pub issuer: String,
    pub subject: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub org: Option<String>,
    #[serde(default)]
    pub trust_domain: Option<String>,
}

impl ProxyPrincipalClaim {
    /// Validate and clamp this external claim against host-configured provider boundaries.
    ///
    /// - Rejects empty/control-char subjects or overlong fields.
    /// - Forces `trust_domain` to `ceiling_trust_domain` when non-empty (prevents external providers
    ///   from spoofing `trust_domain = "local"`).
    /// - Intersects `roles` with `allowed_roles` (when `allowed_roles` is empty, defaults to
    ///   `["member"]` — fail-closed so a plugin can NEVER escalate to `"admin"` unless explicitly allowed).
    pub fn into_clamped_principal(
        self,
        provider_id: &str,
        ceiling_trust_domain: Option<&str>,
        allowed_roles: &[String],
    ) -> Result<Principal, String> {
        let subject = self.subject.trim().to_owned();
        if subject.is_empty() || subject.len() > 256 || subject.chars().any(char::is_control) {
            return Err("invalid principal subject".to_owned());
        }
        let issuer = {
            let clean = self.issuer.trim();
            if clean.is_empty() {
                format!("plugin:{provider_id}")
            } else if clean.len() > 256 || clean.chars().any(char::is_control) {
                return Err("invalid principal issuer".to_owned());
            } else {
                clean.to_owned()
            }
        };
        let display_name = self
            .display_name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(128)
            .collect::<String>();
        let email = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
            .map(str::to_owned);
        let org = self
            .org
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
            .map(str::to_owned);

        // Enforce trust_domain ceiling; never allow external providers to claim `"local"`.
        let raw_domain = ceiling_trust_domain
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.trust_domain.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            .unwrap_or(TRUST_DOMAIN_FEDERATED);
        let trust_domain = if raw_domain.eq_ignore_ascii_case(TRUST_DOMAIN_LOCAL) {
            format!("provider:{provider_id}")
        } else {
            raw_domain.to_owned()
        };

        // Enforce role ceiling (fail-closed: default ceiling is ["member"]).
        let effective_allowed: Vec<&str> = if allowed_roles.is_empty() {
            vec!["member"]
        } else {
            allowed_roles
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect()
        };
        let allow_any = effective_allowed.contains(&"*");
        let mut clamped_roles: Vec<String> = Vec::new();
        for raw_role in &self.roles {
            let r = raw_role.trim().to_ascii_lowercase();
            if r.is_empty() || r.len() > 64 || r.chars().any(char::is_control) {
                continue;
            }
            // Never allow external provider to forge `"owner"`.
            if r == "owner" {
                continue;
            }
            let permitted = allow_any
                || effective_allowed
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(&r));
            if permitted && !clamped_roles.contains(&r) {
                clamped_roles.push(r);
            }
        }
        if clamped_roles.is_empty()
            && (allow_any
                || effective_allowed
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case("member")))
        {
            clamped_roles.push("member".to_owned());
        }

        Ok(Principal::User {
            issuer,
            subject,
            display_name,
            email,
            roles: clamped_roles,
            org,
            trust_domain,
            provider: provider_id.to_owned(),
        })
    }
}

/// Pure-Rust RFC 2104 HMAC-SHA256 (zero external crate dependencies).
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let out = outer.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

/// Encode and HMAC-SHA256 sign a [`ProxyPrincipalClaim`] into `(X-Anix-Principal, X-Anix-Principal-Sig)`.
pub fn sign_proxy_principal(
    secret: &[u8],
    claim: &ProxyPrincipalClaim,
    now_unix: u64,
) -> Result<(String, String), String> {
    let raw = serde_json::to_vec(claim).map_err(|e| format!("encode principal claim: {e}"))?;
    if raw.len() > MAX_PRINCIPAL_CLAIM_BYTES {
        return Err("principal claim exceeds maximum size".to_owned());
    }
    let b64 = URL_SAFE_NO_PAD.encode(&raw);
    let signing_input = format!("{now_unix}.{b64}");
    let mac = hmac_sha256(secret, signing_input.as_bytes());
    let sig = format!("{now_unix}.{}", hex_encode(&mac));
    Ok((b64, sig))
}

/// Verify an HMAC-SHA256 signed reverse-proxy principal header pair with replay skew protection.
pub fn verify_proxy_principal(
    secret: &[u8],
    b64_payload: &str,
    sig_header: &str,
    now_unix: u64,
    max_skew_secs: u64,
) -> Result<ProxyPrincipalClaim, String> {
    if secret.is_empty() {
        return Err("signed-proxy secret is not configured".to_owned());
    }
    let payload_trimmed = b64_payload.trim();
    if payload_trimmed.is_empty() || payload_trimmed.len() > MAX_PRINCIPAL_CLAIM_BYTES * 2 {
        return Err("invalid X-Anix-Principal header size".to_owned());
    }
    let (ts_str, hex_mac) = sig_header
        .trim()
        .split_once('.')
        .ok_or_else(|| "malformed X-Anix-Principal-Sig header (expected <ts>.<hmac_hex>)".to_owned())?;
    let ts: u64 = ts_str
        .parse()
        .map_err(|_| "invalid timestamp in X-Anix-Principal-Sig".to_owned())?;
    let skew = now_unix.abs_diff(ts);
    if skew > max_skew_secs {
        return Err(format!(
            "X-Anix-Principal-Sig timestamp expired (skew {skew}s > {max_skew_secs}s)"
        ));
    }

    let signing_input = format!("{ts}.{payload_trimmed}");
    let expected_hex = hex_encode(&hmac_sha256(secret, signing_input.as_bytes()));
    let got_lower = hex_mac.trim().to_ascii_lowercase();
    if !ct_eq(expected_hex.as_bytes(), got_lower.as_bytes()) {
        return Err("invalid X-Anix-Principal-Sig HMAC signature".to_owned());
    }

    let decoded = URL_SAFE_NO_PAD
        .decode(payload_trimmed.as_bytes())
        .map_err(|e| format!("invalid base64url in X-Anix-Principal: {e}"))?;
    if decoded.len() > MAX_PRINCIPAL_CLAIM_BYTES {
        return Err("decoded X-Anix-Principal exceeds maximum size".to_owned());
    }
    serde_json::from_slice::<ProxyPrincipalClaim>(&decoded)
        .map_err(|e| format!("invalid JSON in X-Anix-Principal: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vector_2() {
        // RFC 4231 Test Case 2: Key = "Jefe", Data = "what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn proxy_principal_sign_verify_and_tamper_rejection() {
        let secret = b"super-secret-shared-key-32-bytes";
        let claim = ProxyPrincipalClaim {
            issuer: "https://eidren.example.com".into(),
            subject: "u_alice".into(),
            display_name: "Alice".into(),
            email: Some("alice@acme.io".into()),
            roles: vec!["admin".into(), "member".into()],
            org: Some("acme".into()),
            trust_domain: Some("org:acme".into()),
        };
        let (hdr, sig) = sign_proxy_principal(secret, &claim, 1_700_000_000).unwrap();
        let verified =
            verify_proxy_principal(secret, &hdr, &sig, 1_700_000_020, 60).unwrap();
        assert_eq!(verified, claim);

        // Expired timestamp rejected.
        assert!(verify_proxy_principal(secret, &hdr, &sig, 1_700_000_120, 60).is_err());
        // Wrong secret rejected.
        assert!(verify_proxy_principal(b"wrong-key", &hdr, &sig, 1_700_000_010, 60).is_err());
        // Tampered payload rejected.
        let mut tampered = hdr.clone();
        tampered.push('A');
        assert!(verify_proxy_principal(secret, &tampered, &sig, 1_700_000_010, 60).is_err());
    }

    #[test]
    fn claim_clamping_enforces_trust_ceiling_and_blocks_escalation() {
        let claim = ProxyPrincipalClaim {
            issuer: "https://idp.example.com".into(),
            subject: "u_bob".into(),
            display_name: "Bob".into(),
            email: Some("bob@acme.io".into()),
            roles: vec!["owner".into(), "admin".into(), "member".into()],
            org: Some("acme".into()),
            trust_domain: Some("local".into()), // attempting to spoof local domain!
        };
        // Default empty allowed_roles must fail-closed to ["member"] only!
        let p = claim
            .clone()
            .into_clamped_principal("oidc", Some("org:acme"), &[])
            .unwrap();
        assert!(!p.is_local_owner());
        assert!(!p.is_admin());
        assert_eq!(p.trust_domain(), "org:acme");
        assert!(p.matches_rule("role:member"));
        assert!(!p.matches_rule("role:admin"));
        assert!(!p.matches_rule("owner"));
        assert!(p.matches_rule("user:u_bob"));
        assert!(p.matches_rule("user:bob@acme.io"));
        assert!(p.matches_rule("https://idp.example.com#u_bob"));
        assert!(p.matches_rule("org:acme"));
        assert!(p.matches_rule("domain:org:acme"));

        // Even when host explicitly allows ["member", "admin"], `"owner"` is still stripped!
        let p_admin = claim
            .into_clamped_principal("oidc", None, &["member".into(), "admin".into()])
            .unwrap();
        assert!(p_admin.is_admin());
        assert!(!p_admin.is_local_owner());
        assert_ne!(p_admin.trust_domain(), "local");
    }
}
