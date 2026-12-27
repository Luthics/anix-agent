//! Crash-atomic active-turn checkpoint (`inflight.json`) and restart auto-resume guardrails.
//!
//! Every session (Always-On Bot or regular interactive/ACP session) writes a tiny atomic
//! `<session_dir>/inflight.json` checkpoint whenever it enters `busy` for a turn, and clears it
//! once the turn completes or is explicitly cancelled by a human. On graceful `Engine::shutdown()`,
//! any still-busy checkpoint is stamped with [`InflightShutdownReason::DaemonRestart`] and flushed
//! to disk before workers are torn down; on `SIGKILL` or process crash, the unclosed file remains
//! on disk and is interpreted as [`InflightShutdownReason::UnexpectedCrash`].
//!
//! Upon daemon startup, recovery evaluates every unclosed checkpoint through three strict safety
//! guardrails:
//! 1. **Crash-loop circuit breaker**: a single `turn_id` may auto-resume at most
//!    `max_resume_attempts` times (default `2`); exceeding the limit halts auto-resume and emits
//!    an `interrupt`-level alert.
//! 2. **Staleness TTL guard**: if the interruption is older than `stale_after_secs` (default
//!    `1800` = 30m), recovery does not blindly resume and instead notifies the human to confirm.
//! 3. **Strict user-cancel isolation**: turns interrupted by human Stop / `SIGINT` / cancel API
//!    are marked `interrupted_by_user = true` and cleared, and are NEVER auto-resumed.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::AgentConfig;
use crate::session::{ensure_dir_0700, now_rfc3339};

/// Filename written inside each persisted `<session_dir>/` while a turn is active.
pub const INFLIGHT_FILE_NAME: &str = "inflight.json";

/// Default maximum automatic resume attempts for the same logical `turn_id` (Guardrail #1).
pub const DEFAULT_INFLIGHT_MAX_RESUME_ATTEMPTS: u32 = 2;

/// Default maximum age (seconds) before an interrupted turn is considered stale (Guardrail #2: 30m).
pub const DEFAULT_INFLIGHT_STALE_SECS: u64 = 1800;

/// Default startup settle buffer (seconds) before firing restart auto-resume wakes.
pub const DEFAULT_INFLIGHT_STARTUP_DELAY_SECS: u64 = 4;

/// Environment variable overriding [`DEFAULT_INFLIGHT_STARTUP_DELAY_SECS`] (e.g. `0` in tests).
pub const ENV_INFLIGHT_STARTUP_DELAY_SECS: &str = "ANIX_INFLIGHT_STARTUP_DELAY_SECS";

/// Maximum Unicode scalar characters kept in [`InflightTurnRecord::prompt_summary`].
pub const MAX_INFLIGHT_PROMPT_SUMMARY_CHARS: usize = 240;

fn default_record_version() -> u8 {
    1
}

fn default_worker_id() -> String {
    "main".to_owned()
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Reason an inflight turn remained unclosed when the previous daemon process exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InflightShutdownReason {
    /// Clean `Engine::shutdown()` (`SIGTERM`, Ctrl-C, `anix-agent daemon restart`, `daemon stop`).
    DaemonRestart,
    /// Process terminated abruptly (`SIGKILL`, crash, OOM, power loss) without clean shutdown stamp.
    UnexpectedCrash,
}

impl InflightShutdownReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DaemonRestart => "daemon_restart",
            Self::UnexpectedCrash => "unexpected_crash",
        }
    }
}

/// Logical turn identity carried across an automatic restart-resume submission so the resumed
/// turn preserves the original `turn_id`, `resume_attempts`, and `prompt_summary` for accurate
/// crash-loop circuit breaking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InflightResumeCarry {
    pub turn_id: String,
    pub resume_attempts: u32,
    pub prompt_summary: String,
    pub started_at_unix: i64,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

