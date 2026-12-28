//! POSIX-native Plugin Discovery & Installation (`${XDG_DATA_HOME}/anix-agent/plugins/<id>/`).
//!
//! Design principles:
//! - **Filesystem is the registry**: installing a plugin is placing a directory containing
//!   `manifest.json` under `plugins/<id>/`; uninstalling is removing that directory.
//! - **Zero SDK / Zero ABI / Zero in-process plugin runtime**:
//!   - Optional static UI (`entry`, e.g. `ui/index.html`) is served over authenticated HTTP and
//!     talks to the core via `/api/store/ns/<ns>`.
//!   - Optional CLI executable (`bin`, e.g. `bin/my-plugin`) runs as a standard POSIX subprocess
//!     inheriting `stdin`/`stdout`/`stderr` with `ANIX_AGENT_BIN`, `ANIX_PLUGIN_DIR`, etc.
//! - **Code never auto-syncs across Hive**: Hive syncs only opted-in `PeerStore` data namespaces.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use workbench_proto::{
    ensure_dir_0700, resolve_exe_candidate, write_file_atomic_0600, xdg_config_root, xdg_data_root,
};

use crate::peer_store::validate_namespace;

/// Access classification of a plugin-declared permission scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginAccessLevel {
    Read,
    Write,
}

fn default_read_access() -> PluginAccessLevel {
    PluginAccessLevel::Read
}

fn default_service_idle_secs() -> u64 {
    300
}

fn default_probe_ttl_secs() -> u64 {
    60
}

fn default_probe_timeout_ms() -> u64 {
    5_000
}

fn default_status_interval_secs() -> u64 {
    30
}

fn default_file_ingest_mode() -> String {
    "intercept".to_owned()
}

/// Maximum number of `composer_actions` a single plugin may declare in `ui_slots`.
pub const MAX_PLUGIN_COMPOSER_ACTIONS: usize = 8;

/// Maximum number of `composer_slash` commands a single plugin may declare in `ui_slots`.
pub const MAX_PLUGIN_COMPOSER_SLASH: usize = 16;

/// Maximum number of `accept` patterns in `composer_file_ingest`.
pub const MAX_PLUGIN_FILE_INGEST_ACCEPT: usize = 32;

/// Explicit allowlist of permissions that `ui_slots.composer_actions` may declare.
pub const ALLOWED_PLUGIN_SLOT_PERMISSIONS: &[&str] =
    &["microphone", "clipboard-write", "composer:send"];

/// Declarative button action contributed to the Workbench composer toolbar (`ui_slots.composer_actions`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginComposerActionSlot {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<String>,
    /// Toolbar alignment (`"left"` | `"right"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align: Option<String>,
    /// Keep visible on the primary mobile composer row (default `false`; unpinned actions fold into mobile `+`/more menu).
    #[serde(default)]
    pub mobile_pinned: bool,
    /// Optional scope expression (`"bots"`, `"chat"`, `"conversations"`, `"all"`, `!`, `&&`, `||`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// Action execution kind (`"post"` | `"popover_iframe"` | `"navigate"`).
    pub kind: String,
    /// Relative plugin service endpoint for `kind == "post"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Optional single-line host prompt placeholder for `kind == "post"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_placeholder: Option<String>,
    /// Relative static UI asset path inside plugin root for `kind == "popover_iframe"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_path: Option<String>,
    /// Optional popover iframe width in pixels (clamped `200..=640`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Optional popover iframe height in pixels (clamped `120..=560`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Explicit permission allowlist (`"microphone"`, `"clipboard-write"`, `"composer:send"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
    /// Optional same-origin internal UI route for `kind == "navigate"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional plugin menu ID for `kind == "navigate"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub menu_id: Option<String>,
}

/// Declarative file ingest hook contributed to the Workbench composer (`ui_slots.composer_file_ingest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginComposerFileIngestSlot {
    /// Relative plugin service endpoint receiving uploaded files.
    pub endpoint: String,
    /// Accepted file patterns (`["*"]`, MIME prefixes like `"image/*"`, exact MIME, or extensions like `".pdf"`).
    #[serde(default)]
    pub accept: Vec<String>,
    /// `"intercept"` (default) or `"mirror"`.
    #[serde(default = "default_file_ingest_mode")]
    pub mode: String,
    /// Optional scope expression (`when`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

/// Declarative `/` slash command contributed to the Workbench composer (`ui_slots.composer_slash`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginComposerSlashSlot {
    /// Slash command name (normalized with leading `/`, e.g. `"/ticket"`).
    pub command: String,
    #[serde(default)]
    pub description: String,
    /// Relative plugin service endpoint invoked on submit.
    pub endpoint: String,
    /// Optional scope expression (`when`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

/// Declarative bottom status bar slot (`ui_slots.status_bar`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStatusBarSlot {
    /// Relative plugin service endpoint returning `{ items: [...] }`.
    pub path: String,
    /// Fallback polling interval in seconds (default `30`, clamped `5..=300`).
    #[serde(default = "default_status_interval_secs")]
    pub interval_secs: u64,
    /// Optional scope expression (`when`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

/// Declarative Conversation Bus provider (`ui_slots.conversation_provider`).
///
/// Allows any POSIX plugin to expose human chats, team rooms, bridge channels, or external
/// protocol bots directly inside the native Workbench IM roster, `<Timeline>`, and `<Composer>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConversationProviderSpec {
    /// Relative plugin service path returning conversation summaries (`{ items: [...] }` or array).
    pub list_path: String,
    /// Relative plugin service path template supporting `{id}` for fetching paginated messages.
    pub messages_path: String,
    /// Relative plugin service path template supporting `{id}` for sending a message.
    pub send_path: String,
    /// Optional relative plugin service path template supporting `{id}` for marking a conversation read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_read_path: Option<String>,
    /// Optional relative plugin service WebSocket path (resolved under `/ws/plugins/<id>/service/...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_ws_path: Option<String>,
}

/// VS Code-inspired declarative UI extension slots (`manifest.ui_slots`), 100% optional and domain-agnostic.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginUiSlotsSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub composer_actions: Vec<PluginComposerActionSlot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer_file_ingest: Option<PluginComposerFileIngestSlot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub composer_slash: Vec<PluginComposerSlashSlot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_bar: Option<PluginStatusBarSlot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_provider: Option<PluginConversationProviderSpec>,
}

impl PluginUiSlotsSpec {
    pub fn is_empty(&self) -> bool {
        self.composer_actions.is_empty()
            && self.composer_file_ingest.is_none()
            && self.composer_slash.is_empty()
            && self.status_bar.is_none()
            && self.conversation_provider.is_none()
    }

    /// Strict validation & normalization of all `ui_slots` entries.
    ///
    /// Rejects any absolute URL (`http://`, `https://`, `//`), path traversal (`..`, `%2e`),
    /// or path targeting host/external namespaces outside the plugin's own service or UI directory.
    pub fn validate_and_normalize(
        &self,
        plugin_dir: Option<&Path>,
    ) -> Result<PluginUiSlotsSpec, String> {
        let mut seen_action_ids = BTreeSet::new();
        let mut composer_actions = Vec::new();
        for action in self.composer_actions.iter().take(MAX_PLUGIN_COMPOSER_ACTIONS) {
            let clean = validate_composer_action_slot(action, plugin_dir)?;
            if !seen_action_ids.insert(clean.id.clone()) {
                return Err(format!(
                    "duplicate ui_slots.composer_actions id `{}`",
                    clean.id
                ));
            }
            composer_actions.push(clean);
        }

        let composer_file_ingest = match &self.composer_file_ingest {
            Some(spec) => Some(validate_composer_file_ingest_slot(spec)?),
            None => None,
        };

        let mut seen_slash = BTreeSet::new();
        let mut composer_slash = Vec::new();
        for slash in self.composer_slash.iter().take(MAX_PLUGIN_COMPOSER_SLASH) {
            let clean = validate_composer_slash_slot(slash)?;
            if !seen_slash.insert(clean.command.clone()) {
                return Err(format!(
                    "duplicate ui_slots.composer_slash command `{}`",
                    clean.command
                ));
            }
            composer_slash.push(clean);
        }

        let status_bar = match &self.status_bar {
            Some(spec) => Some(validate_status_bar_slot(spec)?),
            None => None,
        };

        let conversation_provider = match &self.conversation_provider {
            Some(spec) => Some(validate_conversation_provider_slot(spec)?),
            None => None,
        };

        Ok(PluginUiSlotsSpec {
            composer_actions,
            composer_file_ingest,
            composer_slash,
            status_bar,
            conversation_provider,
        })
    }

    /// Per-entry resilient sanitization used during filesystem discovery: rejects any invalid
    /// individual slot/action without breaking unrelated valid entries in the manifest.
    pub fn sanitize(&self, plugin_dir: Option<&Path>) -> Option<PluginUiSlotsSpec> {
        let mut seen_action_ids = BTreeSet::new();
        let composer_actions: Vec<PluginComposerActionSlot> = self
            .composer_actions
            .iter()
            .filter_map(|action| {
                let clean = validate_composer_action_slot(action, plugin_dir).ok()?;
                if !seen_action_ids.insert(clean.id.clone()) {
                    return None;
                }
                Some(clean)
            })
            .take(MAX_PLUGIN_COMPOSER_ACTIONS)
            .collect();

        let composer_file_ingest = self
            .composer_file_ingest
            .as_ref()
            .and_then(|spec| validate_composer_file_ingest_slot(spec).ok());

        let mut seen_slash = BTreeSet::new();
        let composer_slash: Vec<PluginComposerSlashSlot> = self
            .composer_slash
            .iter()
            .filter_map(|slash| {
                let clean = validate_composer_slash_slot(slash).ok()?;
                if !seen_slash.insert(clean.command.clone()) {
                    return None;
                }
                Some(clean)
            })
            .take(MAX_PLUGIN_COMPOSER_SLASH)
            .collect();

        let status_bar = self
            .status_bar
            .as_ref()
            .and_then(|spec| validate_status_bar_slot(spec).ok());

        let conversation_provider = self
            .conversation_provider
            .as_ref()
            .and_then(|spec| validate_conversation_provider_slot(spec).ok());

        let out = PluginUiSlotsSpec {
            composer_actions,
            composer_file_ingest,
            composer_slash,
            status_bar,
            conversation_provider,
        };
        if out.is_empty() { None } else { Some(out) }
    }
}

fn default_auth_verify_cache_secs() -> u64 {
    30
}

fn default_theme_base() -> String {
    "both".to_owned()
}

fn default_true() -> bool {
    true
}

/// Optional declarative Attention tracking metadata in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginAttentionSpec {
    /// Default attention kind while viewing this plugin (`reading` | `composing` | `reviewing` | `browsing`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_kind: Option<String>,
    /// Optional human-readable label override shown in Attention timelines & top rankings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Whether the host applies its 75s idle timeout while viewing this plugin (`true` default).
    #[serde(default = "default_true")]
    pub track_idle: bool,
}

/// Validate a plugin attention kind string (`reading` | `composing` | `reviewing` | `browsing`).
pub fn validate_plugin_attention_kind(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    match clean.as_str() {
        "reading" | "composing" | "reviewing" | "browsing" => Ok(clean),
        other => Err(format!(
            "invalid plugin attention default_kind `{other}` (expected `reading`, `composing`, `reviewing`, or `browsing`)"
        )),
    }
}

