//! DIY variable-interpolated status bar renderer for `anix-agent`.
//!
//! Template syntax (configured via `status_bar` in `~/.config/anix-agent/config.json` or `/statusbar`):
//! - `{var}` — insert variable with smart semantic default color
//! - `{var:color}` or `{var:color+bold}` — override color/style (`cyan`, `green`, `yellow`,
//!   `magenta`, `red`, `blue`, `white`, `gray`, `dim`, `bold`, `italic`, `underline`)
//! - `{?var ...}` — conditional block rendered ONLY when `var` is non-empty / non-zero
//! - `{right}` — push everything after this token flush to the right edge of the current row
//! - `{nl}` — split the status bar into multiple rows (up to 3; each row supports `{right}`)

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::cli::ApprovalPolicy;
use crate::config::BangMode;

const MAX_STATUS_BAR_LINES: usize = 3;

/// Previous built-in templates (auto-upgraded on load unless customized by user).
pub const LEGACY_DEFAULT_STATUS_BAR: &str = " {dot} {mode} · {model}{?git_branch  ⎇ {git_branch}} · ctx {ctx_pct}{?leaf  {leaf}}{?holds  ⏳{holds}}{?workers_extra  ⚡{workers}}{right}{hints} ";
pub const PREV_DEFAULT_STATUS_BAR: &str = " {dot} {mode} · {model}{?effort  ({effort})}{?git_branch  ⎇ {git_branch}} · ctx {ctx_pct}{?leaf  {leaf}}{?holds  ⏳{holds}}{?workers_extra  ⚡{workers}}{right}{hints} ";
pub const PREV_PRESET_MINIMAL: &str =
    " {dot} {mode} {right}{model}{?effort  ({effort})} · {ctx_pct} ";
pub const LEGACY_PRESET_FULL: &str = " {dot} [{worker}] {dir}{?git_branch ({git_branch})} │ {model} │ ctx {ctx} │ tok {tokens} │ !:{bang_mode}{?leaf │ {leaf}}{?holds │ holds:{holds}}{right}{mode} · ? ";
pub const PREV_PRESET_FULL: &str = " {dot} [{worker}] {dir}{?git_branch ({git_branch})} │ {model}{?effort  ({effort})} │ ctx {ctx} │ tok {tokens}{?cache_pct │ cache {cache_pct}}{?elapsed │ {elapsed}} │ !:{bang_mode}{?leaf │ {leaf}}{?holds │ holds:{holds}}{right}{mode} · ? ";

/// Default clean DIY status bar template.
pub const DEFAULT_STATUS_BAR: &str = " {dot} {mode} · {model}{?effort  ({effort})}{?git_branch  ⎇ {git_branch}} · ctx {ctx_pct}{?leaf  {leaf}}{?subs  ⚡{subs}}{?holds  ⏳{holds}}{?workers_extra  ⚡{workers}}{right}{hints} ";

/// Minimalist status bar preset.
pub const PRESET_MINIMAL: &str =
    " {dot} {mode}{?subs  ⚡{subs}} {right}{model}{?effort  ({effort})} · {ctx_pct} ";

/// Full telemetry status bar preset.
pub const PRESET_FULL: &str = " {dot} [{worker}] {dir}{?git_branch ({git_branch})} │ {model}{?effort  ({effort})} │ ctx {ctx} │ tok {tokens}{?cache_pct │ cache {cache_pct}}{?elapsed │ {elapsed}} │ !:{bang_mode}{?leaf │ {leaf}}{?subs │ ⚡{subs}}{?holds │ holds:{holds}}{?workers_extra │ w:{workers}}{right}{mode} · ? ";

/// DSH-inspired single-line inference + host telemetry preset.
pub const PRESET_DSH: &str = " {dot} {mode} │ {model_short}{?effort ({effort})}{?git_branch  ⎇ {git_branch}{?git_dirty *}} │ {ctx_bar} {ctx_pct}{?ttft  │ TTFT {ttft}}{?tps  · {tps}}{?cache_pct  · cache {cache_pct}}{?cost  · {cost}}{?subs  │ ⚡{subs}}{right}{?cpu cpu {cpu}}{?mem  mem {mem}} · {time} ";

/// DSH Desktop-inspired two-line dock + telemetry stats preset (`{nl}`).
pub const PRESET_DSH2: &str = " {dot} {mode} │ {dir}{?git_branch ({git_branch}{?git_dirty *})} │ {model_short}{?effort ({effort})} │ {ctx_bar} {ctx_pct}{?plan  ☑ {plan}}{?subs  ⚡{subs}}{?holds  ⏳{holds}}{right}{state}{?leaf  · {leaf}} {nl} {?ttft TTFT {ttft} · }{?tps {tps} · }{?cache_pct cache {cache_pct} · }tok {tokens} · {turns}t/{tools}s{?cost  · {cost}}{?exit_code  · exit={exit_code}}{?active_tool  · ⚙ {active_tool}}{right}{host}{?cpu  cpu {cpu}}{?mem  mem {mem}} · {time} ";

