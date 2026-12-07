//! XDG session storage, `meta.json` persistence, built-in default `*.agent` materialization,
//! agent discovery (`~/.config/anix/agents/`), and Layer 1 `anix` binary lookup.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use workbench_proto::ApprovalPolicy;

const BUILTIN_DEFAULT_AGENT: &str = "\
#!/usr/bin/env anix
---
name: anix-tui
shell: msh
output: reply
stderr: auto
max_turns: 40
---
You are an expert POSIX systems and software engineering agent running inside the interactive `anix-tui` TUI workbench.
Be concise, accurate, and pragmatic. Inspect before editing, verify changes with real commands/tests, and summarize results clearly in Markdown.

Workbench capabilities:
- Your `shell` tool runs through the user's approval policy (`ask`/`auto`/`plan`); if a command is denied or edited, respect the user's feedback and never bypass approval.
- Built-in CLI helpers on `$PATH`: `asub \"<prompt>\"` (fresh sub-agent, add `--fork` to inherit context or `--async` for background `$ANIX_INBOX` wakeup; supports `& wait` parallelism); `anix-acp list` & `anix-acp run --profile <agy|codex|claude> [--workspace readonly|worktree] [--model <id>] \"<task>\"` to delegate to heterogeneous external ACP agents; `aview <image|pdf>` to visually inspect local images/PDFs; `aplan` (`aplan <<'EOF'\n- [x] ...\n- [~] ...\n- [ ] ...\nEOF`, or `aplan clear`) to update the live TUI progress checklist without bloating history; `aclr -t <turn_id> \"<summary>\"` to fold dead-end exploration without breaking prompt cache (see `<runtime_tips>` for full recipes).
";

/// Persistent metadata stored per interactive session (`meta.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub created_at: String,
    pub updated_at: String,
    pub agent_path: PathBuf,
    pub model: Option<String>,
    pub provider: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,
    pub active_wal: PathBuf,
    pub active_leaf: Option<u64>,
    pub approval_policy: ApprovalPolicy,
}

/// Lightweight provider descriptor returned by `anix models --json` (zero API keys or config parsing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredProvider {
    pub name: String,
    pub bin: Option<String>,
    pub models: Vec<String>,
}

impl ConfiguredProvider {
    /// Infer wire dialect (`anthropic` | `openai-responses` | `openai-compat`) from `bin` or `name`.
    pub fn inferred_dialect(&self) -> Option<&'static str> {
        for raw in [self.bin.as_deref(), Some(self.name.as_str())]
            .into_iter()
            .flatten()
        {
            let hint = raw.to_ascii_lowercase();
            if hint.contains("anthropic") {
                return Some("anthropic");
            }
            if hint.contains("responses") {
                return Some("openai-responses");
            }
            if hint.contains("compat") {
                return Some("openai-compat");
            }
        }
        None
    }
}

/// Format canonical `provider/model` display & config key (avoiding double-prefixing).
pub fn format_provider_model(provider: Option<&str>, model: &str) -> String {
    let m = model.trim();
    let Some(p) = provider
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "-")
    else {
        return m.to_owned();
    };
    if m.is_empty() || m == "default" {
        return m.to_owned();
    }
    let prefix = format!("{p}/");
    if m.len() > prefix.len() && m[..prefix.len()].eq_ignore_ascii_case(&prefix) {
        format!("{p}/{}", &m[prefix.len()..])
    } else {
        format!("{p}/{m}")
    }
}

