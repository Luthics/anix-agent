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

    pub fn role(&self) -> NodeRole {
        match self {
            Self::LocalAdmin => NodeRole::Admin,
            Self::RemoteNode { role, .. } => *role,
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
    /// Read/write node base configuration (`/api/config/*`: providers, agent prefs, hive.toml).
    /// **HARD LOCKED TO `LocalAdmin` OR `RemoteNode { role: NodeRole::Admin }` ONLY.**
    ConfigAdmin,
    /// Plugin local service invocation (`plugin:<id>:read` or `plugin:<id>:write`).
    PluginService { plugin_id: String, scope: String },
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
            Self::ConfigAdmin => "config:admin".into(),
            Self::PluginService { plugin_id, scope } => format!(
                "plugin:{}:{}",
                plugin_id.to_ascii_lowercase(),
                scope.to_ascii_lowercase()
            ),
        }
    }

    /// Classify a Workbench HTTP request (`method`, `path`) into the required [`Action`].
    pub fn for_workbench_http(method: &str, raw_path: &str) -> Self {
        let clean = raw_path.trim_start_matches('/');
        // Hard-lock internal, Cluster CA, session-management, and local host plugin-permission
        // mutation endpoints to LocalAdmin!
        if clean.starts_with("api/internal/")
            || clean == "api/internal"
            || clean.starts_with("api/hive/register")
            || clean == "api/hive/reconcile"
            || clean == "api/hive/reload"
            || clean == "api/hive/revoke"
            || clean.starts_with("api/hive/certs")
            || (clean == "api/hive/invite" && !method.eq_ignore_ascii_case("GET"))
            || (clean == "api/hive/policy" && !method.eq_ignore_ascii_case("GET"))
            || clean.starts_with("api/auth/approve")
            || clean.starts_with("api/auth/login-ticket")
            || clean.starts_with("api/auth/sessions")
            || clean == "api/workflows/triggers"
            || clean.starts_with("api/workflows/triggers/")
            || ((clean == "api/triggers" || clean.starts_with("api/triggers/"))
                && !method.eq_ignore_ascii_case("GET")
                && !method.eq_ignore_ascii_case("HEAD"))
            || clean == "api/cluster"
            || clean.starts_with("api/cluster/")
        {
            return Self::InternalAdmin;
        }
        if clean == "api/plugins/probes/refresh" {
            return Self::InternalAdmin;
        }
        if let Some(after_plugins) = clean.strip_prefix("api/plugins/") {
            let mut segs = after_plugins.split('/');
            if let (Some(plugin_id), Some(sub)) = (segs.next(), segs.next())
                && !plugin_id.is_empty()
            {
                if sub == "permissions" && !method.eq_ignore_ascii_case("GET") {
                    return Self::InternalAdmin;
                }
                if sub == "reload" || sub == "events" {
                    return Self::InternalAdmin;
                }
                if sub == "service" {
                    let scope = if method.eq_ignore_ascii_case("GET")
                        || method.eq_ignore_ascii_case("HEAD")
                    {
                        "read"
                    } else {
                        "write"
                    };
                    return Self::PluginService {
                        plugin_id: plugin_id.to_ascii_lowercase(),
                        scope: scope.to_owned(),
                    };
                }
            }
        }
        if clean.starts_with("api/bots/") && clean.ends_with("/respond") {
            return Self::HitlResolve;
        }
        if clean == "api/config"
            || clean.starts_with("api/config/")
            || clean == "api/hive/fs"
            || clean.starts_with("api/hive/fs/")
            || clean == "api/acp/install"
            || (clean == "api/bots" && !method.eq_ignore_ascii_case("GET"))
            || (clean.starts_with("api/bots/")
                && matches!(method.to_ascii_uppercase().as_str(), "PUT" | "DELETE")
                && !clean.ends_with("/memory")
                && !clean.contains("/timers/")
                && !clean.contains("/goals"))
            || (clean.starts_with("api/locales/") && !method.eq_ignore_ascii_case("GET"))
            || (clean.starts_with("api/themes/") && !method.eq_ignore_ascii_case("GET"))
        {
            return Self::ConfigAdmin;
        }
        if method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD") {
            Self::WorkbenchRead
        } else {
            Self::WorkbenchWrite
        }
    }

    /// Classify a Workbench Plugin Service WebSocket connection into `(read_action, write_action)`.
    ///
    /// Connecting requires `read_action`; write-scoped actions inside the plugin WS tunnel are
    /// gated by whether the caller is ALSO permitted `write_action`.
    pub fn for_workbench_plugin_ws(plugin_id: &str) -> (Self, Self) {
        let clean = plugin_id.trim().to_ascii_lowercase();
        (
            Self::PluginService {
                plugin_id: clean.clone(),
                scope: "read".to_owned(),
            },
            Self::PluginService {
                plugin_id: clean,
                scope: "write".to_owned(),
            },
        )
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

/// Target node descriptor used when evaluating `[[acl]]` rules with explicit `dst` selectors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeTarget {
    pub node_id: String,
    pub role: NodeRole,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Declarative ACL rule configured in `hive.toml` (`[[acl]]`) or distributed cluster-wide via
/// CA-signed [`crate::SignedPolicy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AclRule {
    /// Source subject selectors (`role:admin`, `role:worker`, `role:readonly`, `tag:<name>`, `node:<id>`, or `*`).
    #[serde(default)]
    pub src: Vec<String>,
    /// Optional destination target selectors (`role:`, `tag:`, `node:`, or `*`).
    /// When omitted or empty, matches any target node (100% compatible with local per-host rules).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dst: Vec<String>,
    /// Allowed action patterns (`cap:exec.*`, `cap:notify*`, `workbench:read`, `*`, etc.).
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

    /// Evaluate whether `caller` is authorized to perform `action` (without target-specific `dst` matching).
    pub fn check(&self, caller: &VerifiedCaller, action: &Action) -> AclDecision {
        self.check_for_target(caller, None, action)
    }

    /// Evaluate whether `caller` is authorized to perform `action` against `target` node.
    pub fn check_for_target(
        &self,
        caller: &VerifiedCaller,
        target: Option<&NodeTarget>,
        action: &Action,
    ) -> AclDecision {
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
        // Node base configuration (`api/config/*`) is strictly restricted to `LocalAdmin` or
        // `NodeRole::Admin` peers (cannot be escalated to `worker` / `readonly` via wildcard ACL).
        if matches!(action, Action::ConfigAdmin)
            && !matches!(
                caller,
                VerifiedCaller::RemoteNode {
                    role: NodeRole::Admin,
                    ..
                }
            )
        {
            return AclDecision::deny(format!(
                "action `{}` requires cluster `admin` role (`{}` is not admin)",
                action.canonical_name(),
                caller.display_id()
            ));
        }

        let action_name = action.canonical_name();

        // 3. Explicit `deny` in any matching `[[acl]]` rule ALWAYS wins.
        for (idx, rule) in self.rules.iter().enumerate() {
            if rule_matches(rule, caller, target)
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
            if rule_matches(rule, caller, target)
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
                | Action::ConfigAdmin
                | Action::PluginService { .. }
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
            Action::PluginService { scope, .. } => scope.eq_ignore_ascii_case("read"),
            Action::Capability(cap) => {
                let lower = cap.to_ascii_lowercase();
                lower == "ping" || lower.starts_with("ping.")
            }
            _ => false,
        },
    }
}