/// Documentation table for `/statusbar vars`.
pub const AVAILABLE_VARS: &[(&str, &str)] = &[
    ("dot", "Live status dot / streaming spinner"),
    (
        "state",
        "Focused worker phase (idle | waiting | thinking | streaming | running)",
    ),
    ("mode", "Approval policy (ask | auto | plan)"),
    (
        "bang_mode",
        "Direct `!` shell mode (attach | trigger | silent)",
    ),
    ("worker", "Focused worker ID (main, w1, ...)"),
    ("agent", "Active *.agent filename"),
    ("model", "Active LLM provider/model ID"),
    ("model_short", "Short model name without provider prefix"),
    ("effort", "Active reasoning effort level (empty if default)"),
    ("provider", "Active LLM provider name"),
    ("dir", "Current working directory basename"),
    ("cwd", "Full current working directory path"),
    (
        "git_branch",
        "Current Git branch or short commit (if in repo)",
    ),
    (
        "git_dirty",
        "Git dirty marker `*` when tracked files have uncommitted edits",
    ),
    ("ctx_pct", "Context watermark percentage (e.g. 12%)"),
    ("ctx_bar", "8-cell context progress bar (e.g. █░░░░░░░)"),
    ("ctx_tokens", "Current context tokens (e.g. 15.3k)"),
    ("ctx_max", "Max context window tokens (e.g. 256.0k)"),
    ("ctx_free", "Remaining free context tokens (e.g. 240.7k)"),
    ("ctx", "Full context readout (e.g. 12% (15.3k/256.0k))"),
    ("in_tokens", "Session input tokens (e.g. 24.1k)"),
    ("out_tokens", "Session output tokens (e.g. 3.2k)"),
    ("tokens", "Combined session tokens (in/out)"),
    ("cache_pct", "Prompt cache hit rate (e.g. 84%, empty if 0)"),
    (
        "cached",
        "Session cached input tokens (e.g. 18.2k, empty if 0)",
    ),
    (
        "reasoning",
        "Session reasoning tokens (e.g. 4.1k, empty if 0)",
    ),
    ("ttft", "Last turn time-to-first-token (e.g. 850ms, 1.4s)"),
    ("tps", "Live / last turn output throughput (e.g. 64.5t/s)"),
    ("llm_time", "Last cycle cumulative LLM latency (e.g. 3.2s)"),
    (
        "tool_time",
        "Last cycle cumulative tool latency (e.g. 1.4s)",
    ),
    (
        "elapsed",
        "Live active turn elapsed time (e.g. 6s, empty if idle)",
    ),
    (
        "last_elapsed",
        "Last completed cycle wall-clock duration (e.g. 4.6s)",
    ),
    ("turns", "Completed LLM turns in focused worker"),
    ("tools", "Completed tool calls in focused worker"),
    (
        "active_tool",
        "Currently running tool summary (empty when no tool runs)",
    ),
    ("plan", "Active plan progress (e.g. 2/5, empty if no plan)"),
    (
        "cost",
        "Session spend (multi-currency: usage.cost > models.toml flat/tiers/schedules/expr > /models cache)",
    ),
    (
        "exit_code",
        "Last non-zero tool/shell exit code (empty on 0 / none)",
    ),
    ("leaf", "Active Tree WAL leaf ID (e.g. #14, empty if fresh)"),
    (
        "subs",
        "Active running sub-agents (e.g. 1 sub / 3 subs, empty if 0)",
    ),
    ("sub_list", "Comma-separated active sub-agent IDs"),
    ("holds", "Active hold lease count (empty if 0)"),
    ("workers", "Total running worker count"),
    (
        "workers_extra",
        "Background worker count (empty if only main)",
    ),
    ("host", "Local machine hostname (zero-fork syscall)"),
    ("load", "1-minute system load average (e.g. 1.42)"),
    ("cpu", "Local host CPU utilization percentage (e.g. 24%)"),
    ("mem", "Local host memory utilization percentage (e.g. 62%)"),
    ("time", "Local wall-clock time HH:MM"),
    ("time_sec", "Local wall-clock time HH:MM:SS"),
    ("session", "Current session ID (e.g. s-a1b2c3d4)"),
    ("hints", "Compact shortcut hint (? shortcuts · ⇧Tab mode)"),
    ("right", "Layout token: right-align everything that follows"),
    (
        "nl",
        "Layout token: start a new status bar row (max 3 rows)",
    ),
];

/// Snapshot of lightweight local host telemetry (zero-fork syscalls).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemTelemetry {
    pub load_1m: Option<f64>,
    pub cpu_pct: Option<u64>,
    pub mem_pct: Option<u64>,
}

/// Live runtime values injected into the status bar template on every draw.
#[derive(Debug, Clone)]
pub struct StatusVars {
    pub busy: bool,
    pub state_label: &'static str,
    pub spinner: &'static str,
    pub mode: ApprovalPolicy,
    pub bang_mode: BangMode,
    pub worker: String,
    pub agent: String,
    pub model: String,
    pub model_short: String,
    pub effort: Option<String>,
    pub provider: String,
    pub cwd: String,
    pub dir: String,
    pub git_branch: Option<String>,
    pub git_dirty: bool,
    pub ctx_pct_num: Option<u64>,
    pub ctx_tokens: String,
    pub ctx_max: String,
    pub ctx_free: String,
    pub in_tokens: String,
    pub out_tokens: String,
    pub cache_pct_num: Option<u64>,
    pub cached_tokens: String,
    pub reasoning_tokens: String,
    pub ttft_ms: Option<u64>,
    pub tps: Option<f64>,
    pub llm_time_ms: Option<u64>,
    pub tool_time_ms: Option<u64>,
    pub elapsed_secs: Option<u64>,
    pub last_elapsed_ms: Option<u64>,
    pub turns: u64,
    pub tools: u64,
    pub active_tool: Option<String>,
    pub plan_progress: Option<String>,
    pub cost_amount: Option<f64>,
    pub cost_currency: String,
    pub cost_estimated: bool,
    pub last_exit_code: Option<i32>,
    pub leaf: Option<u64>,
    pub subagents: usize,
    pub sub_list: String,
    pub holds: usize,
    pub workers: usize,
    pub host: String,
    pub load_1m: Option<f64>,
    pub cpu_pct: Option<u64>,
    pub mem_pct: Option<u64>,
    pub time_hm: String,
    pub time_hms: String,
    pub session_id: String,
}