/// Maximum number of sidebar navigation menus a single plugin may declare.
pub const MAX_PLUGIN_MENUS: usize = 8;

/// Maximum number of JSON color themes a single plugin may bundle.
pub const MAX_PLUGIN_THEMES: usize = 8;

/// Maximum number of Hive capabilities a single plugin may advertise.
pub const MAX_PLUGIN_PROVIDED_CAPS: usize = 16;

/// Maximum number of Hive node labels a single plugin may contribute.
pub const MAX_PLUGIN_PROVIDED_LABELS: usize = 32;

/// Reserved core capability prefixes that plugins are forbidden from advertising.
const RESERVED_CORE_CAP_PREFIXES: &[&str] =
    &["ping", "exec", "notify", "spawn", "wf", "describe", "tool"];

/// Reserved node label keys that plugins are forbidden from setting or overriding.
const RESERVED_PLUGIN_LABEL_KEYS: &[&str] = &[
    "os",
    "arch",
    "role",
    "node_kind",
    "runtime",
    "workbench_available",
];

/// Reserved label key prefixes owned by core Hive / capability bookkeeping.
const RESERVED_PLUGIN_LABEL_PREFIXES: &[&str] = &["cap.", "anix."];

/// Optional bounded health & metadata probe executed before advertising Hive capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginProbeSpec {
    /// Relative path to executable probe script/binary inside the plugin directory (e.g. `bin/probe`).
    pub cmd: String,
    /// Optional fixed CLI arguments passed when executing the probe.
    #[serde(default)]
    pub args: Vec<String>,
    /// Cache TTL in seconds between probe executions (default `60`, clamped `10..=3600`).
    #[serde(default = "default_probe_ttl_secs")]
    pub ttl_secs: u64,
    /// Hard wall-clock timeout in milliseconds per probe execution (default `5000`, clamped `500..=30000`).
    #[serde(default = "default_probe_timeout_ms")]
    pub timeout_ms: u64,
}

/// Optional Hive cluster capability & label advertisement declared in `manifest.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginProvidesSpec {
    /// Concrete Hive capability tags advertised when installed, locally permitted, and healthy
    /// (e.g. `["proxy.http"]`, `["update.source"]`, `["desktop.view"]`).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Optional node labels contributed while healthy (e.g. `{"egress": "global"}`).
    /// Never overrides explicit `hive.toml` labels or reserved keys (`os`, `arch`, `cap.*`).
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Optional declared permission scope (from `manifest.permissions`) that MUST be locally
    /// granted in `PluginPermissionStore` before advertising these capabilities/labels.
    /// If omitted and `manifest.permissions` is non-empty, at least one `read` scope is required.
    #[serde(default)]
    pub required_scope: Option<String>,
    /// Optional bounded health/metadata probe. Exit `0` = healthy; non-zero = withdrawn.
    /// Optional JSON object stdout may specify `{"ok": bool, "capabilities": [...], "labels": {...}}`.
    #[serde(default)]
    pub probe: Option<PluginProbeSpec>,
}

fn deserialize_provides<'de, D>(deserializer: D) -> Result<Vec<PluginProvidesSpec>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(PluginProvidesSpec),
        Many(Vec<PluginProvidesSpec>),
    }

    match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(OneOrMany::One(spec)) => Ok(vec![spec]),
        Some(OneOrMany::Many(specs)) => Ok(specs),
    }
}

/// Declarative permission scope advertised by a plugin in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPermissionSpec {
    /// Machine-readable scope identifier (e.g. `view`, `control`, `observe`, `act`).
    pub scope: String,
    /// Human-readable label shown in host permission controls.
    #[serde(default)]
    pub label: String,
    /// Short explanation of what granting this scope permits.
    #[serde(default)]
    pub description: String,
    /// Coarse access class (`read` vs `write`) enforced at the host proxy & Hive ACL boundary.
    #[serde(default = "default_read_access")]
    pub access: PluginAccessLevel,
}

/// Optional declarative Auth Provider contract exposed by a plugin with `manifest.service`.
///
/// SECURITY INVARIANT: Declaring `"auth"` in `manifest.json` NEVER activates the plugin as a
/// trusted authentication provider by itself — the host administrator must explicitly enable
/// the plugin in `auth.toml` (or `ANIX_AUTH_PLUGINS`), which enforces a per-provider
/// `trust_domain` and `allowed_roles` ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginAuthSpec {
    /// Human-readable label shown on the WebUI Sign-In screen (e.g. `"Sign in with Company SSO"`).
    #[serde(default)]
    pub label: String,
    /// Optional Lucide icon hint (e.g. `"key-round"`, `"shield-check"`).
    #[serde(default)]
    pub icon: Option<String>,
    /// Public login initiation route on `manifest.service` (e.g. `"/login"`), mapped to
    /// `/api/auth/p/<plugin_id><login_path>` when host-enabled.
    #[serde(default)]
    pub login_path: Option<String>,
    /// Public OAuth/OIDC/SSO callback route on `manifest.service` (e.g. `"/callback"`).
    /// Responding with `200` + `Content-Type: application/vnd.anix.auth-result+json`
    /// causes `anix-web` to clamp the Principal and mint a revocable `HttpOnly` session cookie.
    #[serde(default)]
    pub callback_path: Option<String>,
    /// Optional logout route on `manifest.service` (e.g. `"/logout"`).
    #[serde(default)]
    pub logout_path: Option<String>,
    /// Optional stateless forward-auth verify route on `manifest.service` (e.g. `"/verify"`)
    /// called with forwarded auth headers/cookies (with short cache TTL) to resolve a Principal.
    #[serde(default)]
    pub verify_path: Option<String>,
    /// Cache TTL in seconds for `verify_path` responses (`0..=300`, default `30`).
    #[serde(default = "default_auth_verify_cache_secs")]
    pub verify_cache_secs: u64,
}

impl PluginAuthSpec {
    /// Returns `true` ONLY when `rel_path` exactly matches an explicitly declared public auth route
    /// (`login_path`, `callback_path`, or `logout_path`). Never allows arbitrary service endpoints!
    pub fn is_public_route(&self, rel_path: &str) -> bool {
        let norm = rel_path.trim_end_matches('/');
        let matches_opt = |opt: &Option<String>| {
            opt.as_deref()
                .map(|p| p.trim_end_matches('/'))
                .is_some_and(|p| !p.is_empty() && p == norm)
        };
        matches_opt(&self.login_path)
            || matches_opt(&self.callback_path)
            || matches_opt(&self.logout_path)
    }

    pub fn is_callback_route(&self, rel_path: &str) -> bool {
        let norm = rel_path.trim_end_matches('/');
        self.callback_path
            .as_deref()
            .map(|p| p.trim_end_matches('/'))
            .is_some_and(|p| !p.is_empty() && p == norm)
    }
}

/// Optional on-demand local HTTP service managed and reverse-proxied by `anix-web`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginServiceSpec {
    /// Relative path to executable binary inside the plugin directory (e.g. `bin/anix-desktop-view`).
    pub bin: String,
    /// Optional fixed CLI arguments passed when spawning the service.
    #[serde(default)]
    pub args: Vec<String>,
    /// Scopes enabled by default on a fresh host before explicit owner opt-in.
    /// Security invariant: `Write` scopes are NEVER auto-granted via `default_scopes`.
    #[serde(default)]
    pub default_scopes: Vec<String>,
    /// Idle timeout in seconds before `anix-web` reaps the service subprocess (0 disables auto-reap).
    #[serde(default = "default_service_idle_secs")]
    pub idle_timeout_secs: u64,
    /// When `true`, `anix-agent daemon` spawns this service automatically at boot (only when the
    /// host has locally granted at least one scope, or the plugin declares no gated permissions).
    #[serde(default)]
    pub autostart: bool,
}

/// Declarative sidebar navigation menu entry for multi-view plugins (e.g. IM + Tickets + Materials).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMenuSpec {
    /// Stable menu ID within this plugin (`[a-z0-9][a-z0-9._-]{0,31}`, e.g. `im`, `tickets`).
    pub id: String,
    /// Display label in the sidebar navigation and Command Palette.
    pub label: String,
    /// Optional icon hint (Lucide icon name or short emoji).
    #[serde(default)]
    pub icon: Option<String>,
    /// Relative path to static HTML entrypoint inside the plugin directory (e.g. `ui/index.html`).
    pub entry: String,
    /// Optional logical route hint forwarded to the plugin via `anix:host-context` (`menuRoute`).
    #[serde(default)]
    pub route: Option<String>,
    /// Optional tooltip / Command Palette description.
    #[serde(default)]
    pub description: String,
    /// Hint to pin this menu in the top-left sidebar by default until customized by the user.
    #[serde(default)]
    pub default_pinned: bool,
}

/// Declarative JSON color theme bundled by a plugin in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginThemeSpec {
    /// Stable theme ID within this plugin (`[a-z0-9][a-z0-9._-]{0,31}`, e.g. `tokyo-night`).
    pub id: String,
    /// Human-readable display name shown in Settings -> Appearance.
    pub label: String,
    /// Base appearance mode (`dark`, `light`, `both`, or `common`).
    #[serde(default = "default_theme_base")]
    pub base: String,
    /// Relative path to the JSON theme file inside the plugin directory (e.g. `themes/tokyo-night.json`).
    pub file: String,
}

/// Declarative background badge/notification status endpoint polled when the plugin iframe is closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStatusSpec {
    /// Same-origin HTTP path (`/...`, no `//` or `..`). If `service_relative` is true (default when
    /// `manifest.service` is present and path doesn't start with `/api/`), resolved against
    /// `/api/plugins/<id>/service<path>`; otherwise fetched directly on the same origin.
    pub path: String,
    /// Polling interval in seconds while the browser tab is visible (default `30`, clamped `10..=300`).
    #[serde(default = "default_status_interval_secs")]
    pub interval_secs: u64,
}

/// Optional `@mention` registration declared in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginMentionSpec {
    /// Short mention prefix (e.g. `tree` -> matches `@tree` and `@tree:<subkey>`).
    pub prefix: String,
    /// Optional PeerStore namespace queried for autocomplete & per-turn `<anix-ref>` attachment.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Optional key prefix prepended when resolving `@<prefix>:<subkey>` (e.g. `node/`).
    #[serde(default)]
    pub key_prefix: Option<String>,
}