/// Parse a user-entered `provider/model` (or bare `model`) specifier into `(provider, model)`.
///
/// Recognizes all providers configured in `~/.config/anix/config.toml`, the active provider,
/// and built-in dialect names while preserving embedded slashes in model IDs such as
/// `openrouter/anthropic/claude-opus-4-6` or bare `deepseek-ai/DeepSeek-V3`.
pub fn parse_provider_model_spec(
    raw: &str,
    configured: &[ConfiguredProvider],
    active_provider: Option<&str>,
) -> (Option<String>, String) {
    let trimmed = raw.trim();
    let active_clean = active_provider
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "-")
        .map(ToOwned::to_owned);

    if let Some((head, tail)) = trimmed.split_once('/') {
        let head = head.trim();
        let tail = tail.trim();
        if !head.is_empty() && !tail.is_empty() {
            if let Some(cp) = configured
                .iter()
                .find(|p| p.name.eq_ignore_ascii_case(head))
            {
                return (Some(cp.name.clone()), tail.to_owned());
            }
            if let Some(ref act) = active_clean
                && act.eq_ignore_ascii_case(head)
            {
                return (Some(act.clone()), tail.to_owned());
            }
            let head_lower = head.to_ascii_lowercase();
            if matches!(
                head_lower.as_str(),
                "openai-responses" | "openai-compat" | "anthropic"
            ) && !tail.contains('/')
            {
                return (Some(head_lower), tail.to_owned());
            }
        }
    }

    // Bare model ID: if active provider lists it, stay on active; else if uniquely listed under
    // one configured provider, auto-route to that provider!
    if let Some(ref act) = active_clean
        && configured
            .iter()
            .any(|p| p.name == *act && p.models.iter().any(|m| m == trimmed))
    {
        return (Some(act.clone()), trimmed.to_owned());
    }
    let owners: Vec<&ConfiguredProvider> = configured
        .iter()
        .filter(|p| p.models.iter().any(|m| m == trimmed))
        .collect();
    if owners.len() == 1 {
        return (Some(owners[0].name.clone()), trimmed.to_owned());
    }

    (active_clean, trimmed.to_owned())
}

/// Discovered custom slash command (`commands/*.md`) or skill (`skills/*/SKILL.md`) surfaced in `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomSlashKind {
    Command(PathBuf),
    Skill(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomSlashEntry {
    /// Slash command name including leading `/` (e.g. `/review-pr` or `/playwright-cli`).
    pub slash_name: String,
    pub description: String,
    /// Origin badge shown in completion menu (`user`, `project`, or `skill`).
    pub source_tag: &'static str,
    pub kind: CustomSlashKind,
}

/// Persistent cross-session prompt history entry (`~/.local/share/anix-tui/history.jsonl`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub ts: String,
    pub cwd: String,
    pub text: String,
}

/// Summary row shown in `/resume` and `/sessions`.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub meta: SessionMeta,
    pub session_dir: PathBuf,
    pub wal_bytes: u64,
    pub turn_count: usize,
    pub project_label: String,
    pub is_current_project: bool,
}

/// Manages shared Anix session storage (`${XDG_DATA_HOME:-~/.local/share}/anix/sessions/`)
/// and TUI-local runtime data (`${XDG_DATA_HOME:-~/.local/share}/anix-tui/`).
#[derive(Debug, Clone)]
pub struct SessionStore {
    pub home_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub config_agents_dir: PathBuf,
    pub cwd: PathBuf,
    pub project_slug: String,
}

