//! Host-local Auth Provider Configuration (`~/.config/anix-agent/auth.toml` + env overrides).
//!
//! Security invariants (fail-closed):
//! - External Auth Plugins (`manifest.auth`) are NEVER active merely by being installed under
//!   `plugins/<id>/`; the local host administrator must explicitly enable each provider here.
//! - Each external provider binds a host-enforced `trust_domain` and `allowed_roles` ceiling
//!   so a compromised plugin or proxy can never mint `LocalOwner` or escalate to `"admin"`
//!   unless explicitly authorized by host configuration.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use workbench_proto::xdg_config_root;

/// Optional environment variable overriding the host auth config file path.
pub const ENV_AUTH_CONFIG: &str = "ANIX_AUTH_CONFIG";
/// Optional environment variable configuring HMAC-SHA256 secret for `signed-proxy` mode.
pub const ENV_PROXY_AUTH_SECRET: &str = "ANIX_PROXY_AUTH_SECRET";
/// Optional file path containing the `signed-proxy` HMAC secret.
pub const ENV_PROXY_AUTH_SECRET_FILE: &str = "ANIX_PROXY_AUTH_SECRET_FILE";
/// Optional trust domain ceiling for `signed-proxy` principals (default `"org:default"`).
pub const ENV_PROXY_AUTH_TRUST_DOMAIN: &str = "ANIX_PROXY_AUTH_TRUST_DOMAIN";
/// Optional comma-separated allowed roles for `signed-proxy` principals (default `"member,admin"`).
pub const ENV_PROXY_AUTH_ALLOWED_ROLES: &str = "ANIX_PROXY_AUTH_ALLOWED_ROLES";
/// When `"1"` or `"true"`, disables built-in `local-pairing` browser pairing.
pub const ENV_AUTH_DISABLE_PAIRING: &str = "ANIX_AUTH_DISABLE_PAIRING";
/// Optional comma-separated list of Auth Plugin IDs to enable with default member-only ceiling.
pub const ENV_AUTH_PLUGINS: &str = "ANIX_AUTH_PLUGINS";

fn default_true() -> bool {
    true
}

fn default_proxy_max_skew_secs() -> u64 {
    60
}

fn default_proxy_trust_domain() -> String {
    "org:default".to_owned()
}

fn default_member_roles() -> Vec<String> {
    vec!["member".to_owned()]
}

fn default_proxy_allowed_roles() -> Vec<String> {
    vec!["member".to_owned(), "admin".to_owned()]
}

/// Configuration for the built-in HMAC-SHA256 `signed-proxy` Auth Provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedProxyAuthConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Inline shared HMAC secret (prefer `secret_file` or `ANIX_PROXY_AUTH_SECRET` in production).
    #[serde(default)]
    pub secret: Option<String>,
    /// Path to a file containing the shared HMAC secret (trimmed).
    #[serde(default)]
    pub secret_file: Option<PathBuf>,
    /// Trust domain enforced on all principals accepted from this proxy.
    #[serde(default = "default_proxy_trust_domain")]
    pub trust_domain: String,
    /// Role allowlist enforced on proxy principals (default `["member", "admin"]`).
    #[serde(default = "default_proxy_allowed_roles")]
    pub allowed_roles: Vec<String>,
    /// Maximum allowed clock skew in seconds on `X-Anix-Principal-Sig` (default `60`).
    #[serde(default = "default_proxy_max_skew_secs")]
    pub max_skew_secs: u64,
    /// When `true` (default when enabled), requests lacking a valid signed header are rejected
    /// with `401` instead of falling back to anonymous/loopback `LocalOwner`.
    #[serde(default = "default_true")]
    pub strict: bool,
}

impl Default for SignedProxyAuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            secret: None,
            secret_file: None,
            trust_domain: default_proxy_trust_domain(),
            allowed_roles: default_proxy_allowed_roles(),
            max_skew_secs: default_proxy_max_skew_secs(),
            strict: true,
        }
    }
}

impl SignedProxyAuthConfig {
    /// Resolve the active HMAC secret bytes if `signed-proxy` is enabled and configured.
    pub fn resolved_secret(&self) -> Option<Vec<u8>> {
        if !self.enabled {
            return None;
        }
        if let Some(ref raw) = self.secret {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.as_bytes().to_vec());
            }
        }
        if let Some(ref path) = self.secret_file
            && let Ok(raw) = fs::read_to_string(path)
        {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.as_bytes().to_vec());
            }
        }
        None
    }
}