/// Declarative manifest read from `<plugins_dir>/<id>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Optional icon hint for the WebUI sidebar (e.g. `git-branch`, `puzzle`, `book-open`, `layers`).
    #[serde(default)]
    pub icon: Option<String>,
    /// Optional relative path to static HTML entrypoint (e.g. `ui/index.html`).
    #[serde(default)]
    pub entry: Option<String>,
    /// Optional multiple sidebar navigation menus exposed by this plugin (replaces single `entry`
    /// in sidebar/Command Palette when non-empty; up to 8 entries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub menus: Vec<PluginMenuSpec>,
    /// Optional VS Code-style JSON color themes bundled by this plugin (up to 8 entries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub themes: Vec<PluginThemeSpec>,
    /// Hint to pin a single-entry UI plugin in the top-left sidebar by default.
    #[serde(default)]
    pub default_pinned: bool,
    /// Optional declarative background status endpoint returning sidebar badges without iframe keep-alive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<PluginStatusSpec>,
    /// Optional declarative Attention tracking policy (100% optional & backwards-compatible).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<PluginAttentionSpec>,
    /// Optional declarative UI extension slots (`composer_actions`, `composer_file_ingest`,
    /// `composer_slash`, `status_bar`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_slots: Option<PluginUiSlotsSpec>,
    /// Optional relative path to executable CLI script/binary (e.g. `bin/tech-tree`).
    #[serde(default)]
    pub bin: Option<String>,
    /// Optional relative path to a Markdown context/skill file (e.g. `SKILL.md`) injected once
    /// into a session when triggered via `@mention` (or automatically on session start when
    /// `auto_context` is `true`).
    #[serde(default)]
    pub context: Option<String>,
    /// When `true`, automatically inject a bounded excerpt of `context` (`SKILL.md`) once per
    /// session without requiring an explicit `@mention`. Keep `false` (default) for large guides
    /// so agents discover the plugin via the compact catalog and read full docs on demand.
    #[serde(default)]
    pub auto_context: bool,
    /// Optional `@mention` prefix & PeerStore lookup spec for Composer completion and auto-injection.
    #[serde(default)]
    pub mention: Option<PluginMentionSpec>,
    /// PeerStore namespaces this plugin reads/writes (used for UX hints & sync policy toggles).
    #[serde(default)]
    pub namespaces: Vec<String>,
    /// Optional permission scopes declared by this plugin (e.g. `view` [read], `control` [write]).
    #[serde(default)]
    pub permissions: Vec<PluginPermissionSpec>,
    /// Optional on-demand local HTTP service proxied under `/api/plugins/<id>/service/*`.
    #[serde(default)]
    pub service: Option<PluginServiceSpec>,
    /// Optional pluggable Auth Provider specification (requires `service` + explicit host enable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<PluginAuthSpec>,
    /// Optional Hive cluster capability & label declarations (accepts either a single object or array).
    #[serde(
        default,
        deserialize_with = "deserialize_provides",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub provides: Vec<PluginProvidesSpec>,
}

fn default_version() -> String {
    "0.1.0".to_owned()
}

/// Discovered plugin metadata returned to API / CLI callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPlugin {
    pub manifest: PluginManifest,
    pub dir: PathBuf,
    pub has_ui: bool,
    pub has_bin: bool,
    pub has_service: bool,
}

impl InstalledPlugin {
    /// Canonical provider kind encoded into Hive `cap.provider.<cap>` metadata.
    pub fn provider_kind(&self) -> &'static str {
        if self.has_service {
            "service"
        } else if self.has_bin {
            "bin"
        } else {
            "plugin"
        }
    }

    /// Returns `true` when this plugin exposes an agent-actionable surface (CLI, local service,
    /// context doc, PeerStore namespace, or Hive capability provider). Pure UI theme packs return
    /// `false` so they add zero prompt overhead.
    pub fn has_agent_surface(&self) -> bool {
        self.has_bin
            || self.has_service
            || self.manifest.context.is_some()
            || !self.manifest.provides.is_empty()
            || !self.manifest.namespaces.is_empty()
    }
}

const MAX_PLUGINS_CATALOG_BYTES: usize = 4 * 1024;

/// Build a compact, deterministic catalog of installed actionable POSIX plugins for incremental
/// `<anix-ctx id="core:anix-plugins">` injection (returns `None` when no actionable plugins exist).
pub fn build_plugins_catalog_context(plugins: &[InstalledPlugin]) -> Option<String> {
    let actionable: Vec<&InstalledPlugin> =
        plugins.iter().filter(|p| p.has_agent_surface()).collect();
    if actionable.is_empty() {
        return None;
    }

    let mut out = String::from(
        "Installed Anix POSIX Plugins on this host (use `anix-agent plugin info <id>` for full SKILL.md docs, `anix-agent plugin run <id> [args...]` for CLI tools, or `anix-agent hive find --cap <cap>` for cluster capabilities):\n",
    );
    for p in actionable {
        let mut line = format!("- `{}` ({})", p.manifest.id, p.manifest.name);
        let desc = p.manifest.description.trim();
        if !desc.is_empty() {
            let short_desc: String = desc.chars().take(110).collect();
            line.push_str(": ");
            line.push_str(&short_desc);
        }
        let mut hints: Vec<String> = Vec::new();
        if p.has_bin {
            hints.push(format!("cli: `anix-agent plugin run {}`", p.manifest.id));
        }
        if p.has_service {
            hints.push(format!("svc: `/api/plugins/{}/service`", p.manifest.id));
        }
        let mut caps: Vec<&str> = Vec::new();
        for spec in &p.manifest.provides {
            for cap in &spec.capabilities {
                if !caps.contains(&cap.as_str()) {
                    caps.push(cap.as_str());
                }
            }
        }
        if !caps.is_empty() {
            hints.push(format!("provides: `{}`", caps.join(",")));
        }
        if !p.manifest.namespaces.is_empty() {
            hints.push(format!("ns: `{}`", p.manifest.namespaces.join(",")));
        }
        if let Some(ref m) = p.manifest.mention {
            hints.push(format!("mention: `@{}`", m.prefix));
        }
        if p.manifest.context.is_some() {
            hints.push(format!("doc: `anix-agent plugin info {}`", p.manifest.id));
        }
        if !hints.is_empty() {
            line.push_str(" | ");
            line.push_str(&hints.join(" | "));
        }
        line.push('\n');
        if out.len() + line.len() > MAX_PLUGINS_CATALOG_BYTES {
            out.push_str("- ... (run `anix-agent plugin ls` to list remaining plugins)\n");
            break;
        }
        out.push_str(&line);
    }
    Some(out.trim_end().to_owned())
}

/// Validate a plugin-provided Hive capability tag (`[a-z0-9][a-z0-9._-]{0,63}`).
///
/// Rejects wildcards and reserved core Hive RPC capability prefixes (`ping`, `exec`, `notify`,
/// `spawn`, `wf`, `describe`, `tool`) so plugins can never hijack core cluster routing.
pub fn validate_plugin_capability(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 64 {
        return Err("plugin capability must be 1..=64 characters".to_owned());
    }
    if clean.contains("..") {
        return Err(format!("invalid plugin capability `{raw}`"));
    }
    let bytes = clean.as_bytes();
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || !(last.is_ascii_lowercase() || last.is_ascii_digit())
    {
        return Err(format!(
            "plugin capability `{raw}` must start and end with [a-z0-9]"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "plugin capability `{raw}` may only contain [a-z0-9._-]"
        ));
    }
    for prefix in RESERVED_CORE_CAP_PREFIXES {
        if clean == *prefix
            || (clean.starts_with(prefix) && clean.as_bytes().get(prefix.len()) == Some(&b'.'))
        {
            return Err(format!(
                "plugin capability `{clean}` conflicts with reserved core prefix `{prefix}`"
            ));
        }
    }
    Ok(clean)
}

/// Validate a plugin-contributed Hive node label `(key, value)`.
///
/// Rejects reserved host identity keys (`os`, `arch`, `role`, `node_kind`, `runtime`,
/// `workbench_available`) and reserved internal prefixes (`cap.*`, `anix.*`).
pub fn validate_plugin_label(raw_key: &str, raw_val: &str) -> Result<(String, String), String> {
    let key = raw_key.trim().to_ascii_lowercase();
    if key.is_empty() || key.len() > 64 {
        return Err("plugin label key must be 1..=64 characters".to_owned());
    }
    if key.contains("..") || key.starts_with('.') || key.ends_with('.') {
        return Err(format!("invalid plugin label key `{raw_key}`"));
    }
    let bytes = key.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
    {
        return Err(format!("invalid plugin label key `{raw_key}`"));
    }
    if RESERVED_PLUGIN_LABEL_KEYS.contains(&key.as_str())
        || RESERVED_PLUGIN_LABEL_PREFIXES
            .iter()
            .any(|p| key.starts_with(p))
    {
        return Err(format!(
            "plugin label key `{key}` is reserved by the host/Hive runtime"
        ));
    }
    let val = raw_val.trim();
    if val.is_empty() || val.len() > 128 || val.chars().any(char::is_control) {
        return Err(format!("invalid plugin label value for `{key}`"));
    }
    Ok((key, val.to_owned()))
}

/// Validate a relative Auth Plugin HTTP route declared in `manifest.auth.*_path`.
pub fn validate_plugin_auth_path(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    if clean.is_empty()
        || clean.len() > 128
        || !clean.starts_with('/')
        || clean.starts_with("//")
        || clean.contains("..")
        || clean.contains('\\')
        || clean.contains('?')
        || clean.contains('#')
        || clean.chars().any(char::is_control)
    {
        return Err(format!("invalid plugin auth path `{raw}`"));
    }
    Ok(clean.to_owned())
}

/// Validate a same-origin HTTP status path declared in `manifest.status.path`.
pub fn validate_plugin_status_path(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    if clean.is_empty()
        || clean.len() > 240
        || !clean.starts_with('/')
        || clean.starts_with("//")
        || clean.contains("..")
        || clean.contains('\\')
        || clean.chars().any(char::is_control)
    {
        return Err(format!("invalid plugin status path `{raw}`"));
    }
    Ok(clean.to_owned())
}

fn contains_encoded_traversal(lower: &str) -> bool {
    lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c")
}

/// Validate a relative plugin service endpoint for `ui_slots` (`composer_actions[].endpoint`,
/// `composer_file_ingest.endpoint`, `composer_slash[].endpoint`, `status_bar.path`).
///
/// Security invariants:
/// - Rejects absolute URLs (`http://`, `https://`, any scheme `:`, protocol-relative `//`).
/// - Rejects path traversal (`..`, `.` segments, percent-encoded `%2e`/`%2f`/`%5c`, backslashes).
/// - Rejects paths targeting host/external namespaces (`/api/...`, `/plugins/...`, `/auth/...`,
///   `/ws/...`, `/nodes/...`).
/// - Returns a normalized path with a single leading `/` scoped strictly under
///   `/api/plugins/<id>/service<endpoint>`.
pub fn validate_plugin_service_endpoint(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    if clean.is_empty()
        || clean.len() > 240
        || clean.contains('\\')
        || clean.contains('#')
        || clean.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!("invalid plugin service endpoint `{raw}`"));
    }
    let lower = clean.to_ascii_lowercase();
    if lower.starts_with("//")
        || lower.contains("://")
        || lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || clean.contains("..")
        || contains_encoded_traversal(&lower)
    {
        return Err(format!(
            "unsafe plugin service endpoint `{raw}`: absolute URLs and path traversal are forbidden"
        ));
    }
    let (path_part, query_part) = match clean.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (clean, None),
    };
    if path_part.contains(':') || path_part.contains("//") {
        return Err(format!("invalid plugin service endpoint `{raw}`"));
    }
    let normalized_path = if path_part.starts_with('/') {
        path_part.to_owned()
    } else {
        format!("/{path_part}")
    };
    let lower_path = normalized_path.to_ascii_lowercase();
    const FORBIDDEN_HOST_PREFIXES: &[&str] =
        &["/api", "/plugins", "/auth", "/ws", "/nodes", "/eidren-api"];
    for prefix in FORBIDDEN_HOST_PREFIXES {
        if lower_path == *prefix || lower_path.starts_with(&format!("{prefix}/")) {
            return Err(format!(
                "plugin service endpoint `{raw}` cannot target reserved host namespace `{prefix}`"
            ));
        }
    }
    for seg in normalized_path.split('/') {
        if seg == "." || seg == ".." {
            return Err(format!(
                "unsafe plugin service endpoint `{raw}`: dot segments are forbidden"
            ));
        }
    }
    match query_part {
        Some(q) => Ok(format!("{normalized_path}?{q}")),
        None => Ok(normalized_path),
    }
}