impl SessionStore {
    pub fn open(cwd: &Path) -> io::Result<Self> {
        let home_dir = crate::platform::discover_home_dir()
            .ok_or_else(|| io::Error::other("home directory environment variable is not set"))?;

        let xdg_data_root = env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".local/share"));

        let sessions_dir = xdg_data_root.join("anix/sessions");
        let data_dir = xdg_data_root.join("anix-tui");

        let runtime_dir = match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir).join("anix-tui"),
            None => crate::platform::default_runtime_dir(),
        };

        let config_agents_dir = env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.join(".config"))
            .join("anix/agents");

        ensure_dir_0700(&sessions_dir)?;
        ensure_dir_0700(&data_dir)?;
        ensure_dir_0700(&runtime_dir)?;

        let canonical_cwd = crate::platform::canonicalize_display(cwd);
        let project_slug = compute_project_slug(&canonical_cwd);

        Ok(Self {
            home_dir,
            sessions_dir,
            data_dir,
            runtime_dir,
            config_agents_dir,
            cwd: canonical_cwd,
            project_slug,
        })
    }

    pub fn project_sessions_dir(&self) -> PathBuf {
        self.sessions_dir.join(&self.project_slug)
    }

    /// Ensure the built-in v0.4.0 default `*.agent` script exists and return its path.
    pub fn ensure_default_agent(&self) -> io::Result<PathBuf> {
        let dest = self.data_dir.join("default.agent");
        let needs_write = fs::read_to_string(&dest)
            .map(|existing| existing != BUILTIN_DEFAULT_AGENT)
            .unwrap_or(true);
        if needs_write {
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            let mut f = crate::platform::open_exec_file(&mut opts, &dest)?;
            f.write_all(BUILTIN_DEFAULT_AGENT.as_bytes())?;
            f.flush()?;
        }
        Ok(dest)
    }

    /// Resolve an agent specifier (explicit path, `~/.config/anix/agents/<name>[.agent]`, or built-in default).
    pub fn resolve_agent_path(&self, spec: Option<&str>) -> io::Result<PathBuf> {
        let Some(raw) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.ensure_default_agent();
        };

        let expanded = expand_tilde(raw, &self.home_dir);
        if expanded.is_file() {
            return Ok(crate::platform::canonicalize_display(&expanded));
        }

        let rel_cwd = self.cwd.join(&expanded);
        if rel_cwd.is_file() {
            return Ok(crate::platform::canonicalize_display(&rel_cwd));
        }

        for cand in [
            self.config_agents_dir.join(raw),
            self.config_agents_dir.join(format!("{raw}.agent")),
        ] {
            if cand.is_file() {
                return Ok(crate::platform::canonicalize_display(&cand));
            }
        }

        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "agent script `{raw}` not found (checked path and `{}`)",
                self.config_agents_dir.display()
            ),
        ))
    }

    /// List available `*.agent` files under `~/.config/anix/agents/`.
    pub fn list_available_agents(&self) -> Vec<(String, PathBuf)> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.config_agents_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension().and_then(|e| e.to_str()) == Some("agent")
                    && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                {
                    out.push((stem.to_owned(), p));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Discover custom markdown commands (`~/.config/anix/commands/*.md`, `<cwd>/.anix/commands/*.md`)
    /// and skills (`~/.config/anix/skills/*/SKILL.md`, `~/.agents/skills/*/SKILL.md`) for live `/` completion.
    pub fn discover_custom_slash_entries(&self) -> Vec<CustomSlashEntry> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();

        let config_anix = self
            .config_agents_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.home_dir.join(".config/anix"));

        // 1. Project commands (`<cwd>/.anix/commands/*.md`) take highest priority.
        scan_markdown_commands(
            &self.cwd.join(".anix/commands"),
            "project",
            &mut seen,
            &mut out,
        );
        // 2. User commands (`~/.config/anix/commands/*.md`).
        scan_markdown_commands(&config_anix.join("commands"), "user", &mut seen, &mut out);
        // 3. Skills (`~/.config/anix/skills/*/SKILL.md`, `~/.agents/skills/*/SKILL.md`).
        scan_skill_dirs(&config_anix.join("skills"), "skill", &mut seen, &mut out);
        scan_skill_dirs(
            &self.home_dir.join(".agents/skills"),
            "skill",
            &mut seen,
            &mut out,
        );

        out.sort_by(|a, b| a.slash_name.cmp(&b.slash_name));
        out
    }

    /// Build an in-memory draft session without creating any files or directories on disk yet.
    /// Call [`Self::materialize_session`] once the user actually sends their first message.
    pub fn draft_session(
        &self,
        agent_path: PathBuf,
        model: Option<String>,
        provider: Option<String>,
        approval_policy: ApprovalPolicy,
    ) -> (PathBuf, SessionMeta) {
        let id = format!("s-{}", &Uuid::new_v4().simple().to_string()[..10]);
        let session_dir = self.project_sessions_dir().join(&id);
        let now = now_rfc3339();
        let meta = SessionMeta {
            id,
            title: "New session".into(),
            cwd: self.cwd.clone(),
            created_at: now.clone(),
            updated_at: now,
            agent_path,
            model,
            provider,
            reasoning_effort: None,
            acp_profile: None,
            acp_session_id: None,
            active_wal: session_dir.join("main.wal.jsonl"),
            active_leaf: None,
            approval_policy,
        };
        (session_dir, meta)
    }

    /// Persist a draft session directory (`branches/`, `inbox/`, `workers/`, `meta.json`) on disk.
    pub fn materialize_session(&self, session_dir: &Path, meta: &SessionMeta) -> io::Result<()> {
        ensure_dir_0700(session_dir)?;
        ensure_dir_0700(&session_dir.join("branches"))?;
        ensure_dir_0700(&session_dir.join("inbox"))?;
        ensure_dir_0700(&session_dir.join("workers"))?;
        save_session_meta(session_dir, meta)
    }

    /// Create and immediately persist a session directory (`main.wal.jsonl`, `branches/`, `inbox/`, `meta.json`).
    pub fn create_session(
        &self,
        agent_path: PathBuf,
        model: Option<String>,
        provider: Option<String>,
        approval_policy: ApprovalPolicy,
    ) -> io::Result<(PathBuf, SessionMeta)> {
        let (session_dir, meta) = self.draft_session(agent_path, model, provider, approval_policy);
        self.materialize_session(&session_dir, &meta)?;
        Ok((session_dir, meta))
    }

    /// Lightweight read-only peek at effective `(model, provider, max_tokens)` from `agent_path`
    /// frontmatter merged with kernel defaults returned by `anix models --json --offline`.
    pub fn preview_agent_defaults(
        &self,
        agent_path: &Path,
        default_provider: Option<&str>,
        default_model: Option<&str>,
        configured: &[ConfiguredProvider],
    ) -> (Option<String>, Option<String>, u32) {
        let mut model: Option<String> = None;
        let mut provider: Option<String> = None;
        let mut max_tokens: Option<u32> = None;

        if let Ok(raw) = fs::read_to_string(agent_path) {
            let mut in_fm = false;
            for line in raw.lines() {
                let t = line.trim();
                if t == "---" {
                    if !in_fm {
                        in_fm = true;
                        continue;
                    } else {
                        break;
                    }
                }
                if !in_fm {
                    continue;
                }
                if let Some((k, v)) = t.split_once(':') {
                    let key = k.trim();
                    let val = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    if val.is_empty() {
                        continue;
                    }
                    match key {
                        "model" if model.is_none() => model = Some(val.to_owned()),
                        "provider" if provider.is_none() => provider = Some(val.to_owned()),
                        "max_tokens" if max_tokens.is_none() => max_tokens = val.parse().ok(),
                        _ => {}
                    }
                }
            }
        }

        if model.is_none() {
            model = default_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
        if provider.is_none() {
            provider = default_provider
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
        if let Some(ref m) = model
            && provider.is_none()
        {
            let (parsed_p, parsed_m) = parse_provider_model_spec(m, configured, None);
            if parsed_p.is_some() {
                provider = parsed_p;
                model = Some(parsed_m);
            }
        }

        (model, provider, max_tokens.unwrap_or(256_000))
    }

    /// List all sessions for the current working directory, newest first.
    pub fn list_sessions(&self) -> Vec<SessionSummary> {
        let mut list = read_sessions_in_dir(&self.project_sessions_dir(), true);
        list.sort_by(|a, b| b.meta.updated_at.cmp(&a.meta.updated_at));
        list
    }

    /// List all sessions across every project under `${XDG_DATA_HOME}/anix/sessions/`, newest first.
    pub fn list_all_sessions(&self) -> Vec<SessionSummary> {
        let Ok(project_dirs) = fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut list = Vec::new();
        for entry in project_dirs.flatten() {
            let pdir = entry.path();
            if !pdir.is_dir() {
                continue;
            }
            let is_cur = pdir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == self.project_slug);
            list.extend(read_sessions_in_dir(&pdir, is_cur));
        }
        list.sort_by(|a, b| b.meta.updated_at.cmp(&a.meta.updated_at));
        list
    }

    /// Delete a saved session directory safely (verifying it lives under `sessions_dir`).
    pub fn delete_session(&self, session_dir: &Path) -> io::Result<()> {
        let root = fs::canonicalize(&self.sessions_dir)?;
        let target = fs::canonicalize(session_dir)?;
        if !target.starts_with(&root) || target == root {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to delete path outside sessions directory",
            ));
        }
        fs::remove_dir_all(&target)
    }

    /// Path to persistent cross-session input history (`${XDG_DATA_HOME}/anix-tui/history.jsonl`).
    pub fn history_path(&self) -> PathBuf {
        self.data_dir.join("history.jsonl")
    }

    /// Load up to `max_entries` most recent persistent prompt history entries (oldest -> newest).
    pub fn load_input_history(&self, max_entries: usize) -> Vec<HistoryEntry> {
        let Ok(raw) = fs::read_to_string(self.history_path()) else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<HistoryEntry>(trimmed) {
                if entry.text.trim().is_empty() {
                    continue;
                }
                if entries
                    .last()
                    .is_some_and(|prev: &HistoryEntry| prev.text == entry.text)
                {
                    continue;
                }
                entries.push(entry);
            }
        }
        if entries.len() > max_entries {
            entries.drain(0..entries.len() - max_entries);
        }
        entries
    }

    /// Append a submitted prompt to persistent cross-session history (`0600`, JSONL).
    pub fn append_input_history(&self, text: &str) -> io::Result<()> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        ensure_dir_0700(&self.data_dir)?;
        let path = self.history_path();
        let entry = HistoryEntry {
            ts: now_rfc3339(),
            cwd: self.cwd.display().to_string(),
            text: trimmed.to_owned(),
        };
        let line = serde_json::to_string(&entry).map_err(io::Error::other)?;
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        let mut f = crate::platform::open_private_file(&mut opts, &path)?;
        writeln!(f, "{line}")?;
        Ok(())
    }

    /// Find a session by `"latest"` or exact/prefix ID match (checks current project first, then all).
    pub fn find_session(&self, query: &str) -> Option<(PathBuf, SessionMeta)> {
        let sessions = self.list_sessions();
        if query == "latest" {
            return sessions.into_iter().next().map(|s| (s.session_dir, s.meta));
        }
        if let Some(hit) = sessions
            .into_iter()
            .find(|s| s.meta.id == query || s.meta.id.starts_with(query))
        {
            return Some((hit.session_dir, hit.meta));
        }
        self.list_all_sessions()
            .into_iter()
            .find(|s| s.meta.id == query || s.meta.id.starts_with(query))
            .map(|s| (s.session_dir, s.meta))
    }

    /// Allocate a unique branch WAL path under `<session_dir>/branches/`.
    pub fn next_branch_wal_path(&self, session_dir: &Path, name_hint: Option<&str>) -> PathBuf {
        let branches_dir = session_dir.join("branches");
        let _ = ensure_dir_0700(&branches_dir);
        let slug = name_hint
            .map(sanitize_slug)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("fork-{}", &Uuid::new_v4().simple().to_string()[..6]));
        let mut candidate = branches_dir.join(format!("{slug}.wal.jsonl"));
        if candidate.exists() {
            candidate = branches_dir.join(format!(
                "{slug}-{}.wal.jsonl",
                &Uuid::new_v4().simple().to_string()[..4]
            ));
        }
        candidate
    }
}