impl StatusVars {
    /// Resolve a variable name to `(text, semantic_default_style)`.
    pub fn resolve(&self, name: &str) -> Option<(String, Style)> {
        match name {
            "dot" => {
                if self.busy {
                    Some((self.spinner.to_owned(), Style::default().fg(Color::Cyan)))
                } else {
                    Some(("●".to_owned(), Style::default().fg(Color::Green)))
                }
            }
            "state" => {
                let c = match self.state_label {
                    "thinking" => Color::Magenta,
                    "streaming" => Color::Cyan,
                    "running" => Color::Yellow,
                    "waiting" => Color::Blue,
                    "idle" => Color::Green,
                    _ => Color::Gray,
                };
                Some((self.state_label.to_owned(), Style::default().fg(c)))
            }
            "mode" => {
                let c = match self.mode {
                    ApprovalPolicy::Ask => Color::Yellow,
                    ApprovalPolicy::Auto => Color::Green,
                    ApprovalPolicy::Plan => Color::Magenta,
                };
                Some((
                    self.mode.as_str().to_owned(),
                    Style::default().fg(c).add_modifier(Modifier::BOLD),
                ))
            }
            "bang_mode" => Some((
                self.bang_mode.as_str().to_owned(),
                Style::default().fg(Color::Yellow),
            )),
            "worker" => Some((
                self.worker.clone(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            "agent" => Some((self.agent.clone(), Style::default().fg(Color::White))),
            "model" => Some((self.model.clone(), Style::default().fg(Color::Cyan))),
            "model_short" => Some((self.model_short.clone(), Style::default().fg(Color::Cyan))),
            "effort" => Some((
                self.effort.clone().unwrap_or_default(),
                Style::default().fg(Color::Magenta),
            )),
            "provider" => Some((self.provider.clone(), Style::default().fg(Color::Gray))),
            "dir" => Some((self.dir.clone(), Style::default().fg(Color::Blue))),
            "cwd" => Some((self.cwd.clone(), Style::default().fg(Color::Gray))),
            "git_branch" => Some((
                self.git_branch.clone().unwrap_or_default(),
                Style::default().fg(Color::Green),
            )),
            "git_dirty" => Some((
                if self.git_dirty {
                    "*".to_owned()
                } else {
                    String::new()
                },
                Style::default().fg(Color::Yellow),
            )),
            "ctx_pct" => {
                let (txt, color) = match self.ctx_pct_num {
                    Some(p) if p >= 85 => (format!("{p}%"), Color::Red),
                    Some(p) if p >= 70 => (format!("{p}%"), Color::Yellow),
                    Some(p) => (format!("{p}%"), Color::White),
                    None => ("-".to_owned(), Color::DarkGray),
                };
                Some((txt, Style::default().fg(color)))
            }
            "ctx_bar" => {
                let (txt, color) = match self.ctx_pct_num {
                    Some(p) => {
                        let filled = if p == 0 {
                            0usize
                        } else {
                            (((p.min(100) * 8) + 50) / 100).clamp(1, 8) as usize
                        };
                        let bar = format!("{}{}", "█".repeat(filled), "░".repeat(8 - filled));
                        let c = if p >= 85 {
                            Color::Red
                        } else if p >= 70 {
                            Color::Yellow
                        } else {
                            Color::Cyan
                        };
                        (bar, c)
                    }
                    None => ("░░░░░░░░".to_owned(), Color::DarkGray),
                };
                Some((txt, Style::default().fg(color)))
            }
            "ctx_tokens" => Some((self.ctx_tokens.clone(), Style::default().fg(Color::White))),
            "ctx_max" => Some((self.ctx_max.clone(), Style::default().fg(Color::DarkGray))),
            "ctx_free" => Some((self.ctx_free.clone(), Style::default().fg(Color::DarkGray))),
            "ctx" => {
                let (txt, color) = match self.ctx_pct_num {
                    Some(p) => {
                        let c = if p >= 85 {
                            Color::Red
                        } else if p >= 70 {
                            Color::Yellow
                        } else {
                            Color::White
                        };
                        (format!("{p}% ({}/{})", self.ctx_tokens, self.ctx_max), c)
                    }
                    None => ("-".to_owned(), Color::DarkGray),
                };
                Some((txt, Style::default().fg(color)))
            }
            "in_tokens" => Some((self.in_tokens.clone(), Style::default().fg(Color::Gray))),
            "out_tokens" => Some((self.out_tokens.clone(), Style::default().fg(Color::Gray))),
            "tokens" => Some((
                format!("{}/{}", self.in_tokens, self.out_tokens),
                Style::default().fg(Color::Gray),
            )),
            "cache_pct" => {
                let (txt, color) = match self.cache_pct_num {
                    Some(p) if p >= 50 => (format!("{p}%"), Color::Green),
                    Some(p) if p > 0 => (format!("{p}%"), Color::Yellow),
                    _ => (String::new(), Color::DarkGray),
                };
                Some((txt, Style::default().fg(color)))
            }
            "cached" => Some((
                self.cached_tokens.clone(),
                Style::default().fg(Color::Green),
            )),
            "reasoning" => Some((
                self.reasoning_tokens.clone(),
                Style::default().fg(Color::Magenta),
            )),
            "ttft" => {
                let (txt, color) = match self.ttft_ms {
                    Some(ms) => {
                        let c = if ms >= 5_000 {
                            Color::Red
                        } else if ms >= 2_000 {
                            Color::Yellow
                        } else {
                            Color::Green
                        };
                        (fmt_ms_compact(ms), c)
                    }
                    None => (String::new(), Color::DarkGray),
                };
                Some((txt, Style::default().fg(color)))
            }
            "tps" => {
                let (txt, color) = match self.tps {
                    Some(t) if t >= 0.1 => {
                        let c = if t >= 40.0 {
                            Color::Green
                        } else if t >= 15.0 {
                            Color::Cyan
                        } else {
                            Color::Yellow
                        };
                        (format!("{t:.1}t/s"), c)
                    }
                    _ => (String::new(), Color::DarkGray),
                };
                Some((txt, Style::default().fg(color)))
            }
            "llm_time" => Some((
                self.llm_time_ms.map(fmt_ms_compact).unwrap_or_default(),
                Style::default().fg(Color::Cyan),
            )),
            "tool_time" => Some((
                self.tool_time_ms.map(fmt_ms_compact).unwrap_or_default(),
                Style::default().fg(Color::Yellow),
            )),
            "elapsed" => Some((
                self.elapsed_secs
                    .map(|s| format!("{s}s"))
                    .unwrap_or_default(),
                Style::default().fg(Color::Cyan),
            )),
            "last_elapsed" => Some((
                self.last_elapsed_ms.map(fmt_ms_compact).unwrap_or_default(),
                Style::default().fg(Color::Gray),
            )),
            "turns" => Some((self.turns.to_string(), Style::default().fg(Color::White))),
            "tools" => Some((self.tools.to_string(), Style::default().fg(Color::Gray))),
            "active_tool" => Some((
                self.active_tool.clone().unwrap_or_default(),
                Style::default().fg(Color::Yellow),
            )),
            "plan" => Some((
                self.plan_progress.clone().unwrap_or_default(),
                Style::default().fg(Color::Cyan),
            )),
            "cost" => Some((
                self.cost_amount
                    .map(|amt| {
                        let s = crate::pricing::format_money(amt, &self.cost_currency);
                        if self.cost_estimated {
                            format!("~{s}")
                        } else {
                            s
                        }
                    })
                    .unwrap_or_default(),
                Style::default().fg(Color::Green),
            )),
            "exit_code" => Some((
                self.last_exit_code
                    .filter(|&c| c != 0)
                    .map(|c| c.to_string())
                    .unwrap_or_default(),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )),
            "leaf" => Some((
                self.leaf.map(|l| format!("#{l}")).unwrap_or_default(),
                Style::default().fg(Color::Gray),
            )),
            "subs" => Some((
                match self.subagents {
                    0 => String::new(),
                    1 => "1 sub".to_owned(),
                    n => format!("{n} subs"),
                },
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )),
            "sub_list" => Some((self.sub_list.clone(), Style::default().fg(Color::Yellow))),
            "holds" => Some((
                if self.holds > 0 {
                    self.holds.to_string()
                } else {
                    String::new()
                },
                Style::default().fg(Color::Magenta),
            )),
            "workers" => Some((self.workers.to_string(), Style::default().fg(Color::Cyan))),
            "workers_extra" => Some((
                if self.workers > 1 {
                    self.workers.to_string()
                } else {
                    String::new()
                },
                Style::default().fg(Color::Cyan),
            )),
            "host" => Some((self.host.clone(), Style::default().fg(Color::Gray))),
            "load" => Some((
                self.load_1m.map(|v| format!("{v:.2}")).unwrap_or_default(),
                Style::default().fg(Color::Gray),
            )),
            "cpu" => {
                let (txt, color) = match self.cpu_pct {
                    Some(p) => {
                        let c = if p >= 85 {
                            Color::Red
                        } else if p >= 60 {
                            Color::Yellow
                        } else {
                            Color::Green
                        };
                        (format!("{p}%"), c)
                    }
                    None => (String::new(), Color::DarkGray),
                };
                Some((txt, Style::default().fg(color)))
            }
            "mem" => {
                let (txt, color) = match self.mem_pct {
                    Some(p) => {
                        let c = if p >= 90 {
                            Color::Red
                        } else if p >= 75 {
                            Color::Yellow
                        } else {
                            Color::Cyan
                        };
                        (format!("{p}%"), c)
                    }
                    None => (String::new(), Color::DarkGray),
                };
                Some((txt, Style::default().fg(color)))
            }
            "time" => Some((self.time_hm.clone(), Style::default().fg(Color::DarkGray))),
            "time_sec" => Some((self.time_hms.clone(), Style::default().fg(Color::DarkGray))),
            "session" => Some((
                self.session_id.clone(),
                Style::default().fg(Color::DarkGray),
            )),
            "hints" => Some((
                "? shortcuts · ⇧Tab mode".to_owned(),
                Style::default().fg(Color::DarkGray),
            )),
            _ => None,
        }
    }

    fn is_truthy(&self, name: &str) -> bool {
        match name {
            "busy" => self.busy,
            "effort" => self.effort.as_deref().is_some_and(|s| !s.is_empty()),
            "git_branch" => self.git_branch.as_deref().is_some_and(|s| !s.is_empty()),
            "git_dirty" => self.git_dirty,
            "leaf" => self.leaf.is_some(),
            "subs" => self.subagents > 0,
            "sub_list" => !self.sub_list.is_empty(),
            "cache_pct" => self.cache_pct_num.is_some_and(|p| p > 0),
            "cached" => !self.cached_tokens.is_empty(),
            "reasoning" => !self.reasoning_tokens.is_empty(),
            "ttft" => self.ttft_ms.is_some(),
            "tps" => self.tps.is_some_and(|t| t >= 0.1),
            "llm_time" => self.llm_time_ms.is_some(),
            "tool_time" => self.tool_time_ms.is_some(),
            "elapsed" => self.elapsed_secs.is_some(),
            "last_elapsed" => self.last_elapsed_ms.is_some(),
            "turns" => self.turns > 0,
            "tools" => self.tools > 0,
            "active_tool" => self.active_tool.as_deref().is_some_and(|s| !s.is_empty()),
            "plan" => self.plan_progress.as_deref().is_some_and(|s| !s.is_empty()),
            "cost" => self.cost_amount.is_some(),
            "exit_code" => self.last_exit_code.is_some_and(|c| c != 0),
            "holds" => self.holds > 0,
            "workers_extra" => self.workers > 1,
            "load" => self.load_1m.is_some(),
            "cpu" => self.cpu_pct.is_some(),
            "mem" => self.mem_pct.is_some(),
            other => self
                .resolve(other)
                .is_some_and(|(v, _)| !v.is_empty() && v != "-"),
        }
    }
}

/// Number of rendered terminal rows required by `template` (1..=3 via `{nl}`).
pub fn status_bar_line_count(template: &str) -> u16 {
    split_template_rows(template).len() as u16
}

/// Render a DIY template string (supporting `{nl}` multi-line splits) into 1..=3 aligned [`Line`]s.
pub fn render_status_bar_lines(
    template: &str,
    vars: &StatusVars,
    width: usize,
) -> Vec<Line<'static>> {
    split_template_rows(template)
        .into_iter()
        .map(|row| render_single_status_row(row, vars, width))
        .collect()
}

/// Render a single-row DIY template string into a terminal-width-aligned [`Line`].
#[cfg_attr(not(test), allow(dead_code))]
pub fn render_status_bar(template: &str, vars: &StatusVars, width: usize) -> Line<'static> {
    render_status_bar_lines(template, vars, width)
        .into_iter()
        .next()
        .unwrap_or_default()
}

fn split_template_rows(template: &str) -> Vec<&str> {
    let rows: Vec<&str> = template.split("{nl}").take(MAX_STATUS_BAR_LINES).collect();
    if rows.is_empty() { vec![""] } else { rows }
}

fn render_single_status_row(template: &str, vars: &StatusVars, width: usize) -> Line<'static> {
    let base_style = Style::default().fg(Color::DarkGray);
    let (left_tpl, right_tpl) = match template.split_once("{right}") {
        Some((l, r)) => (l, Some(r)),
        None => (template, None),
    };

