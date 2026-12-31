//! Headless Layer 3 session and worker runtime state machine (`SessionRuntime` + `WorkerRuntime`).
//!
//! Strictly free of `ratatui` / `crossterm` dependencies so TUI, WebUI, and Desktop clients share
//! the exact same event reduction, telemetry, billing, approval, and timeline logic.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anix_proto::provider::TokenUsage;
use anix_proto::trace::ContextWatermark;

use crate::models::{TurnUsageRecord, now_unix_secs, parse_rfc3339_unix};
use crate::platform::pid_is_alive;
pub use crate::session::detect_upstream_context_compaction;
use crate::session::{
    SessionMeta, effective_import_source, format_provider_model, now_rfc3339, save_session_meta,
};
use crate::wal_view::{
    DetailEntry, load_wal_reported_cost, load_wal_turn_usages, load_wal_usage_summary,
    resolve_resumable_leaf,
};
use crate::worker::{
    PlanStep, PlanStepStatus, TrackedHold, TrackedSubagent, WorkerEvent, WorkerHandle,
    WorkerMessage,
};
use crate::worktree::WorkerIsolation;
pub use workbench_proto::{
    ActiveToolSnapshot, ApprovalPolicy, BackendCapabilities, SessionSnapshot, WorkerSnapshot,
};

use super::approval::ApprovalQueue;
use super::elicitation::ElicitationQueue;
use super::timeline::{
    NoticeSeverity, SnapshotOptions, TIMELINE_JOURNAL_FILE, TimelinePatch, TimelineProjection,
};

/// Active or recently finished shell/tool invocation tracked by a worker.
#[derive(Debug, Clone)]
pub struct ToolRunState {
    pub id: String,
    pub name: String,
    pub cmd: String,
    pub output: Option<String>,
    pub exit_code: Option<i32>,
    pub turn_id: Option<u64>,
    pub started_at: Instant,
    pub duration: Option<Duration>,
    pub backgrounded: bool,
    pub cancellable: bool,
    pub terminal_id: Option<String>,
}

/// Live ACP v2 / async background task tracked on a [`WorkerRuntime`].
#[derive(Debug, Clone)]
pub struct TrackedBackgroundTask {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub cmd: String,
    pub cwd: Option<String>,
    pub status: String,
    pub cancellable: bool,
    pub started_at: Instant,
}

/// Maximum inter-delta silence still counted as continuous streaming decode.
/// Pauses longer than this (rate-limit stalls, silent tool-call JSON buffering, or
/// background waits inside an ACP turn) are excluded from active streaming duration so
/// live and final TPS never collapse to single digits.
const STREAM_GAP_BREAK_MS: u64 = 3_000;

/// Sliding window for live streaming TPS readout.
const LIVE_TPS_WINDOW_MS: u64 = 3_000;

/// Cap on retained delta samples in the live TPS sliding window.
const MAX_LIVE_TPS_SAMPLES: usize = 128;

/// Estimate token count for a streamed text/reasoning chunk using script-aware weights.
///
/// Pure ASCII/Latin/code averages ~3.5 chars/token (preserving existing calibration),
/// while CJK ideographs/kana/hangul average ~0.85 tokens/char across modern BPE tokenizers.
pub fn estimate_stream_tokens(text: &str) -> f64 {
    let mut tokens = 0.0_f64;
    for ch in text.chars() {
        if ch.is_ascii() {
            tokens += 1.0 / 3.5;
        } else if ch >= '\u{2E80}' {
            // CJK Unified Ideographs, Hiragana/Katakana, Hangul, CJK punctuation & fullwidth forms.
            tokens += 0.85;
        } else {
            // Accented Latin, Cyrillic, Greek, symbols.
            tokens += 0.55;
        }
    }
    tokens
}

/// Tracks per-turn & per-cycle LLM throughput (TPS), TTFT, and non-overlapping LLM vs. tool
/// durations so tool execution, interactive approval waits, silent stalls, and ACP multi-tool
/// loops never inflate or drag down live/final throughput telemetry.
#[derive(Debug, Default, Clone)]
pub struct TurnTpsTracker {
    /// Start of the current LLM API request (`LlmRequestStart`).
    llm_req_started_at: Option<Instant>,
    /// Start of current explicit TTFT wait (set on `CycleStart` and `LlmRequestStart`).
    turn_wait_since: Option<Instant>,
    /// Start of post-tool wait after `active_tools` returns to `0` (used to account for
    /// silent ACP tool-only turns without overwriting `last_ttft_ms` on buffered chunks).
    post_tool_wait_since: Option<Instant>,
    /// TTFT measured for the current turn (if any), subtracted from `req_ms` when computing
    /// decode duration for turns with large unstreamed reasoning/tool-call output.
    turn_ttft_ms: Option<u64>,
    /// First TTFT measured in this cycle (used when whole-cycle unstreamed fallback runs).
    cycle_first_ttft_ms: Option<u64>,
    /// Start of the active LLM streaming window (only `Some` while receiving deltas for this turn).
    stream_started_at: Option<Instant>,
    /// Timestamp of the latest received delta in this turn.
    stream_last_delta_at: Option<Instant>,
    /// Active streaming decode duration (ms) in this turn, excluding `>STREAM_GAP_BREAK_MS` stalls.
    turn_active_stream_ms: u64,
    /// Estimated streamed reasoning + text tokens for the current LLM turn only.
    stream_est_tokens: f64,
    /// Recent `(timestamp, est_tokens)` samples for sliding-window live TPS.
    recent_deltas: VecDeque<(Instant, f64)>,
    /// Wall-clock start of the active tool execution span (`active_tools` transitioning `0 -> 1`).
    tool_phase_started_at: Option<Instant>,
    /// Accumulated active streaming decode duration (ms) across turns in this cycle.
    cycle_gen_ms: u64,
    /// Accumulated estimated tokens streamed via deltas across turns in this cycle.
    cycle_stream_tokens: f64,
    /// Accumulated LLM duration (ms) spent in silent tool-call turns (no streamed deltas).
    cycle_silent_llm_ms: u64,
    /// Accumulated LLM request duration (ms) across completed turns in this cycle.
    cycle_llm_ms: u64,
    /// Accumulated non-overlapping wall-clock tool execution duration (ms) in this cycle.
    cycle_tool_ms: u64,
    pub last_ttft_ms: Option<u64>,
    pub last_tps: Option<f64>,
    pub last_llm_ms: Option<u64>,
    pub last_tool_ms: Option<u64>,
    pub last_elapsed_ms: Option<u64>,
}

impl TurnTpsTracker {
    pub fn on_cycle_start(&mut self, now: Instant) {
        self.llm_req_started_at = None;
        self.turn_wait_since = Some(now);
        self.post_tool_wait_since = None;
        self.turn_ttft_ms = None;
        self.cycle_first_ttft_ms = None;
        self.stream_started_at = None;
        self.stream_last_delta_at = None;
        self.turn_active_stream_ms = 0;
        self.stream_est_tokens = 0.0;
        self.recent_deltas.clear();
        self.tool_phase_started_at = None;
        self.cycle_gen_ms = 0;
        self.cycle_stream_tokens = 0.0;
        self.cycle_silent_llm_ms = 0;
        self.cycle_llm_ms = 0;
        self.cycle_tool_ms = 0;
    }

    pub fn on_llm_request_start(&mut self, now: Instant) {
        // Close any dangling tool span defensively before the next LLM request starts.
        if let Some(phase_start) = self.tool_phase_started_at.take() {
            self.cycle_tool_ms = self
                .cycle_tool_ms
                .saturating_add(now.saturating_duration_since(phase_start).as_millis() as u64);
        }
        self.llm_req_started_at = Some(now);
        self.turn_wait_since = Some(now);
        self.post_tool_wait_since = None;
        self.turn_ttft_ms = None;
        self.stream_started_at = None;
        self.stream_last_delta_at = None;
        self.turn_active_stream_ms = 0;
        self.stream_est_tokens = 0.0;
        self.recent_deltas.clear();
    }

    /// Record a streamed text or reasoning chunk using script-aware token weighting.
    pub fn on_stream_text(&mut self, text: &str, now: Instant) {
        let est = estimate_stream_tokens(text);
        if est > 0.0 {
            self.on_stream_tokens(est, now);
        }
    }

    /// Record a streamed delta by raw character count (ASCII ~3.5 chars/token calibration).
    pub fn on_stream_delta(&mut self, char_count: usize, now: Instant) {
        if char_count > 0 {
            self.on_stream_tokens(char_count as f64 / 3.5, now);
        }
    }

    fn on_stream_tokens(&mut self, est_tokens: f64, now: Instant) {
        if let Some(since) = self.turn_wait_since.take() {
            let ttft = now.saturating_duration_since(since).as_millis() as u64;
            self.last_ttft_ms = Some(ttft);
            self.turn_ttft_ms = Some(ttft);
            if self.cycle_first_ttft_ms.is_none() {
                self.cycle_first_ttft_ms = Some(ttft);
            }
        }
        // Clear any pending post-tool wait now that streaming started for the post-tool turn.
        self.post_tool_wait_since = None;

        if self.stream_started_at.is_none() {
            self.stream_started_at = Some(now);
            self.turn_active_stream_ms = 0;
            self.recent_deltas.clear();
        } else if let Some(prev) = self.stream_last_delta_at {
            let dt_ms = now.saturating_duration_since(prev).as_millis() as u64;
            if dt_ms <= STREAM_GAP_BREAK_MS {
                self.turn_active_stream_ms = self.turn_active_stream_ms.saturating_add(dt_ms);
            } else {
                // Exclude multi-second silent stalls from both active decode time and the live
                // sliding window so TPS reflects actual burst throughput rather than stall time.
                self.recent_deltas.clear();
            }
        }
        self.stream_last_delta_at = Some(now);
        self.stream_est_tokens += est_tokens;
        self.recent_deltas.push_back((now, est_tokens));
        self.prune_recent_deltas(now);
    }

