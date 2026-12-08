//! P1 #4b Default-Deny Capability ACL Engine & Cryptographic Caller Identity.

use serde::{Deserialize, Serialize};

use crate::cert::NodeRole;

/// Cryptographically verified caller identity derived strictly from the transport boundary.
///
/// Never derived from self-reported `Anix-From` headers!
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VerifiedCaller {
    /// Local host CLI / daemon / Maildir / Unix domain socket (`host.web.sock`) caller.
    LocalAdmin,
    /// Remote Hive node cryptographically verified via `APQT/1` mAuth handshake or Relay E2E proof.
    RemoteNode {
        node_id: String,
        key_fp: String,
        cert_serial: u64,
        role: NodeRole,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
    },
}

impl VerifiedCaller {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::LocalAdmin)
    }

    pub fn display_id(&self) -> &str {
        match self {
            Self::LocalAdmin => "local:admin",
            Self::RemoteNode { node_id, .. } => node_id.as_str(),
        }
    }
}

/// Protected action evaluated by [`AclEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Bidirectional mesh peer gossip (`POST /v1/gossip`).
    MeshGossip,
    /// Read mesh topology / SSE events / peers (`GET /v1/topology`, `/v1/events`, `/v1/peers`).
    MeshTopology,
    /// Local plugin registration (`POST /v1/register`, `DELETE /v1/register/{id}`).
    /// **HARD LOCKED TO `LocalAdmin` ONLY.**
    MeshRegisterLocal,
    /// Local daemon internal control (`POST /api/internal/shutdown`, local approve).
    /// **HARD LOCKED TO `LocalAdmin` ONLY.**
    InternalAdmin,
    /// Routed capability invocation (`cap:<name>`, e.g. `cap:ping.mac`, `cap:spawn.win`, `cap:alpha.backtest`).
    Capability(String),
    /// Read-only remote Workbench access (`GET /api/sessions`, `/api/host`, `/api/diff`, `/api/files`, read-only WS).
    WorkbenchRead,
    /// Mutating remote Workbench access (`POST/DELETE /api/sessions`, `POST /api/media`, `SendPrompt`, `CreateSession`, etc.).
    WorkbenchWrite,
    /// Resolve Human-in-the-Loop approval prompts (`hitl:resolve`).
    HitlResolve,
}

impl Action {
    /// Canonical string representation used in `hive.toml` `[[acl]]` rules.
    pub fn canonical_name(&self) -> String {
        match self {
            Self::MeshGossip => "mesh:gossip".into(),
            Self::MeshTopology => "mesh:topology".into(),
            Self::MeshRegisterLocal => "mesh:register_local".into(),
            Self::InternalAdmin => "internal:admin".into(),
            Self::Capability(cap) => format!("cap:{}", cap.to_ascii_lowercase()),
            Self::WorkbenchRead => "workbench:read".into(),
            Self::WorkbenchWrite => "workbench:write".into(),
            Self::HitlResolve => "hitl:resolve".into(),
        }
    }

    /// Classify a Workbench HTTP request (`method`, `path`) into the required [`Action`].
    pub fn for_workbench_http(method: &str, raw_path: &str) -> Self {
        let clean = raw_path.trim_start_matches('/');
        // Hard-lock `/api/internal/*` and `/api/auth/approve` / `/api/hive/register` to LocalAdmin!
        if clean.starts_with("api/internal/")
            || clean == "api/internal"
            || clean.starts_with("api/hive/register")
            || clean == "api/hive/reconcile"
            || clean == "api/hive/reload"
            || clean.starts_with("api/auth/approve")
        {
            return Self::InternalAdmin;
        }
        if method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD") {
            Self::WorkbenchRead
        } else {
            Self::WorkbenchWrite
        }
    }

    /// Classify a Workbench WebSocket client command JSON `type` field into the required [`Action`].
    pub fn for_workbench_ws_command(cmd_type: &str) -> Self {
        match cmd_type {
            // Read-only queries / subscriptions
            "list_sessions" | "get_session" | "ping" | "subscribe" | "get_host" => {
                Self::WorkbenchRead
            }
            // HITL approvals
            "resolve_approval" | "approve" | "deny" => Self::HitlResolve,
            // Everything else (`send_prompt`, `create_session`, `delete_session`, `cancel`, `set_mode`, etc.)
            _ => Self::WorkbenchWrite,
        }
    }
}

