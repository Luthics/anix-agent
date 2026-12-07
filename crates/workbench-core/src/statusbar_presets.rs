//! Pure-string status bar template presets shared by `config` persistence and TUI rendering.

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