pub fn save_session_meta(session_dir: &Path, meta: &SessionMeta) -> io::Result<()> {
    let dest = session_dir.join("meta.json");
    let tmp = session_dir.join(format!(".meta_{}.tmp", Uuid::new_v4().simple()));
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let mut f = crate::platform::open_private_file(&mut opts, &tmp)?;
    f.write_all(json.as_bytes())?;
    f.sync_data()?;
    drop(f);
    fs::rename(&tmp, &dest).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Resolve the Layer 1 `anix` executable path (`--anix-bin` > `$ANIX_BIN` > `$PATH` > `~/.local/bin/anix` > sibling).
pub fn resolve_anix_bin(explicit: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(p) = explicit {
        if let Some(found) = crate::platform::resolve_exe_candidate(p) {
            return Ok(found);
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("explicit --anix-bin `{}` is not executable", p.display()),
        ));
    }
    if let Ok(env_p) = env::var("ANIX_BIN")
        && !env_p.trim().is_empty()
    {
        let p = PathBuf::from(env_p.trim());
        if let Some(found) = crate::platform::resolve_exe_candidate(&p) {
            return Ok(found);
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            if let Some(found) = crate::platform::resolve_exe_candidate(&dir.join("anix")) {
                return Ok(found);
            }
        }
    }
    if let Some(home) = crate::platform::discover_home_dir()
        && let Some(found) = crate::platform::resolve_exe_candidate(&home.join(".local/bin/anix"))
    {
        return Ok(found);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
        && let Some(found) = crate::platform::resolve_exe_candidate(&dir.join("anix"))
    {
        return Ok(found);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Layer 1 `anix` binary not found in $PATH or ~/.local/bin/anix (install from https://github.com/Luthics/anix or pass --anix-bin)",
    ))
}

/// Locate the Layer 4 `anix-acp` executable (explicit flag -> `$ANIX_ACP_BIN` -> `$PATH` -> `~/.local/bin/anix-acp` -> sibling of `anix-tui`).
pub fn resolve_anix_acp_bin(explicit: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(p) = explicit {
        if let Some(found) = crate::platform::resolve_exe_candidate(p) {
            return Ok(found);
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("explicit --acp-bin `{}` is not executable", p.display()),
        ));
    }
    if let Ok(env_p) = env::var("ANIX_ACP_BIN")
        && !env_p.trim().is_empty()
    {
        let p = PathBuf::from(env_p.trim());
        if let Some(found) = crate::platform::resolve_exe_candidate(&p) {
            return Ok(found);
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            if let Some(found) = crate::platform::resolve_exe_candidate(&dir.join("anix-acp")) {
                return Ok(found);
            }
        }
    }
    if let Some(home) = crate::platform::discover_home_dir()
        && let Some(found) =
            crate::platform::resolve_exe_candidate(&home.join(".local/bin/anix-acp"))
    {
        return Ok(found);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
        && let Some(found) = crate::platform::resolve_exe_candidate(&dir.join("anix-acp"))
    {
        return Ok(found);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Layer 4 `anix-acp` binary not found in $PATH or ~/.local/bin/anix-acp (build/install anix-acp or pass --acp-bin)",
    ))
}