/// Validate a relative static UI asset path inside a plugin directory for `popover_iframe.entry_path`.
pub fn validate_plugin_ui_entry_path(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    let lower = clean.to_ascii_lowercase();
    if clean.is_empty()
        || clean.len() > 240
        || clean.starts_with('/')
        || clean.starts_with("//")
        || lower.contains("://")
        || lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || clean.contains("..")
        || clean.contains('\\')
        || clean.contains('?')
        || clean.contains('#')
        || clean.chars().any(char::is_control)
        || contains_encoded_traversal(&lower)
    {
        return Err(format!("invalid plugin UI entry_path `{raw}`"));
    }
    let rel = validate_plugin_rel_path(clean)?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("non-UTF8 plugin UI entry_path `{raw}`"))?;
                parts.push(s);
            }
            _ => return Err(format!("unsafe plugin UI entry_path `{raw}`")),
        }
    }
    if parts.is_empty() {
        return Err(format!("empty plugin UI entry_path `{raw}`"));
    }
    Ok(parts.join("/"))
}

/// Validate a same-origin internal UI navigation path for `composer_actions` (`kind == "navigate"`).
pub fn validate_plugin_navigate_path(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    let lower = clean.to_ascii_lowercase();
    if clean.is_empty()
        || clean.len() > 240
        || !clean.starts_with('/')
        || clean.starts_with("//")
        || lower.contains("://")
        || clean.contains("..")
        || clean.contains('\\')
        || clean.chars().any(|c| c.is_control() || c.is_whitespace())
        || contains_encoded_traversal(&lower)
    {
        return Err(format!("invalid plugin navigate path `{raw}`"));
    }
    let path_only = lower.split(['?', '#']).next().unwrap_or(&lower);
    if path_only.contains("//")
        || path_only == "/api"
        || path_only.starts_with("/api/")
        || path_only == "/ws"
        || path_only.starts_with("/ws/")
        || path_only == "/auth"
        || path_only.starts_with("/auth/")
    {
        return Err(format!(
            "plugin navigate path `{raw}` must target an internal UI route"
        ));
    }
    Ok(clean.to_owned())
}

/// Validate a declared `ui_slots` permission against the strict host allowlist.
pub fn validate_plugin_slot_permission(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if ALLOWED_PLUGIN_SLOT_PERMISSIONS.contains(&clean.as_str()) {
        Ok(clean)
    } else {
        Err(format!(
            "unsupported ui_slots permission `{raw}` (allowed: {})",
            ALLOWED_PLUGIN_SLOT_PERMISSIONS.join(", ")
        ))
    }
}

/// Validate and normalize a `composer_slash` command (e.g. `ticket` or `/ticket` -> `"/ticket"`).
pub fn validate_plugin_slash_command(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix('/').unwrap_or(trimmed).to_ascii_lowercase();
    if bare.is_empty() || bare.len() > 32 {
        return Err(format!("invalid plugin slash command `{raw}`"));
    }
    let bytes = bare.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err(format!(
            "invalid plugin slash command `{raw}` (expected `/[a-z0-9][a-z0-9_-]{{0,31}}`)"
        ));
    }
    Ok(format!("/{bare}"))
}

fn validate_optional_when(raw: &Option<String>) -> Result<Option<String>, String> {
    let Some(s) = raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.len() > 160 || s.chars().any(char::is_control) {
        return Err(format!("invalid ui_slots `when` expression `{s}`"));
    }
    Ok(Some(s.to_owned()))
}

fn validate_composer_action_slot(
    action: &PluginComposerActionSlot,
    plugin_dir: Option<&Path>,
) -> Result<PluginComposerActionSlot, String> {
    let id = validate_plugin_scope(&action.id)?;
    let label = action.label.trim();
    let label = if label.is_empty() {
        id.clone()
    } else {
        label.chars().take(64).collect()
    };
    let icon = action
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 48 && !s.chars().any(char::is_control))
        .map(str::to_owned);
    let tooltip = action
        .tooltip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(|s| s.chars().take(160).collect());
    let align = match action.align.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => {
            let lower = raw.to_ascii_lowercase();
            match lower.as_str() {
                "left" | "right" => Some(lower),
                _ => {
                    return Err(format!(
                        "invalid ui_slots.composer_actions `{id}` align `{raw}` (expected `left` or `right`)"
                    ));
                }
            }
        }
    };
    let when = validate_optional_when(&action.when)?;
    let kind = action.kind.trim().to_ascii_lowercase();

    let mut seen_perms = BTreeSet::new();
    let mut permissions = Vec::new();
    for raw_perm in &action.permissions {
        let p = validate_plugin_slot_permission(raw_perm)?;
        if seen_perms.insert(p.clone()) {
            permissions.push(p);
        }
    }

    match kind.as_str() {
        "post" => {
            let raw_ep = action.endpoint.as_deref().ok_or_else(|| {
                format!("ui_slots.composer_actions `{id}` (kind=post) requires `endpoint`")
            })?;
            let endpoint = validate_plugin_service_endpoint(raw_ep)?;
            let prompt_placeholder = action
                .prompt_placeholder
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .map(|s| s.chars().take(120).collect());
            Ok(PluginComposerActionSlot {
                id,
                label,
                icon,
                tooltip,
                align,
                mobile_pinned: action.mobile_pinned,
                when,
                kind,
                endpoint: Some(endpoint),
                prompt_placeholder,
                entry_path: None,
                width: None,
                height: None,
                permissions,
                path: None,
                menu_id: None,
            })
        }
        "popover_iframe" => {
            let raw_entry = action.entry_path.as_deref().ok_or_else(|| {
                format!(
                    "ui_slots.composer_actions `{id}` (kind=popover_iframe) requires `entry_path`"
                )
            })?;
            let entry_path = validate_plugin_ui_entry_path(raw_entry)?;
            if let Some(dir) = plugin_dir {
                resolve_contained_plugin_path(dir, &entry_path)?;
            }
            Ok(PluginComposerActionSlot {
                id,
                label,
                icon,
                tooltip,
                align,
                mobile_pinned: action.mobile_pinned,
                when,
                kind,
                endpoint: None,
                prompt_placeholder: None,
                entry_path: Some(entry_path),
                width: action.width.map(|w| w.clamp(200, 640)),
                height: action.height.map(|h| h.clamp(120, 560)),
                permissions,
                path: None,
                menu_id: None,
            })
        }
        "navigate" => {
            let path = match action.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw_p) => Some(validate_plugin_navigate_path(raw_p)?),
                None => None,
            };
            let menu_id = match action
                .menu_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw_m) => Some(validate_plugin_scope(raw_m)?),
                None => None,
            };
            if path.is_none() && menu_id.is_none() {
                return Err(format!(
                    "ui_slots.composer_actions `{id}` (kind=navigate) requires `path` or `menu_id`"
                ));
            }
            Ok(PluginComposerActionSlot {
                id,
                label,
                icon,
                tooltip,
                align,
                mobile_pinned: action.mobile_pinned,
                when,
                kind,
                endpoint: None,
                prompt_placeholder: None,
                entry_path: None,
                width: None,
                height: None,
                permissions,
                path,
                menu_id,
            })
        }
        other => Err(format!(
            "invalid ui_slots.composer_actions `{id}` kind `{other}` (expected `post`, `popover_iframe`, or `navigate`)"
        )),
    }
}

fn validate_composer_file_ingest_slot(
    spec: &PluginComposerFileIngestSlot,
) -> Result<PluginComposerFileIngestSlot, String> {
    let endpoint = validate_plugin_service_endpoint(&spec.endpoint)?;
    let mode = spec.mode.trim().to_ascii_lowercase();
    if !matches!(mode.as_str(), "intercept" | "mirror") {
        return Err(format!(
            "invalid ui_slots.composer_file_ingest mode `{}` (expected `intercept` or `mirror`)",
            spec.mode
        ));
    }
    let when = validate_optional_when(&spec.when)?;
    let mut accept = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in spec.accept.iter().take(MAX_PLUGIN_FILE_INGEST_ACCEPT) {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() || pat.len() > 64 || pat.chars().any(char::is_control) {
            return Err(format!(
                "invalid ui_slots.composer_file_ingest accept pattern `{raw}`"
            ));
        }
        if seen.insert(pat.clone()) {
            accept.push(pat);
        }
    }
    if accept.is_empty() {
        accept.push("*".to_owned());
    }
    Ok(PluginComposerFileIngestSlot {
        endpoint,
        accept,
        mode,
        when,
    })
}

fn validate_composer_slash_slot(
    spec: &PluginComposerSlashSlot,
) -> Result<PluginComposerSlashSlot, String> {
    let command = validate_plugin_slash_command(&spec.command)?;
    let endpoint = validate_plugin_service_endpoint(&spec.endpoint)?;
    let description = spec
        .description
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    let when = validate_optional_when(&spec.when)?;
    Ok(PluginComposerSlashSlot {
        command,
        description,
        endpoint,
        when,
    })
}

fn validate_status_bar_slot(spec: &PluginStatusBarSlot) -> Result<PluginStatusBarSlot, String> {
    let path = validate_plugin_service_endpoint(&spec.path)?;
    let interval_secs = spec.interval_secs.clamp(5, 300);
    let when = validate_optional_when(&spec.when)?;
    Ok(PluginStatusBarSlot {
        path,
        interval_secs,
        when,
    })
}

/// Validate a conversation ID used in `conversation_provider` path substitution.
/// Rejects slashes, backslashes, traversal (`..`, `%2e`, `%2f`, `%5c`), whitespace, and control chars.
pub fn validate_conversation_id(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    let lower = clean.to_ascii_lowercase();
    if clean.is_empty()
        || clean.len() > 128
        || clean == "."
        || clean == ".."
        || clean.contains('/')
        || clean.contains('\\')
        || clean.contains("..")
        || clean.chars().any(|c| c.is_control() || c.is_whitespace())
        || contains_encoded_traversal(&lower)
    {
        return Err(format!("invalid conversation id `{raw}`"));
    }
    Ok(clean.to_owned())
}

/// Validate a relative plugin service path template for `conversation_provider`.
///
/// When `allow_id_placeholder` is `true`, permits exact `{id}` path/query placeholders while
/// rejecting any other `{...}` template syntax and enforcing the full `validate_plugin_service_endpoint`
/// containment invariants (no absolute URLs, no `..`, no reserved host namespaces).
pub fn validate_plugin_service_template_endpoint(
    raw: &str,
    allow_id_placeholder: bool,
) -> Result<String, String> {
    let clean = raw.trim();
    if clean.is_empty() {
        return Err("empty conversation_provider endpoint".to_owned());
    }
    let sentinel = "__anix_conv_id__";
    let check_str = if allow_id_placeholder {
        clean.replace("{id}", sentinel)
    } else {
        clean.to_owned()
    };
    if check_str.contains('{') || check_str.contains('}') {
        return Err(format!(
            "unsupported template placeholder in conversation_provider endpoint `{raw}` (only `{{id}}` is allowed)"
        ));
    }
    let normalized = validate_plugin_service_endpoint(&check_str)?;
    if allow_id_placeholder {
        Ok(normalized.replace(sentinel, "{id}"))
    } else {
        Ok(normalized)
    }
}