/// Crash-atomic active-turn checkpoint persisted at `<session_dir>/inflight.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InflightTurnRecord {
    #[serde(default = "default_record_version")]
    pub version: u8,
    /// Stable logical turn ID preserved across auto-resume attempts of the same interrupted turn.
    pub turn_id: String,
    pub session_id: String,
    /// Owning Always-On Bot ID when this session belongs to a Bot (`None` for regular sessions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default = "default_worker_id")]
    pub worker_id: String,
    /// Unix timestamp (seconds) when the original turn entered `busy`.
    pub started_at_unix: i64,
    /// Human-readable RFC3339 timestamp when the original turn entered `busy`.
    pub started_at: String,
    /// Unix timestamp (seconds) stamped during clean shutdown (used as staleness reference when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted_at_unix: Option<i64>,
    /// Bounded single-line summary of the user/event prompt that started this turn.
    pub prompt_summary: String,
    /// Origin label (`"human"`, `"bot:<id>"`, `"workflow:<run>"`, `"agent"`, `"subagent"`).
    pub source: String,
    /// Number of automatic restart-resume attempts already executed for `turn_id`.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub resume_attempts: u32,
    /// `true` when explicitly cancelled by the human (Stop / `SIGINT` / cancel API).
    /// Guardrail #3: NEVER auto-resume when `true`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub interrupted_by_user: bool,
    /// Set by `Engine::shutdown()` while still busy; `None` implies unexpected crash / `SIGKILL`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_reason: Option<InflightShutdownReason>,
    /// Optional Maildir `BotEnvelope` ID already enqueued in `inbox/new/` for this recovery attempt,
    /// preventing duplicate increments if the daemon restarts again before the bot claims it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_resume_event_id: Option<String>,
    /// `true` once recovery has permanently halted (e.g. circuit-breaker or stale notice emitted).
    #[serde(default, skip_serializing_if = "is_false")]
    pub recovery_exhausted: bool,
}

impl InflightTurnRecord {
    /// Construct a fresh checkpoint for a newly started turn (or preserve carried-over identity
    /// when `resume_carry` is supplied by restart auto-resume).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        turn_id: impl Into<String>,
        session_id: impl Into<String>,
        bot_id: Option<String>,
        worker_id: impl Into<String>,
        prompt_text: &str,
        source: impl Into<String>,
        now_unix: i64,
        resume_carry: Option<InflightResumeCarry>,
    ) -> Self {
        match resume_carry {
            Some(carry) => Self {
                version: 1,
                turn_id: carry.turn_id,
                session_id: session_id.into(),
                bot_id: carry.bot_id.or(bot_id),
                worker_id: worker_id.into(),
                started_at_unix: carry.started_at_unix,
                started_at: carry.started_at,
                interrupted_at_unix: None,
                prompt_summary: carry.prompt_summary,
                source: source.into(),
                resume_attempts: carry.resume_attempts,
                interrupted_by_user: false,
                shutdown_reason: None,
                pending_resume_event_id: None,
                recovery_exhausted: false,
            },
            None => Self {
                version: 1,
                turn_id: turn_id.into(),
                session_id: session_id.into(),
                bot_id,
                worker_id: worker_id.into(),
                started_at_unix: now_unix,
                started_at: now_rfc3339(),
                interrupted_at_unix: None,
                prompt_summary: summarize_prompt_for_inflight(prompt_text),
                source: source.into(),
                resume_attempts: 0,
                interrupted_by_user: false,
                shutdown_reason: None,
                pending_resume_event_id: None,
                recovery_exhausted: false,
            },
        }
    }

    /// Build a [`InflightResumeCarry`] for the next auto-resume attempt (`next_attempt`).
    pub fn to_resume_carry(&self, next_attempt: u32) -> InflightResumeCarry {
        InflightResumeCarry {
            turn_id: self.turn_id.clone(),
            resume_attempts: next_attempt,
            prompt_summary: self.prompt_summary.clone(),
            started_at_unix: self.started_at_unix,
            started_at: self.started_at.clone(),
            bot_id: self.bot_id.clone(),
        }
    }

    /// Effective interruption timestamp used for staleness checks (`interrupted_at_unix` if
    /// stamped during clean shutdown, falling back to `started_at_unix` after an abrupt crash).
    pub fn reference_timestamp_unix(&self) -> i64 {
        self.interrupted_at_unix.unwrap_or(self.started_at_unix)
    }

    /// Effective shutdown reason (`DaemonRestart` when explicitly stamped, else `UnexpectedCrash`).
    pub fn effective_shutdown_reason(&self) -> InflightShutdownReason {
        self.shutdown_reason
            .unwrap_or(InflightShutdownReason::UnexpectedCrash)
    }
}

