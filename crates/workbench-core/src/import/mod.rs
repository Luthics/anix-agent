//! Extensible external-session import adapters (`ClaudeCodeAdapter`, `CodexAdapter`,
//! `AntigravityAdapter`, `DshAdapter`) converting foreign transcripts into standard `anix-proto`
//! Tree WAL files verified by `anix fsck` — zero changes required in Layer 1 `anix-core`.

mod antigravity;
mod cache;
mod claude;
mod codex;
mod dsh;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::UNIX_EPOCH;

use anix_proto::IR_VERSION;
use anix_proto::ir::{
    HeaderTag, IrHeader, IrMessage, IrMeta, IrStream, OutputMode, StderrMode, ToolDef,
};
use anix_proto::provider::TokenUsage;
use anix_proto::wal::{WalConfigSnapshot, WalEvent, WalRole};

use crate::session::now_rfc3339;

pub use antigravity::{AGY_APP_DATA_DIRS, AntigravityAdapter, find_agy_transcript};
pub(crate) use antigravity::{
    AgyDbMeta, load_agy_db_summaries, parse_agy_transcript_telemetry, unwrap_agy_user_request,
};
pub use claude::{ClaudeCodeAdapter, find_claude_transcript};
pub(crate) use claude::parse_claude_transcript_telemetry;
pub use codex::{CodexAdapter, find_codex_rollout_file, resolve_codex_home};
pub(crate) use codex::{load_codex_session_index, parse_codex_rollout_telemetry};
pub use dsh::{
    DshAdapter, DshSessionTelemetry, find_dsh_session_file, inspect_dsh_session_telemetry,
    resolve_dsh_home,
};
pub(crate) use dsh::parse_dsh_projcache_telemetry;

/// Single turn's normalized model & token usage extracted from a foreign transcript or bridge log.
#[derive(Debug, Clone)]
pub(crate) struct TranscriptTurnUsage {
    pub unix_secs: i64,
    pub model: String,
    pub usage: TokenUsage,
    pub has_visible_text: bool,
}

/// Single-pass normalized usage & session telemetry extracted from an external transcript file.
/// Shared by `session::inspect_acp_session_telemetry` and `usage_stats::collect_node_usage_stats`.
#[derive(Debug, Clone, Default)]
pub(crate) struct TranscriptUsageTelemetry {
    pub session_id: String,
    pub title: Option<String>,
    pub first_user: Option<String>,
    pub cwd: Option<String>,
    pub last_model: Option<String>,
    pub last_effort: Option<String>,
    pub last_ctx_tokens: Option<u64>,
    pub ctx_window: Option<u32>,
    pub last_ts: Option<String>,
    pub updated_unix: i64,
    pub turn_count: usize,
    pub total_usage_override: Option<TokenUsage>,
    pub turns: Vec<TranscriptTurnUsage>,
}

/// Normalize raw prompt text from external transcripts into a readable single-line title:
/// unwraps Antigravity `<USER_REQUEST>`, Anix structured prompt framing, and filters XML metadata.
pub(crate) fn clean_prompt_title(raw: &str) -> Option<String> {
    let unwrapped = unwrap_agy_user_request(raw);
    let body = match workbench_proto::extract_framed_prompt(&unwrapped) {
        Some((_, inner)) => inner,
        None => unwrapped,
    };
    let body = workbench_proto::strip_anix_ui_spec_prefix(&body);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for prefix in [
        "<ide_",
        "<local-command-",
        "<command-message>",
        "<system-reminder>",
        "<context_summary>",
        "<additional_metadata>",
        "<environment_context>",
    ] {
        if lower.starts_with(prefix) {
            return None;
        }
    }
    let clean = workbench_proto::truncate_single_line(trimmed, 72);
    (!clean.is_empty()).then_some(clean)
}

/// Max UTF-8 bytes preserved per individual imported tool output (keeps full conversation turns
/// crisp while avoiding massive single-tool dumps; `anix` handles overall context compaction).
pub(crate) const TOOL_OUTPUT_MAX_BYTES: usize = 2048;

/// Supported external agent ecosystems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImportSource {
    Claude,
    Codex,
    Antigravity,
    Dsh,
}

impl ImportSource {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Dsh => "dsh",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Dsh => "DeepSeek Harness",
        }
    }

    pub const fn badge(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
            Self::Dsh => "dsh",
        }
    }

    /// Matching `anix-acp` profile name for native `session/load` / `session/resume` continuation.
    pub const fn acp_profile(self) -> &'static str {
        self.badge()
    }

    pub fn parse_filter(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "cc" => Some(Self::Claude),
            "codex" | "codex-cli" => Some(Self::Codex),
            "antigravity" | "agy" | "gemini" => Some(Self::Antigravity),
            "dsh" | "deepseek-harness" | "deepseek" => Some(Self::Dsh),
            _ => None,
        }
    }
}