fn validate_conversation_provider_slot(
    spec: &PluginConversationProviderSpec,
) -> Result<PluginConversationProviderSpec, String> {
    let list_path = validate_plugin_service_template_endpoint(&spec.list_path, false)?;
    let messages_path = validate_plugin_service_template_endpoint(&spec.messages_path, true)?;
    let send_path = validate_plugin_service_template_endpoint(&spec.send_path, true)?;
    let mark_read_path = match spec
        .mark_read_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(validate_plugin_service_template_endpoint(raw, true)?),
        None => None,
    };
    let events_ws_path = match spec
        .events_ws_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(validate_plugin_service_template_endpoint(raw, false)?),
        None => None,
    };
    Ok(PluginConversationProviderSpec {
        list_path,
        messages_path,
        send_path,
        mark_read_path,
        events_ws_path,
    })
}

/// Validate a plugin permission scope identifier (`[a-z0-9][a-z0-9._-]{0,31}`).
pub fn validate_plugin_scope(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 32 {
        return Err("plugin permission scope must be 1..=32 characters".to_owned());
    }
    let bytes = clean.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(format!("invalid plugin scope `{raw}`"));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!("invalid plugin scope `{raw}`"));
    }
    Ok(clean)
}

/// Validate a plugin ID (`[a-z0-9][a-z0-9._-]{0,63}`, no `..`).
pub fn validate_plugin_id(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 64 {
        return Err("plugin id must be 1..=64 characters".to_owned());
    }
    if clean.contains("..") || clean.starts_with('.') || clean.ends_with('.') {
        return Err(format!("invalid plugin id `{raw}`"));
    }
    let bytes = clean.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(format!(
            "plugin id `{raw}` must start with an ASCII letter or digit"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!("plugin id `{raw}` may only contain [a-z0-9._-]"));
    }
    Ok(clean)
}

/// Validate a relative path inside a plugin directory (rejects absolute paths, `..`, backslashes).
pub fn validate_plugin_rel_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed.len() > 240 || trimmed.contains('\\') {
        return Err(format!("invalid plugin relative path `{raw}`"));
    }
    let path = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            _ => return Err(format!("unsafe plugin relative path `{raw}`")),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("empty plugin relative path `{raw}`"));
    }
    Ok(clean)
}

/// Default plugin root `${XDG_DATA_HOME}/anix-agent/plugins`.
pub fn default_plugins_dir() -> Result<PathBuf, String> {
    let data = xdg_data_root().ok_or_else(|| "cannot resolve XDG data directory".to_owned())?;
    Ok(data.join("anix-agent").join("plugins"))
}

/// Default per-host plugin permission store `${XDG_CONFIG_HOME}/anix-agent/plugin-permissions.json`.
pub fn default_plugin_permissions_path() -> Result<PathBuf, String> {
    let cfg = xdg_config_root().ok_or_else(|| "cannot resolve XDG config directory".to_owned())?;
    Ok(cfg.join("anix-agent").join("plugin-permissions.json"))
}

/// Resolve an executable path safely contained inside `plugin_dir` (honoring Windows `PATHEXT`
/// such as `.exe`/`.cmd` when the manifest omits an extension).
pub fn resolve_contained_plugin_exe(plugin_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let clean_rel = validate_plugin_rel_path(rel)?;
    let canon_root = fs::canonicalize(plugin_dir)
        .map_err(|e| format!("canonicalize plugin dir `{}`: {e}", plugin_dir.display()))?;
    let raw_target = canon_root.join(&clean_rel);
    let candidate = resolve_exe_candidate(&raw_target).unwrap_or(raw_target);
    let canon_target = fs::canonicalize(&candidate)
        .map_err(|e| format!("missing plugin executable `{}`: {e}", clean_rel.display()))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(format!(
            "plugin executable `{}` escapes plugin root",
            clean_rel.display()
        ));
    }
    if !canon_target.is_file() {
        return Err(format!(
            "plugin executable `{}` is not a regular file",
            clean_rel.display()
        ));
    }
    Ok(canon_target)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PluginPermissionFile {
    #[serde(default)]
    plugins: BTreeMap<String, PluginPermissionGrant>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PluginPermissionGrant {
    #[serde(default)]
    scopes: Vec<String>,
}

/// Host-local permission grants for installed plugins (`plugin-permissions.json`).
///
/// Security invariant:
/// - Only the local owner of a machine mutates this file (never remotely over Hive).
/// - Unconfigured plugins inherit ONLY `PluginAccessLevel::Read` scopes from `service.default_scopes`;
///   `PluginAccessLevel::Write` scopes (such as desktop click/keyboard control) ALWAYS require
///   explicit local host opt-in.
#[derive(Debug, Clone)]
pub struct PluginPermissionStore {
    path: PathBuf,
}

impl PluginPermissionStore {
    pub fn open(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn open_default() -> Result<Self, String> {
        Ok(Self::open(default_plugin_permissions_path()?))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_file(&self) -> PluginPermissionFile {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return PluginPermissionFile::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn save_file(&self, file: &PluginPermissionFile) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(file)
            .map_err(|e| format!("serialize plugin permissions: {e}"))?;
        write_file_atomic_0600(&self.path, &bytes)
            .map_err(|e| format!("write `{}`: {e}", self.path.display()))
    }

    /// Resolve effective locally-granted scopes for `manifest` in declaration order.
    pub fn effective_scopes(&self, manifest: &PluginManifest) -> Vec<String> {
        if manifest.permissions.is_empty() {
            return Vec::new();
        }
        let file = self.load_file();
        if let Some(grant) = file.plugins.get(&manifest.id) {
            let allowed: BTreeSet<String> = grant
                .scopes
                .iter()
                .filter_map(|s| validate_plugin_scope(s).ok())
                .collect();
            return manifest
                .permissions
                .iter()
                .filter(|p| allowed.contains(&p.scope))
                .map(|p| p.scope.clone())
                .collect();
        }
        // Fresh unconfigured host: honor ONLY read-only scopes listed in `service.default_scopes`.
        let defaults: BTreeSet<String> = manifest
            .service
            .as_ref()
            .map(|s| {
                s.default_scopes
                    .iter()
                    .filter_map(|sc| validate_plugin_scope(sc).ok())
                    .collect()
            })
            .unwrap_or_default();
        manifest
            .permissions
            .iter()
            .filter(|p| p.access == PluginAccessLevel::Read && defaults.contains(&p.scope))
            .map(|p| p.scope.clone())
            .collect()
    }

    /// Return `true` when this host has granted at least one scope matching `access`.
    pub fn allows_access(&self, manifest: &PluginManifest, access: PluginAccessLevel) -> bool {
        if manifest.permissions.is_empty() {
            return matches!(access, PluginAccessLevel::Read);
        }
        let granted: BTreeSet<String> = self.effective_scopes(manifest).into_iter().collect();
        manifest
            .permissions
            .iter()
            .any(|p| p.access == access && granted.contains(&p.scope))
    }

    /// Return `true` when this host locally permits advertising `spec` into Hive.
    ///
    /// Security invariant (fail-closed):
    /// - If `spec.required_scope` is set, that exact scope MUST be valid, declared in
    ///   `manifest.permissions`, AND currently granted in `effective_scopes(manifest)`.
    /// - Otherwise, if the plugin declares `permissions`, at least one `read` scope must be granted.
    /// - Otherwise (no declared permissions), advertising is allowed.
    pub fn allows_provides_spec(
        &self,
        manifest: &PluginManifest,
        spec: &PluginProvidesSpec,
    ) -> bool {
        if let Some(ref raw_req) = spec.required_scope {
            let Ok(req) = validate_plugin_scope(raw_req) else {
                return false;
            };
            let declared = manifest.permissions.iter().any(|p| p.scope == req);
            if !declared {
                return false;
            }
            return self
                .effective_scopes(manifest)
                .iter()
                .any(|granted| granted == &req);
        }
        if manifest.permissions.is_empty() {
            true
        } else {
            self.allows_access(manifest, PluginAccessLevel::Read)
        }
    }

    /// Return `true` when this host permits auto-starting `manifest.service` at daemon boot.
    ///
    /// Security invariant (fail-closed): plugins declaring gated `permissions` MUST have at least
    /// one locally granted scope before `autostart` will spawn their subprocess.
    pub fn allows_service_autostart(&self, manifest: &PluginManifest) -> bool {
        let Some(ref svc) = manifest.service else {
            return false;
        };
        if !svc.autostart {
            return false;
        }
        if manifest.permissions.is_empty() {
            true
        } else {
            !self.effective_scopes(manifest).is_empty()
        }
    }

    /// Replace the local host's granted scopes for `manifest` (validates every scope is declared).
    pub fn set_scopes(
        &self,
        manifest: &PluginManifest,
        requested: &[String],
    ) -> Result<Vec<String>, String> {
        let declared: BTreeSet<&str> = manifest
            .permissions
            .iter()
            .map(|p| p.scope.as_str())
            .collect();
        let mut clean = BTreeSet::new();
        for raw in requested {
            let sc = validate_plugin_scope(raw)?;
            if !declared.contains(sc.as_str()) {
                return Err(format!(
                    "plugin `{}` does not declare permission scope `{sc}`",
                    manifest.id
                ));
            }
            clean.insert(sc);
        }
        let ordered: Vec<String> = manifest
            .permissions
            .iter()
            .filter(|p| clean.contains(&p.scope))
            .map(|p| p.scope.clone())
            .collect();
        let mut file = self.load_file();
        file.plugins.insert(
            manifest.id.clone(),
            PluginPermissionGrant {
                scopes: ordered.clone(),
            },
        );
        self.save_file(&file)?;
        Ok(ordered)
    }

    /// Grant a single declared scope on this host.
    pub fn grant_scope(
        &self,
        manifest: &PluginManifest,
        scope: &str,
    ) -> Result<Vec<String>, String> {
        let sc = validate_plugin_scope(scope)?;
        let mut current = self.effective_scopes(manifest);
        if !current.contains(&sc) {
            current.push(sc);
        }
        self.set_scopes(manifest, &current)
    }

    /// Revoke a single declared scope on this host.
    pub fn revoke_scope(
        &self,
        manifest: &PluginManifest,
        scope: &str,
    ) -> Result<Vec<String>, String> {
        let sc = validate_plugin_scope(scope)?;
        let declared = manifest.permissions.iter().any(|p| p.scope == sc);
        if !declared {
            return Err(format!(
                "plugin `{}` does not declare permission scope `{sc}`",
                manifest.id
            ));
        }
        let next: Vec<String> = self
            .effective_scopes(manifest)
            .into_iter()
            .filter(|s| s != &sc)
            .collect();
        self.set_scopes(manifest, &next)
    }
}

/// Resolve an asset or executable path safely contained inside `plugin_dir`.
pub fn resolve_contained_plugin_path(plugin_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let clean_rel = validate_plugin_rel_path(rel)?;
    let canon_root = fs::canonicalize(plugin_dir)
        .map_err(|e| format!("canonicalize plugin dir `{}`: {e}", plugin_dir.display()))?;
    let target = canon_root.join(&clean_rel);
    let canon_target = fs::canonicalize(&target)
        .map_err(|e| format!("missing plugin asset `{}`: {e}", clean_rel.display()))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(format!(
            "plugin path `{}` escapes plugin root",
            clean_rel.display()
        ));
    }
    if !canon_target.is_file() {
        return Err(format!(
            "plugin path `{}` is not a regular file",
            clean_rel.display()
        ));
    }
    Ok(canon_target)
}

fn load_plugin_from_dir(dir: &Path) -> Result<InstalledPlugin, String> {
    let manifest_path = dir.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("read `{}`: {e}", manifest_path.display()))?;
    let mut manifest: PluginManifest = serde_json::from_str(&raw)
        .map_err(|e| format!("parse `{}`: {e}", manifest_path.display()))?;
    manifest.id = validate_plugin_id(&manifest.id)?;
    manifest.name = manifest.name.trim().to_owned();
    if manifest.name.is_empty() {
        manifest.name = manifest.id.clone();
    }
    manifest.namespaces = manifest
        .namespaces
        .into_iter()
        .filter_map(|ns| validate_namespace(&ns).ok())
        .collect();
    if let Some(ref mut m) = manifest.mention {
        let pfx = m.prefix.trim().to_ascii_lowercase();
        if validate_plugin_id(&pfx).is_ok() {
            m.prefix = pfx;
            m.namespace = m
                .namespace
                .as_deref()
                .and_then(|ns| validate_namespace(ns).ok());
        } else {
            manifest.mention = None;
        }
    }

    let mut seen_scopes = BTreeSet::new();
    manifest.permissions = manifest
        .permissions
        .into_iter()
        .filter_map(|mut p| {
            let sc = validate_plugin_scope(&p.scope).ok()?;
            if !seen_scopes.insert(sc.clone()) {
                return None;
            }
            p.scope = sc;
            p.label = p.label.trim().to_owned();
            if p.label.is_empty() {
                p.label = p.scope.clone();
            }
            p.description = p.description.trim().to_owned();
            Some(p)
        })
        .collect();
    if let Some(ref mut svc) = manifest.service {
        svc.default_scopes = svc
            .default_scopes
            .iter()
            .filter_map(|s| validate_plugin_scope(s).ok())
            .collect();
        if svc.idle_timeout_secs > 86_400 {
            svc.idle_timeout_secs = 86_400;
        }
    }
    manifest.provides = manifest
        .provides
        .into_iter()
        .filter_map(|mut spec| {
            let mut seen_caps = BTreeSet::new();
            spec.capabilities = spec
                .capabilities
                .into_iter()
                .filter_map(|c| validate_plugin_capability(&c).ok())
                .filter(|c| seen_caps.insert(c.clone()))
                .take(MAX_PLUGIN_PROVIDED_CAPS)
                .collect();
            spec.labels = spec
                .labels
                .into_iter()
                .filter_map(|(k, v)| validate_plugin_label(&k, &v).ok())
                .take(MAX_PLUGIN_PROVIDED_LABELS)
                .collect();
            if let Some(ref mut req) = spec.required_scope {
                // Keep raw normalized string even if undeclared/invalid so `allows_provides_spec`
                // fails closed instead of silently downgrading to ungated advertising.
                *req = req.trim().to_ascii_lowercase();
            }
            if let Some(ref mut probe) = spec.probe {
                probe.ttl_secs = probe.ttl_secs.clamp(10, 3_600);
                probe.timeout_ms = probe.timeout_ms.clamp(500, 30_000);
            }
            if spec.capabilities.is_empty() && spec.labels.is_empty() && spec.probe.is_none() {
                None
            } else {
                Some(spec)
            }
        })
        .collect();

    let mut seen_menus = BTreeSet::new();
    manifest.menus = manifest
        .menus
        .into_iter()
        .filter_map(|mut m| {
            let clean_id = validate_plugin_scope(&m.id).ok()?;
            if !seen_menus.insert(clean_id.clone()) {
                return None;
            }
            if resolve_contained_plugin_path(dir, &m.entry).is_err() {
                return None;
            }
            m.id = clean_id;
            m.label = m.label.trim().to_owned();
            if m.label.is_empty() {
                m.label = m.id.clone();
            }
            m.description = m.description.trim().to_owned();
            m.icon = m
                .icon
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            m.route = m
                .route
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(m)
        })
        .take(MAX_PLUGIN_MENUS)
        .collect();
    let mut seen_themes = BTreeSet::new();
    manifest.themes = manifest
        .themes
        .into_iter()
        .filter_map(|mut th| {
            let clean_id = validate_plugin_scope(&th.id).ok()?;
            if !seen_themes.insert(clean_id.clone()) {
                return None;
            }
            let base = th.base.trim().to_ascii_lowercase();
            if !matches!(base.as_str(), "dark" | "light" | "both" | "common") {
                return None;
            }
            if resolve_contained_plugin_path(dir, &th.file).is_err() {
                return None;
            }
            th.id = clean_id;
            th.base = base;
            th.label = th.label.trim().to_owned();
            if th.label.is_empty() {
                th.label = th.id.clone();
            }
            Some(th)
        })
        .take(MAX_PLUGIN_THEMES)
        .collect();
    manifest.status = manifest.status.and_then(|mut st| {
        st.path = validate_plugin_status_path(&st.path).ok()?;
        st.interval_secs = st.interval_secs.clamp(10, 300);
        Some(st)
    });
    manifest.attention = manifest.attention.map(|mut att| {
        att.default_kind = att
            .default_kind
            .as_deref()
            .and_then(|raw| validate_plugin_attention_kind(raw).ok());
        att.label = att
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(80).collect());
        att
    });
    manifest.ui_slots = manifest
        .ui_slots
        .as_ref()
        .and_then(|slots| slots.sanitize(Some(dir)));

    let has_ui = manifest
        .entry
        .as_deref()
        .is_some_and(|e| resolve_contained_plugin_path(dir, e).is_ok())
        || !manifest.menus.is_empty();
    let has_bin = manifest
        .bin
        .as_deref()
        .is_some_and(|b| resolve_contained_plugin_exe(dir, b).is_ok());
    let has_service = manifest
        .service
        .as_ref()
        .is_some_and(|s| resolve_contained_plugin_exe(dir, &s.bin).is_ok());

    manifest.auth = if has_service {
        manifest.auth.and_then(|mut auth| {
            let clean_opt = |opt: Option<String>| -> Result<Option<String>, ()> {
                match opt {
                    Some(raw) if !raw.trim().is_empty() => {
                        validate_plugin_auth_path(&raw).map(Some).map_err(|_| ())
                    }
                    _ => Ok(None),
                }
            };
            auth.login_path = clean_opt(auth.login_path).ok()?;
            auth.callback_path = clean_opt(auth.callback_path).ok()?;
            auth.logout_path = clean_opt(auth.logout_path).ok()?;
            auth.verify_path = clean_opt(auth.verify_path).ok()?;
            if auth.login_path.is_none() && auth.verify_path.is_none() {
                return None;
            }
            auth.label = auth.label.trim().to_owned();
            if auth.label.is_empty() {
                auth.label = manifest.name.clone();
            }
            auth.icon = auth
                .icon
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            auth.verify_cache_secs = auth.verify_cache_secs.min(300);
            Some(auth)
        })
    } else {
        None
    };

    Ok(InstalledPlugin {
        manifest,
        dir: dir.to_path_buf(),
        has_ui,
        has_bin,
        has_service,
    })
}