    let mut left_spans = expand_template(left_tpl, vars, base_style);
    let right_spans = right_tpl
        .map(|r| expand_template(r, vars, base_style))
        .unwrap_or_default();

    let right_w: usize = right_spans.iter().map(|s| s.content.width()).sum();
    let left_w: usize = left_spans.iter().map(|s| s.content.width()).sum();

    if right_spans.is_empty() {
        return Line::from(clip_spans(left_spans, width));
    }

    if left_w + right_w < width {
        let gap = width - left_w - right_w;
        left_spans.push(Span::raw(" ".repeat(gap)));
        left_spans.extend(right_spans);
        Line::from(left_spans)
    } else if right_w + 6 < width {
        let left_budget = width.saturating_sub(right_w + 1);
        let mut out = clip_spans(left_spans, left_budget);
        let used: usize = out.iter().map(|s| s.content.width()).sum();
        let gap = width.saturating_sub(used + right_w);
        if gap > 0 {
            out.push(Span::raw(" ".repeat(gap)));
        }
        out.extend(right_spans);
        Line::from(out)
    } else {
        Line::from(clip_spans(left_spans, width))
    }
}

/// Resolve preset names (`default`, `minimal`, `full`, `dsh`, `dsh2`) or return `None`.
pub fn resolve_preset(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "default" => Some(DEFAULT_STATUS_BAR),
        "minimal" | "compact" => Some(PRESET_MINIMAL),
        "full" | "telemetry" => Some(PRESET_FULL),
        "dsh" => Some(PRESET_DSH),
        "dsh2" | "desktop" => Some(PRESET_DSH2),
        _ => None,
    }
}