/// Summary row surfaced in the interactive `/import` picker.
#[derive(Debug, Clone)]
pub struct ExternalSessionSummary {
    pub source: ImportSource,
    pub id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub updated_at: String,
    pub updated_epoch: i64,
    pub model: Option<String>,
    pub turn_count: usize,
    pub path: PathBuf,
    pub matches_cwd: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportedRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportedTurn {
    pub role: ImportedRole,
    pub ts: String,
    pub text: String,
    pub reasoning: Option<String>,
    pub usage: Option<TokenUsage>,
}

/// Normalized, provider-agnostic conversation produced by any [`ImportAdapter`].
#[derive(Debug, Clone)]
pub struct ImportedConversation {
    pub source: ImportSource,
    pub original_id: String,
    pub title: String,
    pub original_cwd: Option<String>,
    pub model: Option<String>,
    pub turns: Vec<ImportedTurn>,
}

/// Adapter trait implemented for each external coding-agent transcript format.
pub trait ImportAdapter: Send + Sync {
    fn source(&self) -> ImportSource;
    fn can_parse(&self, path: &Path) -> bool;
    fn discover(&self, home: &Path, current_cwd: &Path) -> Vec<ExternalSessionSummary>;
    fn load(&self, path: &Path) -> Result<ImportedConversation, String>;
}

/// Built-in adapter registry (add new sources here without touching UI or WAL code).
pub fn builtin_adapters() -> Vec<Box<dyn ImportAdapter>> {
    vec![
        Box::new(ClaudeCodeAdapter),
        Box::new(CodexAdapter),
        Box::new(AntigravityAdapter),
        Box::new(DshAdapter),
    ]
}

/// Discover sessions across all (or a single filtered) built-in adapters, sorted with matching
/// `cwd` first and most-recently-updated first.
pub fn discover_all_sessions(
    home: &Path,
    current_cwd: &Path,
    filter: Option<ImportSource>,
) -> Vec<ExternalSessionSummary> {
    let mut out = Vec::new();
    for adapter in builtin_adapters() {
        if let Some(f) = filter
            && adapter.source() != f
        {
            continue;
        }
        out.extend(adapter.discover(home, current_cwd));
    }
    out.sort_by(|a, b| {
        b.matches_cwd
            .cmp(&a.matches_cwd)
            .then_with(|| b.updated_epoch.cmp(&a.updated_epoch))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

/// Parse an external session file using an explicit source hint or automatic adapter detection.
pub fn load_external_session(
    path: &Path,
    hint: Option<ImportSource>,
) -> Result<ImportedConversation, String> {
    if !path.is_file() {
        return Err(format!("file does not exist: `{}`", path.display()));
    }
    let adapters = builtin_adapters();
    if let Some(src) = hint
        && let Some(adapter) = adapters.iter().find(|a| a.source() == src)
    {
        return adapter.load(path);
    }
    for adapter in &adapters {
        if adapter.can_parse(path) {
            return adapter.load(path);
        }
    }
    Err(format!(
        "could not recognize transcript format for `{}` (supported: claude, codex, antigravity, dsh)",
        path.display()
    ))
}

/// Serialize a normalized [`ImportedConversation`] into a valid `anix-proto` Tree WAL (`0600`),
/// running active `pre-context.d/` hooks on the seed system prompt and validating via `anix fsck`.
/// Returns the final leaf node ID.
#[allow(clippy::too_many_arguments)]
pub fn write_imported_wal(
    wal_path: &Path,
    session_id: &str,
    base_system_prompt: &str,
    current_cwd: &Path,
    hooks_dir: &Path,
    shell_name: &str,
    conv: &ImportedConversation,
    anix_bin: &Path,
) -> Result<u64, String> {
    if conv.turns.is_empty() {
        return Err("imported session contains no user/assistant turns".into());
    }

    let now = now_rfc3339();
    let system_text =
        build_imported_system_prompt(base_system_prompt, current_cwd, hooks_dir, conv);

    let mut events: Vec<WalEvent> = Vec::with_capacity(conv.turns.len() + 2);
    events.push(WalEvent::SessionInit {
        id: Some(1),
        ir_version: IR_VERSION,
        ts: now.clone(),
        session_id: Some(session_id.to_owned()),
        config: WalConfigSnapshot {
            stderr: Some(StderrMode::Auto),
            output: Some(OutputMode::Reply),
            shell: Some(shell_name.to_owned()),
            tool_name: Some("shell".into()),
        },
    });
    events.push(WalEvent::Message {
        id: Some(2),
        parent_id: Some(1),
        turn_id: 0,
        role: WalRole::System,
        ts: now.clone(),
        text: Some(system_text),
        reasoning: None,
        tool_calls: Vec::new(),
        tool_call_id: None,
        is_error: false,
        media: Vec::new(),
        provider_opaque: None,
        usage: None,
        message_ids: Vec::new(),
    });

    let mut parent_id = 2u64;
    for (idx, turn) in conv.turns.iter().enumerate() {
        let turn_id = (idx as u64) + 1;
        let node_id = turn_id + 2;
        let role = match turn.role {
            ImportedRole::User => WalRole::User,
            ImportedRole::Assistant => WalRole::Assistant,
        };
        let ts = if turn.ts.trim().is_empty() {
            now.clone()
        } else {
            turn.ts.clone()
        };
        events.push(WalEvent::Message {
            id: Some(node_id),
            parent_id: Some(parent_id),
            turn_id,
            role,
            ts,
            text: Some(turn.text.clone()),
            reasoning: turn.reasoning.clone(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: false,
            media: Vec::new(),
            provider_opaque: None,
            usage: turn.usage,
            message_ids: Vec::new(),
        });
        parent_id = node_id;
    }

    if let Some(parent) = wal_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create wal dir failed: {e}"))?;
    }
    let tmp_path = wal_path.with_extension(format!("wal.tmp.{}", uuid::Uuid::new_v4().simple()));
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut f = crate::platform::open_private_file(&mut opts, &tmp_path)
            .map_err(|e| format!("open temp wal failed: {e}"))?;
        for ev in &events {
            let line =
                serde_json::to_string(ev).map_err(|e| format!("serialize WalEvent failed: {e}"))?;
            f.write_all(line.as_bytes())
                .and_then(|()| f.write_all(b"\n"))
                .map_err(|e| format!("write temp wal failed: {e}"))?;
        }
        f.sync_data()
            .map_err(|e| format!("fsync temp wal failed: {e}"))?;
    }

    // Validate with Layer 1 `anix fsck` before promoting into place.
    let fsck = Command::new(anix_bin)
        .args(["fsck"])
        .arg(&tmp_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    match fsck {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let _ = fs::remove_file(&tmp_path);
            let detail = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Err(format!(
                "anix fsck rejected imported WAL: {} {}",
                detail.trim(),
                stdout.trim()
            ));
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("failed running `anix fsck`: {err}"));
        }
    }

    fs::rename(&tmp_path, wal_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("commit imported wal failed: {e}")
    })?;

    Ok(parent_id)
}

/// Assemble the frozen seed system prompt for an imported session: `<posix_runtime>` + agent base
/// prompt + active `hooks/pre-context.d/` (fail-open) + concise `<imported_session>` banner.
fn build_imported_system_prompt(
    base_system_prompt: &str,
    current_cwd: &Path,
    hooks_dir: &Path,
    conv: &ImportedConversation,
) -> String {
    let posix_contract = "\
<posix_runtime>
You are running inside the Anix POSIX runtime (`output=reply`, `stderr=auto`, tool=`shell`).
- Your FINAL text reply (after all `shell` tool calls finish) is delivered directly to `stdout` (`fd 1`). Intermediate commentary during tool-calling turns goes to `stderr` (`fd 2`).
- `$ANIX_OUT` is NOT mounted in `output=reply` mode; do NOT write to `$ANIX_OUT`.
- You may write progress notes or warnings during shell execution to `$ANIX_ERR` (`fd 2`, write-only pipe: redirect into it, never read it).
- `$ANIX_CTL` is a write-only JSONL side-channel pipe for runtime control frames (e.g. `compact`, `fold`, `media`, `hold`, `release`).
- You are running in persistent `--inbox` mode: `$ANIX_INBOX` points to your Maildir inbox; background jobs or sub-agents can send updates back via `anix send \"$ANIX_INBOX\"`.
</posix_runtime>";

    let orig_cwd = conv.original_cwd.as_deref().unwrap_or("(unknown)");
    let import_note = format!(
        "<imported_session source=\"{}\" original_id=\"{}\" original_cwd=\"{}\" current_cwd=\"{}\">\n\
This conversation was imported from {}. Earlier tool calls from {} are summarized inline as `<imported_tool>` blocks for context; from now on use the native Anix `shell` tool.\n\
</imported_session>",
        conv.source.id(),
        conv.original_id.replace('"', "'"),
        orig_cwd.replace('"', "'"),
        current_cwd.display().to_string().replace('"', "'"),
        conv.source.label(),
        conv.source.label(),
    );

    let mut seed_text = String::from(posix_contract);
    if !base_system_prompt.trim().is_empty() {
        seed_text.push_str("\n\n");
        seed_text.push_str(base_system_prompt.trim());
    }
    seed_text.push_str("\n\n");
    seed_text.push_str(&import_note);

    let mut stream = IrStream {
        header: IrHeader {
            ir_version: IR_VERSION,
            record_type: HeaderTag::Header,
            tools: vec![ToolDef {
                name: "shell".into(),
                description: "Execute POSIX shell command".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "cmd": { "type": "string" } },
                    "required": ["cmd"]
                }),
            }],
            max_output_tokens: None,
            params: BTreeMap::new(),
            meta: IrMeta {
                stderr_mode: StderrMode::Auto,
                output_mode: Some(OutputMode::Reply),
                cwd: current_cwd.display().to_string(),
                turn_budget: None,
                extra: BTreeMap::new(),
            },
            extra: BTreeMap::new(),
        },
        messages: vec![IrMessage::system(0, &seed_text)],
    };

    // Best-effort run active Layer 2 `pre-context.d/` hooks (`10-agents-md`, `15-memory`, etc.)
    // so imported sessions immediately get project rules, auto-memory, skills, and tips.
    if let Ok(rd) = fs::read_dir(hooks_dir) {
        let mut entries: Vec<(String, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    return None;
                }
                let p = e.path();
                if is_hook_mask_or_non_exec(&p) {
                    return None;
                }
                Some((name, p))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (_name, path) in entries {
            if let Ok(input) = stream.to_jsonl()
                && let Ok(stdout) = run_hook_fail_open(&path, &input, current_cwd)
                && let Ok(updated) = IrStream::from_jsonl(&stdout)
            {
                stream = updated;
            }
        }
    }

    stream
        .messages
        .into_iter()
        .find_map(|m| match m {
            IrMessage::System { text, .. } => Some(text),
            _ => None,
        })
        .unwrap_or(seed_text)
}