/// Configurable recovery policy governing all three safety guardrails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InflightRecoveryPolicy {
    /// Master switch for auto-resuming regular non-Bot sessions (default: `true`).
    pub auto_resume_sessions: bool,
    /// Master switch for auto-resuming Always-On Bot sessions (default: `true`).
    pub auto_resume_bots: bool,
    /// Guardrail #1: maximum automatic resume attempts per `turn_id` (default: `2`).
    pub max_resume_attempts: u32,
    /// Guardrail #2: maximum elapsed seconds before treating an interrupted turn as stale (default: `1800`).
    pub stale_after_secs: u64,
    /// Startup settle buffer before firing recovery wakeups (default: `4`).
    pub startup_delay_secs: u64,
}

impl Default for InflightRecoveryPolicy {
    fn default() -> Self {
        Self {
            auto_resume_sessions: true,
            auto_resume_bots: true,
            max_resume_attempts: DEFAULT_INFLIGHT_MAX_RESUME_ATTEMPTS,
            stale_after_secs: DEFAULT_INFLIGHT_STALE_SECS,
            startup_delay_secs: resolve_startup_delay_secs(),
        }
    }
}

impl InflightRecoveryPolicy {
    /// Derive runtime policy from persistent [`AgentConfig`] plus optional startup-delay env override.
    pub fn from_agent_config(cfg: &AgentConfig) -> Self {
        Self {
            auto_resume_sessions: cfg.auto_resume_sessions,
            auto_resume_bots: cfg.auto_resume_bots,
            max_resume_attempts: cfg.inflight_max_resume_attempts,
            stale_after_secs: cfg.inflight_stale_secs,
            startup_delay_secs: resolve_startup_delay_secs(),
        }
    }
}

fn resolve_startup_delay_secs() -> u64 {
    std::env::var(ENV_INFLIGHT_STARTUP_DELAY_SECS)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|s| s.min(60))
        .unwrap_or(DEFAULT_INFLIGHT_STARTUP_DELAY_SECS)
}

/// Deterministic decision produced by [`evaluate_inflight_recovery`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InflightRecoveryDecision {
    /// Proceed with automatic resume (`next_attempt` is in `1..=policy.max_resume_attempts`).
    AutoResume {
        next_attempt: u32,
        reason: InflightShutdownReason,
        elapsed_secs: u64,
    },
    /// Guardrail #3: Turn was cancelled by a human — silently clear, NEVER auto-resume.
    SkipUserCancelled,
    /// Auto-resume is disabled globally or via per-session/per-bot override (`auto_resume = false`).
    SkipDisabled,
    /// Checkpoint was already resolved/exhausted on an earlier boot.
    SkipAlreadyExhausted,
    /// Guardrail #1: `resume_attempts >= max_resume_attempts` — stop auto-resuming & alert human.
    CircuitBreakerTripped { attempts: u32, max_attempts: u32 },
    /// Guardrail #2: Interruption age exceeds `stale_after_secs` — notify human instead of blindly resuming.
    StaleExpired {
        elapsed_secs: u64,
        stale_after_secs: u64,
    },
}