fn fmt_ms_compact(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let total_s = ms / 1000;
        format!("{}m{}s", total_s / 60, total_s % 60)
    }
}

/// Zero-fork local hostname lookup (`gethostname`, stripping macOS `.local` suffix).
pub fn detect_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(raw) = std::str::from_utf8(&buf[..end]) {
                let clean = raw.trim().strip_suffix(".local").unwrap_or(raw.trim());
                if !clean.is_empty() {
                    return clean.to_owned();
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

/// Zero-fork local wall-clock time as `(HH:MM, HH:MM:SS)` via `localtime_r`.
pub fn local_time_hm_hms() -> (String, String) {
    #[cfg(unix)]
    {
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if !libc::localtime_r(&now, &mut tm).is_null() {
                let h = tm.tm_hour.clamp(0, 23);
                let m = tm.tm_min.clamp(0, 59);
                let s = tm.tm_sec.clamp(0, 60);
                return (format!("{h:02}:{m:02}"), format!("{h:02}:{m:02}:{s:02}"));
            }
        }
    }
    ("--:--".to_owned(), "--:--:--".to_owned())
}

/// Sample lightweight local host telemetry (`load_1m`, `cpu_pct`, `mem_pct`) using zero-fork syscalls.
pub fn sample_system_telemetry() -> SystemTelemetry {
    let load_1m = sample_load_1m();
    let cpu_pct = sample_cpu_pct(load_1m);
    let mem_pct = sample_mem_pct();
    SystemTelemetry {
        load_1m,
        cpu_pct,
        mem_pct,
    }
}

fn sample_load_1m() -> Option<f64> {
    #[cfg(unix)]
    {
        let mut avg = [0.0f64; 1];
        let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
        if n == 1 && avg[0].is_finite() && avg[0] >= 0.0 {
            return Some(avg[0]);
        }
    }
    None
}

fn fallback_load_cpu_pct(load_1m: Option<f64>) -> Option<u64> {
    let load = load_1m?;
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0);
    Some(((load / cores) * 100.0).round().clamp(0.0, 100.0) as u64)
}