fn is_hook_mask_or_non_exec(path: &Path) -> bool {
    crate::platform::is_hook_masked(path) || !crate::platform::is_executable(path)
}

fn run_hook_fail_open(path: &Path, stdin_data: &str, cwd: &Path) -> io::Result<String> {
    let mut child = Command::new(path)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let bytes = stdin_data.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    let status = child.wait()?;
    if status.success() {
        Ok(out)
    } else {
        Err(io::Error::other("hook failed"))
    }
}

pub(crate) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

pub(crate) fn format_imported_tool(
    name: &str,
    args_preview: &str,
    output: Option<&str>,
    is_error: bool,
) -> String {
    let clean_name = name.replace('"', "'");
    let clean_args = single_line_truncate(args_preview, 140).replace('"', "'");
    let err_attr = if is_error { " error=\"true\"" } else { "" };
    match output.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let (body, truncated) = truncate_utf8_bytes(raw, TOOL_OUTPUT_MAX_BYTES);
            let suffix = if truncated { "\n… (truncated)" } else { "" };
            format!(
                "<imported_tool name=\"{clean_name}\" args=\"{clean_args}\"{err_attr}>\n{body}{suffix}\n</imported_tool>"
            )
        }
        None => {
            format!("<imported_tool name=\"{clean_name}\" args=\"{clean_args}\"{err_attr} />")
        }
    }
}