/// Declarative ACL rule configured in `hive.toml` (`[[acl]]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclRule {
    /// Subject selectors (`role:admin`, `role:worker`, `role:readonly`, `tag:<name>`, `node:<id>`, or `*`).
    #[serde(default)]
    pub src: Vec<String>,
    /// Allowed action patterns (`cap:alpha.*`, `workbench:read`, `*`, etc.).
    #[serde(default)]
    pub allow: Vec<String>,
    /// Explicit deny patterns (ALWAYS override `allow` and built-in role defaults).
    #[serde(default)]
    pub deny: Vec<String>,
}

/// Result of evaluating an ACL check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclDecision {
    pub allowed: bool,
    pub reason: String,
}

impl AclDecision {
    pub fn allow(reason: impl Into<String>) -> Self {
        Self {
            allowed: true,
            reason: reason.into(),
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reason: reason.into(),
        }
    }
}

/// Default-Deny Capability ACL Engine.
#[derive(Debug, Clone, Default)]
pub struct AclEngine {
    rules: Vec<AclRule>,
}

impl AclEngine {
    pub fn new(rules: Vec<AclRule>) -> Self {
        Self { rules }
    }

    pub fn rules(&self) -> &[AclRule] {
        &self.rules
    }

    /// Evaluate whether `caller` is authorized to perform `action`.
    pub fn check(&self, caller: &VerifiedCaller, action: &Action) -> AclDecision {
        // 1. Local IPC / Maildir is always trusted as LocalAdmin.
        if caller.is_local() {
            return AclDecision::allow("local IPC admin");
        }

        // 2. Hard security invariants: local-only endpoints can NEVER be invoked remotely,
        // even by a remote `admin` node or a wildcard `[[acl]]` rule.
        if matches!(action, Action::MeshRegisterLocal | Action::InternalAdmin) {
            return AclDecision::deny(format!(
                "action `{}` is strictly restricted to local IPC (host.web.sock)",
                action.canonical_name()
            ));
        }

        let action_name = action.canonical_name();

        // 3. Explicit `deny` in any matching `[[acl]]` rule ALWAYS wins.
        for (idx, rule) in self.rules.iter().enumerate() {
            if caller_matches_any(caller, &rule.src)
                && rule.deny.iter().any(|p| glob_match(p, &action_name))
            {
                return AclDecision::deny(format!(
                    "explicitly denied by acl[{idx}] for `{}` on `{action_name}`",
                    caller.display_id()
                ));
            }
        }

        // 4. Built-in role baseline policy (Default-Deny for everything not listed).
        if role_baseline_allows(caller, action) {
            return AclDecision::allow(format!(
                "allowed by built-in role policy for `{}` on `{action_name}`",
                caller.display_id()
            ));
        }

        // 5. Explicit `allow` in matching `[[acl]]` rule.
        for (idx, rule) in self.rules.iter().enumerate() {
            if caller_matches_any(caller, &rule.src)
                && rule.allow.iter().any(|p| glob_match(p, &action_name))
            {
                return AclDecision::allow(format!(
                    "allowed by acl[{idx}] for `{}` on `{action_name}`",
                    caller.display_id()
                ));
            }
        }

        // 6. Default-Deny.
        AclDecision::deny(format!(
            "default-deny: `{}` is not permitted to perform `{action_name}`",
            caller.display_id()
        ))
    }
}

fn role_baseline_allows(caller: &VerifiedCaller, action: &Action) -> bool {
    let VerifiedCaller::RemoteNode { role, .. } = caller else {
        return true;
    };
    match role {
        NodeRole::Admin => matches!(
            action,
            Action::MeshGossip
                | Action::MeshTopology
                | Action::Capability(_)
                | Action::WorkbenchRead
                | Action::WorkbenchWrite
                | Action::HitlResolve
        ),
        NodeRole::Worker => match action {
            Action::MeshGossip | Action::MeshTopology => true,
            Action::Capability(cap) => {
                let lower = cap.to_ascii_lowercase();
                lower == "ping" || lower.starts_with("ping.")
            }
            _ => false,
        },
        NodeRole::Readonly => match action {
            Action::MeshGossip | Action::MeshTopology | Action::WorkbenchRead => true,
            Action::Capability(cap) => {
                let lower = cap.to_ascii_lowercase();
                lower == "ping" || lower.starts_with("ping.")
            }
            _ => false,
        },
    }
}