    fn prune_recent_deltas(&mut self, now: Instant) {
        let window = Duration::from_millis(LIVE_TPS_WINDOW_MS);
        while self.recent_deltas.len() > 2 {
            let Some(&(front_ts, _)) = self.recent_deltas.front() else {
                break;
            };
            if now.saturating_duration_since(front_ts) > window
                || self.recent_deltas.len() > MAX_LIVE_TPS_SAMPLES
            {
                self.recent_deltas.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn on_llm_response(&mut self, usage: Option<&TokenUsage>, now: Instant) {
        let req_ms = self
            .llm_req_started_at
            .take()
            .map(|t| now.saturating_duration_since(t).as_millis() as u64);
        let had_stream = self.stream_started_at.take().is_some();
        let active_ms = std::mem::take(&mut self.turn_active_stream_ms);
        let wait_ms = self
            .turn_wait_since
            .take()
            .or_else(|| self.post_tool_wait_since.take())
            .map(|t| now.saturating_duration_since(t).as_millis() as u64);
        let turn_ttft = self.turn_ttft_ms.take();
        self.stream_last_delta_at = None;
        let est_tokens = std::mem::take(&mut self.stream_est_tokens);
        self.recent_deltas.clear();

        let turn_req_ms = req_ms
            .or_else(|| had_stream.then_some(active_ms))
            .or(wait_ms);

        let output_tokens = usage.map(effective_output_tokens).unwrap_or(0);
        // Detect turns where the provider emitted substantial unstreamed output (e.g. hidden
        // reasoning tokens or tool-call JSON arguments without text deltas). In those cases
        // dividing all `output_tokens` by a tiny visible-text burst wildly inflates TPS.
        let heavily_unstreamed = output_tokens > 0
            && (est_tokens < 1.0 || (output_tokens as f64) > (est_tokens * 2.5).max(32.0));

        let non_ttft_req_ms = turn_req_ms.map(|r| match turn_ttft {
            Some(ttft) if r > ttft.saturating_add(100) => r - ttft,
            _ => r,
        });

        let turn_gen_ms = if had_stream && active_ms >= 100 && !heavily_unstreamed {
            Some(active_ms)
        } else if heavily_unstreamed {
            non_ttft_req_ms
                .filter(|&r| r > 0)
                .map(|r| r.max(active_ms))
                .or_else(|| (active_ms > 0).then_some(active_ms))
        } else {
            turn_req_ms
                .filter(|&r| r > 0)
                .or_else(|| (active_ms > 0).then_some(active_ms))
        };

        if let Some(r) = turn_req_ms {
            self.cycle_llm_ms = self.cycle_llm_ms.saturating_add(r);
        }
        if had_stream {
            self.cycle_gen_ms = self.cycle_gen_ms.saturating_add(active_ms);
            self.cycle_stream_tokens += est_tokens;
        } else if let Some(r) = turn_req_ms.filter(|&ms| ms > 0) {
            self.cycle_silent_llm_ms = self.cycle_silent_llm_ms.saturating_add(r);
        }

        if output_tokens > 0
            && let Some(ms) = turn_gen_ms
            && ms > 0
        {
            self.last_tps = Some(output_tokens as f64 / (ms as f64 / 1000.0));
        } else if est_tokens >= 2.0 && active_ms >= 250 {
            self.last_tps = Some(est_tokens / (active_ms as f64 / 1000.0));
        }
    }

    pub fn on_tool_start(&mut self, active_tools_before: usize, now: Instant) {
        if let Some(since) = self.turn_wait_since.take() {
            let ttft = now.saturating_duration_since(since).as_millis() as u64;
            self.last_ttft_ms = Some(ttft);
            self.turn_ttft_ms = Some(ttft);
            if self.cycle_first_ttft_ms.is_none() {
                self.cycle_first_ttft_ms = Some(ttft);
            }
        }
        let post_tool_ms = self
            .post_tool_wait_since
            .take()
            .map(|t| now.saturating_duration_since(t).as_millis() as u64);

        // Defensive fallback if a trace stream emits `ToolStart` without a preceding `LlmResponse`
        // (standard for ACP backends): freeze the active stream window immediately so tool time
        // and pre-tool pauses are never counted in TPS.
        let had_stream = self.stream_started_at.take().is_some();
        let active_ms = std::mem::take(&mut self.turn_active_stream_ms);
        self.stream_last_delta_at = None;
        let est_tokens = std::mem::take(&mut self.stream_est_tokens);
        self.recent_deltas.clear();
        self.turn_ttft_ms = None;

        if had_stream {
            self.cycle_gen_ms = self.cycle_gen_ms.saturating_add(active_ms);
            self.cycle_stream_tokens += est_tokens;
            if est_tokens >= 2.0 && active_ms >= 250 {
                self.last_tps = Some(est_tokens / (active_ms as f64 / 1000.0));
            }
        }

        if let Some(req_start) = self.llm_req_started_at.take() {
            let r_ms = now.saturating_duration_since(req_start).as_millis() as u64;
            self.cycle_llm_ms = self.cycle_llm_ms.saturating_add(r_ms);
            if !had_stream && r_ms > 0 {
                self.cycle_silent_llm_ms = self.cycle_silent_llm_ms.saturating_add(r_ms);
            }
        } else if !had_stream && let Some(ms) = post_tool_ms.filter(|&m| m > 0) {
            // ACP multi-tool cycle: a silent tool-only LLM call ran between the previous tool_end
            // and this tool_start without emitting `LlmRequestStart` or text deltas.
            self.cycle_llm_ms = self.cycle_llm_ms.saturating_add(ms);
            self.cycle_silent_llm_ms = self.cycle_silent_llm_ms.saturating_add(ms);
        }

        if active_tools_before == 0 && self.tool_phase_started_at.is_none() {
            self.tool_phase_started_at = Some(now);
        }
    }

    pub fn on_tool_end(&mut self, active_tools_after: usize, now: Instant) {
        if active_tools_after == 0 {
            if let Some(phase_start) = self.tool_phase_started_at.take() {
                self.cycle_tool_ms = self
                    .cycle_tool_ms
                    .saturating_add(now.saturating_duration_since(phase_start).as_millis() as u64);
            }
            // Track post-tool wait separately from `turn_wait_since` so buffered ACP chunks
            // arriving right after `tool_end` do not overwrite real TTFT with fake ~20ms values.
            self.post_tool_wait_since = Some(now);
        }
    }

    pub fn on_cycle_end(
        &mut self,
        cycle_elapsed: Option<Duration>,
        cycle_usage: Option<&TokenUsage>,
        now: Instant,
    ) {
        if let Some(phase_start) = self.tool_phase_started_at.take() {
            self.cycle_tool_ms = self
                .cycle_tool_ms
                .saturating_add(now.saturating_duration_since(phase_start).as_millis() as u64);
        }
        let had_stream = self.stream_started_at.take().is_some();
        let active_ms = std::mem::take(&mut self.turn_active_stream_ms);
        let est_tokens = std::mem::take(&mut self.stream_est_tokens);
        self.recent_deltas.clear();
        if had_stream {
            self.cycle_gen_ms = self.cycle_gen_ms.saturating_add(active_ms);
            self.cycle_stream_tokens += est_tokens;
        }
        if let Some(req_start) = self.llm_req_started_at.take() {
            let r_ms = now.saturating_duration_since(req_start).as_millis() as u64;
            self.cycle_llm_ms = self.cycle_llm_ms.saturating_add(r_ms);
            if !had_stream && r_ms > 0 {
                self.cycle_silent_llm_ms = self.cycle_silent_llm_ms.saturating_add(r_ms);
            }
        } else if !had_stream && let Some(since) = self.post_tool_wait_since.take() {
            let r_ms = now.saturating_duration_since(since).as_millis() as u64;
            if r_ms > 0 {
                self.cycle_llm_ms = self.cycle_llm_ms.saturating_add(r_ms);
                self.cycle_silent_llm_ms = self.cycle_silent_llm_ms.saturating_add(r_ms);
            }
        }

        let total_ms = cycle_elapsed.map(|d| d.as_millis() as u64);
        let tool_ms = self.cycle_tool_ms;
        let llm_ms = if self.cycle_llm_ms > 0 {
            Some(self.cycle_llm_ms)
        } else {
            total_ms.map(|tot| tot.saturating_sub(tool_ms))
        };

        if let Some(tot) = total_ms {
            self.last_elapsed_ms = Some(tot);
        }
        if let Some(llm) = llm_ms {
            self.last_llm_ms = Some(llm);
        }
        self.last_tool_ms = Some(tool_ms);

        let output_tokens = cycle_usage.map(effective_output_tokens).unwrap_or(0);
        if output_tokens > 0 {
            let unstreamed_ratio_high = self.cycle_stream_tokens < 1.0
                || (output_tokens as f64) > (self.cycle_stream_tokens * 2.5).max(32.0);
            let combined_gen_ms = self.cycle_gen_ms.saturating_add(self.cycle_silent_llm_ms);

            let denom_ms = if self.cycle_gen_ms >= 100
                && self.cycle_silent_llm_ms == 0
                && !unstreamed_ratio_high
            {
                // Virtually all output tokens arrived via active deltas: use pure active decode
                // time (excludes TTFT, tool execution, and >3s silent pauses).
                Some(self.cycle_gen_ms)
            } else if unstreamed_ratio_high || self.cycle_silent_llm_ms > 0 {
                // Significant tokens were generated outside visible deltas (ACP multi-tool JSON
                // or hidden thinking): prefer total non-tool LLM time minus first-turn TTFT,
                // bounded below by `combined_gen_ms` so pauses aren't double-excluded.
                let wall_non_tool = total_ms
                    .map(|tot| tot.saturating_sub(tool_ms))
                    .or(llm_ms)
                    .unwrap_or(combined_gen_ms);
                let net_llm = match self.cycle_first_ttft_ms {
                    Some(ttft) if wall_non_tool > ttft.saturating_add(100) => wall_non_tool - ttft,
                    _ => wall_non_tool,
                };
                let d = net_llm.max(combined_gen_ms);
                (d > 0).then_some(d)
            } else {
                llm_ms
                    .filter(|&ms| ms > 0)
                    .or_else(|| (combined_gen_ms > 0).then_some(combined_gen_ms))
            };

            if let Some(ms) = denom_ms {
                self.last_tps = Some(output_tokens as f64 / (ms as f64 / 1000.0));
            }
        }

        self.turn_wait_since = None;
        self.post_tool_wait_since = None;
        self.turn_ttft_ms = None;
        self.stream_started_at = None;
        self.stream_last_delta_at = None;
        self.turn_active_stream_ms = 0;
        self.stream_est_tokens = 0.0;
        self.llm_req_started_at = None;
        self.tool_phase_started_at = None;
    }

    pub fn on_abort_or_idle(&mut self) {
        self.turn_wait_since = None;
        self.post_tool_wait_since = None;
        self.turn_ttft_ms = None;
        self.stream_started_at = None;
        self.stream_last_delta_at = None;
        self.turn_active_stream_ms = 0;
        self.stream_est_tokens = 0.0;
        self.recent_deltas.clear();
        self.llm_req_started_at = None;
        self.tool_phase_started_at = None;
    }

    pub fn live_tps(
        &self,
        busy: bool,
        has_active_tools: bool,
        awaiting_approval: bool,
    ) -> Option<f64> {
        if busy
            && !has_active_tools
            && !awaiting_approval
            && self.stream_started_at.is_some()
            && self.recent_deltas.len() >= 2
        {
            let first_ts = self.recent_deltas.front().map(|(t, _)| *t)?;
            let last_ts = self.recent_deltas.back().map(|(t, _)| *t)?;
            let secs = last_ts.saturating_duration_since(first_ts).as_secs_f64();
            let est_tokens: f64 = self.recent_deltas.iter().map(|(_, tok)| *tok).sum();
            if secs >= 0.25 && est_tokens >= 2.0 {
                return Some(est_tokens / secs);
            }
        }
        self.last_tps
    }
}

fn effective_output_tokens(u: &TokenUsage) -> u64 {
    if u.output_tokens > 0 {
        u.output_tokens
    } else {
        u.reasoning_tokens.unwrap_or(0)
    }
}

/// Apply per-turn `LlmResponse` telemetry live to a worker's session usage, context watermark,
/// and turn counter so UIs stay accurate throughout long multi-tool cycles before `CycleEnd`
/// arrives with the kernel's authoritative snapshot.
pub fn apply_live_llm_response_stats(
    session_usage: &mut TokenUsage,
    session_cost_usd: &mut Option<f64>,
    context: &mut Option<ContextWatermark>,
    fallback_max_tokens: u32,
    total_turns: &mut u64,
    cycle_turns_seen: &mut u64,
    usage: Option<&TokenUsage>,
) {
    *total_turns = total_turns.saturating_add(1);
    *cycle_turns_seen = cycle_turns_seen.saturating_add(1);
    if let Some(u) = usage {
        session_usage.add_assign(u);
        if let Some(c) = u.cost.filter(|v| v.is_finite() && *v >= 0.0) {
            *session_cost_usd = Some(session_cost_usd.unwrap_or(0.0) + c);
        }
        let ctx_tokens = u.input_tokens.saturating_add(u.output_tokens);
        if ctx_tokens > 0 {
            let max_tokens = context
                .as_ref()
                .map(|c| c.max_tokens)
                .filter(|&m| m > 0)
                .unwrap_or(if fallback_max_tokens > 0 {
                    fallback_max_tokens
                } else {
                    256_000
                });
            *context = Some(ContextWatermark {
                tokens: ctx_tokens,
                max_tokens,
            });
        }
    }
}

/// Reconcile `CycleEnd.turns` against turns already counted live on `LlmResponse` so turns are
/// neither missed (when a trace omits `llm_response`) nor double-counted.
pub fn reconcile_cycle_end_turns(
    total_turns: &mut u64,
    cycle_turns_seen: &mut u64,
    reported_turns: u32,
) {
    let remaining = u64::from(reported_turns).saturating_sub(*cycle_turns_seen);
    *total_turns = total_turns.saturating_add(remaining);
    *cycle_turns_seen = 0;
}

/// A user prompt queued while a worker is busy, awaiting either lossless mid-turn native steering
/// (`InboxSteered`) or natural next-turn pickup (`CycleStart`).
#[derive(Debug, Clone)]
pub struct QueuedPrompt {
    pub id: String,
    pub origin: workbench_proto::PromptOrigin,
    pub preview: String,
    pub display: String,
    pub media: Vec<workbench_proto::TimelineMedia>,
    pub custom_notice: Option<String>,
}

/// Pure, UI-agnostic runtime state of one supervised worker (`anix` or `anix-acp bridge`).
#[derive(Debug)]
pub struct WorkerRuntime {
    pub handle: WorkerHandle,
    pub streaming_reasoning: String,
    pub receiving_reasoning: bool,
    pub compacting: bool,
    pub turn_reply_buf: String,
    pub last_assistant_reply: String,
    pub active_tools: Vec<ToolRunState>,
    pub background_tasks: Vec<TrackedBackgroundTask>,
    pub active_subagents: Vec<TrackedSubagent>,
    /// Direct OS PID of a non-mux ACP server subprocess reported via `run_start.acp_pid`.
    pub acp_child_pid: Option<u32>,
    pub plan_steps: Vec<PlanStep>,
    /// Whether `plan_steps` received a `PlanUpdate` during the active non-compact cycle.
    pub plan_touched_this_cycle: bool,
    /// Consecutive completed non-compact cycles that ended without updating `plan_steps`.
    pub plan_untouched_cycles: u8,
    pub isolation: WorkerIsolation,
    pub awaiting_user_cycle: bool,
    pub awaiting_compact: bool,
    pub active_cycle_running: bool,
    pub busy_since: Option<Instant>,
    /// Timestamp of the last observed worker activity (used for idle ACP worker sleep).
    pub last_activity_at: Instant,
    pub interrupt_sent_at: Option<Instant>,
    pub tps: TurnTpsTracker,
    pub total_turns: u64,
    /// Turns already counted live via `LlmResponse` within the active cycle (reconciled on `CycleEnd`).
    pub cycle_turns_seen: u64,
    pub total_tools: u64,
    pub last_exit_code: Option<i32>,
    pub queued_prompts: Vec<QueuedPrompt>,
    /// Message IDs of `PromptDelivery::Steer` prompts already committed directly into `timeline`
    /// on submit (bypassing `queued_prompts`) and awaiting worker confirmation via `InboxSteered`
    /// or fallback `CycleStart`. Never serialized into `WorkersUpdated.queued_prompts`.
    pub in_flight_steers: Vec<String>,
    /// Raw Maildir prompt envelopes `(message_id, raw_content)` held in memory while an ACP
    /// permission-pool switch (e.g. exiting `agy-yolo` Turbo) is waiting for the active turn to
    /// finish, so queued work never runs on the outgoing pool and is re-delivered after respawn.
    pub held_maildir_envelopes: Vec<(Option<String>, String)>,
    pub detail_log: Vec<DetailEntry>,
    /// Per-turn LLM usage records (with timestamps & model identity) for accurate tiered /
    /// time-scheduled / expression billing across turns.
    pub turn_usage_log: Vec<TurnUsageRecord>,
}

impl WorkerRuntime {
    pub fn new(mut handle: WorkerHandle) -> Self {
        // Pre-seed resumed session stats directly from WAL so UIs reflect prior usage immediately
        // on frame 1 (overridden authoritatively once `RunStart` arrives).
        let (wal_usage, wal_ctx) =
            load_wal_usage_summary(&handle.spec.wal_path, handle.current_leaf);
        if wal_usage.input_tokens > 0 || wal_usage.output_tokens > 0 {
            handle.session_usage = wal_usage;
        }
        handle.session_cost_usd = load_wal_reported_cost(&handle.spec.wal_path);
        let turn_usage_log = load_wal_turn_usages(
            &handle.spec.wal_path,
            handle.current_leaf,
            handle.spec.provider.as_deref(),
            handle.spec.model.as_deref().unwrap_or(""),
        );
        if let Some(tokens) = wal_ctx {
            handle.context = Some(ContextWatermark {
                tokens,
                max_tokens: handle.spec.max_tokens.unwrap_or(256_000),
            });
        }
        let is_acp_boot = handle.spec.acp_profile.is_some();
        if is_acp_boot {
            handle.busy = true;
        }
        Self {
            handle,
            streaming_reasoning: String::new(),
            receiving_reasoning: false,
            compacting: false,
            turn_reply_buf: String::new(),
            last_assistant_reply: String::new(),
            active_tools: Vec::new(),
            background_tasks: Vec::new(),
            active_subagents: Vec::new(),
            acp_child_pid: None,
            plan_steps: Vec::new(),
            plan_touched_this_cycle: false,
            plan_untouched_cycles: 0,
            isolation: WorkerIsolation::Shared,
            awaiting_user_cycle: false,
            awaiting_compact: false,
            active_cycle_running: false,
            busy_since: is_acp_boot.then(Instant::now),
            last_activity_at: Instant::now(),
            interrupt_sent_at: None,
            tps: TurnTpsTracker::default(),
            total_turns: 0,
            cycle_turns_seen: 0,
            total_tools: 0,
            last_exit_code: None,
            queued_prompts: Vec::new(),
            in_flight_steers: Vec::new(),
            held_maildir_envelopes: Vec::new(),
            detail_log: Vec::new(),
            turn_usage_log,
        }
    }

    /// Whether this worker still has unconsumed inbox prompts (`queued_prompts` or
    /// already-rendered `in_flight_steers`) so idle/sleep/drain checks never treat it as idle.
    pub fn has_pending_inbox_prompts(&self) -> bool {
        !self.queued_prompts.is_empty() || !self.in_flight_steers.is_empty()
    }

    pub fn push_detail(&mut self, entry: DetailEntry) {
        self.detail_log.push(entry);
        if self.detail_log.len() > 60 {
            self.detail_log.drain(0..self.detail_log.len() - 60);
        }
    }

    /// Drain buffered streaming reasoning into `detail_log` (if non-empty) and return it.
    pub fn take_streaming_reasoning_to_detail(&mut self) -> String {
        let reasoning = std::mem::take(&mut self.streaming_reasoning);
        if !reasoning.trim().is_empty() {
            self.push_detail(DetailEntry::Thought {
                ts: now_rfc3339(),
                text: reasoning.clone(),
            });
        }
        reasoning
    }

    pub fn snapshot(
        &self,
        worker_id: &str,
        now: Instant,
        awaiting_approval: bool,
        model_label: Option<String>,
    ) -> WorkerSnapshot {
        WorkerSnapshot {
            worker_id: worker_id.to_owned(),
            alive: self.handle.alive,
            busy: self.handle.busy,
            compacting: self.compacting,
            receiving_reasoning: self.receiving_reasoning,
            provider: self.handle.current_provider.clone(),
            model: self.handle.current_model.clone(),
            model_label,
            current_leaf: self.handle.current_leaf,
            session_usage: self.handle.session_usage,
            session_cost_usd: self.handle.session_cost_usd,
            context: self.handle.context,
            total_turns: self.total_turns,
            total_tools: self.total_tools,
            last_exit_code: self.last_exit_code,
            live_tps: self.tps.live_tps(
                self.handle.busy,
                !self.active_tools.is_empty(),
                awaiting_approval,
            ),
            last_ttft_ms: self.tps.last_ttft_ms,
            active_tools: self
                .active_tools
                .iter()
                .map(|t| ActiveToolSnapshot {
                    id: t.id.clone(),
                    name: t.name.clone(),
                    cmd: t.cmd.clone(),
                    elapsed_ms: now.saturating_duration_since(t.started_at).as_millis() as u64,
                    category: workbench_proto::tool_norm::classify_tool_name(&t.name, false),
                    backgrounded: t.backgrounded,
                    cancellable: t.cancellable,
                    terminal_id: t.terminal_id.clone(),
                })
                .collect(),
            background_tasks: self
                .background_tasks
                .iter()
                .map(|t| workbench_proto::BackgroundTaskSnapshot {
                    id: t.id.clone(),
                    kind: t.kind.clone(),
                    title: t.title.clone(),
                    cmd: t.cmd.clone(),
                    cwd: t.cwd.clone(),
                    status: t.status.clone(),
                    cancellable: t.cancellable,
                    elapsed_ms: now.saturating_duration_since(t.started_at).as_millis() as u64,
                })
                .collect(),
            plan_steps: self.plan_steps.clone(),
            queued_prompts: self
                .queued_prompts
                .iter()
                .map(|q| workbench_proto::QueuedPromptSnapshot {
                    id: q.id.clone(),
                    text: q.display.clone(),
                    origin: q.origin.clone(),
                })
                .collect(),
            active_holds_count: self.handle.holds.len(),
            active_subagents_count: self.active_subagents.len(),
            active_subagents: self
                .active_subagents
                .iter()
                .map(|s| workbench_proto::ActiveSubagentSnapshot {
                    id: s.id.clone(),
                    pid: s.pid,
                    agent: s.agent.clone(),
                    model: s.model.clone(),
                    task: s.task.clone(),
                    is_async: s.is_async,
                    elapsed_ms: now.saturating_duration_since(s.started_at).as_millis() as u64,
                })
                .collect(),
        }
    }
}

/// UI-agnostic side effects emitted by [`SessionRuntime::apply_worker_event`].
///
/// Any frontend (Ratatui inline TUI, Axum WebSocket server, Tauri Desktop) consumes these effects
/// without re-implementing trace state transitions.
#[derive(Debug)]
pub enum RuntimeEffect {
    /// Reset any frontend-local incremental text streamer (e.g. TUI `MarkdownStreamer`) for a worker.
    ResetTextStream { worker_id: String },
    /// Push a newly arrived assistant text delta to a frontend-local streamer.
    TextDelta { worker_id: String, text: String },
    /// Flush buffered reasoning + assistant text stream for a worker (e.g. before `ToolStart` or at `CycleEnd`).
    FlushTextStream {
        worker_id: String,
        reasoning: String,
        add_trailing_blank: bool,
    },
    /// Background (non-focused) worker completed a cycle; frontend may display a concise summary.
    BackgroundCycleDone {
        worker_id: String,
        reason: String,
        turns: u32,
        reply_preview: String,
    },
    /// A tool execution finished; frontend may render a completed tool card.
    ToolCompleted {
        worker_id: String,
        tool: ToolRunState,
    },
    /// Record a canonical `<provider>/<model>` entry in host MRU state.
    RecordRecentModel { canonical: String },
    /// Persist discovered ACP profile model & effort options for cold sessions / New Session modal.
    CacheAcpProfileModels {
        profile: String,
        available_models: Vec<String>,
        model_options: Vec<workbench_proto::ModelOptionInfo>,
        available_thought_levels: Vec<String>,
    },
    /// Persist `SessionMeta` to disk if the session has been materialized.
    PersistMeta,
    /// Emit a semantic notice line to the UI.
    Notice {
        severity: NoticeSeverity,
        text: String,
    },
    /// Trigger an OS/terminal user notification after a long cycle.
    NotifyCycleDone {
        worker_id: String,
        elapsed: Duration,
    },
    /// ACP `session/load` replayed historical turns ready for UI display.
    AcpSessionReplayed { messages: Vec<(String, String)> },
    /// A worker process exited; frontend/host should report and finalize its worktree isolation.
    WorkerExited {
        worker_id: String,
        exit_code: i32,
        isolation: WorkerIsolation,
    },
    /// Queued approvals were auto-resolved after an ACP `run_start` reconciled session policy.
    ApprovalsDrained { approval_ids: Vec<String> },
}

/// Output of reducing a single [`WorkerMessage`] against [`SessionRuntime`].
#[derive(Debug, Default)]
pub struct WorkerEventOutcome {
    /// False if the message belonged to a stale/replaced `instance_id` and was ignored.
    pub accepted: bool,
    /// True when `meta.updated_at` was bumped by throttled activity tracking (signals sidebar refresh).
    pub activity_touched: bool,
    /// Incremental timeline patches for live WebUI / Desktop / attach sync.
    pub patches: Vec<TimelinePatch>,
    /// UI-agnostic side effects for the active frontend to execute.
    pub effects: Vec<RuntimeEffect>,
}

const ACTIVITY_TOUCH_THROTTLE: Duration = Duration::from_secs(15);
const ACTIVITY_PERSIST_THROTTLE: Duration = Duration::from_secs(60);

/// Single-session headless runtime owned by [`super::WorkbenchHost`].
#[derive(Debug)]
pub struct SessionRuntime {
    pub session_dir: PathBuf,
    pub meta: SessionMeta,
    /// False for a fresh in-memory draft session until the user actually sends their first message.
    pub persisted: bool,
    /// One-shot `<system_notice type="conversation_rewind">` prepended to the next user prompt after
    /// `/rewind` or switching to a historical `/tree` leaf (disk files are intentionally not reverted).
    pub pending_rewind_notice: Option<String>,
    pub draft_model: String,
    pub draft_provider: String,
    pub draft_max_tokens: u32,
    /// In-memory unsent composer draft text for this session (never persisted to disk or Maildir).
    pub draft_text: String,
    /// Monotonic revision bumped on every `draft_text` mutation so clients ignore stale echoes.
    pub draft_rev: u64,
    /// Normalized text and timestamp of the most recent human prompt submission, used to suppress
    /// late out-of-order `ClientCommand::SetDraft` echoes (e.g. `textarea.onBlur` racing Send).
    last_submitted_human_text: Option<(String, Instant)>,
    /// Bounded ring buffer of recently accepted `client_message_id` keys `(id, accepted_at)`
    /// preventing duplicate turns across weak-network retries and double-submits.
    recent_client_msg_ids: VecDeque<(String, Instant)>,
    pub capabilities: BackendCapabilities,
    pub acp_replay_pending: bool,
    pub workers: BTreeMap<String, WorkerRuntime>,
    pub focused_worker: String,
    pub next_worker_seq: u32,
    pub approvals: ApprovalQueue,
    pub elicitations: ElicitationQueue,
    pub timeline: TimelineProjection,
    /// Cached historical ACP telemetry seeded from disk (`transcript.jsonl`, Codex rollout, Claude
    /// JSONL, DSH projcache, `acp-bridge.jsonl`) so lazy ACP sessions display exact cumulative
    /// usage/turns BEFORE the main worker spawns and seed the worker when it eventually starts.
    pub seeded_acp_usage: Option<TokenUsage>,
    pub seeded_acp_turns: u64,
    pub seeded_acp_context: Option<ContextWatermark>,
    pub last_accessed_at: Instant,
    /// True when the active/next turn was submitted by a human (`PromptOrigin::Human`),
    /// allowing even delegated/automated sessions to raise an unread indicator for that reply.
    pub last_prompt_was_human: bool,
    /// In-memory mirror of `<session_dir>/inflight.json` for zero-syscall hot-path tracking,
    /// shutdown stamping, and live `--drain` inspection.
    pub active_inflight: Option<crate::inflight::InflightTurnRecord>,
    meta_dirty: bool,
    last_activity_touch: Option<Instant>,
    last_activity_persist: Option<Instant>,
}

impl SessionRuntime {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_dir: PathBuf,
        meta: SessionMeta,
        persisted: bool,
        draft_model: String,
        draft_provider: String,
        draft_max_tokens: u32,
        policy: ApprovalPolicy,
        always_allowed: HashSet<String>,
        acp_replay_pending: bool,
    ) -> Self {
        let mut capabilities = BackendCapabilities::from_session_meta(
            meta.acp_profile.as_deref(),
            meta.acp_session_id.as_deref(),
            meta.reasoning_effort.as_deref(),
        );
        capabilities
            .seed_acp_session_prefs(meta.acp_mode.as_deref(), meta.reasoning_effort.as_deref());
        let next_worker_seq = next_worker_seq_from_disk(&session_dir);
        let mut timeline = TimelineProjection::new();
        let mut effective_acp_replay_pending = acp_replay_pending;
        let mut meta = meta;
        let should_journal = meta.acp_profile.is_some()
            || meta
                .source
                .as_deref()
                .is_some_and(|s| s.starts_with("bot:"));
        if persisted && should_journal {
            let journal_path = session_dir.join(TIMELINE_JOURNAL_FILE);
            if timeline.hydrate_from_journal(&journal_path) {
                effective_acp_replay_pending = false;
                if meta.last_preview.is_none() {
                    meta.last_preview = latest_assistant_preview_from_timeline(&timeline);
                    if meta.last_preview.is_some() {
                        let _ = save_session_meta(&session_dir, &meta);
                    }
                }
            }
        }
        Self {
            session_dir,
            meta,
            persisted,
            pending_rewind_notice: None,
            draft_model,
            draft_provider,
            draft_max_tokens,
            draft_text: String::new(),
            draft_rev: 0,
            last_submitted_human_text: None,
            recent_client_msg_ids: VecDeque::new(),
            capabilities,
            acp_replay_pending: effective_acp_replay_pending,
            workers: BTreeMap::new(),
            focused_worker: "main".into(),
            next_worker_seq,
            approvals: ApprovalQueue::new(policy, always_allowed),
            elicitations: ElicitationQueue::new(),
            timeline,
            seeded_acp_usage: None,
            seeded_acp_turns: 0,
            seeded_acp_context: None,
            last_accessed_at: Instant::now(),
            last_prompt_was_human: false,
            active_inflight: None,
            meta_dirty: false,
            last_activity_touch: None,
            last_activity_persist: None,
        }
    }

    pub fn touch_access(&mut self, now: Instant) {
        self.last_accessed_at = now;
    }

    /// Mark an unpersisted draft session as materialized on disk and attach its `timeline.jsonl`
    /// journal so the very first turn and all subsequent turns persist immediately.
    pub fn mark_persisted(&mut self) {
        self.persisted = true;
        if self.meta.acp_profile.is_some()
            || self
                .meta
                .source
                .as_deref()
                .is_some_and(|s| s.starts_with("bot:"))
        {
            let journal_path = self.session_dir.join(TIMELINE_JOURNAL_FILE);
            self.timeline.attach_journal(journal_path);
        }
    }

    pub fn take_meta_dirty(&mut self) -> bool {
        std::mem::take(&mut self.meta_dirty)
    }

    pub fn effective_turn_count(&self) -> usize {
        let live_turns = self
            .workers
            .get("main")
            .map(|w| w.total_turns as usize)
            .unwrap_or(0);
        live_turns
            .max(self.seeded_acp_turns as usize)
            .max(self.meta.reply_seq as usize)
    }

    /// Seed (or monotonically raise) cached historical ACP telemetry on this session and propagate
    /// it to the live `main` worker if already spawned.
    pub fn seed_acp_telemetry(
        &mut self,
        usage: Option<TokenUsage>,
        turns: usize,
        context: Option<ContextWatermark>,
    ) {
        if let Some(u) = usage {
            let new_tot = u.input_tokens.saturating_add(u.output_tokens);
            let prev_tot = self
                .seeded_acp_usage
                .map(|p| p.input_tokens.saturating_add(p.output_tokens))
                .unwrap_or(0);
            if new_tot >= prev_tot && new_tot > 0 {
                self.seeded_acp_usage = Some(u);
            }
        }
        let turns_u64 = turns as u64;
        if turns_u64 > self.seeded_acp_turns {
            self.seeded_acp_turns = turns_u64;
        }
        if let Some(ctx) = context
            && ctx.max_tokens > 0
        {
            self.seeded_acp_context = Some(ctx);
        }

        if let Some(w) = self.workers.get_mut("main") {
            if let Some(u) = self.seeded_acp_usage {
                let cur_tot = w
                    .handle
                    .session_usage
                    .input_tokens
                    .saturating_add(w.handle.session_usage.output_tokens);
                if u.input_tokens.saturating_add(u.output_tokens) > cur_tot {
                    w.handle.session_usage = u;
                }
            }
            if self.seeded_acp_turns > w.total_turns {
                w.total_turns = self.seeded_acp_turns;
            }
            if w.handle.context.is_none()
                && let Some(ctx) = self.seeded_acp_context
            {
                w.handle.context = Some(ctx);
            }
        }
    }

    /// Monotonically snapshot the live `main` ACP worker's telemetry back onto the session cache
    /// so idle worker sleep or reconnect never loses accumulated tokens/turns.
    fn sync_seeded_acp_from_main(&mut self) {
        if self.meta.acp_profile.is_none() {
            return;
        }
        let Some(w) = self.workers.get("main") else {
            return;
        };
        let usage = w.handle.session_usage;
        let turns = w.total_turns as usize;
        let ctx = w.handle.context;
        self.seed_acp_telemetry(
            (usage.input_tokens > 0 || usage.output_tokens > 0).then_some(usage),
            turns,
            ctx,
        );
    }

    /// Record substantive session activity into `meta.updated_at` with anti-flicker throttling.
    ///
    /// - When `force` is `false` (streaming deltas / tool output), updates at most once every
    ///   [`ACTIVITY_TOUCH_THROTTLE`] (15s) to prevent sidebar flicker and SSE churn.
    /// - Persists `meta.json` to disk at most once every [`ACTIVITY_PERSIST_THROTTLE`] (60s)
    ///   when `allow_persist` is true so long-running sessions survive restarts with accurate
    ///   last-active timestamps without disk I/O storms.
    pub fn touch_activity(&mut self, now: Instant, force: bool, allow_persist: bool) -> bool {
        self.last_accessed_at = now;
        let should_touch = force
            || self
                .last_activity_touch
                .is_none_or(|prev| now.saturating_duration_since(prev) >= ACTIVITY_TOUCH_THROTTLE);
        if !should_touch {
            return false;
        }
        self.meta.updated_at = now_rfc3339();
        self.last_activity_touch = Some(now);
        if allow_persist
            && self.persisted
            && self
                .last_activity_persist
                .is_none_or(|prev| now.saturating_duration_since(prev) >= ACTIVITY_PERSIST_THROTTLE)
        {
            self.meta_dirty = true;
            self.last_activity_persist = Some(now);
        }
        true
    }

    pub fn id(&self) -> &str {
        &self.meta.id
    }

    pub fn focused(&self) -> Option<&WorkerRuntime> {
        self.workers.get(&self.focused_worker)
    }

    pub fn focused_mut(&mut self) -> Option<&mut WorkerRuntime> {
        self.workers.get_mut(&self.focused_worker)
    }

    pub fn any_worker_busy(&self) -> bool {
        self.workers.values().any(|w| w.handle.busy)
    }

    /// Summarize the live running activity for Priority Inbox & Command Palette cards.
    /// Returns `None` when the session is completely idle with no pending approvals/inputs.
    pub fn live_activity_summary(&self) -> Option<String> {
        const MAX_ACTIVITY_CHARS: usize = 96;
        let clamp = |s: String| -> String {
            let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
            if collapsed.chars().count() <= MAX_ACTIVITY_CHARS {
                collapsed
            } else {
                let cut: String = collapsed.chars().take(MAX_ACTIVITY_CHARS - 1).collect();
                format!("{}…", cut.trim_end())
            }
        };

        if let Some(apr) = self.approvals.front() {
            let cmd = apr.pending.cmd.trim();
            return Some(if cmd.is_empty() {
                "Approval needed".to_owned()
            } else {
                clamp(format!("Approval needed: {cmd}"))
            });
        }
        if let Some(elc) = self.elicitations.front() {
            let msg = elc.pending.message.trim();
            return Some(if msg.is_empty() {
                "Waiting for your input…".to_owned()
            } else {
                clamp(format!("Input needed: {msg}"))
            });
        }

        // Prefer `main` worker, then any other busy worker.
        let ordered_workers = self.workers.get("main").into_iter().chain(
            self.workers
                .iter()
                .filter(|(k, _)| *k != "main")
                .map(|(_, v)| v),
        );

        let mut any_compacting = false;
        let mut any_reasoning = false;
        let mut streaming_buf: Option<&str> = None;
        let mut active_subagent_desc: Option<&str> = None;

        for w in ordered_workers {
            let active_tool = w
                .active_tools
                .iter()
                .rev()
                .find(|t| {
                    workbench_proto::is_active_mcp_tool_activity(Some(&t.name), "delegate")
                        || workbench_proto::is_active_mcp_tool_activity(Some(&t.name), "send")
                })
                .or_else(|| w.active_tools.last());
            if let Some(tool) = active_tool {
                let extra = w.active_tools.len().saturating_sub(1);
                let suffix = if extra > 0 {
                    format!(" (+{extra})")
                } else {
                    String::new()
                };
                let name = tool.name.trim();
                let cmd = tool.cmd.trim();
                let label = if !name.is_empty() && !cmd.is_empty() {
                    if cmd.eq_ignore_ascii_case(name) {
                        format!("Running {name}{suffix}")
                    } else {
                        format!("Running {name}{suffix}: {cmd}")
                    }
                } else if !cmd.is_empty() {
                    format!("Running{suffix}: {cmd}")
                } else if !name.is_empty() {
                    format!("Running {name}{suffix}…")
                } else {
                    format!("Running tool{suffix}…")
                };
                return Some(clamp(label));
            }
            if w.compacting {
                any_compacting = true;
            }
            if active_subagent_desc.is_none()
                && let Some(sub) = w.active_subagents.last()
            {
                active_subagent_desc = Some(sub.task.as_str());
            }
            if w.receiving_reasoning {
                any_reasoning = true;
            }
            if streaming_buf.is_none() && w.handle.busy && !w.turn_reply_buf.trim().is_empty() {
                streaming_buf = Some(w.turn_reply_buf.as_str());
            }
        }

        if any_compacting {
            return Some("Compacting context…".to_owned());
        }
        if let Some(desc) = active_subagent_desc {
            let desc = desc.trim();
            return Some(if desc.is_empty() {
                "Running subagent…".to_owned()
            } else {
                clamp(format!("Subagent: {desc}"))
            });
        }
        if any_reasoning {
            return Some("Thinking…".to_owned());
        }
        if let Some(buf) = streaming_buf
            && let Some(preview) = crate::session::summarize_reply_preview(buf)
        {
            return Some(clamp(preview));
        }
        if self.any_worker_busy() {
            return Some("Running…".to_owned());
        }
        None
    }

    pub fn reset_capabilities_from_meta(&mut self) {
        self.capabilities = BackendCapabilities::from_session_meta(
            self.meta.acp_profile.as_deref(),
            self.meta.acp_session_id.as_deref(),
            self.meta.reasoning_effort.as_deref(),
        );
        self.capabilities.seed_acp_session_prefs(
            self.meta.acp_mode.as_deref(),
            self.meta.reasoning_effort.as_deref(),
        );
    }

    pub fn persist_meta_if_materialized(&self) {
        if self.persisted {
            let _ = save_session_meta(&self.session_dir, &self.meta);
        }
    }

    pub fn main_inbox_dir(&self) -> PathBuf {
        self.session_dir.join("inbox")
    }

    /// Poll child process exits, prune expired hold leases and dead subagents, and auto-drain any
    /// front approvals that match the current policy/always-allow list.
    pub fn poll_tick(&mut self, now: Instant) -> Vec<(String, i32, WorkerIsolation)> {
        let mut exited = Vec::new();
        for (id, st) in &mut self.workers {
            if let Some(code) = st.handle.poll_exit() {
                let iso = std::mem::take(&mut st.isolation);
                exited.push((id.clone(), code, iso));
            }
            st.handle.holds.retain(|h| h.deadline > now);
            st.active_subagents
                .retain(|s| s.pid.is_none_or(pid_is_alive));
        }
        self.approvals.drain_auto_decidable_front();
        exited
    }

    /// Abort pending approvals and gracefully terminate all supervised workers and subagents.
    pub fn shutdown_all_workers(&mut self) {
        self.approvals.abort_all("workbench shutting down");
        self.elicitations.cancel_all();
        for (_, mut w) in std::mem::take(&mut self.workers) {
            for sub in &w.active_subagents {
                if let Some(pid) = sub.pid
                    && pid > 0
                {
                    crate::platform::signal_pid(pid, crate::platform::StopSignal::Terminate);
                }
            }
            w.handle.stop(crate::platform::StopSignal::Terminate);
            let _ = crate::worktree::finalize_isolation(&w.isolation);
        }
    }

    pub fn workers_snapshot(&self, now: Instant) -> Vec<WorkerSnapshot> {
        let awaiting_user = !self.approvals.is_empty() || !self.elicitations.is_empty();
        self.workers
            .iter()
            .map(|(wid, st)| {
                let model_label = (!st.handle.current_model.is_empty()).then(|| {
                    self.capabilities
                        .model_options
                        .iter()
                        .find(|o| o.id.eq_ignore_ascii_case(&st.handle.current_model))
                        .map(|o| o.label.clone())
                        .unwrap_or_else(|| {
                            workbench_proto::tool_norm::format_model_display_label(
                                &st.handle.current_model,
                            )
                        })
                });
                st.snapshot(wid, now, awaiting_user, model_label)
            })
            .collect()
    }

    pub fn snapshot(&self, now: Instant) -> SessionSnapshot {
        self.snapshot_with_options(now, SnapshotOptions::default())
    }

    pub fn snapshot_limited(&self, now: Instant, limit_turns: Option<usize>) -> SessionSnapshot {
        self.snapshot_with_options(
            now,
            SnapshotOptions {
                limit_turns,
                limit_items: None,
                slim: false,
                view: workbench_proto::TimelineView::Full,
            },
        )
    }

    /// Maximum UTF-8 byte length retained for an in-memory session composer draft.
    pub const MAX_DRAFT_TEXT_BYTES: usize = 64 * 1024;
    /// Window during which a late `SetDraft` carrying the exact just-submitted human text is
    /// ignored so `textarea.onBlur` racing HTTP `/send` never resurrects a sent message.
    pub const LATE_DRAFT_SUPPRESS_WINDOW: Duration = Duration::from_millis(1_500);
    /// Maximum number of recent `client_message_id` keys retained per session for retry dedup.
    pub const CLIENT_MSG_DEDUP_CAP: usize = 64;
    /// Time-to-live for retained `client_message_id` dedup entries (5 minutes).
    pub const CLIENT_MSG_DEDUP_TTL: Duration = Duration::from_secs(300);

    pub fn normalize_draft_text(raw: &str) -> String {
        if raw.trim().is_empty() {
            String::new()
        } else if raw.len() <= Self::MAX_DRAFT_TEXT_BYTES {
            raw.to_owned()
        } else {
            let mut end = Self::MAX_DRAFT_TEXT_BYTES;
            while end > 0 && !raw.is_char_boundary(end) {
                end -= 1;
            }
            raw[..end].to_owned()
        }
    }

    /// Update this session's in-memory unsent composer draft.
    ///
    /// Returns `Some((prev_preview, next_preview, new_rev))` only when the normalized text
    /// actually changed, so redundant client flushes never emit duplicate events. Late echoes
    /// matching the just-submitted human prompt within [`Self::LATE_DRAFT_SUPPRESS_WINDOW`] are
    /// silently dropped.
    pub fn set_draft_text(&mut self, raw: &str) -> Option<(Option<String>, Option<String>, u64)> {
        self.set_draft_text_at(raw, Instant::now())
    }

    pub fn set_draft_text_at(
        &mut self,
        raw: &str,
        now: Instant,
    ) -> Option<(Option<String>, Option<String>, u64)> {
        let next = Self::normalize_draft_text(raw);
        if !next.is_empty()
            && let Some((ref submitted, submitted_at)) = self.last_submitted_human_text
            && now.saturating_duration_since(submitted_at) <= Self::LATE_DRAFT_SUPPRESS_WINDOW
            && submitted.trim() == next.trim()
        {
            return None;
        }
        if next == self.draft_text {
            return None;
        }
        let prev_preview = self.draft_preview();
        self.draft_text = next;
        self.draft_rev = self.draft_rev.saturating_add(1);
        let next_preview = self.draft_preview();
        Some((prev_preview, next_preview, self.draft_rev))
    }

    /// Monotonic draft-clear barrier executed on every human prompt submission.
    ///
    /// Unconditionally clears `draft_text`, increments `draft_rev += 1` (even when `draft_text`
    /// was already empty so clients advance past any in-flight stale `SetDraft`), and records
    /// `submitted_raw` to suppress late out-of-order `SetDraft` packets for 1.5s.
    pub fn clear_draft_on_submit(&mut self, submitted_raw: &str) -> (Option<String>, u64) {
        self.clear_draft_on_submit_at(submitted_raw, Instant::now())
    }

    pub fn clear_draft_on_submit_at(
        &mut self,
        submitted_raw: &str,
        now: Instant,
    ) -> (Option<String>, u64) {
        let submitted_norm = Self::normalize_draft_text(submitted_raw);
        if !submitted_norm.is_empty() {
            self.last_submitted_human_text = Some((submitted_norm, now));
        }
        let prev_preview = self.draft_preview();
        self.draft_text.clear();
        self.draft_rev = self.draft_rev.saturating_add(1);
        (prev_preview, self.draft_rev)
    }

    fn prune_recent_client_msg_ids(&mut self, now: Instant) {
        while let Some((_, ts)) = self.recent_client_msg_ids.front() {
            if now.saturating_duration_since(*ts) > Self::CLIENT_MSG_DEDUP_TTL {
                self.recent_client_msg_ids.pop_front();
            } else {
                break;
            }
        }
    }

    /// Check whether `raw_id` was already accepted within [`Self::CLIENT_MSG_DEDUP_TTL`].
    pub fn has_recent_client_message_id(&mut self, raw_id: &str) -> bool {
        self.has_recent_client_message_id_at(raw_id, Instant::now())
    }

    pub fn has_recent_client_message_id_at(&mut self, raw_id: &str, now: Instant) -> bool {
        let id = raw_id.trim();
        if id.is_empty() {
            return false;
        }
        self.prune_recent_client_msg_ids(now);
        self.recent_client_msg_ids
            .iter()
            .any(|(seen, _)| seen == id)
    }

    /// Record a freshly accepted `client_message_id` into the bounded per-session dedup ring.
    pub fn record_client_message_id(&mut self, raw_id: &str) {
        self.record_client_message_id_at(raw_id, Instant::now());
    }

    pub fn record_client_message_id_at(&mut self, raw_id: &str, now: Instant) {
        let id = raw_id.trim();
        if id.is_empty() {
            return;
        }
        self.prune_recent_client_msg_ids(now);
        if self.recent_client_msg_ids.iter().any(|(seen, _)| seen == id) {
            return;
        }
        self.recent_client_msg_ids.push_back((id.to_owned(), now));
        while self.recent_client_msg_ids.len() > Self::CLIENT_MSG_DEDUP_CAP {
            self.recent_client_msg_ids.pop_front();
        }
    }

    /// Compact single-line sidebar preview of the current unsent draft (`None` when empty).
    pub fn draft_preview(&self) -> Option<String> {
        let collapsed: String = self
            .draft_text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if collapsed.is_empty() {
            None
        } else {
            Some(workbench_proto::truncate_single_line(&collapsed, 96))
        }
    }

    pub fn snapshot_with_options(&self, now: Instant, opts: SnapshotOptions) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.meta.id.clone(),
            title: self.meta.title.clone(),
            cwd: self.meta.cwd.clone(),
            persisted: self.persisted,
            focused_worker: self.focused_worker.clone(),
            policy: self.approvals.policy,
            acp_mode: self
                .capabilities
                .mode
                .as_ref()
                .and_then(|m| m.current.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| self.meta.acp_mode.clone()),
            capabilities: self.capabilities.clone(),
            acp_replay_pending: self.acp_replay_pending,
            draft_model: self.draft_model.clone(),
            draft_provider: self.draft_provider.clone(),
            draft_effort: self.meta.reasoning_effort.clone(),
            draft_text: self.draft_text.clone(),
            draft_rev: self.draft_rev,
            import_source: effective_import_source(&self.meta),
            parent_session_id: self.meta.parent_session_id.clone(),
            parent_node: self.meta.parent_node.clone(),
            delegated_by: self.meta.delegated_by.clone(),
            workspace_mode: self.meta.workspace_mode.clone(),
            worktree_branch: self.meta.worktree_branch.clone(),
            workflow_run_id: self.meta.workflow_run_id.clone(),
            workflow_step_key: self.meta.workflow_step_key.clone(),
            source: self.meta.source.clone(),
            muted_in_sidebar: self.meta.muted_in_sidebar,
            workers: self.workers_snapshot(now),
            pending_approvals: self.approvals.summaries(),
            pending_elicitations: self.elicitations.summaries(),
            timeline: self.timeline.snapshot_with_options(opts),
        }
    }