/// Normalize a sequence of turns for universal multi-provider replay:
/// - Drops empty turns
/// - Drops any leading Assistant turns before the first User prompt
/// - Coalesces adjacent same-role turns cleanly with `\n\n`
pub(crate) fn coalesce_turns(raw: Vec<ImportedTurn>) -> Vec<ImportedTurn> {
    let mut out: Vec<ImportedTurn> = Vec::new();
    for mut turn in raw {
        turn.text = turn.text.trim().to_owned();
        if let Some(ref mut r) = turn.reasoning {
            *r = r.trim().to_owned();
            if r.is_empty() {
                turn.reasoning = None;
            }
        }
        if turn.text.is_empty() && turn.reasoning.is_none() {
            continue;
        }
        if out.is_empty() && turn.role != ImportedRole::User {
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.role == turn.role
        {
            if !turn.text.is_empty() {
                if !last.text.is_empty() {
                    last.text.push_str("\n\n");
                }
                last.text.push_str(&turn.text);
            }
            if let Some(r) = turn.reasoning {
                match last.reasoning {
                    Some(ref mut prev) => {
                        prev.push_str("\n\n");
                        prev.push_str(&r);
                    }
                    None => last.reasoning = Some(r),
                }
            }
            if !turn.ts.is_empty() {
                last.ts = turn.ts;
            }
            if let Some(u) = turn.usage {
                match last.usage {
                    Some(ref mut prev) => {
                        prev.input_tokens = prev.input_tokens.saturating_add(u.input_tokens);
                        prev.output_tokens = prev.output_tokens.saturating_add(u.output_tokens);
                        prev.cached_tokens = match (prev.cached_tokens, u.cached_tokens) {
                            (Some(a), Some(b)) => Some(a.saturating_add(b)),
                            (Some(a), None) => Some(a),
                            (None, Some(b)) => Some(b),
                            (None, None) => None,
                        };
                    }
                    None => last.usage = Some(u),
                }
            }
        } else {
            out.push(turn);
        }
    }
    out
}

pub(crate) fn single_line_truncate(raw: &str, max_chars: usize) -> String {
    workbench_proto::truncate_single_line(raw, max_chars)
}

pub(crate) fn normalize_title(raw: &str, fallback: &str) -> String {
    let clean = single_line_truncate(raw, 72);
    if clean.is_empty() {
        fallback.to_owned()
    } else {
        clean
    }
}

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const ZSTD_SKIPPABLE_MAGIC_MASK: u32 = 0xFFFF_FFF0;
const ZSTD_SKIPPABLE_MAGIC_BASE: u32 = 0x184D_2A50;

/// Streaming Zstandard reader supporting concatenated standard frames and skippable frames
/// (RFC 8878 §3.1.2) on top of single-frame `ruzstd::StreamingDecoder`.
struct MultiFrameZstdReader {
    decoder: Option<ruzstd::StreamingDecoder<BufReader<File>, ruzstd::FrameDecoder>>,
    inner: Option<BufReader<File>>,
}

impl MultiFrameZstdReader {
    fn new(inner: BufReader<File>) -> io::Result<Self> {
        let mut reader = Self {
            decoder: None,
            inner: Some(inner),
        };
        reader.advance_frame()?;
        Ok(reader)
    }

    fn advance_frame(&mut self) -> io::Result<bool> {
        let mut inner = if let Some(dec) = self.decoder.take() {
            dec.into_inner()
        } else if let Some(r) = self.inner.take() {
            r
        } else {
            return Ok(false);
        };

        loop {
            let buf = inner.fill_buf()?;
            if buf.is_empty() {
                self.inner = Some(inner);
                return Ok(false);
            }
            let mut magic = [0u8; 4];
            if buf.len() >= 4 {
                magic.copy_from_slice(&buf[..4]);
            } else {
                use std::io::Seek;
                let pos = inner.stream_position()?;
                inner.read_exact(&mut magic)?;
                inner.seek(io::SeekFrom::Start(pos))?;
            }
            let magic_le = u32::from_le_bytes(magic);
            if (magic_le & ZSTD_SKIPPABLE_MAGIC_MASK) == ZSTD_SKIPPABLE_MAGIC_BASE {
                let mut hdr = [0u8; 8];
                inner.read_exact(&mut hdr)?;
                let skip_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
                let mut limited = (&mut inner).take(skip_len);
                let skipped = io::copy(&mut limited, &mut io::sink())?;
                if skipped < skip_len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated zstd skippable frame",
                    ));
                }
                continue;
            }
            let dec = ruzstd::StreamingDecoder::new(inner)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            self.decoder = Some(dec);
            return Ok(true);
        }
    }
}

impl Read for MultiFrameZstdReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let Some(dec) = self.decoder.as_mut() else {
                return Ok(0);
            };
            let n = dec.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if !self.advance_frame()? {
                return Ok(0);
            }
        }
    }
}

/// Open a plain or Zstd-compressed (single-frame, multi-frame, or skippable-frame) transcript.
pub(crate) fn open_maybe_zstd_reader(path: &Path) -> io::Result<Box<dyn BufRead>> {
    let mut f = File::open(path)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    drop(f);
    let file = File::open(path)?;
    let magic_le = u32::from_le_bytes(magic);
    let is_zstd = n == 4
        && (magic == ZSTD_MAGIC
            || (magic_le & ZSTD_SKIPPABLE_MAGIC_MASK) == ZSTD_SKIPPABLE_MAGIC_BASE);
    if is_zstd {
        let dec = MultiFrameZstdReader::new(BufReader::with_capacity(64 * 1024, file))?;
        Ok(Box::new(BufReader::with_capacity(64 * 1024, dec)))
    } else {
        Ok(Box::new(BufReader::with_capacity(64 * 1024, file)))
    }
}

/// Strip Windows extended-length verbatim path prefixes (`\\?\C:\...` -> `C:\...`).
pub(crate) fn strip_windows_verbatim_prefix(raw: &str) -> std::borrow::Cow<'_, str> {
    workbench_proto::strip_windows_verbatim_prefix(raw)
}

pub(crate) fn cwd_matches(session_cwd: Option<&str>, current_cwd: &Path) -> bool {
    let Some(s) = session_cwd else {
        return false;
    };
    let clean = strip_windows_verbatim_prefix(s);
    if crate::session::normalize_cwd_str(clean.as_ref())
        == crate::session::normalize_cwd_str(&current_cwd.to_string_lossy())
    {
        return true;
    }
    let sp = fs::canonicalize(Path::new(clean.as_ref()))
        .unwrap_or_else(|_| PathBuf::from(clean.as_ref()));
    let cp = fs::canonicalize(current_cwd).unwrap_or_else(|_| current_cwd.to_path_buf());
    sp == cp
}

pub(crate) fn file_mtime_epoch_and_rfc3339(path: &Path) -> (i64, String) {
    let secs = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (secs, epoch_to_rfc3339(secs))
}

pub(crate) fn parse_rfc3339_epoch(ts: &str) -> Option<i64> {
    workbench_proto::parse_rfc3339_unix(ts)
}