/// Host-enforced configuration & trust ceiling for one explicitly enabled Auth Plugin (`plugins/<id>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPluginHostPolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Trust domain stamped onto every Principal minted by this plugin.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Role ceiling permitted for this plugin (default fail-closed: `["member"]`).
    #[serde(default = "default_member_roles")]
    pub allowed_roles: Vec<String>,
    /// Optional default session TTL in seconds when the plugin callback omits `ttl_secs`.
    #[serde(default)]
    pub default_ttl_secs: Option<u64>,
}

impl Default for AuthPluginHostPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            trust_domain: None,
            allowed_roles: default_member_roles(),
            default_ttl_secs: None,
        }
    }
}

/// Top-level host auth provider configuration (`~/.config/anix-agent/auth.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAuthConfig {
    /// Whether built-in 6-digit browser pairing (`local-pairing`) is enabled (default `true`).
    #[serde(default = "default_true")]
    pub local_pairing: bool,
    /// Optional built-in HMAC-SHA256 signed reverse-proxy Auth Provider.
    #[serde(default)]
    pub signed_proxy: SignedProxyAuthConfig,
    /// Explicitly enabled external Auth Plugins keyed by plugin ID (`plugins/<id>`).
    #[serde(default)]
    pub plugins: BTreeMap<String, AuthPluginHostPolicy>,
}

impl Default for HostAuthConfig {
    fn default() -> Self {
        Self {
            local_pairing: true,
            signed_proxy: SignedProxyAuthConfig::default(),
            plugins: BTreeMap::new(),
        }
    }
}

impl HostAuthConfig {
    /// Returns `true` when strict external auth (`signed-proxy` with `strict = true`) or any
    /// enabled Auth Plugin requires requests to authenticate even on loopback listeners.
    pub fn enforces_strict_auth(&self) -> bool {
        (self.signed_proxy.strict && self.signed_proxy.resolved_secret().is_some())
            || self.plugins.values().any(|p| p.enabled)
    }

    pub fn enabled_plugin(&self, plugin_id: &str) -> Option<&AuthPluginHostPolicy> {
        self.plugins.get(plugin_id).filter(|p| p.enabled)
    }

    pub fn has_enabled_plugins(&self) -> bool {
        self.plugins.values().any(|p| p.enabled)
    }
}

/// Resolve canonical host auth config path (`$ANIX_AUTH_CONFIG` or `~/.config/anix-agent/auth.toml`).
pub fn default_auth_config_path() -> PathBuf {
    if let Ok(raw) = std::env::var(ENV_AUTH_CONFIG)
        && !raw.trim().is_empty()
    {
        return PathBuf::from(raw.trim());
    }
    xdg_config_root()
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("anix-agent")
        .join("auth.toml")
}

/// Load `HostAuthConfig` from `path` (if present) and layer container environment overrides.
pub fn load_host_auth_config_from(path: &Path) -> HostAuthConfig {
    let mut cfg = if path.is_file() {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| toml::from_str::<HostAuthConfig>(&raw).ok())
            .unwrap_or_default()
    } else {
        HostAuthConfig::default()
    };

    if let Ok(raw) = std::env::var(ENV_AUTH_DISABLE_PAIRING)
        && matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    {
        cfg.local_pairing = false;
    }

    if let Ok(sec) = std::env::var(ENV_PROXY_AUTH_SECRET)
        && !sec.trim().is_empty()
    {
        cfg.signed_proxy.enabled = true;
        cfg.signed_proxy.secret = Some(sec.trim().to_owned());
        cfg.signed_proxy.strict = true;
    } else if let Ok(path_str) = std::env::var(ENV_PROXY_AUTH_SECRET_FILE)
        && !path_str.trim().is_empty()
    {
        cfg.signed_proxy.enabled = true;
        cfg.signed_proxy.secret_file = Some(PathBuf::from(path_str.trim()));
        cfg.signed_proxy.strict = true;
    }

    if let Ok(dom) = std::env::var(ENV_PROXY_AUTH_TRUST_DOMAIN)
        && !dom.trim().is_empty()
    {
        cfg.signed_proxy.trust_domain = dom.trim().to_owned();
    }
    if let Ok(roles_raw) = std::env::var(ENV_PROXY_AUTH_ALLOWED_ROLES)
        && !roles_raw.trim().is_empty()
    {
        let parsed: Vec<String> = roles_raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !parsed.is_empty() {
            cfg.signed_proxy.allowed_roles = parsed;
        }
    }

    if let Ok(plugins_raw) = std::env::var(ENV_AUTH_PLUGINS) {
        for raw_id in plugins_raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let clean = raw_id.to_ascii_lowercase();
            cfg.plugins.entry(clean).or_default().enabled = true;
        }
    }

    cfg
}