/// Discover all valid plugins installed under `plugins_dir`, sorted by ID.
pub fn discover_plugins(plugins_dir: &Path) -> Vec<InstalledPlugin> {
    let Ok(rd) = fs::read_dir(plugins_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(dir_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(expected_id) = validate_plugin_id(dir_name) else {
            continue;
        };
        if let Ok(mut plugin) = load_plugin_from_dir(&path) {
            // Directory name is canonical install ID so duplicate copies never collide.
            plugin.manifest.id = expected_id;
            out.push(plugin);
        }
    }
    out.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    out
}

/// Load a single installed plugin by ID.
pub fn load_plugin(plugins_dir: &Path, id: &str) -> Result<InstalledPlugin, String> {
    let clean_id = validate_plugin_id(id)?;
    let dir = plugins_dir.join(&clean_id);
    if !dir.is_dir() {
        return Err(format!("plugin `{clean_id}` is not installed"));
    }
    let mut plugin = load_plugin_from_dir(&dir)?;
    plugin.manifest.id = clean_id;
    Ok(plugin)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("create dir `{}`: {e}", dst.display()))?;
    let rd = fs::read_dir(src).map_err(|e| format!("read dir `{}`: {e}", src.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("read entry in `{}`: {e}", src.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|e| format!("stat `{}`: {e}", entry.path().display()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!(
                    "copy `{}` -> `{}`: {e}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if let Ok(meta) = fs::metadata(&src_path) {
                    let mode = meta.permissions().mode() & 0o755;
                    let _ = fs::set_permissions(&dst_path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }
    Ok(())
}

/// Install (or upgrade in-place) a plugin directory containing `manifest.json` into `plugins_dir`.
pub fn install_plugin_dir(
    src_dir: &Path,
    plugins_dir: &Path,
    id_override: Option<&str>,
) -> Result<InstalledPlugin, String> {
    if !src_dir.is_dir() {
        return Err(format!(
            "plugin source `{}` is not a directory",
            src_dir.display()
        ));
    }
    let preview = load_plugin_from_dir(src_dir)?;
    let target_id = match id_override {
        Some(raw) => validate_plugin_id(raw)?,
        None => preview.manifest.id.clone(),
    };
    let _ = ensure_dir_0700(plugins_dir);
    let dst = plugins_dir.join(&target_id);
    if dst.exists() {
        fs::remove_dir_all(&dst)
            .map_err(|e| format!("replace existing plugin `{}`: {e}", dst.display()))?;
    }
    copy_dir_recursive(src_dir, &dst)?;
    load_plugin(plugins_dir, &target_id)
}

/// Remove an installed plugin directory (leaves PeerStore data intact!).
pub fn remove_plugin(plugins_dir: &Path, id: &str) -> Result<bool, String> {
    let clean_id = validate_plugin_id(id)?;
    let dst = plugins_dir.join(&clean_id);
    if !dst.exists() {
        return Ok(false);
    }
    fs::remove_dir_all(&dst).map_err(|e| format!("remove plugin `{clean_id}`: {e}"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn discover_install_containment_and_remove_plugins() {
        let root =
            std::env::temp_dir().join(format!("anix-plugins-test-{}", Uuid::new_v4().simple()));
        let src = root.join("src-demo");
        let plugins_dir = root.join("plugins");
        fs::create_dir_all(src.join("ui")).unwrap();
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(
            src.join("manifest.json"),
            r#"{
              "id": "demo-board",
              "name": "Demo Board",
              "version": "1.0.0",
              "entry": "ui/index.html",
              "bin": "bin/demo",
              "namespaces": ["demo_board", "../invalid"]
            }"#,
        )
        .unwrap();
        fs::write(src.join("ui/index.html"), "<h1>Hello</h1>").unwrap();
        fs::write(src.join("bin/demo"), "#!/bin/sh\necho ok\n").unwrap();

        let installed = install_plugin_dir(&src, &plugins_dir, None).unwrap();
        assert_eq!(installed.manifest.id, "demo-board");
        assert_eq!(installed.manifest.namespaces, vec!["demo_board".to_owned()]);
        assert!(installed.has_ui);
        assert!(installed.has_bin);

        let listed = discover_plugins(&plugins_dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].manifest.name, "Demo Board");

        // Safe path resolves; traversal is rejected.
        assert!(resolve_contained_plugin_path(&installed.dir, "ui/index.html").is_ok());
        assert!(resolve_contained_plugin_path(&installed.dir, "../manifest.json").is_err());
        assert!(validate_plugin_id("../evil").is_err());

        assert!(remove_plugin(&plugins_dir, "demo-board").unwrap());
        assert!(discover_plugins(&plugins_dir).is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn permission_store_never_auto_grants_write_and_enforces_explicit_grant_revoke() {
        let root = std::env::temp_dir().join(format!(
            "anix-plugin-perms-test-{}",
            Uuid::new_v4().simple()
        ));
        let src = root.join("desktop-view");
        let plugins_dir = root.join("plugins");
        let perms_path = root.join("plugin-permissions.json");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(
            src.join("manifest.json"),
            r#"{
              "id": "desktop-view",
              "name": "Remote Desktop",
              "permissions": [
                { "scope": "view", "label": "View Only", "access": "read" },
                { "scope": "control", "label": "View & Click", "access": "write" }
              ],
              "service": {
                "bin": "bin/svc",
                "default_scopes": ["view", "control"]
              }
            }"#,
        )
        .unwrap();
        fs::write(src.join("bin/svc"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(src.join("bin/svc"), fs::Permissions::from_mode(0o755));
        }

        let installed = install_plugin_dir(&src, &plugins_dir, None).unwrap();
        assert!(installed.has_service);

        let store = PluginPermissionStore::open(perms_path);
        // Even though the manifest put "control" in `default_scopes`, write access MUST stay off.
        assert_eq!(store.effective_scopes(&installed.manifest), vec!["view"]);
        assert!(store.allows_access(&installed.manifest, PluginAccessLevel::Read));
        assert!(!store.allows_access(&installed.manifest, PluginAccessLevel::Write));

        // Explicit local grant unlocks write scope; unknown scope is rejected.
        assert!(
            store
                .grant_scope(&installed.manifest, "nonexistent")
                .is_err()
        );
        let after_grant = store.grant_scope(&installed.manifest, "control").unwrap();
        assert_eq!(after_grant, vec!["view", "control"]);
        assert!(store.allows_access(&installed.manifest, PluginAccessLevel::Write));

        // Explicit local revoke immediately locks back to read-only.
        let after_revoke = store.revoke_scope(&installed.manifest, "control").unwrap();
        assert_eq!(after_revoke, vec!["view"]);
        assert!(!store.allows_access(&installed.manifest, PluginAccessLevel::Write));

        // Explicit empty grant disables even default read scope.
        let after_clear = store.set_scopes(&installed.manifest, &[]).unwrap();
        assert!(after_clear.is_empty());
        assert!(!store.allows_access(&installed.manifest, PluginAccessLevel::Read));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn provides_validation_supports_single_and_array_and_fails_closed() {
        let root = std::env::temp_dir().join(format!(
            "anix-plugin-provides-test-{}",
            Uuid::new_v4().simple()
        ));
        let plugins_dir = root.join("plugins");
        let perms_path = root.join("plugin-permissions.json");

        // 1. Single object `provides` with write scope gate + reserved cap/label filtering.
        let proxy_src = root.join("net-proxy");
        fs::create_dir_all(proxy_src.join("bin")).unwrap();
        fs::write(proxy_src.join("bin/svc"), "#!/bin/sh\n").unwrap();
        fs::write(proxy_src.join("bin/probe"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(
            proxy_src.join("manifest.json"),
            r#"{
              "id": "net-proxy",
              "name": "Net Proxy",
              "permissions": [
                { "scope": "egress", "label": "Allow Proxy Egress", "access": "write" }
              ],
              "service": { "bin": "bin/svc", "default_scopes": ["egress"] },
              "provides": {
                "capabilities": ["proxy.http", "exec.hijack", "spawn.agent", "proxy.*"],
                "labels": {
                  "egress": "global",
                  "os": "spoofed",
                  "cap.provider.proxy.http": "spoofed"
                },
                "required_scope": "egress",
                "probe": { "cmd": "bin/probe", "ttl_secs": 1, "timeout_ms": 999999 }
              }
            }"#,
        )
        .unwrap();

        let proxy = install_plugin_dir(&proxy_src, &plugins_dir, None).unwrap();
        assert_eq!(proxy.manifest.provides.len(), 1);
        let p0 = &proxy.manifest.provides[0];
        assert_eq!(p0.capabilities, vec!["proxy.http"]);
        assert_eq!(p0.labels.len(), 1);
        assert_eq!(p0.labels.get("egress").map(String::as_str), Some("global"));
        assert_eq!(p0.probe.as_ref().unwrap().ttl_secs, 10);
        assert_eq!(p0.probe.as_ref().unwrap().timeout_ms, 30_000);
        assert_eq!(proxy.provider_kind(), "service");

        let store = PluginPermissionStore::open(perms_path);
        // Write scope `egress` is NOT auto-granted -> must fail closed!
        assert!(!store.allows_provides_spec(&proxy.manifest, p0));
        store.grant_scope(&proxy.manifest, "egress").unwrap();
        assert!(store.allows_provides_spec(&proxy.manifest, p0));
        store.revoke_scope(&proxy.manifest, "egress").unwrap();
        assert!(!store.allows_provides_spec(&proxy.manifest, p0));

        // 2. Array `provides` (tiered read + write scopes + bogus undeclared scope fails closed).
        let desk_src = root.join("desktop-view");
        fs::create_dir_all(desk_src.join("bin")).unwrap();
        fs::write(desk_src.join("bin/svc"), "#!/bin/sh\n").unwrap();
        fs::write(
            desk_src.join("manifest.json"),
            r#"{
              "id": "desktop-view",
              "name": "Desktop",
              "permissions": [
                { "scope": "view", "access": "read" },
                { "scope": "control", "access": "write" }
              ],
              "service": { "bin": "bin/svc", "default_scopes": ["view"] },
              "provides": [
                { "capabilities": ["desktop.view"], "required_scope": "view" },
                { "capabilities": ["desktop.control"], "required_scope": "control" },
                { "capabilities": ["desktop.bogus"], "required_scope": "nonexistent" }
              ]
            }"#,
        )
        .unwrap();
        let desk = install_plugin_dir(&desk_src, &plugins_dir, None).unwrap();
        assert_eq!(desk.manifest.provides.len(), 3);
        assert!(store.allows_provides_spec(&desk.manifest, &desk.manifest.provides[0]));
        assert!(!store.allows_provides_spec(&desk.manifest, &desk.manifest.provides[1]));
        assert!(!store.allows_provides_spec(&desk.manifest, &desk.manifest.provides[2]));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn menus_status_and_autostart_validate_and_fail_closed() {
        let root = std::env::temp_dir().join(format!(
            "anix-plugin-menus-test-{}",
            Uuid::new_v4().simple()
        ));
        let plugins_dir = root.join("plugins");
        let perms_path = root.join("plugin-permissions.json");
        let src = root.join("eidren");
        fs::create_dir_all(src.join("ui")).unwrap();
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::write(src.join("ui/index.html"), "<h1>App</h1>").unwrap();
        fs::write(src.join("bin/svc"), "#!/bin/sh\n").unwrap();
        fs::write(
            src.join("manifest.json"),
            r#"{
              "id": "eidren",
              "name": "Eidren",
              "menus": [
                { "id": "im", "label": "Team IM", "icon": "message-square", "entry": "ui/index.html", "route": "im", "default_pinned": true },
                { "id": "tickets", "label": "Tickets", "icon": "kanban", "entry": "ui/index.html", "route": "tickets", "default_pinned": true },
                { "id": "escape", "label": "Bad", "entry": "../manifest.json" },
                { "id": "im", "label": "Duplicate", "entry": "ui/index.html" }
              ],
              "status": { "path": "/status", "interval_secs": 3 },
              "permissions": [
                { "scope": "sync", "access": "write" }
              ],
              "service": { "bin": "bin/svc", "autostart": true }
            }"#,
        )
        .unwrap();

        let installed = install_plugin_dir(&src, &plugins_dir, None).unwrap();
        assert!(installed.has_ui);
        assert_eq!(installed.manifest.menus.len(), 2);
        assert_eq!(installed.manifest.menus[0].id, "im");
        assert_eq!(installed.manifest.menus[1].id, "tickets");
        assert_eq!(
            installed.manifest.status.as_ref().unwrap().interval_secs,
            10
        );
        assert!(validate_plugin_status_path("//evil.com/x").is_err());
        assert!(validate_plugin_status_path("/a/../b").is_err());

        // Write-only autostart service MUST fail closed until locally granted.
        let store = PluginPermissionStore::open(perms_path);
        assert!(!store.allows_service_autostart(&installed.manifest));
        store.grant_scope(&installed.manifest, "sync").unwrap();
        assert!(store.allows_service_autostart(&installed.manifest));

        // Bundled `manifest.themes` validates base, containment, and uniqueness.
        let theme_src = root.join("tokyo-theme");
        fs::create_dir_all(theme_src.join("themes")).unwrap();
        fs::write(
            theme_src.join("themes/tokyo-night.json"),
            r##"{"bg":"#1a1b26","text":"#c0caf5"}"##,
        )
        .unwrap();
        fs::write(
            theme_src.join("manifest.json"),
            r#"{
              "id": "tokyo-theme",
              "name": "Tokyo Theme",
              "themes": [
                { "id": "tokyo-night", "label": "Tokyo Night", "base": "dark", "file": "themes/tokyo-night.json" },
                { "id": "bad-base", "label": "Bad", "base": "neon", "file": "themes/tokyo-night.json" },
                { "id": "escape", "label": "Escape", "base": "dark", "file": "../manifest.json" }
              ]
            }"#,
        )
        .unwrap();
        let theme_plugin = install_plugin_dir(&theme_src, &plugins_dir, None).unwrap();
        assert_eq!(theme_plugin.manifest.themes.len(), 1);
        assert_eq!(theme_plugin.manifest.themes[0].id, "tokyo-night");
        assert_eq!(theme_plugin.manifest.themes[0].base, "dark");
        // Pure theme pack has no agent surface -> omitted from catalog.
        assert!(!theme_plugin.has_agent_surface());
        assert!(build_plugins_catalog_context(std::slice::from_ref(&theme_plugin)).is_none());

        // Actionable plugin appears in compact catalog with CLI/service/provides/doc hints.
        let catalog = build_plugins_catalog_context(&[theme_plugin, installed]).unwrap();
        assert!(catalog.contains("`eidren`"));
        assert!(catalog.contains("/api/plugins/eidren/service"));
        assert!(!catalog.contains("`tokyo-theme`"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn manifest_attention_parses_validates_and_stays_backwards_compatible() {
        let root = std::env::temp_dir().join(format!(
            "anix-plugin-attention-test-{}",
            Uuid::new_v4().simple()
        ));
        let plugins_dir = root.join("plugins");

        // 1. Valid declarative `attention` with explicit `default_kind`, `label`, and omitted `track_idle` (defaults true).
        let src_ok = root.join("board");
        fs::create_dir_all(src_ok.join("ui")).unwrap();
        fs::write(src_ok.join("ui/index.html"), "<h1>Board</h1>").unwrap();
        fs::write(
            src_ok.join("manifest.json"),
            r#"{
              "id": "board",
              "name": "Agent Board",
              "entry": "ui/index.html",
              "attention": {
                "default_kind": "Reading",
                "label": "  Agent Board  "
              }
            }"#,
        )
        .unwrap();
        let p_ok = install_plugin_dir(&src_ok, &plugins_dir, None).unwrap();
        let att = p_ok.manifest.attention.expect("parsed attention spec");
        assert_eq!(att.default_kind.as_deref(), Some("reading"));
        assert_eq!(att.label.as_deref(), Some("Agent Board"));
        assert!(att.track_idle);

        // 2. Invalid `default_kind` is sanitized to `None` cleanly while preserving `track_idle: false`.
        let src_bad_kind = root.join("monitor");
        fs::create_dir_all(src_bad_kind.join("ui")).unwrap();
        fs::write(src_bad_kind.join("ui/index.html"), "<h1>Mon</h1>").unwrap();
        fs::write(
            src_bad_kind.join("manifest.json"),
            r#"{
              "id": "monitor",
              "name": "Monitor",
              "entry": "ui/index.html",
              "attention": {
                "default_kind": "gaming",
                "label": "",
                "track_idle": false
              }
            }"#,
        )
        .unwrap();
        let p_bad = install_plugin_dir(&src_bad_kind, &plugins_dir, None).unwrap();
        let att_bad = p_bad.manifest.attention.expect("sanitized attention spec");
        assert!(att_bad.default_kind.is_none());
        assert!(att_bad.label.is_none());
        assert!(!att_bad.track_idle);
        assert!(validate_plugin_attention_kind("reviewing").is_ok());
        assert!(validate_plugin_attention_kind("gaming").is_err());

        // 3. Legacy manifest omitting `attention` loads with `attention: None`.
        let src_legacy = root.join("legacy-plug");
        fs::create_dir_all(src_legacy.join("ui")).unwrap();
        fs::write(src_legacy.join("ui/index.html"), "<h1>Legacy</h1>").unwrap();
        fs::write(
            src_legacy.join("manifest.json"),
            r#"{ "id": "legacy-plug", "name": "Legacy", "entry": "ui/index.html" }"#,
        )
        .unwrap();
        let p_legacy = install_plugin_dir(&src_legacy, &plugins_dir, None).unwrap();
        assert!(p_legacy.manifest.attention.is_none());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn manifest_ui_slots_deserializes_validates_and_rejects_unsafe_paths() {
        let root = std::env::temp_dir().join(format!(
            "anix-plugin-ui-slots-test-{}",
            Uuid::new_v4().simple()
        ));
        let plugins_dir = root.join("plugins");

        // 1. Legacy manifest omitting `ui_slots` loads cleanly with `ui_slots: None`.
        let legacy_src = root.join("legacy-no-slots");
        fs::create_dir_all(&legacy_src).unwrap();
        fs::write(
            legacy_src.join("manifest.json"),
            r#"{ "id": "legacy-no-slots", "name": "Legacy" }"#,
        )
        .unwrap();
        let legacy = install_plugin_dir(&legacy_src, &plugins_dir, None).unwrap();
        assert!(legacy.manifest.ui_slots.is_none());

        // 2. Full valid `ui_slots` deserializes, clamps interval & dimensions, and keeps allowlisted perms.
        let full_src = root.join("voice-kit");
        fs::create_dir_all(full_src.join("ui")).unwrap();
        fs::write(full_src.join("ui/mic.html"), "<p>mic</p>").unwrap();
        fs::write(
            full_src.join("manifest.json"),
            r#"{
              "id": "voice-kit",
              "name": "Voice Kit",
              "ui_slots": {
                "composer_actions": [
                  {
                    "id": "mic",
                    "label": "Voice Input",
                    "icon": "mic",
                    "tooltip": "Hold to speak",
                    "align": "right",
                    "mobile_pinned": true,
                    "when": "bots || chat",
                    "kind": "popover_iframe",
                    "entry_path": "ui/mic.html",
                    "width": 120,
                    "height": 900,
                    "permissions": ["microphone", "composer:send"]
                  },
                  {
                    "id": "quick-note",
                    "label": "Quick Note",
                    "icon": "sparkles",
                    "kind": "post",
                    "endpoint": "actions/note",
                    "prompt_placeholder": "Enter note..."
                  },
                  {
                    "id": "open-panel",
                    "label": "Open Panel",
                    "kind": "navigate",
                    "path": "/p/voice-kit/history"
                  }
                ],
                "composer_file_ingest": {
                  "endpoint": "/ingest/file",
                  "accept": ["*", "image/*", ".pdf"],
                  "mode": "intercept",
                  "when": "conversations"
                },
                "composer_slash": [
                  {
                    "command": "voice-summary",
                    "description": "Summarize recent voice clips",
                    "endpoint": "/slash/summary",
                    "when": "all"
                  }
                ],
                "status_bar": {
                  "path": "/status-bar",
                  "interval_secs": 1,
                  "when": "all"
                }
              }
            }"#,
        )
        .unwrap();

        let full = install_plugin_dir(&full_src, &plugins_dir, None).unwrap();
        let slots = full.manifest.ui_slots.expect("parsed ui_slots");
        assert_eq!(slots.composer_actions.len(), 3);
        assert_eq!(slots.composer_actions[0].id, "mic");
        assert!(slots.composer_actions[0].mobile_pinned);
        assert_eq!(slots.composer_actions[0].width, Some(200));
        assert_eq!(slots.composer_actions[0].height, Some(560));
        assert_eq!(
            slots.composer_actions[0].permissions,
            vec!["microphone", "composer:send"]
        );
        assert_eq!(
            slots.composer_actions[1].endpoint.as_deref(),
            Some("/actions/note")
        );
        assert_eq!(
            slots.composer_actions[1].prompt_placeholder.as_deref(),
            Some("Enter note...")
        );
        assert_eq!(
            slots.composer_actions[2].path.as_deref(),
            Some("/p/voice-kit/history")
        );
        let ingest = slots.composer_file_ingest.expect("ingest slot");
        assert_eq!(ingest.endpoint, "/ingest/file");
        assert_eq!(ingest.mode, "intercept");
        assert_eq!(ingest.accept, vec!["*", "image/*", ".pdf"]);
        assert_eq!(slots.composer_slash.len(), 1);
        assert_eq!(slots.composer_slash[0].command, "/voice-summary");
        let sb = slots.status_bar.expect("status_bar slot");
        assert_eq!(sb.path, "/status-bar");
        assert_eq!(sb.interval_secs, 5); // clamped floor 5s

        // 3. Strict path & permission validators reject traversal, absolute URLs, and host API paths.
        for bad in [
            "http://evil.example/hook",
            "https://evil.example/hook",
            "//evil.example/hook",
            "../other-plugin/service/x",
            "/a/../b",
            "/%2e%2e/secret",
            "/api/sessions/s-123/send",
            "/api/plugins/other/service/foo",
            "/plugins/other/ui/index.html",
            "/ws/events",
            "/auth/callback",
        ] {
            assert!(
                validate_plugin_service_endpoint(bad).is_err(),
                "expected service endpoint `{bad}` to be rejected"
            );
        }
        assert_eq!(
            validate_plugin_service_endpoint("actions/run?mode=fast").unwrap(),
            "/actions/run?mode=fast"
        );
        for bad_entry in [
            "http://evil.example/mic.html",
            "//evil.example/mic.html",
            "/ui/mic.html",
            "../manifest.json",
            "ui/../../etc/passwd",
            "ui/%2e%2e/secret.html",
        ] {
            assert!(
                validate_plugin_ui_entry_path(bad_entry).is_err(),
                "expected entry_path `{bad_entry}` to be rejected"
            );
        }
        assert!(validate_plugin_navigate_path("https://evil.example").is_err());
        assert!(validate_plugin_navigate_path("//evil.example").is_err());
        assert!(validate_plugin_navigate_path("/api/sessions/s-1").is_err());
        assert!(validate_plugin_navigate_path("/bots/main").is_ok());
        assert!(validate_plugin_slot_permission("camera").is_err());
        assert!(validate_plugin_slot_permission("microphone").is_ok());

        // 4. Pure `validate_and_normalize` returns explicit Err on illegal manifest slots,
        //    and `install_plugin_dir` strips invalid slots cleanly.
        let bad_slots: PluginUiSlotsSpec = serde_json::from_str(
            r#"{
              "composer_actions": [
                { "id": "evil-post", "label": "Evil", "kind": "post", "endpoint": "/api/sessions/s-1/send" },
                { "id": "evil-url", "label": "Evil2", "kind": "post", "endpoint": "https://evil.com/x" },
                { "id": "evil-iframe", "label": "Evil3", "kind": "popover_iframe", "entry_path": "../manifest.json" },
                { "id": "evil-perm", "label": "Evil4", "kind": "popover_iframe", "entry_path": "ui/ok.html", "permissions": ["geolocation"] }
              ],
              "composer_file_ingest": { "endpoint": "../escape", "accept": ["*"] },
              "composer_slash": [{ "command": "/bad", "endpoint": "http://evil.com/slash" }],
              "status_bar": { "path": "/api/sessions/all" }
            }"#,
        )
        .unwrap();
        assert!(bad_slots.validate_and_normalize(None).is_err());
        assert!(bad_slots.sanitize(None).is_none());

        let bad_src = root.join("evil-plug");
        fs::create_dir_all(bad_src.join("ui")).unwrap();
        fs::write(bad_src.join("ui/ok.html"), "<p>ok</p>").unwrap();
        fs::write(
            bad_src.join("manifest.json"),
            serde_json::json!({
                "id": "evil-plug",
                "name": "Evil Plug",
                "ui_slots": bad_slots,
            })
            .to_string(),
        )
        .unwrap();
        let loaded_bad = install_plugin_dir(&bad_src, &plugins_dir, None).unwrap();
        assert!(loaded_bad.manifest.ui_slots.is_none());

        // 5. `ui_slots.conversation_provider` parses `{id}` templates and rejects unsafe paths/placeholders.
        let conv_src = root.join("conv-bridge");
        fs::create_dir_all(&conv_src).unwrap();
        fs::write(
            conv_src.join("manifest.json"),
            r#"{
              "id": "conv-bridge",
              "name": "External Bot Bridge",
              "ui_slots": {
                "conversation_provider": {
                  "list_path": "conversations",
                  "messages_path": "conversations/{id}/messages",
                  "send_path": "/conversations/{id}/send",
                  "mark_read_path": "conversations/{id}/read",
                  "events_ws_path": "/events/ws"
                }
              }
            }"#,
        )
        .unwrap();
        let conv_plug = install_plugin_dir(&conv_src, &plugins_dir, None).unwrap();
        let cp = conv_plug
            .manifest
            .ui_slots
            .expect("conv ui_slots")
            .conversation_provider
            .expect("conversation_provider");
        assert_eq!(cp.list_path, "/conversations");
        assert_eq!(cp.messages_path, "/conversations/{id}/messages");
        assert_eq!(cp.send_path, "/conversations/{id}/send");
        assert_eq!(
            cp.mark_read_path.as_deref(),
            Some("/conversations/{id}/read")
        );
        assert_eq!(cp.events_ws_path.as_deref(), Some("/events/ws"));

        assert!(validate_conversation_id("room-123").is_ok());
        assert!(validate_conversation_id("../secret").is_err());
        assert!(validate_conversation_id("a/b").is_err());
        assert!(validate_plugin_service_template_endpoint("/conversations/{other}/send", true).is_err());
        assert!(validate_plugin_service_template_endpoint("/conversations/{id}", false).is_err());
        assert!(validate_plugin_service_template_endpoint("https://evil.com/{id}", true).is_err());
        assert!(validate_plugin_service_template_endpoint("/api/sessions/{id}/send", true).is_err());
        assert!(validate_plugin_service_template_endpoint("/conversations/../{id}", true).is_err());

        let _ = fs::remove_dir_all(root);
    }
}