#[cfg(target_os = "macos")]
fn mach_host_port() -> u32 {
    use std::sync::OnceLock;
    static HOST_PORT: OnceLock<u32> = OnceLock::new();
    unsafe extern "C" {
        fn mach_host_self() -> u32;
    }
    *HOST_PORT.get_or_init(|| unsafe { mach_host_self() })
}

#[cfg(target_os = "macos")]
fn sample_cpu_pct(load_1m: Option<f64>) -> Option<u64> {
    use std::sync::Mutex;

    const HOST_CPU_LOAD_INFO: i32 = 3;
    const HOST_CPU_LOAD_INFO_COUNT: u32 = 4;

    #[repr(C)]
    #[derive(Default)]
    struct HostCpuLoadInfo {
        cpu_ticks: [u32; 4], // [user, system, idle, nice]
    }

    unsafe extern "C" {
        fn host_statistics(
            host_priv: u32,
            flavor: i32,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> i32;
    }

    static PREV_TICKS: Mutex<Option<[u32; 4]>> = Mutex::new(None);

    let mut info = HostCpuLoadInfo::default();
    let mut count = HOST_CPU_LOAD_INFO_COUNT;
    let kr = unsafe {
        host_statistics(
            mach_host_port(),
            HOST_CPU_LOAD_INFO,
            (&mut info as *mut HostCpuLoadInfo).cast::<i32>(),
            &mut count,
        )
    };
    if kr != 0 {
        return fallback_load_cpu_pct(load_1m);
    }
    let cur = info.cpu_ticks;
    let prev = {
        let mut guard = PREV_TICKS.lock().ok()?;
        let old = *guard;
        *guard = Some(cur);
        old
    };
    let Some(prev) = prev else {
        return fallback_load_cpu_pct(load_1m);
    };
    let d_user = cur[0].wrapping_sub(prev[0]) as u64;
    let d_sys = cur[1].wrapping_sub(prev[1]) as u64;
    let d_idle = cur[2].wrapping_sub(prev[2]) as u64;
    let d_nice = cur[3].wrapping_sub(prev[3]) as u64;
    let busy = d_user + d_sys + d_nice;
    let total = busy + d_idle;
    if total == 0 {
        return fallback_load_cpu_pct(load_1m);
    }
    Some(((busy * 100) / total).min(100))
}

#[cfg(target_os = "linux")]
fn sample_cpu_pct(load_1m: Option<f64>) -> Option<u64> {
    use std::sync::Mutex;

    static PREV_STAT: Mutex<Option<(u64, u64)>> = Mutex::new(None);

    let raw = fs::read_to_string("/proc/stat").ok()?;
    let line = raw.lines().next()?.strip_prefix("cpu ")?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if vals.len() < 4 {
        return fallback_load_cpu_pct(load_1m);
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();
    let prev = {
        let mut guard = PREV_STAT.lock().ok()?;
        let old = *guard;
        *guard = Some((total, idle));
        old
    };
    let Some((prev_total, prev_idle)) = prev else {
        return fallback_load_cpu_pct(load_1m);
    };
    let dt = total.saturating_sub(prev_total);
    let di = idle.saturating_sub(prev_idle);
    if dt == 0 {
        return fallback_load_cpu_pct(load_1m);
    }
    Some(((dt.saturating_sub(di) * 100) / dt).min(100))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sample_cpu_pct(load_1m: Option<f64>) -> Option<u64> {
    fallback_load_cpu_pct(load_1m)
}

#[cfg(target_os = "macos")]
fn sample_mem_pct() -> Option<u64> {
    const HOST_VM_INFO64: i32 = 4;

    #[repr(C)]
    #[derive(Default)]
    struct VmStats64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    unsafe extern "C" {
        fn host_statistics64(
            host_priv: u32,
            flavor: i32,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> i32;
    }

    let mut total_mem: u64 = 0;
    let mut mem_len = std::mem::size_of::<u64>();
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut total_mem as *mut u64).cast::<libc::c_void>(),
            &mut mem_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || total_mem == 0 {
        return None;
    }
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    let mut vm = VmStats64::default();
    let mut count = (std::mem::size_of::<VmStats64>() / std::mem::size_of::<u32>()) as u32;
    let kr = unsafe {
        host_statistics64(
            mach_host_port(),
            HOST_VM_INFO64,
            (&mut vm as *mut VmStats64).cast::<i32>(),
            &mut count,
        )
    };
    if kr != 0 {
        return None;
    }
    // Activity Monitor "Memory Used" formula: (App / internal - purgeable) + wired + compressed.
    let used_pages = vm.internal_page_count.saturating_sub(vm.purgeable_count) as u64
        + vm.wire_count as u64
        + vm.compressor_page_count as u64;
    let used_bytes = used_pages.saturating_mul(page_size as u64);
    Some(((used_bytes.saturating_mul(100)) / total_mem).min(100))
}

#[cfg(target_os = "linux")]
fn sample_mem_pct() -> Option<u64> {
    let raw = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next()?.parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next()?.parse::<u64>().ok();
        }
        if total_kb.is_some() && avail_kb.is_some() {
            break;
        }
    }
    let total = total_kb.filter(|&v| v > 0)?;
    let avail = avail_kb?;
    let used = total.saturating_sub(avail);
    Some(((used.saturating_mul(100)) / total).min(100))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn sample_mem_pct() -> Option<u64> {
    None
}

/// Lightweight Git tracked-worktree dirty check (skips spawning `git` outside Git repos).
pub fn detect_git_dirty(cwd: &Path) -> bool {
    if detect_git_branch(cwd).is_none() {
        return false;
    }
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|out| out.status.success() && !out.stdout.is_empty())
        .unwrap_or(false)
}

/// Lightweight, zero-subprocess Git branch reader walking upward from `cwd` to `.git/HEAD`.
pub fn detect_git_branch(cwd: &Path) -> Option<String> {
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        let head_path = if dot_git.is_dir() {
            Some(dot_git.join("HEAD"))
        } else if dot_git.is_file() {
            // Git worktree / submodule `.git` file: `gitdir: <path>`
            fs::read_to_string(&dot_git)
                .ok()
                .and_then(|raw| {
                    raw.trim()
                        .strip_prefix("gitdir:")
                        .map(str::trim)
                        .map(ToOwned::to_owned)
                })
                .map(|rel| {
                    let p = Path::new(&rel);
                    if p.is_absolute() {
                        p.join("HEAD")
                    } else {
                        dir.join(p).join("HEAD")
                    }
                })
        } else {
            None
        };
        if let Some(hp) = head_path
            && let Ok(head) = fs::read_to_string(hp)
        {
            let trimmed = head.trim();
            if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
                return Some(branch.to_owned());
            }
            if trimmed.len() >= 7 {
                return Some(trimmed[..7].to_owned());
            }
        }
        cur = dir.parent();
    }
    None
}