/// Load effective `HostAuthConfig` from default path + env overrides.
pub fn load_host_auth_config() -> HostAuthConfig {
    let path = default_auth_config_path();
    load_host_auth_config_from(&path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_auth_config_parses_toml_and_defaults_fail_closed() {
        let raw = r#"
local_pairing = false

[signed_proxy]
enabled = true
secret = "my-secret"
trust_domain = "org:acme"
allowed_roles = ["member", "admin"]

[plugins.oidc]
enabled = true
trust_domain = "org:acme"
allowed_roles = ["member"]
default_ttl_secs = 86400
"#;
        let cfg: HostAuthConfig = toml::from_str(raw).unwrap();
        assert!(!cfg.local_pairing);
        assert!(cfg.enforces_strict_auth());
        assert_eq!(cfg.signed_proxy.resolved_secret().as_deref(), Some(b"my-secret".as_slice()));
        let oidc = cfg.enabled_plugin("oidc").unwrap();
        assert_eq!(oidc.trust_domain.as_deref(), Some("org:acme"));
        assert_eq!(oidc.allowed_roles, vec!["member".to_owned()]);
        assert!(cfg.enabled_plugin("unknown").is_none());
    }

    #[test]
    fn signed_proxy_env_only_config_preserves_non_zero_skew_and_defaults() {
        let missing = PathBuf::from("/nonexistent-anix-auth-config/auth.toml");
        let prev_sec = std::env::var_os(ENV_PROXY_AUTH_SECRET);
        let prev_td = std::env::var_os(ENV_PROXY_AUTH_TRUST_DOMAIN);
        let prev_roles = std::env::var_os(ENV_PROXY_AUTH_ALLOWED_ROLES);
        let prev_disable = std::env::var_os(ENV_AUTH_DISABLE_PAIRING);

        // SAFETY: isolated unit test restoring all modified env vars before returning.
        unsafe {
            std::env::set_var(ENV_PROXY_AUTH_SECRET, "env-only-hmac-secret");
            std::env::remove_var(ENV_PROXY_AUTH_TRUST_DOMAIN);
            std::env::remove_var(ENV_PROXY_AUTH_ALLOWED_ROLES);
            std::env::set_var(ENV_AUTH_DISABLE_PAIRING, "1");
        }
        let cfg = load_host_auth_config_from(&missing);
        unsafe {
            match prev_sec {
                Some(v) => std::env::set_var(ENV_PROXY_AUTH_SECRET, v),
                None => std::env::remove_var(ENV_PROXY_AUTH_SECRET),
            }
            match prev_td {
                Some(v) => std::env::set_var(ENV_PROXY_AUTH_TRUST_DOMAIN, v),
                None => std::env::remove_var(ENV_PROXY_AUTH_TRUST_DOMAIN),
            }
            match prev_roles {
                Some(v) => std::env::set_var(ENV_PROXY_AUTH_ALLOWED_ROLES, v),
                None => std::env::remove_var(ENV_PROXY_AUTH_ALLOWED_ROLES),
            }
            match prev_disable {
                Some(v) => std::env::set_var(ENV_AUTH_DISABLE_PAIRING, v),
                None => std::env::remove_var(ENV_AUTH_DISABLE_PAIRING),
            }
        }

        assert!(!cfg.local_pairing);
        assert!(cfg.signed_proxy.enabled);
        assert!(cfg.signed_proxy.strict);
        assert!(cfg.enforces_strict_auth());
        assert_eq!(cfg.signed_proxy.max_skew_secs, 60);
        assert_eq!(cfg.signed_proxy.trust_domain, "org:default");
        assert_eq!(
            cfg.signed_proxy.allowed_roles,
            vec!["member".to_owned(), "admin".to_owned()]
        );
        assert_eq!(
            cfg.signed_proxy.resolved_secret().as_deref(),
            Some(b"env-only-hmac-secret".as_slice())
        );
    }
}