    /// Pure reducer for a single [`WorkerMessage`] arriving from a supervised worker.
    ///
    /// Mutates worker telemetry, capabilities, session metadata, and [`TimelineProjection`], and
    /// returns typed [`RuntimeEffect`]s + [`TimelinePatch`]es for any frontend to render/broadcast.
    pub fn apply_worker_event(&mut self, msg: WorkerMessage, now: Instant) -> WorkerEventOutcome {
        let wid = msg.event.worker_id();
        match self.workers.get(wid) {
            Some(st) if st.handle.instance_id == msg.instance_id => {}
            _ => return WorkerEventOutcome::default(),
        }

        if let Some(st) = self.workers.get_mut(wid) {
            st.last_activity_at = now;
        }
        let mut out = WorkerEventOutcome {
            accepted: true,
            activity_touched: false,
            patches: Vec::new(),
            effects: Vec::new(),
        };

        // Track last-active timestamp across substantive model/tool activity (not only final
        // CycleEnd replies), throttled to avoid UI flicker and excessive SSE/disk churn.
        let activity_kind = match &msg.event {
            WorkerEvent::CycleStart { .. } | WorkerEvent::LlmResponse { .. } => Some((true, true)),
            WorkerEvent::TextDelta { text, .. } | WorkerEvent::ReasoningDelta { text, .. } => {
                (!text.is_empty()).then_some((false, true))
            }
            WorkerEvent::ToolStart { .. }
            | WorkerEvent::ToolOutput { .. }
            | WorkerEvent::ToolEnd { .. }
            | WorkerEvent::CompactStart { .. }
            | WorkerEvent::Compact { .. }
            | WorkerEvent::SubagentUpdate { .. }
            | WorkerEvent::BackgroundTasksUpdate { .. }
            | WorkerEvent::PlanUpdate { .. } => Some((false, true)),
            _ => None,
        };
        if let Some((force, allow_persist)) = activity_kind {
            out.activity_touched = self.touch_activity(now, force, allow_persist);
            if self.take_meta_dirty() {
                out.effects.push(RuntimeEffect::PersistMeta);
            }
        }

        match msg.event {
            WorkerEvent::RunStart {
                worker_id,
                model,
                provider,
                leaf_id,
                session_usage,
                session_cost_usd,
                context,
                acp_meta,
                ..
            } => {
                let reported_acp_pid = acp_meta.as_ref().and_then(|m| m.acp_pid);
                let mut meta_dirty = false;
                if worker_id == "main" {
                    if let Some(meta) = acp_meta {
                        let defer_pool_mode_override = worker_id == "main"
                            && workbench_proto::acp_mode_requires_pool_switch(
                                self.meta.acp_profile.as_deref(),
                                meta.active_mode.as_deref(),
                                self.meta.acp_mode.as_deref(),
                            )
                            && self
                                .workers
                                .get(&worker_id)
                                .is_some_and(|st| st.handle.busy || st.awaiting_user_cycle);
                        let preserved_mode = defer_pool_mode_override
                            .then(|| self.meta.acp_mode.clone())
                            .flatten();
                        // Validate external session binding BEFORE updating `capabilities` so
                        // `capabilities.external_session_id` never diverges from `meta.acp_session_id`.
                        let mut effective_meta = meta;
                        if let Some(ref sid) = effective_meta.session_id {
                            match self.meta.acp_session_id.as_deref() {
                                None => {
                                    self.meta.acp_session_id = Some(sid.clone());
                                    meta_dirty = true;
                                }
                                Some(existing) if existing == sid.as_str() => {}
                                Some(existing) => {
                                    let text = format!(
                                        "⚠ [{worker_id}] ACP server reported session `{sid}` instead of bound `{existing}`; preserving original session ID"
                                    );
                                    out.patches.push(self.timeline.push_notice(
                                        NoticeSeverity::Warning,
                                        Some(&worker_id),
                                        text.clone(),
                                    ));
                                    out.effects.push(RuntimeEffect::Notice {
                                        severity: NoticeSeverity::Warning,
                                        text,
                                    });
                                    effective_meta.session_id = Some(existing.to_owned());
                                }
                            }
                        }
                        self.capabilities.apply_acp_run_start(&effective_meta);
                        if !effective_meta.available_commands.is_empty() {
                            let announced_compact = effective_meta
                                .available_commands
                                .iter()
                                .any(|c| c.trim_start_matches('/').eq_ignore_ascii_case("compact"));
                            if announced_compact {
                                if self.meta.last_supports_compact != Some(true) {
                                    self.meta.last_supports_compact = Some(true);
                                    meta_dirty = true;
                                }
                            } else if self.meta.last_supports_compact.is_none()
                                && !self
                                    .meta
                                    .acp_profile
                                    .as_deref()
                                    .is_some_and(|p| p.eq_ignore_ascii_case("agy"))
                            {
                                self.meta.last_supports_compact = Some(false);
                                meta_dirty = true;
                            }
                        }
                        if let Some(ref prof) = self.meta.acp_profile
                            && (!effective_meta.available_models.is_empty()
                                || !effective_meta.model_options.is_empty())
                        {
                            out.effects.push(RuntimeEffect::CacheAcpProfileModels {
                                profile: prof.clone(),
                                available_models: effective_meta.available_models.clone(),
                                model_options: effective_meta.model_options.clone(),
                                available_thought_levels: effective_meta
                                    .available_thought_levels
                                    .clone(),
                            });
                        }
                        if let Some(pending_mode) = preserved_mode
                            && let Some(ref mut mode_spec) = self.capabilities.mode
                        {
                            mode_spec.current = Some(pending_mode);
                        }
                        if let Some(ref lvl) = effective_meta.thought_level {
                            if let Some(st) = self.workers.get_mut(&worker_id) {
                                st.handle.spec.reasoning_effort = Some(lvl.clone());
                            }
                            if self.meta.reasoning_effort.as_deref() != Some(lvl.as_str()) {
                                self.meta.reasoning_effort = Some(lvl.clone());
                                meta_dirty = true;
                            }
                        }
                        if let Some(ref mode) = effective_meta.active_mode {
                            if let Some(st) = self.workers.get_mut(&worker_id) {
                                st.handle.spec.acp_mode = Some(mode.clone());
                            }
                            if !defer_pool_mode_override {
                                if self.meta.acp_mode.as_deref() != Some(mode.as_str()) {
                                    self.meta.acp_mode = Some(mode.clone());
                                    meta_dirty = true;
                                }
                                let synced_policy = workbench_proto::policy_for_acp_mode(mode);
                                if self.approvals.policy != synced_policy
                                    || self.meta.approval_policy != synced_policy
                                {
                                    self.approvals.policy = synced_policy;
                                    self.meta.approval_policy = synced_policy;
                                    meta_dirty = true;
                                    let drained = self.approvals.drain_auto_decidable_front_ids();
                                    if !drained.is_empty() {
                                        out.effects.push(RuntimeEffect::ApprovalsDrained {
                                            approval_ids: drained,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    let is_real_model = !model.trim().is_empty()
                        && model.trim() != "default"
                        && self.meta.acp_profile.as_deref() != Some(model.trim());
                    if is_real_model && self.meta.model.as_deref() != Some(model.trim()) {
                        self.meta.model = Some(model.trim().to_owned());
                        self.draft_model = model.trim().to_owned();
                        meta_dirty = true;
                    }
                    if !provider.trim().is_empty()
                        && provider.trim() != "-"
                        && self.meta.provider.as_deref() != Some(provider.trim())
                    {
                        self.meta.provider = Some(provider.trim().to_owned());
                        self.draft_provider = provider.trim().to_owned();
                        meta_dirty = true;
                    }
                    if let Some(c) = context
                        && c.max_tokens > 0
                        && self.update_main_context_telemetry(c.tokens, c.max_tokens, &mut out)
                    {
                        meta_dirty = true;
                    }
                    if meta_dirty {
                        out.effects.push(RuntimeEffect::PersistMeta);
                    }
                }
                let is_recordable_model = !model.trim().is_empty()
                    && model.trim() != "default"
                    && self.meta.acp_profile.as_deref() != Some(model.trim());
                if is_recordable_model {
                    let canonical = format_provider_model(Some(&provider), &model);
                    out.effects
                        .push(RuntimeEffect::RecordRecentModel { canonical });
                }
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    if reported_acp_pid.is_some() {
                        st.acp_child_pid = reported_acp_pid;
                    }
                    st.handle.current_model = model;
                    st.handle.current_provider = provider;
                    // Backfill pre-seeded WAL turn records that lacked explicit `spec.model/provider`.
                    for rec in &mut st.turn_usage_log {
                        if rec.provider.is_none() && !st.handle.current_provider.is_empty() {
                            rec.provider = Some(st.handle.current_provider.clone());
                        }
                        if rec.model.is_empty() && !st.handle.current_model.is_empty() {
                            rec.model = st.handle.current_model.clone();
                        }
                    }
                    if let Some(lid) = leaf_id {
                        st.handle.current_leaf =
                            resolve_resumable_leaf(&st.handle.spec.wal_path, Some(lid));
                    }
                    if let Some(u) = session_usage
                        && (self.meta.acp_profile.is_none()
                            || u.input_tokens.saturating_add(u.output_tokens)
                                > st.handle
                                    .session_usage
                                    .input_tokens
                                    .saturating_add(st.handle.session_usage.output_tokens))
                    {
                        st.handle.session_usage = u;
                    }
                    if session_cost_usd.is_some() {
                        st.handle.session_cost_usd = session_cost_usd;
                    }
                    if let Some(c) = context {
                        st.handle.context = Some(c);
                    }
                }
                if worker_id == "main" {
                    self.sync_seeded_acp_from_main();
                }
            }
            WorkerEvent::CycleStart {
                worker_id,
                cycle_id,
                source,
            } => {
                let is_compact_cycle = source.eq_ignore_ascii_case("compact");
                let mut woke_async = false;
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.busy = true;
                    st.compacting = is_compact_cycle;
                    if is_compact_cycle {
                        st.awaiting_compact = false;
                    }
                    st.receiving_reasoning = false;
                    st.streaming_reasoning.clear();
                    st.turn_reply_buf.clear();
                    if !is_compact_cycle {
                        st.plan_touched_this_cycle = false;
                        if !st.plan_steps.is_empty()
                            && st.plan_steps.iter().all(|s| {
                                matches!(
                                    s.status,
                                    PlanStepStatus::Done
                                        | PlanStepStatus::Skipped
                                        | PlanStepStatus::Failed
                                )
                            })
                        {
                            st.plan_steps.clear();
                            st.plan_untouched_cycles = 0;
                        }
                    }
                    if st.busy_since.is_none() {
                        st.busy_since = Some(now);
                    }
                    st.cycle_turns_seen = 0;
                    st.tps.on_cycle_start(now);
                    if !is_compact_cycle {
                        if !st.awaiting_user_cycle {
                            woke_async = true;
                        }
                        st.awaiting_user_cycle = false;
                    }
                    st.active_cycle_running = true;
                }
                let (committed_queued, had_in_flight_steers) = if is_compact_cycle {
                    (Vec::new(), false)
                } else {
                    self.workers
                        .get_mut(&worker_id)
                        .map(|st| {
                            let queued = std::mem::take(&mut st.queued_prompts);
                            let had_steers = !st.in_flight_steers.is_empty();
                            st.in_flight_steers.clear();
                            (queued, had_steers)
                        })
                        .unwrap_or_default()
                };
                if !committed_queued.is_empty() {
                    woke_async = false;
                    out.patches
                        .extend(self.timeline.finalize_streams(&worker_id));
                    for q in committed_queued {
                        if let Some(notice) = q.custom_notice {
                            out.patches.push(self.timeline.push_notice(
                                NoticeSeverity::Info,
                                Some(&worker_id),
                                notice,
                            ));
                        }
                        out.patches
                            .push(self.timeline.push_user_message_with_origin(
                                &worker_id,
                                q.display,
                                Some(q.origin),
                                false,
                                q.media,
                            ));
                    }
                } else if had_in_flight_steers {
                    woke_async = false;
                }
                out.effects.push(RuntimeEffect::ResetTextStream {
                    worker_id: worker_id.clone(),
                });
                if woke_async && source == "inbox" {
                    let text =
                        format!("✉ [{worker_id}] woke from Maildir inbox (cycle #{cycle_id})");
                    out.patches.push(self.timeline.push_notice(
                        NoticeSeverity::Info,
                        Some(&worker_id),
                        text.clone(),
                    ));
                    out.effects.push(RuntimeEffect::Notice {
                        severity: NoticeSeverity::Info,
                        text,
                    });
                }
            }
            WorkerEvent::InboxSteered {
                worker_id,
                count,
                message_ids,
            } => {
                let steered_items: Vec<QueuedPrompt> = self
                    .workers
                    .get_mut(&worker_id)
                    .map(|st| {
                        let taken = if !message_ids.is_empty() {
                            let id_set: std::collections::BTreeSet<&str> =
                                message_ids.iter().map(String::as_str).collect();
                            // 1. Match direct `Steer` prompts already committed into `timeline`
                            //    on submit — clear them without re-emitting duplicate UserMessage.
                            let before_in_flight = st.in_flight_steers.len();
                            st.in_flight_steers
                                .retain(|id| !id_set.contains(id.as_str()));
                            let consumed_in_flight =
                                before_in_flight.saturating_sub(st.in_flight_steers.len());
                            // 2. Match any manually promoted `queued_prompts` items (need to enter
                            //    `timeline` now).
                            let mut promoted = Vec::new();
                            let mut kept = Vec::with_capacity(st.queued_prompts.len());
                            for item in std::mem::take(&mut st.queued_prompts) {
                                if id_set.contains(item.id.as_str()) {
                                    promoted.push(item);
                                } else {
                                    kept.push(item);
                                }
                            }
                            st.queued_prompts = kept;
                            if consumed_in_flight > 0 || !promoted.is_empty() {
                                promoted
                            } else {
                                let mut remaining = count as usize;
                                let drop_in_flight = remaining.min(st.in_flight_steers.len());
                                if drop_in_flight > 0 {
                                    st.in_flight_steers.drain(0..drop_in_flight);
                                    remaining -= drop_in_flight;
                                }
                                let drop_q = remaining.min(st.queued_prompts.len());
                                st.queued_prompts.drain(0..drop_q).collect()
                            }
                        } else {
                            // Legacy worker without `message_ids`: consume FIFO from
                            // `in_flight_steers` first, then any remainder from `queued_prompts`.
                            let mut remaining = count as usize;
                            let drop_in_flight = remaining.min(st.in_flight_steers.len());
                            if drop_in_flight > 0 {
                                st.in_flight_steers.drain(0..drop_in_flight);
                                remaining -= drop_in_flight;
                            }
                            let drop_q = remaining.min(st.queued_prompts.len());
                            st.queued_prompts.drain(0..drop_q).collect()
                        };
                        if st.active_cycle_running && !st.has_pending_inbox_prompts() {
                            st.awaiting_user_cycle = false;
                        }
                        taken
                    })
                    .unwrap_or_default();
                // Finalize any open reasoning/assistant stream before the steered user message and
                // post-steer reply start so tokens always appear cleanly below the steered prompt.
                out.patches
                    .extend(self.timeline.finalize_streams(&worker_id));
                for q in steered_items {
                    if let Some(notice) = q.custom_notice {
                        out.patches.push(self.timeline.push_notice(
                            NoticeSeverity::Info,
                            Some(&worker_id),
                            notice,
                        ));
                    }
                    out.patches
                        .push(self.timeline.push_user_message_with_origin(
                            &worker_id,
                            q.display,
                            Some(q.origin),
                            true,
                            q.media,
                        ));
                }
                let text =
                    format!("✉ [{worker_id}] steered +{count} inbox msg(s) into active cycle");
                out.patches.push(self.timeline.push_notice(
                    NoticeSeverity::Info,
                    Some(&worker_id),
                    text.clone(),
                ));
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Info,
                    text,
                });
            }
            WorkerEvent::LlmRequestStart { worker_id } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_llm_request_start(now);
                }
            }
            WorkerEvent::LlmResponse {
                worker_id,
                ts,
                usage,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_llm_response(usage.as_ref(), now);
                    let fallback_max = st
                        .handle
                        .context
                        .as_ref()
                        .map(|c| c.max_tokens)
                        .filter(|&m| m > 0)
                        .or_else(|| st.handle.spec.max_tokens.filter(|&m| m > 0))
                        .unwrap_or(self.draft_max_tokens);
                    // For ACP workers, `context_update` (driven by ACP `usage_update`) reports the
                    // authoritative active context window; don't overwrite it with a multi-step
                    // summed `llm_response` token total.
                    let preserve_acp_ctx =
                        st.handle.spec.acp_profile.is_some() && st.handle.context.is_some();
                    let saved_acp_ctx = if preserve_acp_ctx {
                        st.handle.context
                    } else {
                        None
                    };
                    apply_live_llm_response_stats(
                        &mut st.handle.session_usage,
                        &mut st.handle.session_cost_usd,
                        &mut st.handle.context,
                        fallback_max,
                        &mut st.total_turns,
                        &mut st.cycle_turns_seen,
                        usage.as_ref(),
                    );
                    if preserve_acp_ctx {
                        st.handle.context = saved_acp_ctx;
                    }
                    if let Some(u) = usage {
                        let ts_unix = parse_rfc3339_unix(&ts).unwrap_or_else(now_unix_secs);
                        let prov = (!st.handle.current_provider.is_empty())
                            .then(|| st.handle.current_provider.clone())
                            .or_else(|| st.handle.spec.provider.clone());
                        let model = if !st.handle.current_model.is_empty() {
                            st.handle.current_model.clone()
                        } else {
                            st.handle.spec.model.clone().unwrap_or_default()
                        };
                        let in_tok = (u.input_tokens > 0).then_some(u.input_tokens);
                        let out_tok = (u.output_tokens > 0).then_some(u.output_tokens);
                        st.turn_usage_log.push(TurnUsageRecord {
                            ts_unix,
                            provider: prov.clone(),
                            model: model.clone(),
                            usage: u,
                            is_aggregate_baseline: false,
                        });
                        if let Some(patch) = self.timeline.annotate_last_assistant_meta(
                            &worker_id,
                            Some(&model),
                            prov.as_deref(),
                            in_tok,
                            out_tok,
                        ) {
                            out.patches.push(patch);
                        }
                    }
                }
            }
            WorkerEvent::ReasoningDelta { worker_id, text } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_stream_text(&text, now);
                    st.receiving_reasoning = true;
                    st.streaming_reasoning.push_str(&text);
                }
                out.patches
                    .push(self.timeline.push_reasoning_delta(&worker_id, &text));
            }
            WorkerEvent::TextDelta { worker_id, text } => {
                let (cur_model, cur_prov) = if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_stream_text(&text, now);
                    st.receiving_reasoning = false;
                    st.turn_reply_buf.push_str(&text);
                    (
                        (!st.handle.current_model.is_empty())
                            .then(|| st.handle.current_model.clone()),
                        (!st.handle.current_provider.is_empty())
                            .then(|| st.handle.current_provider.clone()),
                    )
                } else {
                    (None, None)
                };
                out.patches.extend(self.timeline.push_text_delta_with_meta(
                    &worker_id,
                    &text,
                    cur_model.as_deref(),
                    cur_prov.as_deref(),
                ));
                out.effects
                    .push(RuntimeEffect::TextDelta { worker_id, text });
            }
            WorkerEvent::ToolStart {
                worker_id,
                tool_call_id,
                tool_name,
                cmd,
                input,
                backgrounded,
                cancellable,
                terminal_id,
            } => {
                let mut flushed_reasoning = String::new();
                let is_focused = worker_id == self.focused_worker;
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.receiving_reasoning = false;
                    if is_focused {
                        flushed_reasoning = st.take_streaming_reasoning_to_detail();
                    }
                }
                if is_focused {
                    out.effects.push(RuntimeEffect::FlushTextStream {
                        worker_id: worker_id.clone(),
                        reasoning: flushed_reasoning,
                        add_trailing_blank: false,
                    });
                }
                out.patches.extend(self.timeline.on_tool_start(
                    &worker_id,
                    &tool_call_id,
                    &tool_name,
                    &cmd,
                    input.as_deref(),
                ));
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.tps.on_tool_start(st.active_tools.len(), now);
                    st.total_tools = st.total_tools.saturating_add(1);
                    if !st.turn_reply_buf.trim().is_empty() {
                        st.last_assistant_reply = std::mem::take(&mut st.turn_reply_buf);
                    } else {
                        st.turn_reply_buf.clear();
                    }
                    st.active_tools.push(ToolRunState {
                        id: tool_call_id,
                        name: tool_name,
                        cmd,
                        output: None,
                        exit_code: None,
                        turn_id: None,
                        started_at: now,
                        duration: None,
                        backgrounded,
                        cancellable,
                        terminal_id,
                    });
                }
            }
            WorkerEvent::ToolInput {
                worker_id,
                tool_call_id,
                cmd,
                input,
                backgrounded,
                cancellable,
                terminal_id,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id)
                    && let Some(t) = st.active_tools.iter_mut().find(|t| t.id == tool_call_id)
                {
                    if let Some(ref c) = cmd {
                        t.cmd = c.clone();
                    }
                    if backgrounded {
                        t.backgrounded = true;
                    }
                    if cancellable {
                        t.cancellable = true;
                    }
                    if terminal_id.is_some() {
                        t.terminal_id = terminal_id;
                    }
                }
                if let Some(patch) = self.timeline.on_tool_input(
                    &worker_id,
                    &tool_call_id,
                    cmd.as_deref(),
                    input.as_deref(),
                ) {
                    out.patches.push(patch);
                }
            }
            WorkerEvent::ToolWaiting {
                worker_id,
                tool_call_id,
                waiting,
                ..
            } => {
                if let Some(patch) =
                    self.timeline
                        .on_tool_waiting(&worker_id, &tool_call_id, waiting)
                {
                    out.patches.push(patch);
                }
            }
            WorkerEvent::ToolOutput {
                worker_id,
                tool_call_id,
                raw_output,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id)
                    && let Some(t) = st.active_tools.iter_mut().find(|t| t.id == tool_call_id)
                {
                    t.output = Some(raw_output.clone());
                }
                if let Some(patch) =
                    self.timeline
                        .on_tool_output(&worker_id, &tool_call_id, &raw_output)
                {
                    out.patches.push(patch);
                }
            }
            WorkerEvent::ToolEnd {
                worker_id,
                tool_call_id,
                turn_id,
                exit_code,
                ..
            } => {
                let mut dur_ms = 0u64;
                let finished = self.workers.get_mut(&worker_id).and_then(|st| {
                    // Clean up any sync sub-agent that may have exited abruptly before emitting `finished`.
                    st.active_subagents
                        .retain(|s| s.is_async || s.pid.is_some_and(pid_is_alive));
                    st.active_tools
                        .iter()
                        .position(|t| t.id == tool_call_id)
                        .map(|idx| {
                            let mut t = st.active_tools.remove(idx);
                            let dur = now.saturating_duration_since(t.started_at);
                            dur_ms = dur.as_millis() as u64;
                            st.tps.on_tool_end(st.active_tools.len(), now);
                            t.exit_code = Some(exit_code);
                            t.turn_id = Some(turn_id);
                            t.duration = Some(dur);
                            st.push_detail(DetailEntry::Tool {
                                ts: now_rfc3339(),
                                name: t.name.clone(),
                                cmd: t.cmd.clone(),
                                exit_code: Some(exit_code),
                                output: t.output.clone().unwrap_or_default(),
                            });
                            t
                        })
                });
                if let Some(patch) =
                    self.timeline
                        .on_tool_end(&worker_id, &tool_call_id, exit_code, turn_id, dur_ms)
                {
                    out.patches.push(patch);
                }
                if let Some(tool) = finished {
                    out.effects
                        .push(RuntimeEffect::ToolCompleted { worker_id, tool });
                }
            }
            WorkerEvent::HoldStarted {
                worker_id,
                id,
                deadline_sec,
                label,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.holds.retain(|h| h.id != id);
                    st.handle.holds.push(TrackedHold {
                        id: id.clone(),
                        label: label.clone(),
                        deadline: now + Duration::from_secs(deadline_sec),
                    });
                }
                let lbl = label.unwrap_or_else(|| id.clone());
                let text = format!("⏳ [{worker_id}] hold started: {lbl} ({deadline_sec}s lease)");
                out.patches.push(self.timeline.push_notice(
                    NoticeSeverity::Accent,
                    Some(&worker_id),
                    text.clone(),
                ));
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Accent,
                    text,
                });
            }
            WorkerEvent::HoldReleased {
                worker_id,
                id,
                reason,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.holds.retain(|h| h.id != id);
                    st.active_subagents.retain(|s| s.id != id);
                }
                let text = format!("✓ [{worker_id}] hold released: {id} ({reason})");
                out.patches.push(self.timeline.push_notice(
                    NoticeSeverity::Muted,
                    Some(&worker_id),
                    text.clone(),
                ));
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Muted,
                    text,
                });
            }
            WorkerEvent::HoldExpired {
                worker_id,
                id,
                label,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.holds.retain(|h| h.id != id);
                    st.active_subagents.retain(|s| s.id != id);
                }
                let lbl = label.unwrap_or(id);
                let text = format!("⌛ [{worker_id}] hold expired: {lbl}");
                out.patches.push(self.timeline.push_notice(
                    NoticeSeverity::Warning,
                    Some(&worker_id),
                    text.clone(),
                ));
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Warning,
                    text,
                });
            }
            WorkerEvent::CompactStart { worker_id, .. } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.awaiting_compact = false;
                    st.compacting = true;
                    st.handle.busy = true;
                    if st.busy_since.is_none() {
                        st.busy_since = Some(now);
                    }
                }
            }
            WorkerEvent::Compact {
                worker_id,
                ts,
                reason,
                checkpoint_turn,
                leaf_id,
                compact_usage,
                cumulative_usage,
                cumulative_cost_usd,
                context,
            } => {
                let mut resolved_leaf = None;
                let mut ctx_pct = None;
                let mut ctx_suffix = String::new();
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.streaming_reasoning.clear();
                    st.receiving_reasoning = false;
                    st.turn_reply_buf.clear();
                    st.compacting = false;
                    st.awaiting_compact = false;
                    if reason.eq_ignore_ascii_case("Anix-Control: compact")
                        && !st.awaiting_user_cycle
                        && !st.has_pending_inbox_prompts()
                    {
                        st.handle.busy = false;
                        st.busy_since = None;
                        st.tps.on_abort_or_idle();
                    }
                    if let Some(u) = cumulative_usage {
                        st.handle.session_usage = u;
                    }
                    if cumulative_cost_usd.is_some() {
                        st.handle.session_cost_usd = cumulative_cost_usd;
                    }
                    if let Some(cu) = compact_usage {
                        let ts_unix = parse_rfc3339_unix(&ts).unwrap_or_else(now_unix_secs);
                        let prov = (!st.handle.current_provider.is_empty())
                            .then(|| st.handle.current_provider.clone())
                            .or_else(|| st.handle.spec.provider.clone());
                        let model = if !st.handle.current_model.is_empty() {
                            st.handle.current_model.clone()
                        } else {
                            st.handle.spec.model.clone().unwrap_or_default()
                        };
                        st.turn_usage_log.push(TurnUsageRecord {
                            ts_unix,
                            provider: prov,
                            model,
                            usage: cu,
                            is_aggregate_baseline: false,
                        });
                    }
                    if let Some(c) = context {
                        let pct = if c.max_tokens > 0 {
                            (c.tokens.saturating_mul(100) / u64::from(c.max_tokens)).min(100)
                        } else {
                            0
                        };
                        ctx_pct = Some(pct);
                        ctx_suffix = format!(" · ctx {pct}%");
                        st.handle.context = Some(c);
                    }
                    if leaf_id.is_some() {
                        let safe_leaf = resolve_resumable_leaf(&st.handle.spec.wal_path, leaf_id);
                        st.handle.current_leaf = safe_leaf;
                        resolved_leaf = safe_leaf;
                    }
                }
                out.patches
                    .extend(self.timeline.finalize_streams(&worker_id));
                out.patches.push(self.timeline.push_compact(
                    &worker_id,
                    &reason,
                    checkpoint_turn,
                    ctx_pct,
                ));
                out.effects.push(RuntimeEffect::ResetTextStream {
                    worker_id: worker_id.clone(),
                });
                if worker_id == "main" && resolved_leaf.is_some() {
                    self.meta.active_leaf = resolved_leaf;
                    out.effects.push(RuntimeEffect::PersistMeta);
                }
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Info,
                    text: format!(
                        "🗜 [{worker_id}] compacted context ({reason}, checkpoint turn #{checkpoint_turn}{ctx_suffix})"
                    ),
                });
            }
            WorkerEvent::Fold {
                worker_id,
                from_turn,
                to_turn,
                summary,
            } => {
                out.patches.push(
                    self.timeline
                        .push_fold(&worker_id, from_turn, to_turn, &summary),
                );
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Muted,
                    text: format!("⊟ [{worker_id}] folded turns {from_turn}..{to_turn}: {summary}"),
                });
            }
            WorkerEvent::PlanUpdate { worker_id, steps } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.plan_steps = steps;
                    st.plan_touched_this_cycle = true;
                    st.plan_untouched_cycles = 0;
                }
            }
            WorkerEvent::SubagentUpdate {
                worker_id,
                id,
                started,
                pid,
                agent,
                model,
                task,
                is_async,
                ..
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.active_subagents.retain(|s| s.id != id);
                    if started {
                        st.active_subagents.push(TrackedSubagent {
                            id,
                            pid,
                            agent,
                            model,
                            task,
                            is_async,
                            started_at: now,
                        });
                    }
                }
            }
            WorkerEvent::BackgroundTasksUpdate {
                worker_id, tasks, ..
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    let prev_started: std::collections::HashMap<(String, String), Instant> = st
                        .background_tasks
                        .iter()
                        .map(|t| ((t.kind.clone(), t.id.clone()), t.started_at))
                        .collect();
                    st.background_tasks = tasks
                        .into_iter()
                        .map(|t| {
                            let started_at = prev_started
                                .get(&(t.kind.clone(), t.id.clone()))
                                .copied()
                                .unwrap_or(now);
                            TrackedBackgroundTask {
                                id: t.id,
                                kind: t.kind,
                                title: t.title,
                                cmd: t.cmd,
                                cwd: t.cwd,
                                status: t.status,
                                cancellable: t.cancellable,
                                started_at,
                            }
                        })
                        .collect();
                }
            }
            WorkerEvent::CycleEnd {
                worker_id,
                reason,
                exit_code,
                turns,
                cycle_usage,
                session_usage,
                session_cost_usd,
                context,
                leaf_id,
                ..
            } => {
                let mut cycle_elapsed: Option<Duration> = None;
                let mut resolved_leaf: Option<u64> = None;
                let mut has_leaf_update = false;
                let mut flushed_reasoning = String::new();
                let mut reply_preview = String::new();
                let is_focused = worker_id == self.focused_worker;
                let mut was_compact_cycle = false;
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    cycle_elapsed = st.busy_since.map(|t| now.saturating_duration_since(t));
                    st.tps
                        .on_cycle_end(cycle_elapsed, cycle_usage.as_ref(), now);
                    reconcile_cycle_end_turns(&mut st.total_turns, &mut st.cycle_turns_seen, turns);
                    st.last_exit_code = Some(exit_code);
                    was_compact_cycle = st.compacting;
                    st.handle.busy = false;
                    st.active_cycle_running = false;
                    st.busy_since = None;
                    st.compacting = false;
                    st.awaiting_compact = false;
                    st.receiving_reasoning = false;
                    st.active_tools.clear();
                    if !was_compact_cycle {
                        if !st.plan_steps.is_empty() {
                            if st.plan_touched_this_cycle {
                                st.plan_untouched_cycles = 0;
                            } else {
                                st.plan_untouched_cycles =
                                    st.plan_untouched_cycles.saturating_add(1);
                                if st.plan_untouched_cycles >= 2 {
                                    st.plan_steps.clear();
                                    st.plan_untouched_cycles = 0;
                                }
                            }
                        } else {
                            st.plan_untouched_cycles = 0;
                        }
                        st.plan_touched_this_cycle = false;
                    }
                    if !st.turn_reply_buf.trim().is_empty() {
                        reply_preview = st
                            .turn_reply_buf
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .to_owned();
                        st.last_assistant_reply = std::mem::take(&mut st.turn_reply_buf);
                    } else {
                        st.turn_reply_buf.clear();
                    }
                    if is_focused {
                        flushed_reasoning = st.take_streaming_reasoning_to_detail();
                    } else {
                        st.streaming_reasoning.clear();
                    }
                    if let Some(u) = session_usage
                        && (self.meta.acp_profile.is_none()
                            || u.input_tokens.saturating_add(u.output_tokens)
                                > st.handle
                                    .session_usage
                                    .input_tokens
                                    .saturating_add(st.handle.session_usage.output_tokens))
                    {
                        st.handle.session_usage = u;
                    }
                    if session_cost_usd.is_some() {
                        st.handle.session_cost_usd = session_cost_usd;
                    }
                    if context.is_some() {
                        st.handle.context = context;
                    }
                    if leaf_id.is_some() {
                        let safe_leaf = resolve_resumable_leaf(&st.handle.spec.wal_path, leaf_id);
                        st.handle.current_leaf = safe_leaf;
                        resolved_leaf = safe_leaf;
                        has_leaf_update = true;
                    }
                }
                if worker_id == "main" {
                    self.sync_seeded_acp_from_main();
                }
                out.patches
                    .extend(self.timeline.finalize_streams(&worker_id));
                if worker_id == "main" {
                    if has_leaf_update {
                        self.meta.active_leaf = resolved_leaf;
                    }
                    if let Some(c) = self
                        .workers
                        .get("main")
                        .and_then(|st| st.handle.context)
                        .filter(|c| c.max_tokens > 0)
                    {
                        let _ = self.update_main_context_telemetry(c.tokens, c.max_tokens, &mut out);
                    }
                    let produced_reply = turns > 0 || !reply_preview.is_empty();
                    if produced_reply {
                        self.meta.reply_seq = self.meta.reply_seq.saturating_add(1);
                        if self.meta.is_automated_subsession() && !self.last_prompt_was_human {
                            self.meta.read_seq = self.meta.reply_seq;
                        }
                    }
                    self.last_prompt_was_human = false;
                    if !was_compact_cycle
                        && !matches!(exit_code, 130 | -2)
                        && (produced_reply || exit_code != 0)
                    {
                        self.meta.completion_seq = self.meta.completion_seq.saturating_add(1);
                    }
                    let fresh_preview = self
                        .workers
                        .get("main")
                        .and_then(|st| {
                            crate::session::summarize_reply_preview(&st.last_assistant_reply)
                        })
                        .or_else(|| latest_assistant_preview_from_timeline(&self.timeline));
                    if fresh_preview.is_some() {
                        self.meta.last_preview = fresh_preview;
                    }
                    self.meta.updated_at = now_rfc3339();
                    self.last_accessed_at = now;
                    self.last_activity_touch = Some(now);
                    self.last_activity_persist = Some(now);
                    self.timeline.compact_journal_if_needed();
                    out.effects.push(RuntimeEffect::PersistMeta);
                }

                if is_focused {
                    out.effects.push(RuntimeEffect::FlushTextStream {
                        worker_id: worker_id.clone(),
                        reasoning: flushed_reasoning,
                        add_trailing_blank: true,
                    });
                } else {
                    out.effects.push(RuntimeEffect::ResetTextStream {
                        worker_id: worker_id.clone(),
                    });
                    out.effects.push(RuntimeEffect::BackgroundCycleDone {
                        worker_id: worker_id.clone(),
                        reason,
                        turns,
                        reply_preview,
                    });
                }

                if let Some(elapsed) = cycle_elapsed {
                    out.effects
                        .push(RuntimeEffect::NotifyCycleDone { worker_id, elapsed });
                }
            }
            WorkerEvent::Idle {
                worker_id, reason, ..
            } => {
                if worker_id == "main" {
                    self.acp_replay_pending = false;
                }
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    let compact_rejected = reason
                        .as_deref()
                        .is_some_and(|r| r.eq_ignore_ascii_case("compact_unsupported"));
                    if compact_rejected {
                        st.awaiting_compact = false;
                        st.compacting = false;
                        if !st.awaiting_user_cycle && !st.has_pending_inbox_prompts() {
                            st.handle.busy = false;
                            st.active_cycle_running = false;
                            st.busy_since = None;
                            st.cycle_turns_seen = 0;
                            st.tps.on_abort_or_idle();
                        }
                    } else if !st.awaiting_compact && !st.awaiting_user_cycle {
                        st.handle.busy = false;
                        st.active_cycle_running = false;
                        st.busy_since = None;
                        st.cycle_turns_seen = 0;
                        st.compacting = false;
                        st.tps.on_abort_or_idle();
                    }
                }
            }
            WorkerEvent::ProviderError {
                worker_id,
                code,
                message,
            } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.busy = false;
                    st.active_cycle_running = false;
                    st.busy_since = None;
                    st.cycle_turns_seen = 0;
                    st.compacting = false;
                    st.awaiting_compact = false;
                    st.awaiting_user_cycle = false;
                    st.receiving_reasoning = false;
                    st.streaming_reasoning.clear();
                    st.turn_reply_buf.clear();
                    st.tps.on_abort_or_idle();
                }
                out.patches
                    .extend(self.timeline.finalize_streams(&worker_id));
                out.effects.push(RuntimeEffect::ResetTextStream {
                    worker_id: worker_id.clone(),
                });
                let text = format!("✗ [{worker_id}] provider error ({code}): {message}");
                out.patches.push(self.timeline.push_notice(
                    NoticeSeverity::Error,
                    Some(&worker_id),
                    text.clone(),
                ));
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Error,
                    text,
                });
            }
            WorkerEvent::Warning { worker_id, message } => {
                let text = format!("⚠ [{worker_id}] {message}");
                out.patches.push(self.timeline.push_notice(
                    NoticeSeverity::Warning,
                    Some(&worker_id),
                    text.clone(),
                ));
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Warning,
                    text,
                });
            }
            WorkerEvent::ContextUpdate { worker_id, context } => {
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    st.handle.context = Some(context);
                }
                if worker_id == "main"
                    && context.max_tokens > 0
                    && self.update_main_context_telemetry(
                        context.tokens,
                        context.max_tokens,
                        &mut out,
                    )
                {
                    out.effects.push(RuntimeEffect::PersistMeta);
                }
            }
            WorkerEvent::SessionReplay {
                worker_id,
                messages,
            } => {
                if worker_id == "main" {
                    if self.acp_replay_pending {
                        self.acp_replay_pending = false;
                        out.patches.push(
                            self.timeline
                                .seed_from_acp_replay_preserving_live(&worker_id, &messages),
                        );
                        out.effects
                            .push(RuntimeEffect::AcpSessionReplayed { messages });
                    } else {
                        // Local `timeline.jsonl` was already hydrated: preserve full local
                        // tool cards, reasoning, and interrupted turns; only append genuinely
                        // newer turns added externally outside `anix-agent`.
                        let extra = self.timeline.merge_acp_replay_tail(&worker_id, &messages);
                        if !extra.is_empty() {
                            out.patches.extend(extra);
                        }
                    }
                }
            }
            WorkerEvent::StderrLine { worker_id, line } => {
                let text = format!("[{worker_id} stderr] {line}");
                out.patches.push(self.timeline.push_notice(
                    NoticeSeverity::Muted,
                    Some(&worker_id),
                    text.clone(),
                ));
                out.effects.push(RuntimeEffect::Notice {
                    severity: NoticeSeverity::Muted,
                    text,
                });
            }
            WorkerEvent::Exited {
                worker_id,
                exit_code,
            } => {
                if worker_id == "main" {
                    self.acp_replay_pending = false;
                }
                let mut iso = WorkerIsolation::Shared;
                let mut was_busy = false;
                if let Some(st) = self.workers.get_mut(&worker_id) {
                    was_busy = st.handle.busy || st.active_cycle_running || st.awaiting_user_cycle;
                    st.handle.alive = false;
                    st.handle.busy = false;
                    st.active_cycle_running = false;
                    st.busy_since = None;
                    st.cycle_turns_seen = 0;
                    st.compacting = false;
                    st.awaiting_compact = false;
                    st.awaiting_user_cycle = false;
                    st.receiving_reasoning = false;
                    st.streaming_reasoning.clear();
                    st.turn_reply_buf.clear();
                    st.active_tools.clear();
                    st.background_tasks.clear();
                    st.acp_child_pid = None;
                    st.tps.on_abort_or_idle();
                    st.queued_prompts.clear();
                    st.in_flight_steers.clear();
                    iso = std::mem::take(&mut st.isolation);
                }
                out.patches
                    .extend(self.timeline.finalize_streams(&worker_id));
                out.effects.push(RuntimeEffect::ResetTextStream {
                    worker_id: worker_id.clone(),
                });
                if worker_id == "main" && exit_code != 0 {
                    let safe_leaf =
                        resolve_resumable_leaf(&self.meta.active_wal, self.meta.active_leaf);
                    let mut persist_needed = false;
                    if safe_leaf != self.meta.active_leaf {
                        self.meta.active_leaf = safe_leaf;
                        if let Some(st) = self.workers.get_mut("main") {
                            st.handle.current_leaf = safe_leaf;
                        }
                        persist_needed = true;
                    }
                    if !matches!(exit_code, 130 | -2) {
                        self.meta.completion_seq = self.meta.completion_seq.saturating_add(1);
                        persist_needed = true;
                    }
                    if persist_needed {
                        out.effects.push(RuntimeEffect::PersistMeta);
                    }
                }
                let unexpected_busy_crash =
                    was_busy && exit_code != 0 && !matches!(exit_code, 130 | -2);
                let (severity, text) = if exit_code == 0 {
                    (
                        NoticeSeverity::Muted,
                        format!("● [{worker_id}] finished (exit={exit_code})"),
                    )
                } else if unexpected_busy_crash {
                    (
                        NoticeSeverity::Error,
                        format!(
                            "✗ [{worker_id}] worker exited unexpectedly while busy (exit={exit_code})"
                        ),
                    )
                } else {
                    (
                        NoticeSeverity::Warning,
                        format!("● [{worker_id}] finished (exit={exit_code})"),
                    )
                };
                out.patches.push(self.timeline.push_notice(
                    severity,
                    Some(&worker_id),
                    text.clone(),
                ));
                out.effects.push(RuntimeEffect::Notice { severity, text });
                out.effects.push(RuntimeEffect::WorkerExited {
                    worker_id,
                    exit_code,
                    isolation: iso,
                });
            }
        }

        out
    }

    /// Update cached main-worker context telemetry and detect upstream silent auto-compaction.
    /// When a sharp drop (`detect_upstream_context_compaction`) is observed while context packs
    /// or visual UI instructions were previously injected, clears them so the next turn
    /// automatically re-injects fresh versioned context, and emits a low-noise info notice.
    fn update_main_context_telemetry(
        &mut self,
        tokens: u64,
        max_tokens: u32,
        out: &mut WorkerEventOutcome,
    ) -> bool {
        let prev_tokens = self.meta.last_context_tokens;
        let mut dirty = false;
        if detect_upstream_context_compaction(prev_tokens, tokens)
            && (!self.meta.injected_contexts.is_empty() || self.meta.visual_ui_spec_version > 0)
        {
            self.meta.injected_contexts.clear();
            self.meta.visual_ui_spec_version = 0;
            dirty = true;
            let prev = prev_tokens.unwrap_or(0);
            let text = format!(
                "🗜 detected upstream context compaction ({prev} → {tokens} tokens); scheduled context re-injection"
            );
            out.patches.push(self.timeline.push_notice(
                NoticeSeverity::Info,
                Some("main"),
                text.clone(),
            ));
            out.effects.push(RuntimeEffect::Notice {
                severity: NoticeSeverity::Info,
                text,
            });
        }
        if self.meta.last_context_tokens != Some(tokens)
            || self.meta.last_context_max_tokens != Some(max_tokens)
        {
            self.meta.last_context_tokens = Some(tokens);
            self.meta.last_context_max_tokens = Some(max_tokens);
            dirty = true;
        }
        dirty
    }
}