fn expand_template(tpl: &str, vars: &StatusVars, base_style: Style) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut literal = String::new();
    let bytes = tpl.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'{' {
            // Escaped `{{` -> literal `{`
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                literal.push('{');
                i += 2;
                continue;
            }
            if let Some(end_idx) = find_matching_brace(tpl, i) {
                if !literal.is_empty() {
                    out.push(Span::styled(std::mem::take(&mut literal), base_style));
                }
                let inner = &tpl[i + 1..end_idx];
                if let Some(cond_body) = inner.strip_prefix('?') {
                    // `{?var <nested template>}`
                    let mut split_at = cond_body.len();
                    for (pos, ch) in cond_body.char_indices() {
                        if ch.is_whitespace() {
                            split_at = pos;
                            break;
                        }
                    }
                    let var_name = &cond_body[..split_at];
                    let body = cond_body[split_at..]
                        .strip_prefix(' ')
                        .unwrap_or(&cond_body[split_at..]);
                    if vars.is_truthy(var_name) {
                        out.extend(expand_template(body, vars, base_style));
                    }
                } else {
                    let (var_name, style_spec) = match inner.split_once(':') {
                        Some((n, s)) => (n.trim(), Some(s.trim())),
                        None => (inner.trim(), None),
                    };
                    if let Some((val, default_style)) = vars.resolve(var_name) {
                        if !val.is_empty() {
                            let final_style = match style_spec {
                                Some(spec) => apply_style_spec(default_style, spec),
                                None => default_style,
                            };
                            out.push(Span::styled(val, final_style));
                        }
                    } else {
                        // Preserve unrecognized tokens visibly so users notice typos immediately.
                        out.push(Span::styled(format!("{{{inner}}}"), base_style));
                    }
                }
                i = end_idx + 1;
                continue;
            }
        } else if bytes[i] == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            literal.push('}');
            i += 2;
            continue;
        }

        let ch = tpl[i..].chars().next().unwrap_or(' ');
        literal.push(ch);
        i += ch.len_utf8();
    }

    if !literal.is_empty() {
        out.push(Span::styled(literal, base_style));
    }
    out
}

fn find_matching_brace(s: &str, open_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, ch) in s[open_idx..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open_idx + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn apply_style_spec(mut style: Style, spec: &str) -> Style {
    for part in spec.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "cyan" => style = style.fg(Color::Cyan),
            "green" => style = style.fg(Color::Green),
            "yellow" => style = style.fg(Color::Yellow),
            "magenta" | "purple" => style = style.fg(Color::Magenta),
            "red" => style = style.fg(Color::Red),
            "blue" => style = style.fg(Color::Blue),
            "white" => style = style.fg(Color::White),
            "gray" | "grey" => style = style.fg(Color::Gray),
            "dim" | "darkgray" => style = style.fg(Color::DarkGray),
            "bold" => style = style.add_modifier(Modifier::BOLD),
            "italic" => style = style.add_modifier(Modifier::ITALIC),
            "underline" => style = style.add_modifier(Modifier::UNDERLINED),
            _ => {}
        }
    }
    style
}