pub(crate) fn epoch_to_rfc3339(secs: i64) -> String {
    workbench_proto::unix_secs_to_rfc3339(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::resolve_anix_bin;

    #[test]
    fn all_three_adapters_parse_and_produce_fsck_valid_tree_wal() {
        let tmp = std::env::temp_dir().join(format!("anix-import-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // 1. Claude Code sample (tree parentUuid + sidechain ignored + tool_use/tool_result paired)
        let claude_path = tmp.join("claude-demo.jsonl");
        let claude_jsonl = [
            r#"{"type":"ai-title","aiTitle":"Fix auth bug","sessionId":"cc-1"}"#,
            r#"{"type":"user","uuid":"u1","parentUuid":null,"isSidechain":false,"cwd":"/tmp/repo","timestamp":"2026-11-27T10:00:00Z","sessionId":"cc-1","message":{"role":"user","content":"Check auth.rs"}}"#,
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","isSidechain":false,"timestamp":"2026-11-27T10:00:02Z","sessionId":"cc-1","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Inspect auth.rs first","signature":"sig123"},{"type":"tool_use","id":"tu1","name":"Read","input":{"file_path":"src/auth.rs"}}]}}"#,
            r#"{"type":"user","uuid":"u2","parentUuid":"a1","isSidechain":false,"timestamp":"2026-11-27T10:00:03Z","sessionId":"cc-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"fn verify() -> bool { true }"}]}}"#,
            r#"{"type":"assistant","uuid":"a2","parentUuid":"u2","isSidechain":false,"timestamp":"2026-11-27T10:00:05Z","sessionId":"cc-1","message":{"role":"assistant","content":[{"type":"text","text":"`verify()` always returns true."}]}}"#,
            r#"{"type":"assistant","uuid":"side1","parentUuid":"u1","isSidechain":true,"timestamp":"2026-11-27T10:00:06Z","sessionId":"cc-1","message":{"role":"assistant","content":[{"type":"text","text":"SIDECHAIN MUST BE IGNORED"}]}}"#,
        ]
        .join("\n");
        fs::write(&claude_path, claude_jsonl).unwrap();
        let cc = load_external_session(&claude_path, None).expect("claude parses");
        assert_eq!(cc.source, ImportSource::Claude);
        assert_eq!(cc.title, "Fix auth bug");
        assert_eq!(cc.turns.len(), 2);
        assert!(cc.turns[1].text.contains("<imported_tool name=\"Read\""));
        assert!(cc.turns[1].text.contains("verify()"));
        assert!(!cc.turns[1].text.contains("SIDECHAIN"));

        // 2. Codex CLI sample
        let codex_path = tmp.join("rollout-2026-11-27-codex.jsonl");
        let codex_jsonl = [
            r#"{"timestamp":"2026-11-27T11:00:00Z","type":"session_meta","payload":{"id":"cx-1","cwd":"/tmp/repo","timestamp":"2026-11-27T11:00:00Z"}}"#,
            r#"{"timestamp":"2026-11-27T11:00:01Z","type":"turn_context","payload":{"model":"gpt-5-codex","cwd":"/tmp/repo"}}"#,
            r#"{"timestamp":"2026-11-27T11:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Run tests"}]}}"#,
            r#"{"timestamp":"2026-11-27T11:00:03Z","type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"exec_command","arguments":"{\"cmd\":\"cargo test\"}"}}"#,
            r#"{"timestamp":"2026-11-27T11:00:04Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"test result: ok."}}"#,
            r#"{"timestamp":"2026-11-27T11:00:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"All tests passed."}]}}"#,
        ]
        .join("\n");
        fs::write(&codex_path, codex_jsonl).unwrap();
        let cx = load_external_session(&codex_path, None).expect("codex parses");
        assert_eq!(cx.source, ImportSource::Codex);
        assert_eq!(cx.model.as_deref(), Some("gpt-5-codex"));
        assert_eq!(cx.turns.len(), 2);
        assert!(
            cx.turns[1]
                .text
                .contains("<imported_tool name=\"exec_command\"")
        );
        assert!(cx.turns[1].text.contains("All tests passed."));

        // 3. Antigravity sample
        let agy_dir = tmp.join("brain-abc/.system_generated/logs");
        fs::create_dir_all(&agy_dir).unwrap();
        let agy_path = agy_dir.join("transcript.jsonl");
        let agy_jsonl = [
            r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-11-27T12:00:00Z","content":"<USER_REQUEST>\nSummarize Cargo.toml\n</USER_REQUEST>"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-11-27T12:00:02Z","model":"gemini-pro","thinking":"Read Cargo.toml","tool_calls":[{"name":"read_file","args":{"Path":"/tmp/Cargo.toml"}}]}"#,
            r#"{"step_index":2,"type":"GENERIC","created_at":"2026-11-27T12:00:03Z","content":"[package]\nname = \"demo\""}"#,
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","created_at":"2026-11-27T12:00:04Z","model":"gemini-pro","content":"The package is named `demo`."}"#,
        ]
        .join("\n");
        fs::write(&agy_path, agy_jsonl).unwrap();
        let agy = load_external_session(&agy_path, None).expect("antigravity parses");
        assert_eq!(agy.source, ImportSource::Antigravity);
        assert_eq!(agy.turns.len(), 2);
        assert_eq!(agy.turns[0].text, "Summarize Cargo.toml");
        assert!(
            agy.turns[1]
                .text
                .contains("<imported_tool name=\"read_file\"")
        );
        assert!(agy.turns[1].text.contains("demo"));

        // 4. Write Tree WAL and verify against real `anix fsck` if `anix` is available.
        if let Ok(anix_bin) = resolve_anix_bin(None) {
            let wal_out = tmp.join("imported.wal");
            let empty_hooks = tmp.join("empty-hooks");
            fs::create_dir_all(&empty_hooks).unwrap();
            let leaf = write_imported_wal(
                &wal_out,
                "s-import-test",
                "Base test prompt",
                &tmp,
                &empty_hooks,
                "msh",
                &cc,
                &anix_bin,
            )
            .expect("write_imported_wal + anix fsck must succeed");
            assert_eq!(leaf, 4); // 1=SessionInit, 2=System, 3=User, 4=Assistant
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn antigravity_discover_preserves_full_uuid_for_acp_session_load() {
        let tmp =
            std::env::temp_dir().join(format!("anix-agy-discover-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let full_uuid = "ab74856c-1ce4-4746-9725-48a9262b850c";
        let logs_dir = tmp
            .join(".gemini/antigravity-cli/brain")
            .join(full_uuid)
            .join(".system_generated/logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let transcript = logs_dir.join("transcript.jsonl");
        let content = [
            r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-12-06T01:00:00Z","content":"<USER_REQUEST>\nHello ACP\n</USER_REQUEST>"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-06T01:00:02Z","content":"Hi there!"}"#,
        ]
        .join("\n");
        fs::write(&transcript, content).unwrap();

        let discovered = discover_all_sessions(&tmp, &tmp, Some(ImportSource::Antigravity));
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].id, full_uuid);
        assert_eq!(discovered[0].title, "Hello ACP");

        // Annotation pbtxt title (`annotations/<uuid>.pbtxt`) takes precedence over raw first prompt.
        let annotations_dir = tmp.join(".gemini/antigravity-cli/annotations");
        fs::create_dir_all(&annotations_dir).unwrap();
        fs::write(
            annotations_dir.join(format!("{full_uuid}.pbtxt")),
            "title:\"anix-hive-dev\"  plan_execute:true\n",
        )
        .unwrap();
        let discovered_titled = discover_all_sessions(&tmp, &tmp, Some(ImportSource::Antigravity));
        assert_eq!(discovered_titled[0].title, "anix-hive-dev");

        let loaded = load_external_session(&transcript, Some(ImportSource::Antigravity))
            .expect("load antigravity with annotation title");
        assert_eq!(loaded.title, "anix-hive-dev");

        assert_eq!(
            antigravity::parse_pbtxt_title(
                r#"title:"查看 \"Spark\" 狀態"  last_user_view_time:{seconds:1}"#
            )
            .as_deref(),
            Some("查看 \"Spark\" 狀態")
        );
        assert_eq!(
            antigravity::decode_file_uri("file:///Users/wenl/my%20works/anix").as_deref(),
            Some("/Users/wenl/my works/anix")
        );
        assert_eq!(
            antigravity::decode_file_uri("file:///C:/Users/demo/repo").as_deref(),
            Some("C:/Users/demo/repo")
        );

        // Also discover Antigravity Desktop App sessions under `~/.gemini/antigravity/brain`
        // including Windows drive-letter `cwd:` hints.
        let desktop_uuid = "2eac9c54-73da-4182-a847-ab5e7295c7fc";
        let desktop_logs = tmp
            .join(".gemini/antigravity/brain")
            .join(desktop_uuid)
            .join(".system_generated/logs");
        fs::create_dir_all(&desktop_logs).unwrap();
        let desktop_transcript = desktop_logs.join("transcript.jsonl");
        let desktop_content = [
            r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-12-09T09:00:00Z","content":"Active Workspaces:\n- D:\\luthics\\stone\n<USER_REQUEST>\nDesktop chat\n</USER_REQUEST>"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-09T09:00:02Z","content":"Desktop reply!"}"#,
        ]
        .join("\n");
        fs::write(&desktop_transcript, desktop_content).unwrap();

        let both = discover_all_sessions(&tmp, &tmp, Some(ImportSource::Antigravity));
        assert_eq!(both.len(), 2);
        let desktop_entry = both
            .iter()
            .find(|s| s.id == desktop_uuid)
            .expect("desktop session discovered");
        assert_eq!(desktop_entry.title, "Desktop chat");
        assert_eq!(desktop_entry.cwd.as_deref(), Some(r"D:\luthics\stone"));
        assert_eq!(
            find_agy_transcript(&tmp, desktop_uuid).as_deref(),
            Some(desktop_transcript.as_path())
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    fn wrap_zstd_raw_frame(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        // RFC 8878 Zstandard magic + FHD=0x00 (no FCS/checksum/dict) + Window_Descriptor=0x20
        out.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x20]);
        // Single last raw block: Last_Block=1, Block_Type=0 (Raw), Block_Size=payload.len()
        let hdr = ((payload.len() as u32) << 3) | 1;
        out.extend_from_slice(&[hdr as u8, (hdr >> 8) as u8, (hdr >> 16) as u8]);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn codex_desktop_zst_session_index_and_guardian_filter() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-import-codex-zst-{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let codex_dir = tmp.join(".codex");
        let sessions_dir = codex_dir.join("sessions/2026/12/10");
        let archived_dir = codex_dir.join("archived_sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::create_dir_all(&archived_dir).unwrap();

        // 1. Codex Desktop session_index.jsonl with human-friendly thread_name & updated_at
        let index_lines = [
            r#"{"id":"thread-zst-001","thread_name":"排查 Java 分支拉取缓慢","updated_at":"2026-12-10T10:15:00Z"}"#,
            r#"{"id":"thread-arch-002","thread_name":"对比 Strata 与 PSV","updated_at":"2026-12-09T08:00:00Z"}"#,
            r#"{"id":"thread-guardian-999","thread_name":"Guardian review","updated_at":"2026-12-10T11:00:00Z"}"#,
        ]
        .join("\n");
        fs::write(codex_dir.join("session_index.jsonl"), index_lines).unwrap();

        // 2. Active `.jsonl.zst` rollout in `~/.codex/sessions/2026/12/10/`
        let zst_jsonl = [
            r#"{"timestamp":"2026-12-10T10:00:00Z","type":"session_meta","payload":{"id":"thread-zst-001","cwd":"/Users/demo/Axen","source":"vscode"}}"#,
            r#"{"timestamp":"2026-12-10T10:00:01Z","type":"turn_context","payload":{"model":"gpt-5.4","cwd":"/Users/demo/Axen"}}"#,
            r#"{"timestamp":"2026-12-10T10:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"看看为什么 git pull 很慢"}]}}"#,
            r#"{"timestamp":"2026-12-10T10:00:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"排查完成，是代理超时导致的。"}]}}"#,
        ]
        .join("\n");
        let zst_path = sessions_dir.join("rollout-2026-12-10-thread-zst-001.jsonl.zst");
        fs::write(&zst_path, wrap_zstd_raw_frame(zst_jsonl.as_bytes())).unwrap();

        // 3. Archived `.jsonl.zst` rollout in `~/.codex/archived_sessions/`
        let arch_jsonl = [
            r#"{"timestamp":"2026-12-09T07:50:00Z","type":"session_meta","payload":{"id":"thread-arch-002","cwd":"/Users/demo/MaaS","source":"vscode"}}"#,
            r#"{"timestamp":"2026-12-09T07:51:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"对比 Strata 和 PSV 架构"}]}}"#,
            r#"{"timestamp":"2026-12-09T07:52:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"主要差异在控制面与调度粒度。"}]}}"#,
        ]
        .join("\n");
        let arch_path = archived_dir.join("rollout-2026-12-09-thread-arch-002.jsonl.zst");
        fs::write(&arch_path, wrap_zstd_raw_frame(arch_jsonl.as_bytes())).unwrap();

        // 4. Internal Guardian subagent rollout (must be filtered out from discovery)
        let guardian_jsonl = [
            r#"{"timestamp":"2026-12-10T11:00:00Z","type":"session_meta","payload":{"id":"thread-guardian-999","cwd":"/Users/demo/Axen","parent_thread_id":"thread-zst-001","source":{"subagent":{"other":"guardian"}}}}"#,
            r#"{"timestamp":"2026-12-10T11:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"The following is the Codex agent history whose request you are assessing."}]}}"#,
            r#"{"timestamp":"2026-12-10T11:00:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"{\"risk_level\":\"low\"}"}]}}"#,
        ]
        .join("\n");
        fs::write(
            sessions_dir.join("rollout-2026-12-10-guardian.jsonl"),
            guardian_jsonl,
        )
        .unwrap();

        let discovered = discover_all_sessions(
            &tmp,
            Path::new("/Users/demo/Axen"),
            Some(ImportSource::Codex),
        );
        assert_eq!(
            discovered.len(),
            2,
            "expected 2 user sessions, guardian filtered out: {discovered:#?}"
        );

        let active = discovered
            .iter()
            .find(|s| s.id == "thread-zst-001")
            .expect("active .jsonl.zst session discovered");
        assert_eq!(active.title, "排查 Java 分支拉取缓慢");
        assert_eq!(active.updated_at, "2026-12-10T10:15:00Z");
        assert_eq!(active.cwd.as_deref(), Some("/Users/demo/Axen"));
        assert_eq!(active.turn_count, 2);
        assert!(active.matches_cwd);

        let archived = discovered
            .iter()
            .find(|s| s.id == "thread-arch-002")
            .expect("archived .jsonl.zst session discovered");
        assert_eq!(archived.title, "对比 Strata 与 PSV");
        assert_eq!(archived.cwd.as_deref(), Some("/Users/demo/MaaS"));
        assert_eq!(archived.turn_count, 2);

        // Verify loading the `.jsonl.zst` conversation parses turns & title accurately
        let loaded = load_external_session(&zst_path, None).expect("load zst codex rollout");
        assert_eq!(loaded.source, ImportSource::Codex);
        assert_eq!(loaded.original_id, "thread-zst-001");
        assert_eq!(loaded.title, "排查 Java 分支拉取缓慢");
        assert_eq!(loaded.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(loaded.turns.len(), 2);
        assert_eq!(loaded.turns[0].text, "看看为什么 git pull 很慢");
        assert_eq!(loaded.turns[1].text, "排查完成，是代理超时导致的。");

        // Cache file must be persisted under the isolated temp home and serve hits while still
        // picking up fresh `session_index.jsonl` renames AND invalidating when a rollout grows.
        assert!(cache::cache_path_for_home(&tmp).is_file());
        let plain_path = sessions_dir.join("rollout-2026-12-10-live.jsonl");
        let live_v1 = [
            r#"{"timestamp":"2026-12-10T12:00:00Z","type":"session_meta","payload":{"id":"thread-live-003","cwd":"/Users/demo/Axen"}}"#,
            r#"{"timestamp":"2026-12-10T12:00:01Z","type":"turn_context","payload":{"model":"gpt-6.3-astra"}}"#,
            r#"{"timestamp":"2026-12-10T12:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"first q"}]}}"#,
            r#"{"timestamp":"2026-12-10T12:00:03Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"first a"}]}}"#,
        ]
        .join("\n");
        fs::write(&plain_path, &live_v1).unwrap();
        let d2 = discover_all_sessions(
            &tmp,
            Path::new("/Users/demo/Axen"),
            Some(ImportSource::Codex),
        );
        assert_eq!(
            d2.iter()
                .find(|s| s.id == "thread-live-003")
                .unwrap()
                .turn_count,
            2
        );

        // Append a second user/assistant exchange -> cache stamp changes -> turn_count updates to 4.
        let live_v2 = format!(
            "{live_v1}\n{}\n{}",
            r#"{"timestamp":"2026-12-10T12:01:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"second q"}]}}"#,
            r#"{"timestamp":"2026-12-10T12:01:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"second a"}]}}"#,
        );
        fs::write(&plain_path, &live_v2).unwrap();
        // Also rename `thread-zst-001` in `session_index.jsonl` without touching the `.zst` file.
        let idx_path = tmp.join(".codex/session_index.jsonl");
        let mut idx_text = fs::read_to_string(&idx_path).unwrap();
        idx_text.push_str(
            "\n{\"id\":\"thread-zst-001\",\"thread_name\":\"重命名后的标题\",\"updated_at\":\"2026-12-11T00:00:00Z\"}\n",
        );
        fs::write(&idx_path, idx_text).unwrap();

        let d3 = discover_all_sessions(
            &tmp,
            Path::new("/Users/demo/OtherCwd"),
            Some(ImportSource::Codex),
        );
        let live = d3.iter().find(|s| s.id == "thread-live-003").unwrap();
        assert_eq!(live.turn_count, 4);
        assert!(!live.matches_cwd);
        let renamed = d3.iter().find(|s| s.id == "thread-zst-001").unwrap();
        assert_eq!(renamed.title, "重命名后的标题");
        assert_eq!(renamed.turn_count, 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn dsh_discovers_and_loads_zstd_v4_sessions_with_projcache() {
        let tmp = std::env::temp_dir().join(format!("anix-dsh-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let dsh_dir = tmp.join(".dsh");
        let sess_id = "session-9e7594fb-6b51-4099-8865-30dccd062b37";
        let sess_dir = dsh_dir
            .join("sessions")
            .join("--C-Users-Demo-workspace--")
            .join(sess_id);
        let cache_dir = dsh_dir
            .join("storages")
            .join("session_projcache")
            .join("sessions");
        fs::create_dir_all(&sess_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        let projcache = r#"{
            "version": 7,
            "record": {
                "identity": {
                    "formatVersion": 4,
                    "createdAt": 1796002804244,
                    "cwd": "C:\\Users\\Demo\\workspace"
                },
                "rows": {
                    "title": { "ver": 1, "seq": 50, "val": "Playwright-cli 查看飞书链接" },
                    "titleInput": {
                        "ver": 3,
                        "seq": 50,
                        "val": { "first": { "seq": 9, "text": "查看飞书链接" }, "count": 4 }
                    },
                    "tokenUsage": {
                        "ver": 2,
                        "seq": 50,
                        "val": {
                            "totals": {
                                "uncachedInputTokens": 1200,
                                "outputTokens": 450,
                                "cacheReadTokens": 8000
                            }
                        }
                    },
                    "contextPressure": {
                        "ver": 5,
                        "seq": 50,
                        "val": {
                            "surfaceTokens": 9200,
                            "contextWindow": 1048576,
                            "pressureTokens": 9650
                        }
                    }
                }
            }
        }"#;
        fs::write(cache_dir.join(format!("{sess_id}.json")), projcache).unwrap();

        let dsh_jsonl = [
            r#"{"type":"session","version":4,"id":"session-9e7594fb-6b51-4099-8865-30dccd062b37","createdAt":1796002804244,"cwd":"C:\\Users\\Demo\\workspace","isSeeded":false,"delegationDepth":0,"agentPreset":"standard"}"#,
            r#"{"type":"model/selection","seq":3,"time":1796267550987,"data":{"provider":"deepseek-account","model":"deepseek-flash","reasoningEffort":"high"}}"#,
            r#"{"type":"user/message","seq":9,"time":1796267555963,"data":{"content":[{"type":"text","text":"playwright-cli 查看飞书链接"}],"source":{"kind":"user"},"role":"user"}}"#,
            r#"{"type":"assistant/message","seq":20,"time":1796267557747,"data":{"turn":1,"step":1,"message":{"role":"assistant","content":[{"type":"reasoning","text":"先检查 playwright-cli 是否可用。"},{"type":"text","text":"正在检查环境。"}]}}}"#,
            r#"{"type":"tool/call","seq":21,"time":1796267557748,"data":{"turn":1,"step":1,"callId":"call_1","name":"pwsh","arguments":"{\"command\":\"Get-Command playwright-cli\"}"}}"#,
            r#"{"type":"tool/result","seq":24,"time":1796267559508,"data":{"turn":1,"step":1,"message":{"role":"tool","toolCallId":"call_1","content":[{"type":"text","text":"playwright-cli.ps1"}]}}}"#,
            r#"{"type":"assistant/message","seq":25,"time":1796267560508,"data":{"turn":1,"step":2,"message":{"role":"assistant","content":[{"type":"text","text":"已经查看完成。"}]}}}"#,
        ]
        .join("\n");
        let zstd_path = sess_dir.join("session.v4.jsonl.zstd");
        fs::write(&zstd_path, wrap_zstd_raw_frame(dsh_jsonl.as_bytes())).unwrap();

        let discovered = discover_all_sessions(
            &tmp,
            Path::new(r"C:\Users\Demo\workspace"),
            Some(ImportSource::Dsh),
        );
        assert_eq!(
            discovered.len(),
            1,
            "expected 1 dsh session: {discovered:#?}"
        );
        assert_eq!(discovered[0].source, ImportSource::Dsh);
        assert_eq!(discovered[0].id, sess_id);
        assert_eq!(discovered[0].title, "Playwright-cli 查看飞书链接");
        assert_eq!(discovered[0].model.as_deref(), Some("deepseek-flash"));
        assert_eq!(discovered[0].turn_count, 4);

        assert_eq!(
            find_dsh_session_file(&tmp, sess_id).as_deref(),
            Some(zstd_path.as_path())
        );

        let tel = inspect_dsh_session_telemetry(&tmp, sess_id);
        assert_eq!(tel.model.as_deref(), Some("deepseek-flash"));
        assert_eq!(tel.effort.as_deref(), Some("high"));
        assert_eq!(tel.context_tokens, Some(9650));
        assert_eq!(tel.context_window, Some(1_048_576));
        assert_eq!(tel.input_tokens, 9200);
        assert_eq!(tel.cached_tokens, 8000);
        assert_eq!(tel.output_tokens, 450);

        let loaded = load_external_session(&zstd_path, None).expect("load dsh zstd session");
        assert_eq!(loaded.source, ImportSource::Dsh);
        assert_eq!(loaded.title, "Playwright-cli 查看飞书链接");
        assert_eq!(loaded.model.as_deref(), Some("deepseek-flash"));
        assert_eq!(loaded.turns.len(), 2);
        assert_eq!(loaded.turns[0].text, "playwright-cli 查看飞书链接");
        assert_eq!(
            loaded.turns[1].reasoning.as_deref(),
            Some("先检查 playwright-cli 是否可用。")
        );
        assert!(
            loaded.turns[1]
                .text
                .contains("<imported_tool name=\"pwsh\"")
        );
        assert!(loaded.turns[1].text.contains("playwright-cli.ps1"));
        assert!(loaded.turns[1].text.contains("已经查看完成。"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