pub fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

/// Format an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS...Z`) into a crisp relative label
/// (`just now`, `5m ago`, `3h ago`, `2d ago`).
pub fn format_relative_time(rfc3339: &str) -> String {
    let Some(ts_secs) = parse_rfc3339_utc_secs(rfc3339) else {
        return rfc3339.chars().take(10).collect();
    };
    let now_secs = OffsetDateTime::now_utc().unix_timestamp();
    let diff = now_secs.saturating_sub(ts_secs);
    if diff < 60 {
        "just now".into()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else if diff < 86_400 * 30 {
        format!("{}d ago", diff / 86_400)
    } else {
        rfc3339.chars().take(10).collect()
    }
}

fn parse_rfc3339_utc_secs(s: &str) -> Option<i64> {
    if s.len() < 19 {
        return None;
    }
    let y: i32 = s.get(0..4)?.parse().ok()?;
    let mo: u8 = s.get(5..7)?.parse().ok()?;
    let d: u8 = s.get(8..10)?.parse().ok()?;
    let h: u8 = s.get(11..13)?.parse().ok()?;
    let mi: u8 = s.get(14..16)?.parse().ok()?;
    let sec: u8 = s.get(17..19)?.parse().ok()?;
    let month = time::Month::try_from(mo).ok()?;
    let date = time::Date::from_calendar_date(y, month, d).ok()?;
    let t = time::Time::from_hms(h, mi, sec).ok()?;
    Some(date.with_time(t).assume_utc().unix_timestamp())
}

fn read_sessions_in_dir(project_dir: &Path, is_current_project: bool) -> Vec<SessionSummary> {
    let Ok(entries) = fs::read_dir(project_dir) else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let meta_path = dir.join("meta.json");
        let Ok(raw) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<SessionMeta>(&raw) else {
            continue;
        };
        let wal_bytes = fs::metadata(&meta.active_wal).map(|m| m.len()).unwrap_or(0);
        let turn_count = count_wal_steps(&meta.active_wal);
        if is_session_empty(&dir, &meta) {
            continue;
        }
        let project_label = meta
            .cwd
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| meta.cwd.display().to_string());
        list.push(SessionSummary {
            meta,
            session_dir: dir,
            wal_bytes,
            turn_count,
            project_label,
            is_current_project,
        });
    }
    list
}