fn clip_spans(spans: Vec<Span<'static>>, max_cols: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for sp in spans {
        let w = sp.content.width();
        if used + w <= max_cols {
            used += w;
            out.push(sp);
        } else {
            let rem = max_cols.saturating_sub(used);
            if rem > 1 {
                let mut buf = String::new();
                let mut cur = 0usize;
                for ch in sp.content.chars() {
                    let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    if cur + cw + 1 > rem {
                        buf.push('…');
                        break;
                    }
                    buf.push(ch);
                    cur += cw;
                }
                out.push(Span::styled(buf, sp.style));
            }
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_diy_variables_conditionals_colors_and_right_alignment() {
        let vars = StatusVars {
            busy: false,
            state_label: "idle",
            spinner: "⠋",
            mode: ApprovalPolicy::Ask,
            bang_mode: BangMode::Attach,
            worker: "main".into(),
            agent: "default.agent".into(),
            model: "openai-responses/deepseek-v4.1".into(),
            model_short: "deepseek-v4.1".into(),
            effort: Some("xhigh".into()),
            provider: "openai-responses".into(),
            cwd: "/tmp/demo".into(),
            dir: "demo".into(),
            git_branch: Some("main".into()),
            git_dirty: true,
            ctx_pct_num: Some(12),
            ctx_tokens: "15.3k".into(),
            ctx_max: "128.0k".into(),
            ctx_free: "112.7k".into(),
            in_tokens: "10.0k".into(),
            out_tokens: "2.0k".into(),
            cache_pct_num: Some(80),
            cached_tokens: "8.0k".into(),
            reasoning_tokens: "1.2k".into(),
            ttft_ms: Some(850),
            tps: Some(64.5),
            llm_time_ms: Some(3200),
            tool_time_ms: Some(1400),
            elapsed_secs: None,
            last_elapsed_ms: Some(4600),
            turns: 4,
            tools: 9,
            active_tool: None,
            plan_progress: Some("2/5".into()),
            cost_amount: Some(0.042),
            cost_currency: "USD".into(),
            cost_estimated: false,
            last_exit_code: None,
            leaf: Some(7),
            subagents: 0,
            sub_list: String::new(),
            holds: 0,
            workers: 1,
            host: "mbp".into(),
            load_1m: Some(1.42),
            cpu_pct: Some(24),
            mem_pct: Some(62),
            time_hm: "10:38".into(),
            time_hms: "10:38:15".into(),
            session_id: "s-12345".into(),
        };

        let line = render_status_bar(DEFAULT_STATUS_BAR, &vars, 120);
        let text = line.to_string();
        assert!(text.contains("ask"));
        assert!(text.contains("openai-responses/deepseek-v4.1 (xhigh)"));
        assert!(text.contains("⎇ main"));
        assert!(text.contains("ctx 12%"));
        assert!(text.contains("#7"));
        assert!(!text.contains("⏳")); // holds == 0 -> omitted
        assert!(!text.contains("⚡")); // workers == 1 && subagents == 0 -> omitted
        assert!(text.ends_with("? shortcuts · ⇧Tab mode "));
        assert_eq!(text.width(), 120);

        let mut multi_sub = vars.clone();
        multi_sub.subagents = 3;
        multi_sub.sub_list = "sub-a,sub-b,sub-c".into();
        assert!(
            render_status_bar(DEFAULT_STATUS_BAR, &multi_sub, 140)
                .to_string()
                .contains("⚡3 subs")
        );
        assert!(
            render_status_bar(PRESET_FULL, &multi_sub, 160)
                .to_string()
                .contains("⚡3 subs")
        );

        // Two-line DSH Desktop preset (`{nl}`) + telemetry variables
        assert_eq!(status_bar_line_count(PRESET_DSH2), 2);
        let dsh_lines = render_status_bar_lines(PRESET_DSH2, &multi_sub, 140);
        assert_eq!(dsh_lines.len(), 2);
        let row1 = dsh_lines[0].to_string();
        let row2 = dsh_lines[1].to_string();
        assert!(row1.contains("main*") && row1.contains("█░░░░░░░") && row1.contains("☑ 2/5"));
        assert!(
            row2.contains("TTFT 850ms")
                && row2.contains("64.5t/s")
                && row2.contains("cache 80%")
                && row2.contains("4t/9s")
                && row2.contains("$0.042")
                && row2.contains("cpu 24%")
                && row2.contains("mem 62%")
                && row2.contains("10:38")
        );

        // System telemetry sampling works natively without panicking.
        let sys = sample_system_telemetry();
        assert!(sys.load_1m.is_some());
        assert!(!detect_hostname().is_empty());

        // Multi-currency `{cost}` rendering (CNY renders `¥` without hardcoded `$`)
        let mut cny_vars = vars.clone();
        cny_vars.cost_amount = Some(0.128);
        cny_vars.cost_currency = "CNY".into();
        cny_vars.cost_estimated = false;
        assert!(
            render_status_bar("{cost}", &cny_vars, 20)
                .to_string()
                .contains("¥0.128")
        );

        // Custom DIY template with explicit color override
        let custom = render_status_bar(
            "{dir:yellow+bold} ({model_short:magenta}){right}{tokens}",
            &vars,
            40,
        );
        assert!(custom.to_string().starts_with("demo (deepseek-v4.1)"));
        assert!(custom.to_string().ends_with("10.0k/2.0k"));
    }
}