/// Pure policy evaluator applying all three safety guardrails in strict priority order:
/// 1. User cancellation (`SkipUserCancelled`) & prior exhaustion (`SkipAlreadyExhausted`)
/// 2. Global / per-session opt-out (`SkipDisabled`)
/// 3. Crash-loop circuit breaker (`CircuitBreakerTripped`)
/// 4. Staleness TTL expiration (`StaleExpired`)
/// 5. Otherwise `AutoResume` with `next_attempt = rec.resume_attempts + 1`.
pub fn evaluate_inflight_recovery(
    rec: &InflightTurnRecord,
    is_bot: bool,
    per_target_auto_resume: Option<bool>,
    policy: &InflightRecoveryPolicy,
    now_unix: i64,
) -> InflightRecoveryDecision {
    // Guardrail #3: Strict user-cancel isolation always wins first.
    if rec.interrupted_by_user {
        return InflightRecoveryDecision::SkipUserCancelled;
    }
    if rec.recovery_exhausted {
        return InflightRecoveryDecision::SkipAlreadyExhausted;
    }

    let enabled = per_target_auto_resume.unwrap_or(if is_bot {
        policy.auto_resume_bots
    } else {
        policy.auto_resume_sessions
    });
    if !enabled {
        return InflightRecoveryDecision::SkipDisabled;
    }

    // Guardrail #1: Crash-loop circuit breaker (`max_resume_attempts == 0` disables retries cleanly).
    if rec.resume_attempts >= policy.max_resume_attempts {
        return InflightRecoveryDecision::CircuitBreakerTripped {
            attempts: rec.resume_attempts,
            max_attempts: policy.max_resume_attempts,
        };
    }

    // Guardrail #2: Staleness TTL check.
    let elapsed_secs = now_unix
        .saturating_sub(rec.reference_timestamp_unix())
        .max(0) as u64;
    if policy.stale_after_secs > 0 && elapsed_secs > policy.stale_after_secs {
        return InflightRecoveryDecision::StaleExpired {
            elapsed_secs,
            stale_after_secs: policy.stale_after_secs,
        };
    }

    InflightRecoveryDecision::AutoResume {
        next_attempt: rec.resume_attempts.saturating_add(1),
        reason: rec.effective_shutdown_reason(),
        elapsed_secs,
    }
}

/// Path to `<session_dir>/inflight.json`.
pub fn inflight_path(session_dir: &Path) -> PathBuf {
    session_dir.join(INFLIGHT_FILE_NAME)
}

/// Atomically persist `inflight.json` inside `session_dir` (write temp + sync + rename).
pub fn save_inflight_turn(session_dir: &Path, rec: &InflightTurnRecord) -> io::Result<()> {
    ensure_dir_0700(session_dir)?;
    let path = inflight_path(session_dir);
    let tmp = session_dir.join(format!(
        "{INFLIGHT_FILE_NAME}.tmp.{}.{}",
        std::process::id(),
        &Uuid::new_v4().simple().to_string()[..8]
    ));
    let payload = serde_json::to_vec_pretty(rec)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)?;
    f.write_all(&payload)?;
    let _ = f.sync_all();
    drop(f);
    fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Read `<session_dir>/inflight.json` if present and valid.