/// Returns `true` when a session directory has no user/assistant/tool messages yet and no forked
/// branch WALs (e.g. a freshly opened workbench where the user immediately ran `/resume` or quit).
pub fn is_session_empty(session_dir: &Path, meta: &SessionMeta) -> bool {
    if count_wal_steps(&meta.active_wal) > 0 {
        return false;
    }
    if let Ok(raw) = fs::read_to_string(&meta.active_wal)
        && raw.contains("\"type\":\"branch_base\"")
    {
        return false;
    }
    let branches_dir = session_dir.join("branches");
    if let Ok(entries) = fs::read_dir(&branches_dir)
        && entries.flatten().any(|e| {
            e.path()
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".wal.jsonl"))
        })
    {
        return false;
    }
    true
}

fn count_wal_steps(wal_path: &Path) -> usize {
    let Ok(raw) = fs::read_to_string(wal_path) else {
        return 0;
    };
    raw.lines()
        .filter(|l| l.contains("\"type\":\"message\"") && !l.contains("\"role\":\"system\""))
        .count()
}

fn scan_markdown_commands(
    dir: &Path,
    tag: &'static str,
    seen: &mut std::collections::HashSet<String>,
    out: &mut Vec<CustomSlashEntry>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() || p.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let slash_name = format!("/{stem}");
        if !seen.insert(slash_name.clone()) {
            continue;
        }
        let desc = extract_md_description(&p)
            .unwrap_or_else(|| format!("Custom command from {}", p.display()));
        out.push(CustomSlashEntry {
            slash_name,
            description: format!("{desc} ({tag})"),
            source_tag: tag,
            kind: CustomSlashKind::Command(p),
        });
    }
}