fn caller_matches_any(caller: &VerifiedCaller, selectors: &[String]) -> bool {
    let VerifiedCaller::RemoteNode {
        node_id,
        role,
        tags,
        ..
    } = caller
    else {
        return false;
    };
    selectors.iter().any(|sel| {
        let s = sel.trim();
        if s == "*" {
            return true;
        }
        if let Some(r) = s.strip_prefix("role:") {
            return r.eq_ignore_ascii_case(role.as_str());
        }
        if let Some(n) = s.strip_prefix("node:") {
            return glob_match(n, &node_id.to_ascii_lowercase());
        }
        if let Some(t) = s.strip_prefix("tag:") {
            return tags.iter().any(|tag| tag.eq_ignore_ascii_case(t));
        }
        false
    })
}

/// Case-insensitive glob matcher supporting `*` (zero or more chars) and `?` (single char).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.trim().to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.trim().to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(node_id: &str, role: NodeRole, tags: &[&str]) -> VerifiedCaller {
        VerifiedCaller::RemoteNode {
            node_id: node_id.into(),
            key_fp: "deadbeef".into(),
            cert_serial: 1,
            role,
            tags: tags.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn default_deny_role_matrix() {
        let engine = AclEngine::default();
        let admin = remote("mac-admin", NodeRole::Admin, &[]);
        let worker = remote("win-worker", NodeRole::Worker, &["gpu"]);
        let ro = remote("ipad-ro", NodeRole::Readonly, &[]);

        // Local-only hard lockouts block EVEN remote Admin
        assert!(
            engine
                .check(&VerifiedCaller::LocalAdmin, &Action::InternalAdmin)
                .allowed
        );
        assert!(
            engine
                .check(&VerifiedCaller::LocalAdmin, &Action::MeshRegisterLocal)
                .allowed
        );
        assert!(!engine.check(&admin, &Action::InternalAdmin).allowed);
        assert!(!engine.check(&admin, &Action::MeshRegisterLocal).allowed);

        // Admin gets Workbench & spawn
        assert!(engine.check(&admin, &Action::WorkbenchWrite).allowed);
        assert!(
            engine
                .check(&admin, &Action::Capability("spawn.win".into()))
                .allowed
        );

        // Worker gets gossip & ping, DENIED workbench & spawn
        assert!(engine.check(&worker, &Action::MeshGossip).allowed);
        assert!(
            engine
                .check(&worker, &Action::Capability("ping.mac".into()))
                .allowed
        );
        assert!(
            !engine
                .check(&worker, &Action::Capability("spawn.mac".into()))
                .allowed
        );
        assert!(!engine.check(&worker, &Action::WorkbenchRead).allowed);
        assert!(!engine.check(&worker, &Action::WorkbenchWrite).allowed);

        // Readonly gets workbench:read, DENIED workbench:write & spawn & hitl
        assert!(engine.check(&ro, &Action::WorkbenchRead).allowed);
        assert!(!engine.check(&ro, &Action::WorkbenchWrite).allowed);
        assert!(!engine.check(&ro, &Action::HitlResolve).allowed);
        assert!(
            !engine
                .check(&ro, &Action::Capability("spawn.mac".into()))
                .allowed
        );
    }

    #[test]
    fn custom_rules_allow_and_explicit_deny_override() {
        let engine = AclEngine::new(vec![
            AclRule {
                src: vec!["tag:gpu".into()],
                allow: vec!["cap:alpha.*".into()],
                deny: vec![],
            },
            AclRule {
                src: vec!["role:admin".into()],
                allow: vec![],
                deny: vec!["cap:danger.*".into()],
            },
        ]);
        let gpu_worker = remote("win-gpu", NodeRole::Worker, &["gpu"]);
        let admin = remote("mac-admin", NodeRole::Admin, &[]);

        assert!(
            engine
                .check(&gpu_worker, &Action::Capability("alpha.backtest".into()))
                .allowed
        );
        assert!(
            !engine
                .check(&gpu_worker, &Action::Capability("beta.run".into()))
                .allowed
        );
        assert!(
            !engine
                .check(&admin, &Action::Capability("danger.wipe".into()))
                .allowed
        );
    }

    #[test]
    fn workbench_http_internal_endpoints_locked_down() {
        assert_eq!(
            Action::for_workbench_http("POST", "/api/internal/shutdown"),
            Action::InternalAdmin
        );
        assert_eq!(
            Action::for_workbench_http("POST", "api/hive/register"),
            Action::InternalAdmin
        );
        assert_eq!(
            Action::for_workbench_http("GET", "/api/sessions"),
            Action::WorkbenchRead
        );
        assert_eq!(
            Action::for_workbench_http("POST", "/api/sessions"),
            Action::WorkbenchWrite
        );
    }
}