pub fn load_inflight_turn(session_dir: &Path) -> Option<InflightTurnRecord> {
    let raw = fs::read_to_string(inflight_path(session_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Remove `<session_dir>/inflight.json` (succeeds silently if already absent).
pub fn clear_inflight_turn(session_dir: &Path) -> io::Result<()> {
    match fs::remove_file(inflight_path(session_dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Crash-safe user-cancel marker (Guardrail #3): if an inflight checkpoint exists on disk, first
/// atomically stamp `interrupted_by_user = true` and then remove `inflight.json`. Even an instant
/// crash between the two operations guarantees the turn can NEVER be auto-resumed.
pub fn mark_inflight_user_cancelled_and_clear(session_dir: &Path) {
    if let Some(mut existing) = load_inflight_turn(session_dir) {
        existing.interrupted_by_user = true;
        let _ = save_inflight_turn(session_dir, &existing);
    }
    let _ = clear_inflight_turn(session_dir);
}

/// Scan `<sessions_root>/*/inflight.json` AND multi-project `<sessions_root>/*/*/inflight.json`
/// and return every valid unclosed checkpoint together with its owning session directory.
pub fn scan_inflight_turns(sessions_root: &Path) -> Vec<(PathBuf, InflightTurnRecord)> {
    let Ok(entries) = fs::read_dir(sessions_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if inflight_path(&dir).is_file() {
            if let Some(rec) = load_inflight_turn(&dir) {
                out.push((dir, rec));
            }
            continue;
        }
        // Multi-project layout: `<sessions_root>/<project_slug>/<session_id>/inflight.json`.
        if let Ok(children) = fs::read_dir(&dir) {
            for child in children.flatten() {
                let sdir = child.path();
                if sdir.is_dir()
                    && inflight_path(&sdir).is_file()
                    && let Some(rec) = load_inflight_turn(&sdir)
                {
                    out.push((sdir, rec));
                }
            }
        }
    }
    out.sort_by_key(|(_, r)| r.started_at_unix);
    out
}

/// Produce a clean single-line bounded summary (`<= 240` chars) of a prompt for `inflight.json`.
/// Strips any leading `<anix-ctx ...>...</anix-ctx>` or `<anix-ref ...>...</anix-ref>` wrapper tags.
pub fn summarize_prompt_for_inflight(raw: &str) -> String {
    let mut s = raw.trim();
    loop {
        if let Some(rest) = strip_leading_xml_block(s, "anix-ctx")
            .or_else(|| strip_leading_xml_block(s, "anix-ref"))
        {
            s = rest.trim_start();
        } else {
            break;
        }
    }
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "(empty prompt)".to_owned();
    }
    let char_count = collapsed.chars().count();
    if char_count <= MAX_INFLIGHT_PROMPT_SUMMARY_CHARS {
        return collapsed;
    }
    let truncated: String = collapsed
        .chars()
        .take(MAX_INFLIGHT_PROMPT_SUMMARY_CHARS.saturating_sub(1))
        .collect();
    format!("{truncated}…")
}

fn strip_leading_xml_block<'a>(input: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    if !input.starts_with(&open) {
        return None;
    }
    let close = format!("</{tag}>");
    let end = input.find(&close)?;
    Some(&input[end + close.len()..])
}

/// Format elapsed seconds into a compact human-readable duration (e.g. `45s`, `12m`, `1h 05m`).
pub fn format_elapsed_compact(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Build the ultra-concise (2-sentence) recovery prompt enqueued into an Always-On Bot's Maildir
/// inbox when resuming an interrupted turn after a daemon restart or crash.
pub fn format_bot_crash_resume_prompt(
    rec: &InflightTurnRecord,
    next_attempt: u32,
    max_attempts: u32,
    reason: InflightShutdownReason,
    _elapsed_secs: u64,
) -> String {
    let cause = match reason {
        InflightShutdownReason::DaemonRestart => "a daemon restart",
        InflightShutdownReason::UnexpectedCrash => "an unexpected daemon exit",
    };
    let bot_label = rec.bot_id.as_deref().unwrap_or("bot");
    format!(
        "Previous turn (`{}`) was interrupted by {cause} (auto-resume {next_attempt}/{max_attempts}); background commands/subtasks may have been terminated. Verify current state and recent `bot say` output for `{bot_label}` (restart any needed tasks), then continue from the breakpoint.",
        rec.turn_id,
    )
}

/// Build the ultra-concise (2-sentence) recovery prompt delivered to a regular (non-Bot) session
/// when auto-resuming an interrupted turn after a daemon restart or crash.
pub fn format_session_crash_resume_prompt(
    rec: &InflightTurnRecord,
    next_attempt: u32,
    max_attempts: u32,
    reason: InflightShutdownReason,
    _elapsed_secs: u64,
) -> String {
    let cause = match reason {
        InflightShutdownReason::DaemonRestart => "a daemon restart",
        InflightShutdownReason::UnexpectedCrash => "an unexpected daemon exit",
    };
    format!(
        "Previous turn (`{}`) was interrupted by {cause} (auto-resume {next_attempt}/{max_attempts}); background commands/subtasks may have been terminated. Verify current state (restart any needed tasks) and continue from the breakpoint.",
        rec.turn_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(started_at: i64) -> InflightTurnRecord {
        InflightTurnRecord {
            version: 1,
            turn_id: "turn_001".to_owned(),
            session_id: "s-abc1234567".to_owned(),
            bot_id: Some("anix-agent".to_owned()),
            worker_id: "main".to_owned(),
            started_at_unix: started_at,
            started_at: "2026-12-28T00:00:00Z".to_owned(),
            interrupted_at_unix: Some(started_at + 10),
            prompt_summary: "Implement --drain and inflight auto-resume".to_owned(),
            source: "human".to_owned(),
            resume_attempts: 0,
            interrupted_by_user: false,
            shutdown_reason: Some(InflightShutdownReason::DaemonRestart),
            pending_resume_event_id: None,
            recovery_exhausted: false,
        }
    }

    #[test]
    fn atomic_save_load_scan_and_clear_round_trip() {
        let root = std::env::temp_dir().join(format!("anix-inflight-{}", Uuid::new_v4().simple()));
        let s1 = root.join("s-111");
        let s2 = root.join("proj-a").join("s-222");
        fs::create_dir_all(&s1).unwrap();
        fs::create_dir_all(&s2).unwrap();

        let rec = sample_record(1_700_000_000);
        let mut rec2 = sample_record(1_700_000_050);
        rec2.session_id = "s-222".to_owned();
        save_inflight_turn(&s1, &rec).unwrap();
        save_inflight_turn(&s2, &rec2).unwrap();
        assert_eq!(load_inflight_turn(&s1).as_ref(), Some(&rec));
        assert_eq!(load_inflight_turn(&s2).as_ref(), Some(&rec2));

        let scanned = scan_inflight_turns(&root);
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].0, s1);
        assert_eq!(scanned[1].0, s2);

        clear_inflight_turn(&s1).unwrap();
        clear_inflight_turn(&s2).unwrap();
        assert!(load_inflight_turn(&s1).is_none());
        assert!(scan_inflight_turns(&root).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn guardrail_1_circuit_breaker_halts_after_max_attempts() {
        let policy = InflightRecoveryPolicy {
            auto_resume_sessions: true,
            auto_resume_bots: true,
            max_resume_attempts: 2,
            stale_after_secs: 1800,
            startup_delay_secs: 0,
        };
        let mut rec = sample_record(1_700_000_000);
        let now = 1_700_000_020;

        // Attempt 0 -> AutoResume(1)
        assert_eq!(
            evaluate_inflight_recovery(&rec, true, None, &policy, now),
            InflightRecoveryDecision::AutoResume {
                next_attempt: 1,
                reason: InflightShutdownReason::DaemonRestart,
                elapsed_secs: 10,
            }
        );

        // Attempt 1 -> AutoResume(2)
        rec.resume_attempts = 1;
        assert_eq!(
            evaluate_inflight_recovery(&rec, true, None, &policy, now),
            InflightRecoveryDecision::AutoResume {
                next_attempt: 2,
                reason: InflightShutdownReason::DaemonRestart,
                elapsed_secs: 10,
            }
        );

        // Attempt 2 -> CircuitBreakerTripped
        rec.resume_attempts = 2;
        assert_eq!(
            evaluate_inflight_recovery(&rec, true, None, &policy, now),
            InflightRecoveryDecision::CircuitBreakerTripped {
                attempts: 2,
                max_attempts: 2,
            }
        );
    }

    #[test]
    fn guardrail_2_stale_ttl_blocks_blind_resume() {
        let policy = InflightRecoveryPolicy {
            auto_resume_sessions: true,
            auto_resume_bots: true,
            max_resume_attempts: 2,
            stale_after_secs: 1800,
            startup_delay_secs: 0,
        };
        let rec = sample_record(1_700_000_000); // interrupted_at = 1_700_000_010

        // Exactly at boundary (1800s) -> still eligible.
        assert!(matches!(
            evaluate_inflight_recovery(&rec, false, None, &policy, 1_700_001_810),
            InflightRecoveryDecision::AutoResume { next_attempt: 1, .. }
        ));

        // 1 second past boundary (1801s) -> StaleExpired.
        assert_eq!(
            evaluate_inflight_recovery(&rec, false, None, &policy, 1_700_001_811),
            InflightRecoveryDecision::StaleExpired {
                elapsed_secs: 1801,
                stale_after_secs: 1800,
            }
        );
    }

    #[test]
    fn guardrail_3_user_cancelled_never_resumes_and_clears_disk() {
        let policy = InflightRecoveryPolicy::default();
        let mut rec = sample_record(1_700_000_000);
        rec.interrupted_by_user = true;

        assert_eq!(
            evaluate_inflight_recovery(&rec, true, Some(true), &policy, 1_700_000_015),
            InflightRecoveryDecision::SkipUserCancelled
        );

        let dir = std::env::temp_dir().join(format!("anix-cancel-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let active = sample_record(1_700_000_000);
        save_inflight_turn(&dir, &active).unwrap();
        mark_inflight_user_cancelled_and_clear(&dir);
        assert!(load_inflight_turn(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn opt_out_policy_respects_global_and_per_session_overrides() {
        let mut policy = InflightRecoveryPolicy::default();
        policy.auto_resume_sessions = false;
        let mut rec = sample_record(1_700_000_000);
        rec.bot_id = None;
        rec.shutdown_reason = None; // simulate SIGKILL / unexpected crash
        rec.interrupted_at_unix = None;

        // Global disabled for regular sessions -> SkipDisabled.
        assert_eq!(
            evaluate_inflight_recovery(&rec, false, None, &policy, 1_700_000_020),
            InflightRecoveryDecision::SkipDisabled
        );
        // Explicit per-session opt-in overrides global false and detects UnexpectedCrash.
        assert_eq!(
            evaluate_inflight_recovery(&rec, false, Some(true), &policy, 1_700_000_020),
            InflightRecoveryDecision::AutoResume {
                next_attempt: 1,
                reason: InflightShutdownReason::UnexpectedCrash,
                elapsed_secs: 20,
            }
        );
        // Explicit per-bot opt-out overrides global true.
        assert_eq!(
            evaluate_inflight_recovery(&rec, true, Some(false), &policy, 1_700_000_020),
            InflightRecoveryDecision::SkipDisabled
        );
    }

    #[test]
    fn resume_carry_preserves_turn_id_and_attempts_and_prompts_strip_ctx_tags() {
        let rec = sample_record(1_700_000_000);
        let carry = rec.to_resume_carry(1);
        let resumed = InflightTurnRecord::start(
            "brand_new_msg_id_ignored",
            &rec.session_id,
            None,
            "main",
            "<anix-ctx id=\"core:bot-runtime\" v=\"2\">ignored</anix-ctx>\n\nrecovery wrapper",
            "bot:anix-agent",
            1_700_000_050,
            Some(carry),
        );
        assert_eq!(resumed.turn_id, "turn_001");
        assert_eq!(resumed.resume_attempts, 1);
        assert_eq!(resumed.prompt_summary, rec.prompt_summary);
        assert_eq!(resumed.bot_id.as_deref(), Some("anix-agent"));

        let stripped = summarize_prompt_for_inflight(
            "<anix-ctx id=\"k\" v=\"1\">header</anix-ctx>\n<anix-ref id=\"bot:main\">ref</anix-ref>\n  Fix   busy   resume  ",
        );
        assert_eq!(stripped, "Fix busy resume");

        let bot_prompt = format_bot_crash_resume_prompt(
            &rec,
            1,
            2,
            InflightShutdownReason::DaemonRestart,
            12,
        );
        assert!(bot_prompt.contains("turn_001"));
        assert!(bot_prompt.contains("daemon restart"));
        assert!(bot_prompt.contains("background commands/subtasks"));
        assert!(bot_prompt.contains("anix-agent"));
        assert!(bot_prompt.len() < 320, "recovery prompt must stay concise");

        let sess_prompt = format_session_crash_resume_prompt(
            &rec,
            1,
            2,
            InflightShutdownReason::UnexpectedCrash,
            12,
        );
        assert!(sess_prompt.contains("turn_001"));
        assert!(sess_prompt.contains("background commands/subtasks"));
        assert!(sess_prompt.len() < 280, "session recovery prompt must stay concise");
    }
}