fn rule_matches(rule: &AclRule, caller: &VerifiedCaller, target: Option<&NodeTarget>) -> bool {
    if !caller_matches_any(caller, &rule.src) {
        return false;
    }
    if rule.dst.is_empty() {
        return true;
    }
    let Some(t) = target else {
        return false;
    };
    subject_matches_any(&t.node_id, t.role, &t.tags, &rule.dst)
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
    subject_matches_any(node_id, *role, tags, selectors)
}

fn subject_matches_any(
    node_id: &str,
    role: NodeRole,
    tags: &[String],
    selectors: &[String],
) -> bool {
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
                dst: vec![],
                allow: vec!["cap:alpha.*".into()],
                deny: vec![],
            },
            AclRule {
                src: vec!["role:admin".into()],
                dst: vec![],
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
        assert_eq!(
            Action::for_workbench_http("GET", "/api/config/node"),
            Action::ConfigAdmin
        );
        assert_eq!(
            Action::for_workbench_http("PUT", "api/config/providers"),
            Action::ConfigAdmin
        );
        assert_eq!(
            Action::for_workbench_http("POST", "/api/acp/install"),
            Action::ConfigAdmin
        );
        // Cross-node streaming file transfer endpoints require ConfigAdmin (Admin only, never Worker/Readonly).
        for (m, p) in [
            ("GET", "/api/hive/fs/stat"),
            ("GET", "api/hive/fs/read"),
            ("GET", "/api/hive/fs/sha256"),
            ("POST", "/api/hive/fs/mkdir"),
            ("POST", "/api/hive/fs/upload/init"),
            ("POST", "/api/hive/fs/upload/chunk"),
            ("POST", "/api/hive/fs/upload/finish"),
            ("DELETE", "/api/hive/fs/upload/up_123"),
        ] {
            assert_eq!(
                Action::for_workbench_http(m, p),
                Action::ConfigAdmin,
                "expected ConfigAdmin for {m} {p}"
            );
        }
        let engine = AclEngine::new(vec![AclRule {
            src: vec!["*".into()],
            dst: vec![],
            allow: vec!["*".into()],
            deny: vec![],
        }]);
        let worker = remote("win-worker", NodeRole::Worker, &["dev"]);
        let ro = remote("ipad-ro", NodeRole::Readonly, &["dev"]);
        let admin = remote("mac-admin", NodeRole::Admin, &["dev"]);
        assert!(!engine.check(&worker, &Action::ConfigAdmin).allowed);
        assert!(!engine.check(&ro, &Action::ConfigAdmin).allowed);
        assert!(engine.check(&admin, &Action::ConfigAdmin).allowed);
        assert!(
            engine
                .check(&VerifiedCaller::LocalAdmin, &Action::ConfigAdmin)
                .allowed
        );
    }

    #[test]
    fn three_tier_dev_builder_debug_dst_policy() {
        let engine = AclEngine::new(vec![
            AclRule {
                src: vec!["tag:dev".into()],
                dst: vec!["tag:dev".into(), "tag:builder".into()],
                allow: vec![
                    "cap:*".into(),
                    "workbench:read".into(),
                    "workbench:write".into(),
                ],
                deny: vec![],
            },
            AclRule {
                src: vec!["tag:debug".into()],
                dst: vec!["tag:dev".into()],
                allow: vec!["cap:notify*".into()],
                deny: vec![],
            },
        ]);

        let dev_caller = remote("mac-dev", NodeRole::Worker, &["dev"]);
        let builder_caller = remote("win-builder", NodeRole::Worker, &["builder"]);
        let debug_caller = remote("test-debug", NodeRole::Worker, &["debug"]);

        let dev_target = NodeTarget {
            node_id: "mac-dev-2".into(),
            role: NodeRole::Admin,
            tags: vec!["dev".into()],
        };
        let builder_target = NodeTarget {
            node_id: "win-builder".into(),
            role: NodeRole::Worker,
            tags: vec!["builder".into()],
        };

        // Dev -> Builder: can run cap:exec
        assert!(
            engine
                .check_for_target(
                    &dev_caller,
                    Some(&builder_target),
                    &Action::Capability("exec.win-builder".into()),
                )
                .allowed
        );
        // Builder -> Dev: DENIED cap:exec, cap:spawn, workbench
        assert!(
            !engine
                .check_for_target(
                    &builder_caller,
                    Some(&dev_target),
                    &Action::Capability("exec.mac-dev-2".into()),
                )
                .allowed
        );
        assert!(
            !engine
                .check_for_target(&builder_caller, Some(&dev_target), &Action::WorkbenchWrite)
                .allowed
        );
        // Debug -> Dev: ALLOWED cap:notify, DENIED cap:exec & workbench:write & hitl:resolve
        assert!(
            engine
                .check_for_target(
                    &debug_caller,
                    Some(&dev_target),
                    &Action::Capability("notify.mac-dev-2".into()),
                )
                .allowed
        );
        assert!(
            !engine
                .check_for_target(
                    &debug_caller,
                    Some(&dev_target),
                    &Action::Capability("exec.mac-dev-2".into()),
                )
                .allowed
        );
        assert!(
            !engine
                .check_for_target(&debug_caller, Some(&dev_target), &Action::WorkbenchWrite)
                .allowed
        );
        assert!(
            !engine
                .check_for_target(&debug_caller, Some(&dev_target), &Action::HitlResolve)
                .allowed
        );
        // Debug -> Builder: DENIED cap:notify (dst restricted to tag:dev)
        assert!(
            !engine
                .check_for_target(
                    &debug_caller,
                    Some(&builder_target),
                    &Action::Capability("notify.win-builder".into()),
                )
                .allowed
        );
    }

    #[test]
    fn workbench_http_and_ws_action_mapping_enforces_least_privilege_and_fail_closed() {
        // Internal shutdown/auth endpoints must stay local-only (`InternalAdmin`).
        assert_eq!(
            Action::for_workbench_http("POST", "api/internal/shutdown"),
            Action::InternalAdmin
        );
        assert_eq!(
            Action::for_workbench_http("POST", "api/auth/approve"),
            Action::InternalAdmin
        );
        // Node config & ACP installs require ConfigAdmin / Admin.
        assert_eq!(
            Action::for_workbench_http("POST", "api/config/providers"),
            Action::ConfigAdmin
        );
        assert_eq!(
            Action::for_workbench_http("POST", "api/acp/install"),
            Action::ConfigAdmin
        );
        // Read-only session/file queries map to WorkbenchRead; mutations map to WorkbenchWrite.
        assert_eq!(
            Action::for_workbench_http("GET", "api/sessions"),
            Action::WorkbenchRead
        );
        assert_eq!(
            Action::for_workbench_http("POST", "api/sessions/s-1/send"),
            Action::WorkbenchWrite
        );
        // WS commands: subscribe/refresh are read; unknown commands fail-closed to write!
        assert_eq!(
            Action::for_workbench_ws_command("subscribe"),
            Action::WorkbenchRead
        );
        assert_eq!(
            Action::for_workbench_ws_command("send_prompt"),
            Action::WorkbenchWrite
        );
        assert_eq!(
            Action::for_workbench_ws_command("brand_new_mutating_cmd"),
            Action::WorkbenchWrite
        );

        // Even with wildcard `allow: ["*"]`, remote worker CANNOT invoke ConfigAdmin or InternalAdmin!
        let wildcard_acl = AclEngine::new(vec![AclRule {
            src: vec!["*".into()],
            dst: vec!["*".into()],
            allow: vec!["*".into()],
            deny: vec![],
        }]);
        let worker = remote("w-1", NodeRole::Worker, &[]);
        let admin = remote("adm-1", NodeRole::Admin, &[]);
        assert!(!wildcard_acl.check(&worker, &Action::ConfigAdmin).allowed);
        assert!(!wildcard_acl.check(&admin, &Action::InternalAdmin).allowed);
        assert!(
            !wildcard_acl
                .check(&admin, &Action::MeshRegisterLocal)
                .allowed
        );
        assert!(wildcard_acl.check(&admin, &Action::ConfigAdmin).allowed);

        // Plugin service actions: GET -> read, POST -> write, permissions mutation -> InternalAdmin!
        let plugin_read =
            Action::for_workbench_http("GET", "api/plugins/desktop-view/service/frame");
        let plugin_write =
            Action::for_workbench_http("POST", "api/plugins/desktop-view/service/input");
        let plugin_perms_put =
            Action::for_workbench_http("PUT", "api/plugins/desktop-view/permissions");
        let plugin_reload_post =
            Action::for_workbench_http("POST", "api/plugins/desktop-view/reload");
        let cluster_events_get = Action::for_workbench_http("GET", "api/cluster/events");
        assert_eq!(plugin_read.canonical_name(), "plugin:desktop-view:read");
        assert_eq!(plugin_write.canonical_name(), "plugin:desktop-view:write");
        assert_eq!(plugin_perms_put, Action::InternalAdmin);
        assert_eq!(plugin_reload_post, Action::InternalAdmin);
        assert_eq!(cluster_events_get, Action::InternalAdmin);

        let readonly = remote("ro-1", NodeRole::Readonly, &[]);
        let baseline = AclEngine::new(vec![]);
        assert!(baseline.check(&readonly, &plugin_read).allowed);
        assert!(!baseline.check(&readonly, &plugin_write).allowed);
        assert!(baseline.check(&admin, &plugin_read).allowed);
        assert!(baseline.check(&admin, &plugin_write).allowed);
        assert!(!wildcard_acl.check(&admin, &plugin_perms_put).allowed);

        // Explicit deny on plugin write blocks even a remote admin while preserving read-only view.
        let view_only_acl = AclEngine::new(vec![AclRule {
            src: vec!["*".into()],
            dst: vec![],
            allow: vec![],
            deny: vec!["plugin:desktop-view:write".into()],
        }]);
        assert!(view_only_acl.check(&admin, &plugin_read).allowed);
        assert!(!view_only_acl.check(&admin, &plugin_write).allowed);

        // Plugin WebSocket helper returns matching (read, write) capability pair.
        let (ws_read, ws_write) = Action::for_workbench_plugin_ws("Desktop-View");
        assert_eq!(ws_read, plugin_read);
        assert_eq!(ws_write, plugin_write);
        assert!(baseline.check(&readonly, &ws_read).allowed);
        assert!(!baseline.check(&readonly, &ws_write).allowed);
        assert!(view_only_acl.check(&admin, &ws_read).allowed);
        assert!(!view_only_acl.check(&admin, &ws_write).allowed);
    }

    #[test]
    fn glob_match_handles_wildcards_question_marks_and_repeated_stars() {
        assert!(glob_match("cap:exec.*", "cap:exec.linux-1"));
        assert!(glob_match("a?c*e", "abcdefe"));
        assert!(!glob_match("a?c", "abdc"));
        assert!(glob_match("*****a", "bbbbba"));
        assert!(!glob_match("*****a", "bbbbbb"));
    }
}