fn next_worker_seq_from_disk(session_dir: &std::path::Path) -> u32 {
    let mut max_seq = 0u32;
    if let Ok(rd) = std::fs::read_dir(session_dir.join("workers")) {
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && let Some(num_str) = name.strip_prefix('w')
                && let Ok(n) = num_str.parse::<u32>()
            {
                max_seq = max_seq.max(n);
            }
        }
    }
    max_seq.saturating_add(1)
}

fn latest_assistant_preview_from_timeline(timeline: &TimelineProjection) -> Option<String> {
    timeline
        .items()
        .iter()
        .rev()
        .find_map(|item| match &item.kind {
            workbench_proto::timeline::TimelineItemKind::AssistantMessage { text, .. } => {
                crate::session::summarize_reply_preview(text)
            }
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::AcpRunStartMeta;
    use workbench_proto::timeline::TimelineItemKind;

    fn make_test_session(acp_session_id: Option<&str>) -> SessionRuntime {
        let dir = std::env::temp_dir().join(format!(
            "anix-rt-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let meta = SessionMeta {
            id: "s-test".into(),
            title: "[acp:agy] test".into(),
            cwd: dir.clone(),
            created_at: now_rfc3339(),
            updated_at: now_rfc3339(),
            agent_path: dir.join("default.agent"),
            active_wal: dir.join("main.wal.jsonl"),
            active_leaf: None,
            model: Some("gemini-3".into()),
            provider: Some("acp:agy".into()),
            acp_profile: Some("agy".into()),
            acp_session_id: acp_session_id.map(str::to_owned),
            acp_mode: None,
            reasoning_effort: None,
            approval_policy: ApprovalPolicy::Ask,
            import_source: None,
            external_session_id: None,
            last_context_tokens: None,
            last_context_max_tokens: None,
            last_supports_compact: None,
            reply_seq: 0,
            completion_seq: 0,
            read_seq: 0,
            manually_unread: false,
            last_preview: None,
            parent_session_id: None,
            parent_node: None,
            parent_bot_id: None,
            goal_id: None,
            delegated_by: None,
            workspace_mode: None,
            worktree_branch: None,
            worktree_repo_root: None,
            workflow_run_id: None,
            workflow_step_key: None,
            source: None,
            muted_in_sidebar: false,
            remote_children: Vec::new(),
            visual_ui_spec_version: 0,
            injected_contexts: std::collections::BTreeMap::new(),
            auto_resume: None,
            prev_session_id: None,
        };
        let mut sess = SessionRuntime::new(
            dir.clone(),
            meta,
            false,
            "gemini-3".into(),
            "acp:agy".into(),
            0,
            ApprovalPolicy::Ask,
            HashSet::new(),
            false,
        );
        sess.workers.insert(
            "main".into(),
            WorkerRuntime::new(WorkerHandle::mock_for_test(1, &dir)),
        );
        sess
    }

    #[test]
    fn run_start_refuses_to_overwrite_existing_bound_acp_session_id() {
        let mut sess = make_test_session(Some("orig-uuid-1234"));
        let out = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::RunStart {
                    worker_id: "main".into(),
                    model: "gemini-3".into(),
                    provider: "acp:agy".into(),
                    shell: "acp".into(),
                    leaf_id: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: None,
                    acp_meta: Some(Box::new(AcpRunStartMeta {
                        session_id: Some("brand-new-empty-uuid".into()),
                        acp_pid: None,
                        available_models: Vec::new(),
                        model_options: Vec::new(),
                        thought_level: None,
                        thought_config_id: None,
                        available_thought_levels: Vec::new(),
                        mode_config_id: None,
                        active_mode: None,
                        mode_options: Vec::new(),
                        supports_load_session: true,
                        supports_native_steer: true,
                        supports_fork: false,
                        available_commands: Vec::new(),
                    })),
                },
            },
            Instant::now(),
        );
        assert!(out.accepted);
        assert_eq!(sess.meta.acp_session_id.as_deref(), Some("orig-uuid-1234"));
        assert!(out.patches.iter().any(|p| matches!(
            p,
            TimelinePatch::Append { item }
                if matches!(&item.kind, TimelineItemKind::Notice { severity: NoticeSeverity::Warning, text, .. } if text.contains("preserving original session ID"))
        )));
    }

    #[test]
    fn run_start_emits_cache_acp_profile_models_effect() {
        let mut sess = make_test_session(Some("orig-uuid-1234"));
        let out = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::RunStart {
                    worker_id: "main".into(),
                    model: "gemini-4-neon".into(),
                    provider: "acp:agy".into(),
                    shell: "acp".into(),
                    leaf_id: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: None,
                    acp_meta: Some(Box::new(AcpRunStartMeta {
                        session_id: Some("orig-uuid-1234".into()),
                        acp_pid: None,
                        available_models: vec!["gemini-4-neon".into(), "claude-opus-5-5".into()],
                        model_options: vec![workbench_proto::ModelOptionInfo {
                            id: "gemini-4-neon".into(),
                            label: "Gemini 4 Neon".into(),
                            group: Some("Google".into()),
                        }],
                        thought_level: Some("high".into()),
                        thought_config_id: Some("reasoning".into()),
                        available_thought_levels: vec!["low".into(), "high".into()],
                        mode_config_id: None,
                        active_mode: None,
                        mode_options: Vec::new(),
                        supports_load_session: true,
                        supports_native_steer: true,
                        supports_fork: false,
                        available_commands: Vec::new(),
                    })),
                },
            },
            Instant::now(),
        );
        assert!(out.accepted);
        assert!(out.effects.iter().any(|e| matches!(
            e,
            RuntimeEffect::CacheAcpProfileModels {
                profile,
                available_models,
                available_thought_levels,
                ..
            } if profile == "agy"
                && available_models.len() == 2
                && available_thought_levels == &["low".to_owned(), "high".to_owned()]
        )));
    }

    #[test]
    fn inbox_steered_finalizes_open_stream_before_next_reply() {
        let mut sess = make_test_session(Some("orig-uuid-1234"));
        sess.timeline.push_text_delta("main", "first part ");
        sess.timeline.push_user_message("main", "change plan", true);

        let out = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::InboxSteered {
                    worker_id: "main".into(),
                    count: 1,
                    message_ids: Vec::new(),
                },
            },
            Instant::now(),
        );
        assert!(out.accepted);
        sess.timeline.push_text_delta("main", "second reply");

        // Items: [0] first assistant (finalized), [1] steering user msg, [2] steered notice, [3] new assistant below!
        assert_eq!(sess.timeline.items().len(), 4);
        assert!(matches!(
            &sess.timeline.items()[0].kind,
            TimelineItemKind::AssistantMessage { text, streaming: false, .. } if text == "first part "
        ));
        assert!(matches!(
            &sess.timeline.items()[3].kind,
            TimelineItemKind::AssistantMessage { text, .. } if text == "second reply"
        ));
    }

    #[test]
    fn queued_prompt_commits_on_inbox_steered_in_order() {
        let mut sess = make_test_session(Some("orig-uuid-1234"));
        sess.timeline.push_text_delta("main", "working on step 1");
        let w = sess.workers.get_mut("main").unwrap();
        w.queued_prompts.push(QueuedPrompt {
            id: "ui_1".into(),
            origin: workbench_proto::PromptOrigin::Human,
            preview: "first".into(),
            display: "first".into(),
            media: Vec::new(),
            custom_notice: None,
        });
        w.queued_prompts.push(QueuedPrompt {
            id: "ui_2".into(),
            origin: workbench_proto::PromptOrigin::Human,
            preview: "steer now".into(),
            display: "steer now".into(),
            media: Vec::new(),
            custom_notice: None,
        });
        assert_eq!(
            sess.workers_snapshot(Instant::now())[0]
                .queued_prompts
                .len(),
            2
        );

        // Targeted steer of `ui_2` commits ONLY `ui_2` and preserves `ui_1` in the queue.
        let out = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::InboxSteered {
                    worker_id: "main".into(),
                    count: 1,
                    message_ids: vec!["ui_2".into()],
                },
            },
            Instant::now(),
        );
        assert!(out.accepted);
        let remaining = &sess.workers.get("main").unwrap().queued_prompts;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "ui_1");
        sess.timeline.push_text_delta("main", "steered reply");

        assert_eq!(sess.timeline.items().len(), 4);
        assert!(matches!(
            &sess.timeline.items()[0].kind,
            TimelineItemKind::AssistantMessage { text, streaming: false, .. } if text == "working on step 1"
        ));
        assert!(matches!(
            &sess.timeline.items()[1].kind,
            TimelineItemKind::UserMessage { text, steering: true, .. } if text == "steer now"
        ));
        assert!(matches!(
            &sess.timeline.items()[3].kind,
            TimelineItemKind::AssistantMessage { text, .. } if text == "steered reply"
        ));
    }

    #[test]
    fn in_flight_steer_deduplicates_on_inbox_steered_and_preserves_queued_prompts() {
        let mut sess = make_test_session(Some("orig-uuid-1234"));
        sess.timeline.push_text_delta("main", "working on step 1");
        // Direct Steer already landed in `timeline` + `in_flight_steers`, while an earlier Queue
        // prompt sits in `queued_prompts`.
        sess.timeline.push_user_message("main", "direct steer now", true);
        let w = sess.workers.get_mut("main").unwrap();
        w.active_cycle_running = true;
        w.awaiting_user_cycle = true;
        w.queued_prompts.push(QueuedPrompt {
            id: "q_1".into(),
            origin: workbench_proto::PromptOrigin::Human,
            preview: "queued follow-up".into(),
            display: "queued follow-up".into(),
            media: Vec::new(),
            custom_notice: None,
        });
        w.in_flight_steers.push("steer_1".into());
        assert!(w.has_pending_inbox_prompts());
        // `in_flight_steers` must NEVER leak into `WorkerSnapshot.queued_prompts`.
        assert_eq!(
            sess.workers_snapshot(Instant::now())[0].queued_prompts.len(),
            1
        );

        // Worker confirms `InboxSteered` for `steer_1` only -> no duplicate UserMessage, `q_1` stays!
        let out = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::InboxSteered {
                    worker_id: "main".into(),
                    count: 1,
                    message_ids: vec!["steer_1".into()],
                },
            },
            Instant::now(),
        );
        assert!(out.accepted);
        let w = sess.workers.get("main").unwrap();
        assert!(w.in_flight_steers.is_empty());
        assert_eq!(w.queued_prompts.len(), 1);
        assert_eq!(w.queued_prompts[0].id, "q_1");
        assert!(w.awaiting_user_cycle, "queued prompt still awaiting next cycle");

        let user_msgs: Vec<_> = sess
            .timeline
            .items()
            .iter()
            .filter_map(|it| match &it.kind {
                TimelineItemKind::UserMessage { text, steering, .. } => {
                    Some((text.as_str(), *steering))
                }
                _ => None,
            })
            .collect();
        assert_eq!(user_msgs, vec![("direct steer now", true)]);
    }

    #[test]
    fn in_flight_steer_fallback_cycle_start_clears_without_duplicate_or_async_wake_notice() {
        let mut sess = make_test_session(Some("orig-uuid-1234"));
        sess.timeline.push_user_message("main", "late steer", true);
        {
            let w = sess.workers.get_mut("main").unwrap();
            w.active_cycle_running = false;
            w.awaiting_user_cycle = false;
            w.in_flight_steers.push("steer_late".into());
            assert!(w.has_pending_inbox_prompts());
        }

        // Previous turn ended before `poll_steer` grabbed `steer_late`, so worker picks it up
        // as the next turn's `CycleStart { source: "inbox" }`.
        let out = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleStart {
                    worker_id: "main".into(),
                    cycle_id: 2,
                    source: "inbox".into(),
                },
            },
            Instant::now(),
        );
        assert!(out.accepted);
        let w = sess.workers.get("main").unwrap();
        assert!(w.in_flight_steers.is_empty());
        assert!(!w.has_pending_inbox_prompts());

        let user_count = sess
            .timeline
            .items()
            .iter()
            .filter(|it| matches!(it.kind, TimelineItemKind::UserMessage { .. }))
            .count();
        assert_eq!(user_count, 1, "must not duplicate already-rendered steer UserMessage");
        let has_async_notice = sess.timeline.items().iter().any(|it| {
            matches!(&it.kind, TimelineItemKind::Notice { text, .. } if text.contains("woke from Maildir inbox"))
        });
        assert!(
            !has_async_notice,
            "fallback CycleStart for in_flight_steers must not emit spurious async-wake notice"
        );
    }

    #[test]
    fn queued_prompt_commits_on_next_cycle_start_without_splitting_active_stream() {
        let mut sess = make_test_session(Some("orig-uuid-1234"));
        sess.timeline.push_text_delta("main", "turn 1 answer");
        sess.workers
            .get_mut("main")
            .unwrap()
            .queued_prompts
            .push(QueuedPrompt {
                id: "ui_hi2".into(),
                origin: workbench_proto::PromptOrigin::Human,
                preview: "hi2".into(),
                display: "hi2".into(),
                media: Vec::new(),
                custom_notice: None,
            });

        // Turn 1 finishes and briefly emits Idle before Turn 2 starts: queued prompt MUST survive!
        let _ = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleEnd {
                    worker_id: "main".into(),
                    cycle_id: 1,
                    source: "inbox".into(),
                    reason: "end_turn".into(),
                    exit_code: 0,
                    turns: 1,
                    cycle_usage: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: None,
                    leaf_id: None,
                },
            },
            Instant::now(),
        );
        let _ = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::Idle {
                    worker_id: "main".into(),
                    active_holds: 0,
                    reason: None,
                },
            },
            Instant::now(),
        );
        assert_eq!(sess.workers.get("main").unwrap().queued_prompts.len(), 1);

        // Turn 2 picks up the queued prompt cleanly via CycleStart.
        let _ = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleStart {
                    worker_id: "main".into(),
                    cycle_id: 2,
                    source: "inbox".into(),
                },
            },
            Instant::now(),
        );
        assert!(sess.workers.get("main").unwrap().queued_prompts.is_empty());
        sess.timeline.push_text_delta("main", "turn 2 answer");

        assert_eq!(sess.timeline.items().len(), 3);
        assert!(matches!(
            &sess.timeline.items()[0].kind,
            TimelineItemKind::AssistantMessage { text, streaming: false, .. } if text == "turn 1 answer"
        ));
        assert!(matches!(
            &sess.timeline.items()[1].kind,
            TimelineItemKind::UserMessage { text, steering: false, .. } if text == "hi2"
        ));
        assert!(matches!(
            &sess.timeline.items()[2].kind,
            TimelineItemKind::AssistantMessage { text, .. } if text == "turn 2 answer"
        ));
    }

    #[test]
    fn cycle_end_advances_reply_seq_and_marks_unread() {
        let mut sess = make_test_session(None);
        assert!(!sess.meta.has_unread());

        // Empty cancelled cycle (turns=0, no reply text) must NOT falsely trigger unread.
        sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleEnd {
                    worker_id: "main".into(),
                    cycle_id: 1,
                    source: "user".into(),
                    reason: "cancelled".into(),
                    exit_code: 0,
                    turns: 0,
                    cycle_usage: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: None,
                    leaf_id: None,
                },
            },
            Instant::now(),
        );
        assert!(!sess.meta.has_unread());
        assert_eq!(sess.meta.reply_seq, 0);

        // Completed reply cycle increments `reply_seq` -> unread until acknowledged.
        sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleEnd {
                    worker_id: "main".into(),
                    cycle_id: 2,
                    source: "user".into(),
                    reason: "end_turn".into(),
                    exit_code: 0,
                    turns: 1,
                    cycle_usage: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: None,
                    leaf_id: None,
                },
            },
            Instant::now(),
        );
        assert!(sess.meta.has_unread());
        assert_eq!(sess.meta.reply_seq, 1);
        assert_eq!(sess.meta.read_seq, 0);

        // Marking read catches `read_seq` up to `reply_seq` with O(1) fixed storage.
        sess.meta.read_seq = sess.meta.reply_seq;
        assert!(!sess.meta.has_unread());

        // Automated subagent / workflow sessions suppress unread white dots for non-human turns
        // while still incrementing `reply_seq` for parent pull-watchers and `wf wait --session`.
        let mut sub = make_test_session(None);
        sub.meta.parent_session_id = Some("s-parent".into());
        sub.meta.delegated_by = Some("mcp:anix".into());
        assert!(sub.meta.is_automated_subsession());

        sub.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleEnd {
                    worker_id: "main".into(),
                    cycle_id: 1,
                    source: "agent".into(),
                    reason: "end_turn".into(),
                    exit_code: 0,
                    turns: 1,
                    cycle_usage: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: None,
                    leaf_id: None,
                },
            },
            Instant::now(),
        );
        assert_eq!(sub.meta.reply_seq, 1);
        assert_eq!(sub.meta.read_seq, 1);
        assert!(!sub.meta.has_unread());

        // A human-initiated turn in the same session DOES raise an unread dot, then resets.
        sub.last_prompt_was_human = true;
        sub.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleEnd {
                    worker_id: "main".into(),
                    cycle_id: 2,
                    source: "user".into(),
                    reason: "end_turn".into(),
                    exit_code: 0,
                    turns: 1,
                    cycle_usage: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: None,
                    leaf_id: None,
                },
            },
            Instant::now(),
        );
        assert_eq!(sub.meta.reply_seq, 2);
        assert_eq!(sub.meta.read_seq, 1);
        assert!(sub.meta.has_unread());
        assert!(!sub.last_prompt_was_human);

        // Markdown reply text is compressed into a clean, bounded `last_preview` with links/tables cleaned.
        let preview = crate::session::summarize_reply_preview(
            "## Summary\n\n```rust\nfn hidden() {}\n```\n- **Spark** finished in [web_auth.rs](file:///Users/wenl/works/anix/web_auth.rs#L19-L24) at `05:06`.\n| Metric | Value |\n| --- | --- |\n| TPS | 294 |\nSecond line of detail.",
        )
        .expect("preview generated");
        assert!(preview.contains("Summary"));
        assert!(preview.contains("Spark finished in web_auth.rs at 05:06."));
        assert!(!preview.contains("file://"));
        assert!(!preview.contains("| Metric"));
        assert!(!preview.contains("fn hidden"));
        assert!(preview.chars().count() <= crate::session::MAX_REPLY_PREVIEW_CHARS);

        // Live running tool activity is surfaced immediately on `live_activity_summary()`.
        sess.workers.get_mut("main").unwrap().handle.busy = true;
        sess.workers
            .get_mut("main")
            .unwrap()
            .active_tools
            .push(ToolRunState {
                id: "tc-1".into(),
                name: "run_command".into(),
                cmd: "cargo test --workspace".into(),
                output: None,
                exit_code: None,
                turn_id: None,
                started_at: Instant::now(),
                duration: None,
                backgrounded: false,
                cancellable: false,
                terminal_id: None,
            });
        assert_eq!(
            sess.live_activity_summary().as_deref(),
            Some("Running run_command: cargo test --workspace")
        );
        sess.workers.get_mut("main").unwrap().active_tools.clear();
        sess.workers.get_mut("main").unwrap().receiving_reasoning = true;
        assert_eq!(sess.live_activity_summary().as_deref(), Some("Thinking…"));
    }

    #[test]
    fn compact_start_and_acp_compact_cycle_preserve_compacting_and_survive_startup_idle() {
        let mut sess = make_test_session(Some("acp-compact-uuid"));

        // 1. User initiates `/compact` right as a lazily spawned worker boots:
        //    startup `Idle` MUST NOT wipe `compacting` or `busy` while `awaiting_compact` is set.
        {
            let st = sess.workers.get_mut("main").unwrap();
            st.handle.busy = true;
            st.compacting = true;
            st.awaiting_compact = true;
        }
        let _ = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::Idle {
                    worker_id: "main".into(),
                    active_holds: 0,
                    reason: Some("startup".into()),
                },
            },
            Instant::now(),
        );
        let st = sess.workers.get("main").unwrap();
        assert!(st.handle.busy);
        assert!(st.compacting);
        assert!(st.awaiting_compact);
        assert_eq!(
            sess.live_activity_summary().as_deref(),
            Some("Compacting context…")
        );

        // 2. If the user queues a prompt while compacting, ACP `CycleStart(source="compact")`
        //    + `CompactStart` MUST keep `compacting = true` and leave the queued prompt intact.
        {
            let st = sess.workers.get_mut("main").unwrap();
            st.awaiting_user_cycle = true;
            st.queued_prompts.push(QueuedPrompt {
                id: "ui_after_compact".into(),
                origin: workbench_proto::PromptOrigin::Human,
                preview: "hi".into(),
                display: "hi".into(),
                media: Vec::new(),
                custom_notice: None,
            });
        }
        let _ = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleStart {
                    worker_id: "main".into(),
                    cycle_id: 1,
                    source: "compact".into(),
                },
            },
            Instant::now(),
        );
        let _ = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CompactStart {
                    worker_id: "main".into(),
                    reason: "Anix-Control: compact".into(),
                },
            },
            Instant::now(),
        );
        let st = sess.workers.get("main").unwrap();
        assert!(st.compacting);
        assert!(!st.awaiting_compact);
        assert_eq!(st.queued_prompts.len(), 1);
        assert_eq!(
            sess.live_activity_summary().as_deref(),
            Some("Compacting context…")
        );

        // 3. Native `Compact` completion clears `compacting`, but keeps `busy = true` because
        //    the queued prompt is still waiting for the immediately following cycle.
        let _ = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::Compact {
                    worker_id: "main".into(),
                    ts: "2026-12-13T12:37:37Z".into(),
                    reason: "Anix-Control: compact".into(),
                    checkpoint_turn: 10,
                    leaf_id: None,
                    compact_usage: None,
                    cumulative_usage: None,
                    cumulative_cost_usd: None,
                    context: None,
                },
            },
            Instant::now(),
        );
        let st = sess.workers.get("main").unwrap();
        assert!(!st.compacting);
        assert!(st.handle.busy);

        // 4. `Idle(reason="compact_unsupported")` MUST clear `compacting` and `busy`.
        {
            let st = sess.workers.get_mut("main").unwrap();
            st.queued_prompts.clear();
            st.awaiting_user_cycle = false;
            st.compacting = true;
            st.awaiting_compact = true;
            st.handle.busy = true;
        }
        let _ = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::Idle {
                    worker_id: "main".into(),
                    active_holds: 0,
                    reason: Some("compact_unsupported".into()),
                },
            },
            Instant::now(),
        );
        let st = sess.workers.get("main").unwrap();
        assert!(!st.compacting);
        assert!(!st.awaiting_compact);
        assert!(!st.handle.busy);
    }

    #[test]
    fn plan_steps_lifecycle_clears_completed_on_next_cycle_and_stale_unfinished_after_two_turns() {
        let mut sess = make_test_session(None);
        let mk_step = |title: &str, status: PlanStepStatus| PlanStep {
            title: title.into(),
            status,
        };
        let cycle_start = |sess: &mut SessionRuntime, cycle_id: u64, source: &str| {
            let _ = sess.apply_worker_event(
                WorkerMessage {
                    instance_id: 1,
                    event: WorkerEvent::CycleStart {
                        worker_id: "main".into(),
                        cycle_id,
                        source: source.into(),
                    },
                },
                Instant::now(),
            );
        };
        let cycle_end = |sess: &mut SessionRuntime, cycle_id: u64, source: &str| {
            let _ = sess.apply_worker_event(
                WorkerMessage {
                    instance_id: 1,
                    event: WorkerEvent::CycleEnd {
                        worker_id: "main".into(),
                        cycle_id,
                        source: source.into(),
                        reason: "end_turn".into(),
                        exit_code: 0,
                        turns: 1,
                        cycle_usage: None,
                        session_usage: None,
                        session_cost_usd: None,
                        context: None,
                        leaf_id: None,
                    },
                },
                Instant::now(),
            );
        };
        let push_plan = |sess: &mut SessionRuntime, steps: Vec<PlanStep>| {
            let _ = sess.apply_worker_event(
                WorkerMessage {
                    instance_id: 1,
                    event: WorkerEvent::PlanUpdate {
                        worker_id: "main".into(),
                        steps,
                    },
                },
                Instant::now(),
            );
        };

        // 1. Completed plan survives its own CycleEnd and a `/compact` cycle, then clears on next user CycleStart.
        cycle_start(&mut sess, 1, "user");
        push_plan(
            &mut sess,
            vec![
                mk_step("Inspect", PlanStepStatus::Done),
                mk_step("Verify", PlanStepStatus::Done),
            ],
        );
        cycle_end(&mut sess, 1, "user");
        assert_eq!(sess.workers["main"].plan_steps.len(), 2);

        cycle_start(&mut sess, 2, "compact");
        cycle_end(&mut sess, 2, "compact");
        assert_eq!(
            sess.workers["main"].plan_steps.len(),
            2,
            "compact cycle must not clear plan"
        );

        cycle_start(&mut sess, 3, "user");
        assert!(
            sess.workers["main"].plan_steps.is_empty(),
            "completed plan must clear when next non-compact cycle begins"
        );
        cycle_end(&mut sess, 3, "user");

        // 2. Unfinished zombie plan survives 1 untouched cycle (and compact cycles), resets if touched,
        //    and auto-clears once 2 consecutive non-compact cycles complete without updating it.
        cycle_start(&mut sess, 4, "user");
        push_plan(
            &mut sess,
            vec![
                mk_step("Step 1", PlanStepStatus::Done),
                mk_step("Step 2", PlanStepStatus::InProgress),
            ],
        );
        cycle_end(&mut sess, 4, "user");
        assert_eq!(sess.workers["main"].plan_steps.len(), 2);
        assert_eq!(sess.workers["main"].plan_untouched_cycles, 0);

        // First untouched user cycle -> kept (untouched == 1)
        cycle_start(&mut sess, 5, "user");
        cycle_end(&mut sess, 5, "user");
        assert_eq!(sess.workers["main"].plan_steps.len(), 2);
        assert_eq!(sess.workers["main"].plan_untouched_cycles, 1);

        // Compact cycle must not advance untouched count
        cycle_start(&mut sess, 6, "compact");
        cycle_end(&mut sess, 6, "compact");
        assert_eq!(sess.workers["main"].plan_steps.len(), 2);
        assert_eq!(sess.workers["main"].plan_untouched_cycles, 1);

        // Touching the plan in cycle 7 resets untouched count back to 0
        cycle_start(&mut sess, 7, "user");
        push_plan(
            &mut sess,
            vec![
                mk_step("Step 1", PlanStepStatus::Done),
                mk_step("Step 2", PlanStepStatus::Pending),
            ],
        );
        cycle_end(&mut sess, 7, "user");
        assert_eq!(sess.workers["main"].plan_steps.len(), 2);
        assert_eq!(sess.workers["main"].plan_untouched_cycles, 0);

        // Two consecutive untouched non-compact cycles -> auto-cleared at end of cycle 9
        cycle_start(&mut sess, 8, "user");
        cycle_end(&mut sess, 8, "user");
        assert_eq!(sess.workers["main"].plan_steps.len(), 2);
        assert_eq!(sess.workers["main"].plan_untouched_cycles, 1);

        cycle_start(&mut sess, 9, "user");
        assert_eq!(
            sess.workers["main"].plan_steps.len(),
            2,
            "plan remains visible during cycle 9 in case the agent resumes it"
        );
        cycle_end(&mut sess, 9, "user");
        assert!(
            sess.workers["main"].plan_steps.is_empty(),
            "stale unfinished plan must auto-clear after 2 untouched non-compact cycles"
        );
        assert_eq!(sess.workers["main"].plan_untouched_cycles, 0);
    }

    #[test]
    fn draft_submit_barrier_suppresses_late_echo_and_dedups_client_msg_ids() {
        let mut sess = make_test_session(None);
        let t0 = Instant::now();

        // 1. Even when draft_text is already empty, clear_draft_on_submit MUST advance draft_rev.
        assert!(sess.draft_text.is_empty());
        assert_eq!(sess.draft_rev, 0);
        let (prev_preview, rev1) = sess.clear_draft_on_submit_at("ship release", t0);
        assert!(prev_preview.is_none());
        assert_eq!(rev1, 1);
        assert!(sess.draft_text.is_empty());

        // 2. Late SetDraft carrying the exact submitted text (even with trailing space) within 1500ms is ignored.
        assert!(
            sess.set_draft_text_at("ship release ", t0 + Duration::from_millis(400))
                .is_none()
        );
        assert!(sess.draft_text.is_empty());
        assert_eq!(sess.draft_rev, 1);

        // 3. Different new draft text within 1500ms IS accepted normally.
        let changed = sess
            .set_draft_text_at("next follow-up", t0 + Duration::from_millis(450))
            .expect("distinct draft accepted");
        assert_eq!(changed.2, 2);
        assert_eq!(sess.draft_text, "next follow-up");

        // 4. After 1500ms window passes, even the same text can be typed again cleanly.
        let (prev2, rev3) = sess.clear_draft_on_submit_at("repeat me", t0 + Duration::from_millis(500));
        assert_eq!(prev2.as_deref(), Some("next follow-up"));
        assert_eq!(rev3, 3);
        let after_window = sess
            .set_draft_text_at("repeat me", t0 + Duration::from_millis(2_100))
            .expect("same text allowed after 1.5s window");
        assert_eq!(after_window.2, 4);

        // 5. Client message ID dedup enforces exact match, bounded capacity (64), and 5m TTL.
        assert!(!sess.has_recent_client_message_id_at("cm_1", t0));
        sess.record_client_message_id_at("cm_1", t0);
        assert!(sess.has_recent_client_message_id_at("cm_1", t0 + Duration::from_secs(60)));
        // Expired after 5m TTL
        assert!(!sess.has_recent_client_message_id_at("cm_1", t0 + Duration::from_secs(301)));

        // Capacity cap evicts oldest entry
        let t1 = t0 + Duration::from_secs(400);
        for i in 0..70 {
            sess.record_client_message_id_at(&format!("cm_cap_{i}"), t1);
        }
        assert!(!sess.has_recent_client_message_id_at("cm_cap_0", t1));
        assert!(sess.has_recent_client_message_id_at("cm_cap_69", t1));
    }

    #[test]
    fn detect_upstream_context_compaction_boundaries_and_runtime_context_update_reinjects() {
        // 1. Pure boundary matrix: requires prev >= 80_000, drop >= 40_000 AND drop >= 30%.
        assert!(!detect_upstream_context_compaction(None, 20_000));
        assert!(!detect_upstream_context_compaction(Some(79_999), 10_000));
        assert!(!detect_upstream_context_compaction(Some(80_000), 40_001)); // drop = 39_999 (< 40k)
        assert!(detect_upstream_context_compaction(Some(80_000), 40_000)); // drop = 40k (50%)
        assert!(!detect_upstream_context_compaction(Some(200_000), 140_001)); // drop = 59_999 (< 30%)
        assert!(detect_upstream_context_compaction(Some(200_000), 140_000)); // drop = 60k (30% exact)
        assert!(!detect_upstream_context_compaction(Some(200_000), 220_000)); // growth
        assert!(!detect_upstream_context_compaction(Some(200_000), 200_000)); // unchanged
        assert!(detect_upstream_context_compaction(Some(220_000), 45_000));

        // 2. SessionRuntime ContextUpdate integration:
        let mut sess = make_test_session(Some("acp-compact-test"));
        sess.meta.last_context_tokens = Some(200_000);
        sess.meta.last_context_max_tokens = Some(1_000_000);
        sess.meta
            .injected_contexts
            .insert("core:bot-runtime".into(), "4".into());
        sess.meta
            .injected_contexts
            .insert("core:anix-platform".into(), "5".into());
        sess.meta.visual_ui_spec_version = 2;

        // 200K -> 220K: normal growth MUST preserve injected_contexts & visual_ui_spec_version.
        let grow_step = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::ContextUpdate {
                    worker_id: "main".into(),
                    context: ContextWatermark {
                        tokens: 220_000,
                        max_tokens: 1_000_000,
                    },
                },
            },
            Instant::now(),
        );
        assert_eq!(sess.meta.last_context_tokens, Some(220_000));
        assert_eq!(sess.meta.injected_contexts.len(), 2);
        assert_eq!(sess.meta.visual_ui_spec_version, 2);
        assert!(
            !grow_step.effects.iter().any(|e| matches!(
                e,
                RuntimeEffect::Notice { text, .. } if text.contains("upstream context compaction")
            )),
            "normal context growth must not emit compaction notice"
        );

        // 220K -> 45K: upstream silent auto-compaction MUST clear injected_contexts &
        // visual_ui_spec_version=0, schedule PersistMeta, and emit Info notice.
        let compact_step = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::ContextUpdate {
                    worker_id: "main".into(),
                    context: ContextWatermark {
                        tokens: 45_000,
                        max_tokens: 1_000_000,
                    },
                },
            },
            Instant::now(),
        );
        assert_eq!(sess.meta.last_context_tokens, Some(45_000));
        assert!(
            sess.meta.injected_contexts.is_empty(),
            "upstream compaction must clear injected_contexts for automatic re-injection"
        );
        assert_eq!(sess.meta.visual_ui_spec_version, 0);
        assert!(
            compact_step
                .effects
                .iter()
                .any(|e| matches!(e, RuntimeEffect::PersistMeta)),
            "upstream compaction must emit RuntimeEffect::PersistMeta"
        );
        assert!(
            compact_step.effects.iter().any(|e| matches!(
                e,
                RuntimeEffect::Notice {
                    severity: NoticeSeverity::Info,
                    text,
                } if text.contains("220000 → 45000") && text.contains("re-injection")
            )),
            "upstream compaction must emit Info notice"
        );

        // Follow-up CycleEnd at the same compacted 45K watermark must NOT emit duplicate notice.
        let turn_step = sess.apply_worker_event(
            WorkerMessage {
                instance_id: 1,
                event: WorkerEvent::CycleEnd {
                    worker_id: "main".into(),
                    cycle_id: 1,
                    source: "user".into(),
                    reason: "end_turn".into(),
                    exit_code: 0,
                    turns: 1,
                    cycle_usage: None,
                    session_usage: None,
                    session_cost_usd: None,
                    context: Some(ContextWatermark {
                        tokens: 45_000,
                        max_tokens: 1_000_000,
                    }),
                    leaf_id: None,
                },
            },
            Instant::now(),
        );
        assert!(
            !turn_step.effects.iter().any(|e| matches!(
                e,
                RuntimeEffect::Notice { text, .. } if text.contains("upstream context compaction")
            )),
            "subsequent CycleEnd after ContextUpdate must not duplicate compaction notice"
        );
    }
}