fn scan_skill_dirs(
    dir: &Path,
    tag: &'static str,
    seen: &mut std::collections::HashSet<String>,
    out: &mut Vec<CustomSlashEntry>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let sub = entry.path();
        if !sub.is_dir() {
            continue;
        }
        let skill_md = sub.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        let Some(name) = sub.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let slash_name = format!("/{name}");
        if !seen.insert(slash_name.clone()) {
            continue;
        }
        let desc =
            extract_md_description(&skill_md).unwrap_or_else(|| format!("Run skill `{name}`"));
        out.push(CustomSlashEntry {
            slash_name,
            description: format!("{desc} ({tag})"),
            source_tag: tag,
            kind: CustomSlashKind::Skill(skill_md),
        });
    }
}

fn extract_md_description(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---")
        && let Some((fm, body)) = rest.split_once("\n---")
    {
        for line in fm.lines() {
            let l = line.trim();
            if let Some(v) = l.strip_prefix("description:") {
                let clean = v.trim().trim_matches(|c| c == '"' || c == '\'');
                if !clean.is_empty() {
                    return Some(clean.chars().take(80).collect());
                }
            }
        }
        return first_meaningful_line(body);
    }
    first_meaningful_line(trimmed)
}

fn first_meaningful_line(body: &str) -> Option<String> {
    for line in body.lines() {
        let clean = line.trim().trim_start_matches('#').trim();
        if !clean.is_empty() {
            return Some(clean.chars().take(80).collect());
        }
    }
    None
}

pub fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    crate::platform::ensure_dir_0700(dir)
}

pub fn is_executable(path: &Path) -> bool {
    crate::platform::is_executable(path)
}

fn expand_tilde(raw: &str, home_dir: &Path) -> PathBuf {
    if raw == "~" {
        return home_dir.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir.join(rest);
    }
    PathBuf::from(raw)
}

fn compute_project_slug(cwd: &Path) -> String {
    let base = cwd
        .file_name()
        .map(|s| sanitize_slug(&s.to_string_lossy()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "root".into());
    let mut hasher = Sha256::new();
    hasher.update(cwd.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{base}-{hex}")
}

fn sanitize_slug(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_provider_model_specs_and_dialects() {
        let providers = vec![
            ConfiguredProvider {
                name: "ds".into(),
                bin: Some("anix-provider-openai-compat".into()),
                models: vec!["deepseek-v4.1".into(), "deepseek-r1".into()],
            },
            ConfiguredProvider {
                name: "my-claude".into(),
                bin: Some("anix-provider-anthropic".into()),
                models: vec!["claude-sonnet-4-6".into(), "claude-opus-4-6".into()],
            },
            ConfiguredProvider {
                name: "openrouter".into(),
                bin: Some("anix-provider-openai-compat".into()),
                models: vec!["anthropic/claude-opus-4-6".into()],
            },
        ];
        assert_eq!(providers[0].inferred_dialect(), Some("openai-compat"));
        assert_eq!(providers[1].inferred_dialect(), Some("anthropic"));

        assert_eq!(
            parse_provider_model_spec("my-claude/claude-opus-4-6", &providers, Some("ds")),
            (Some("my-claude".into()), "claude-opus-4-6".into())
        );
        assert_eq!(
            parse_provider_model_spec(
                "openrouter/anthropic/claude-opus-4-6",
                &providers,
                Some("ds")
            ),
            (
                Some("openrouter".into()),
                "anthropic/claude-opus-4-6".into()
            )
        );
        assert_eq!(
            parse_provider_model_spec("claude-sonnet-4-6", &providers, Some("ds")),
            (Some("my-claude".into()), "claude-sonnet-4-6".into())
        );
        assert_eq!(
            format_provider_model(Some("ds"), "deepseek-v4.1"),
            "ds/deepseek-v4.1"
        );
        assert_eq!(
            format_provider_model(Some("ds"), "ds/deepseek-v4.1"),
            "ds/deepseek-v4.1"
        );
    }
}
