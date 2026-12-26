//! Canonical tool-call classification, shell/plan parameter normalization, and output unwrapping.
//!
//! Single source of truth shared across `anix-acp` (bridge & approval broker) and
//! `workbench-core` (daemon timeline projection), so WebUI, TUI, and Desktop clients remain
//! thin renderers over structured [`ToolCallMeta`] DTOs.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::timeline::{ToolCallDetail, ToolCallMeta, ToolCategory, ToolChipTone, ToolParamChip};
use crate::{PlanStep, PlanStepStatus};

/// Parse an ACP/vendor `cost` field (bare USD number or `{amount|usd, currency}` object).
pub fn parse_acp_cost_usd(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64().filter(|x| x.is_finite() && *x >= 0.0) {
        return Some(n);
    }
    let obj = v.as_object()?;
    if let Some(cur) = obj.get("currency").and_then(Value::as_str)
        && !cur.trim().is_empty()
        && !cur.eq_ignore_ascii_case("USD")
    {
        return None;
    }
    obj.get("amount")
        .or_else(|| obj.get("usd"))
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite() && *x >= 0.0)
}

/// Parse an ACP/vendor `usage` JSON payload into Anix's normalized inclusive-input [`TokenUsage`].
///
/// Handles both inclusive OpenAI-style totals and exclusive Anthropic/Antigravity input counts
/// (including Anthropic `cache_read_input_tokens` / `cache_creation_input_tokens` when
/// `totalTokens` is omitted).
pub fn parse_acp_usage_value(v: &Value) -> Option<anix_proto::provider::TokenUsage> {
    let raw_input = v
        .get("inputTokens")
        .or_else(|| v.get("input_tokens"))
        .or_else(|| v.get("promptTokens"))
        .or_else(|| v.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = v
        .get("outputTokens")
        .or_else(|| v.get("output_tokens"))
        .or_else(|| v.get("completionTokens"))
        .or_else(|| v.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = v
        .get("cachedReadTokens")
        .or_else(|| v.get("cached_tokens"))
        .or_else(|| v.get("cached_input_tokens"))
        .or_else(|| v.get("cache_read_input_tokens"))
        .or_else(|| v.get("cacheReadTokens"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let cache_write = v
        .get("cachedWriteTokens")
        .or_else(|| v.get("cache_write_tokens"))
        .or_else(|| v.get("cache_creation_input_tokens"))
        .or_else(|| v.get("cache_write_input_tokens"))
        .or_else(|| v.get("cacheWriteTokens"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let reasoning = v
        .get("thoughtTokens")
        .or_else(|| v.get("thoughtsTokens"))
        .or_else(|| v.get("reasoning_tokens"))
        .or_else(|| v.get("reasoning_output_tokens"))
        .or_else(|| {
            v.get("output_tokens_details").and_then(|d| {
                d.get("thinking_tokens")
                    .or_else(|| d.get("reasoning_tokens"))
            })
        })
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let total_tokens = v
        .get("totalTokens")
        .or_else(|| v.get("total_tokens"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let cost = v.get("cost").and_then(parse_acp_cost_usd);

    if raw_input == 0 && output == 0 && cached.is_none() && reasoning.is_none() && cost.is_none() {
        return None;
    }

    let cached_sum = cached.unwrap_or(0).saturating_add(cache_write.unwrap_or(0));
    let input_is_exclusive = if cached_sum == 0 {
        false
    } else if raw_input < cached_sum {
        true
    } else if let Some(total) = total_tokens {
        let thought = reasoning.unwrap_or(0);
        let excl_base = raw_input.saturating_add(cached_sum).saturating_add(output);
        let incl_base = raw_input.saturating_add(output);
        let dist_excl = total
            .abs_diff(excl_base)
            .min(total.abs_diff(excl_base.saturating_add(thought)));
        let dist_incl = total
            .abs_diff(incl_base)
            .min(total.abs_diff(incl_base.saturating_add(thought)));
        dist_excl < dist_incl
    } else {
        v.get("cache_read_input_tokens").is_some() || v.get("cache_creation_input_tokens").is_some()
    };
    let input = if input_is_exclusive {
        raw_input.saturating_add(cached_sum)
    } else {
        raw_input
    };

    Some(anix_proto::provider::TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cached_tokens: cached,
        cache_write_tokens: cache_write,
        reasoning_tokens: reasoning,
        cost,
    })
}

/// Strip namespace prefixes like `default_api:read_file`, `functions.exec_command`, `mcp__srv__tool`,
/// and `run update_steps` to recover the canonical lowercase tool basename.
pub fn normalize_tool_leaf(raw_name: &str) -> String {
    let lower = raw_name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return String::new();
    }
    let tail = lower.rsplit([':', '/', '.']).next().unwrap_or(&lower);
    let tail = tail.strip_prefix("run ").unwrap_or(tail).trim();
    let leaf = tail.rsplit("__").next().unwrap_or(tail);
    leaf.to_owned()
}

pub fn is_shell_tool_name(name: &str) -> bool {
    matches!(
        normalize_tool_leaf(name).as_str(),
        "shell"
            | "bash"
            | "sh"
            | "zsh"
            | "msh"
            | "execute"
            | "execute_command"
            | "exec_command"
            | "run_command"
            | "run_shell"
            | "run_shell_command"
            | "shell_command"
            | "terminal"
            | "cmd"
    )
}

pub fn is_plan_tool_name(name: &str) -> bool {
    matches!(
        normalize_tool_leaf(name).as_str(),
        "update_steps" | "update_plan" | "todowrite" | "todo_write" | "write_todos" | "manage_todo"
    )
}

pub fn is_interactive_question_tool(tool_name: &str, title: &str) -> bool {
    let check = |s: &str| {
        let leaf = normalize_tool_leaf(s);
        matches!(
            leaf.as_str(),
            "ask_question"
                | "ask_user"
                | "ask_user_question"
                | "ask_followup_question"
                | "request_user_input"
                | "elicitation"
        ) || leaf.contains("ask_user")
    };
    check(tool_name) || check(title)
}

/// Classify any native, ACP, or MCP tool name into a canonical [`ToolCategory`].
pub fn classify_tool_name(raw_name: &str, waiting: bool) -> ToolCategory {
    if waiting {
        return ToolCategory::Questions;
    }
    let leaf = normalize_tool_leaf(raw_name);
    let full = raw_name.trim().to_ascii_lowercase();
    if leaf.is_empty() {
        return ToolCategory::Tools;
    }
    if is_interactive_question_tool(&leaf, "") {
        return ToolCategory::Questions;
    }
    if is_plan_tool_name(&leaf) || leaf == "task_boundary" {
        return ToolCategory::Plan;
    }
    if matches!(
        leaf.as_str(),
        "invoke_subagent"
            | "define_subagent"
            | "manage_subagents"
            | "send_message"
            | "delegate"
            | "swarm"
            | "spawn_agent"
            | "spawn_worker"
            | "subagent"
            | "agent"
            | "list_agents"
            | "wait_agent"
            | "run_workflow"
    ) || full.contains("subagent")
    {
        return ToolCategory::Subagents;
    }
    if matches!(
        leaf.as_str(),
        "search_web" | "web_search" | "google_search" | "brave_search" | "tavily_search"
    ) {
        return ToolCategory::WebSearch;
    }
    if matches!(
        leaf.as_str(),
        "web_fetch"
            | "fetch_url"
            | "read_url_content"
            | "fetch_webpage"
            | "open_url"
            | "browser"
            | "navigate"
            | "click_element"
    ) || leaf.starts_with("browser_")
    {
        return ToolCategory::WebFetch;
    }
    if matches!(
        leaf.as_str(),
        "view_image" | "read_image" | "inspect_image" | "generate_image"
    ) {
        return ToolCategory::ReadImage;
    }
    if matches!(
        leaf.as_str(),
        "edit"
            | "edit_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "apply_patch"
            | "patch"
            | "patch_file"
            | "str_replace"
            | "str_replace_editor"
            | "update_file"
            | "notebook_edit"
    ) {
        return ToolCategory::Edit;
    }
    if matches!(
        leaf.as_str(),
        "write" | "write_file" | "write_to_file" | "create_file" | "save_file" | "new_file"
    ) {
        return ToolCategory::Write;
    }
    if matches!(
        leaf.as_str(),
        "grep"
            | "grep_search"
            | "ripgrep"
            | "rg"
            | "glob"
            | "find"
            | "find_by_name"
            | "find_files"
            | "search"
            | "search_files"
            | "codebase_search"
            | "semantic_search"
            | "symbol_search"
    ) {
        return ToolCategory::Search;
    }
    if matches!(
        leaf.as_str(),
        "read"
            | "read_file"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "open_file"
            | "cat"
            | "list_dir"
            | "list_directory"
            | "ls"
            | "stat"
            | "read_resource"
            | "list_resources"
            | "read_terminal"
    ) {
        return ToolCategory::Read;
    }
    if is_shell_tool_name(&leaf) || leaf == "command_status" || leaf == "send_command_input" {
        return ToolCategory::Commands;
    }
    ToolCategory::Tools
}

/// Strip redundant shell login/command wrappers (`/bin/zsh -lc "..."`, `bash -c '...'`, etc.)
/// so command previews, CMD blocks, and safe-command approval matchers inspect the actual command.
pub fn strip_shell_wrapper(command: &str) -> String {
    let trimmed = command.trim();
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return String::new();
    };
    let bin = first.rsplit('/').next().unwrap_or(first);
    if !matches!(bin, "bash" | "zsh" | "sh" | "dash" | "fish") {
        return trimmed.to_owned();
    }
    let after_bin = trimmed[first.len()..].trim_start();
    let Some(flag) = after_bin.split_whitespace().next() else {
        return trimmed.to_owned();
    };
    let valid_flag = flag.starts_with('-')
        && flag.len() >= 2
        && flag[1..].bytes().all(|b| matches!(b, b'l' | b'c' | b'i'))
        && flag[1..].contains('c');
    if !valid_flag {
        return trimmed.to_owned();
    }
    let rest = after_bin[flag.len()..].trim();
    if rest.is_empty() || rest.starts_with('-') {
        return trimmed.to_owned();
    }
    if rest.len() >= 2 && rest.starts_with('\'') && rest.ends_with('\'') {
        let inner = &rest[1..rest.len() - 1];
        if !inner.contains('\'') {
            return inner.to_owned();
        }
    }
    if rest.len() >= 2 && rest.starts_with('"') && rest.ends_with('"') {
        let inner = &rest[1..rest.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        let mut valid = true;
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('\n') => {}
                    Some(esc @ ('$' | '`' | '"' | '\\')) => out.push(esc),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else if c == '"' {
                valid = false;
                break;
            } else {
                out.push(c);
            }
        }
        if valid {
            return out;
        }
    }
    rest.to_owned()
}

/// Normalize heterogeneous plan/todo entries (`title`/`content`/`step`/`text`/`task` + `status`)
/// into canonical [`PlanStep`] records.
pub fn normalize_plan_entries(entries: &[Value]) -> Vec<PlanStep> {
    entries
        .iter()
        .filter_map(|e| {
            let title = e
                .get("title")
                .or_else(|| e.get("content"))
                .or_else(|| e.get("step"))
                .or_else(|| e.get("text"))
                .or_else(|| e.get("task"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let raw_st = e
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .trim()
                .to_ascii_lowercase();
            let status = match raw_st.as_str() {
                "completed" | "done" | "finished" => PlanStepStatus::Done,
                "in_progress" | "inprogress" | "running" | "active" => PlanStepStatus::InProgress,
                "skipped" | "cancelled" | "canceled" => PlanStepStatus::Skipped,
                "failed" | "error" => PlanStepStatus::Failed,
                _ => PlanStepStatus::Pending,
            };
            Some(PlanStep {
                title: title.to_owned(),
                status,
            })
        })
        .collect()
}

/// Extract live plan checklist steps from tool calls used by ACP backends that publish
/// steps via tools instead of `sessionUpdate: "plan"` (e.g. `agy` `update_steps`,
/// `claude-agent-acp` `TodoWrite`, `codex` `update_plan`).
pub fn extract_plan_steps_from_tool(
    tool_name: &str,
    title: &str,
    raw_input: Option<&Value>,
    args: Option<&Value>,
) -> Option<Vec<PlanStep>> {
    let named_plan_tool = is_plan_tool_name(tool_name) || is_plan_tool_name(title);

    for container in [raw_input, args] {
        let Some(obj) = container.and_then(Value::as_object) else {
            continue;
        };
        for key in ["steps", "todos", "plan"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                if !named_plan_tool
                    && (key == "plan"
                        || !arr
                            .iter()
                            .any(|e| e.get("status").and_then(Value::as_str).is_some()))
                {
                    continue;
                }
                let steps = normalize_plan_entries(arr);
                if !steps.is_empty() || named_plan_tool {
                    return Some(steps);
                }
            }
        }
    }
    None
}

/// Format a concise human-readable progress summary for a [`PlanStep`] list.
pub fn summarize_plan_steps(steps: &[PlanStep]) -> String {
    let done = steps
        .iter()
        .filter(|s| s.status == PlanStepStatus::Done)
        .count();
    let failed = steps
        .iter()
        .filter(|s| s.status == PlanStepStatus::Failed)
        .count();
    let all_done = !steps.is_empty()
        && steps
            .iter()
            .all(|s| matches!(s.status, PlanStepStatus::Done | PlanStepStatus::Skipped));

    if let Some(active) = steps
        .iter()
        .find(|s| s.status == PlanStepStatus::InProgress)
    {
        format!("{} ({done}/{})", active.title, steps.len())
    } else if all_done {
        format!("All {} steps completed", steps.len())
    } else if failed > 0 {
        if let Some(f) = steps.iter().find(|s| s.status == PlanStepStatus::Failed) {
            format!("{} ({done}/{})", f.title, steps.len())
        } else {
            format!("{done}/{} ({failed} failed)", steps.len())
        }
    } else if let Some(next) = steps.iter().find(|s| s.status == PlanStepStatus::Pending) {
        format!("{} ({done}/{})", next.title, steps.len())
    } else {
        format!("{done}/{}", steps.len())
    }
}

/// Extract a standard MCP tool invocation envelope (`{server, tool, arguments}` or
/// `{ServerName, ToolName, Arguments}`) from a structured tool input object.
pub fn extract_mcp_call(obj: &Map<String, Value>) -> Option<(&str, &str, Option<&Value>)> {
    let srv = obj
        .get("ServerName")
        .or_else(|| obj.get("server"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let tool = obj
        .get("ToolName")
        .or_else(|| obj.get("tool"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let args = obj.get("Arguments").or_else(|| obj.get("arguments"));
    Some((srv, tool, args))
}

/// Format a concise single-line preview for any JSON value (bounded to `max_chars`),
/// surfacing nested scalar values instead of collapsing objects to bare `{key1, key2}` lists.
pub fn compact_value_preview(val: &Value, max_chars: usize) -> Option<String> {
    compact_value_preview_depth(val, max_chars, 0)
}

fn compact_value_preview_depth(val: &Value, max_chars: usize, depth: u8) -> Option<String> {
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => compact_single_line(s, max_chars),
        Value::Array(arr) => {
            if arr.is_empty() {
                return None;
            }
            if arr.iter().all(Value::is_string) {
                let joined = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                compact_single_line(&joined, max_chars)
            } else {
                Some(format!("[{} items]", arr.len()))
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                return None;
            }
            if depth >= 2 {
                let keys: Vec<&str> = map.keys().take(3).map(String::as_str).collect();
                let suffix = if map.len() > 3 { ", …" } else { "" };
                return compact_single_line(&format!("{{{}{suffix}}}", keys.join(", ")), max_chars);
            }
            let mut pairs = Vec::new();
            for (k, v) in map {
                if let Some(pv) = compact_value_preview_depth(v, max_chars.min(48), depth + 1) {
                    pairs.push(format!("{k}={pv}"));
                }
                if pairs.len() >= 3 {
                    break;
                }
            }
            if pairs.is_empty() {
                return None;
            }
            compact_single_line(&pairs.join(", "), max_chars)
        }
    }
}

/// Extract a concise single-line human summary from an MCP tool's `arguments` payload.
pub fn summarize_mcp_args(args: Option<&Value>, max_chars: usize) -> Option<String> {
    let val = args?;
    match val {
        Value::Object(map) => {
            for key in [
                "title",
                "summary",
                "toolSummary",
                "description",
                "path",
                "file_path",
                "url",
                "query",
                "command",
                "task",
                "prompt",
                "code",
            ] {
                if let Some(s) = map.get(key).and_then(Value::as_str)
                    && let Some(preview) = compact_single_line(s, max_chars)
                {
                    return Some(preview);
                }
            }
            compact_value_preview_depth(val, max_chars, 1)
        }
        _ => compact_value_preview_depth(val, max_chars, 1),
    }
}

/// Normalize any tool call (`name`, `cmd`, optional raw `input`) into canonical [`ToolCallMeta`].
pub fn normalize_tool_call(name: &str, cmd: &str, input: Option<&str>) -> ToolCallMeta {
    let parsed_val: Option<Value> = input
        .map(str::trim)
        .filter(|s| s.starts_with('{'))
        .and_then(|s| serde_json::from_str(s).ok());
    let parsed_obj = parsed_val.as_ref().and_then(Value::as_object);

    // 1. Plan / checklist tools (`update_steps`, `TodoWrite`, `update_plan`, or generic `other` carrying steps)
    let is_generic = matches!(name.trim().to_ascii_lowercase().as_str(), "other" | "tool");
    if (is_plan_tool_name(name) || is_plan_tool_name(cmd) || is_generic)
        && let Some(steps) = extract_plan_steps_from_tool(name, cmd, parsed_val.as_ref(), None)
        && !steps.is_empty()
    {
        let summary = summarize_plan_steps(&steps);
        return ToolCallMeta {
            category: ToolCategory::Plan,
            summary: None,
            detail: Some(ToolCallDetail::Plan { steps, summary }),
        };
    }

    // 2. Shell / command tools across agy, codex, claude, dsh, gemini, and native anix
    if let Some((shell_summary, shell_detail)) = parse_shell_tool_call(name, cmd, input, parsed_obj)
    {
        return ToolCallMeta {
            category: ToolCategory::Commands,
            summary: shell_summary,
            detail: Some(shell_detail),
        };
    }

    // 3. Any other tool: canonical category + explicit `toolSummary` or MCP `server.tool` label.
    let explicit_summary = parsed_obj
        .and_then(|obj| obj.get("toolSummary"))
        .and_then(Value::as_str)
        .and_then(|s| compact_single_line(s, 96));

    if let Some(obj) = parsed_obj
        && let Some((srv, tool, _args)) = extract_mcp_call(obj)
    {
        let inner_cat = classify_tool_name(tool, false);
        let category = if inner_cat == ToolCategory::Commands {
            ToolCategory::Tools
        } else {
            inner_cat
        };
        return ToolCallMeta {
            category,
            summary: explicit_summary.or_else(|| Some(format!("{srv}.{tool}"))),
            detail: None,
        };
    }

    // If a structured JSON tool call failed shell detection (no command field, non-shell keys),
    // do not mislabel a generic ACP kind like `execute` as a shell command.
    let mut category = if parsed_obj.is_some() && is_shell_tool_name(name) {
        ToolCategory::Tools
    } else {
        classify_tool_name(name, false)
    };
    if category == ToolCategory::Read && has_inline_image_path_target(cmd, parsed_obj) {
        category = ToolCategory::ReadImage;
    }

    ToolCallMeta {
        category,
        summary: explicit_summary,
        detail: None,
    }
}

fn is_inline_raster_image_path(raw: &str) -> bool {
    let trimmed = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == '`');
    if trimmed.is_empty() {
        return false;
    }
    let clean = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let Some((_, ext)) = clean.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp" | "ico"
    )
}

fn has_inline_image_path_target(cmd: &str, parsed_obj: Option<&Map<String, Value>>) -> bool {
    if is_inline_raster_image_path(cmd) {
        return true;
    }
    let Some(obj) = parsed_obj else {
        return false;
    };
    for (k, v) in obj {
        let lk = k.to_ascii_lowercase();
        let is_path_key = matches!(
            lk.as_str(),
            "path"
                | "file_path"
                | "filepath"
                | "absolute_path"
                | "absolutepath"
                | "target_file"
                | "file"
                | "filename"
                | "image_path"
                | "imagepath"
                | "uri"
                | "paths"
                | "files"
                | "images"
        );
        if !is_path_key {
            continue;
        }
        match v {
            Value::String(s) if is_inline_raster_image_path(s) => return true,
            Value::Array(arr)
                if arr
                    .iter()
                    .filter_map(Value::as_str)
                    .any(is_inline_raster_image_path) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Unwrap structured JSON shell output objects (`{ stdout, stderr, output }`) into readable
/// terminal text while leaving arbitrary CLI JSON output and plain text untouched.
pub fn unwrap_shell_output(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return raw.to_owned();
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
        return raw.to_owned();
    };
    let stdout = obj
        .get("stdout")
        .and_then(Value::as_str)
        .map(str::trim_end)
        .unwrap_or("");
    let stderr = obj
        .get("stderr")
        .and_then(Value::as_str)
        .map(str::trim_end)
        .unwrap_or("");
    let output = obj
        .get("output")
        .and_then(Value::as_str)
        .map(str::trim_end)
        .unwrap_or("");
    let has_shell_keys =
        obj.contains_key("stdout") || obj.contains_key("stderr") || obj.contains_key("output");
    if !has_shell_keys {
        return raw.to_owned();
    }
    let mut parts: Vec<String> = Vec::new();
    if !stdout.is_empty() {
        parts.push(stdout.to_owned());
    }
    if !output.is_empty() && output != stdout {
        parts.push(output.to_owned());
    }
    if !stderr.is_empty() {
        parts.push(format!("[stderr]\n{stderr}"));
    }
    if parts.is_empty() {
        raw.to_owned()
    } else {
        parts.join("\n")
    }
}

/// Parse JSON-encoded `[provider, model]` tuple strings used by ACP backends such as DeepSeek
/// Harness (`dsh`), e.g. `["deepseek-account","deepseek-flash"]` -> `("deepseek-account", "deepseek-flash")`.
pub fn parse_json_model_tuple(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    let arr: Vec<String> = serde_json::from_str(trimmed).ok()?;
    if arr.len() >= 2 {
        Some((arr[0].clone(), arr[arr.len() - 1].clone()))
    } else {
        None
    }
}

/// Produce a clean human-readable short model label from a wire model ID.
pub fn format_model_display_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((_, model)) = parse_json_model_tuple(trimmed) {
        return model;
    }
    if let Some((_, tail)) = trimmed.rsplit_once('/') {
        return tail.to_owned();
    }
    trimmed.to_owned()
}

fn compact_single_line(raw: &str, max_chars: usize) -> Option<String> {
    let clean: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return None;
    }
    if clean.chars().count() <= max_chars {
        Some(clean)
    } else {
        let cut: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
        Some(format!("{}…", cut.trim_end()))
    }
}

fn first_non_empty_line(text: &str) -> String {
    for line in text.lines() {
        let t = line.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    text.trim().to_owned()
}

fn unwrap_command_value(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let t = s.trim();
        return (!t.is_empty()).then(|| strip_shell_wrapper(t));
    }
    if let Some(arr) = val.as_array() {
        let strs: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
        if strs.is_empty() {
            return None;
        }
        if strs.len() == 3 {
            let bin = strs[0].rsplit('/').next().unwrap_or(strs[0]);
            let flag = strs[1];
            if matches!(bin, "bash" | "zsh" | "sh" | "dash" | "fish")
                && flag.starts_with('-')
                && flag.len() >= 2
                && flag[1..].bytes().all(|b| matches!(b, b'l' | b'c' | b'i'))
                && flag[1..].contains('c')
            {
                return Some(strs[2].trim().to_owned());
            }
        }
        return Some(strip_shell_wrapper(&strs.join(" ")));
    }
    None
}

fn fmt_ms_or_sec(ms: u64) -> String {
    if ms >= 1000 && ms % 1000 == 0 {
        format!("{}s", ms / 1000)
    } else if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

fn compact_path(raw: &str) -> String {
    let clean = raw.trim_end_matches(['/', '\\']);
    if clean.chars().count() <= 36 {
        return if clean.is_empty() {
            raw.to_owned()
        } else {
            clean.to_owned()
        };
    }
    let parts: Vec<&str> = clean.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        return clean.to_owned();
    }
    format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
}

fn compact_extra_value(val: &Value) -> Option<String> {
    if matches!(val, Value::Null | Value::Bool(false)) {
        return None;
    }
    compact_value_preview(val, 64)
}

fn is_shell_meta_key(key: &str) -> bool {
    matches!(
        key,
        "cwd"
            | "Cwd"
            | "workdir"
            | "working_directory"
            | "dir_path"
            | "directory"
            | "BypassSandbox"
            | "bypassSandbox"
            | "dangerouslyDisableSandbox"
            | "sandbox_permissions"
            | "IsDaemon"
            | "isDaemon"
            | "run_in_background"
            | "background"
            | "additionalPermissions"
            | "url"
            | "NotificationTimeoutSeconds"
            | "timeout_sec"
            | "timeout_ms"
            | "timeout"
            | "WaitMsBeforeAsync"
            | "kill_on_timeout"
            | "shell"
            | "tty"
            | "toolSummary"
            | "description"
            | "justification"
            | "reason"
    )
}

fn parse_shell_tool_call(
    name: &str,
    cmd: &str,
    raw_input: Option<&str>,
    obj: Option<&Map<String, Value>>,
) -> Option<(Option<String>, ToolCallDetail)> {
    let name_is_shell = is_shell_tool_name(name);

    let Some(obj) = obj else {
        if !name_is_shell {
            return None;
        }
        let raw_cmd = raw_input
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('{'))
            .or_else(|| {
                let c = cmd.trim();
                (!c.is_empty()).then_some(c)
            })?;
        let command = strip_shell_wrapper(raw_cmd);
        let command_first_line = first_non_empty_line(&command);
        return Some((
            None,
            ToolCallDetail::Shell {
                command,
                command_first_line,
                cwd: None,
                unsandboxed: false,
                background_label: None,
                chips: Vec::new(),
            },
        ));
    };

    let mut command: Option<String> = None;
    let mut consumed: HashSet<&str> = HashSet::new();
    for k in ["CommandLine", "command", "cmd", "script"] {
        if let Some(v) = obj.get(k) {
            consumed.insert(k);
            if command.is_none() {
                command = unwrap_command_value(v);
            }
        }
    }
    let command = match command {
        Some(c) => c,
        None => {
            // Only fall back to `cmd` when the JSON object carries exclusively shell metadata
            // (e.g. `{"cwd": "/repo"}` from terminal_info); any structured non-shell payload
            // (MCP `{server, tool, arguments}`, code REPL `{code, title}`, etc.) is NOT a shell call.
            if !name_is_shell || !obj.keys().all(|k| is_shell_meta_key(k)) {
                return None;
            }
            let fallback = cmd.trim();
            if fallback.is_empty() {
                return None;
            }
            strip_shell_wrapper(fallback)
        }
    };

    let mut summary: Option<String> = None;
    for k in ["toolSummary", "description", "justification", "reason"] {
        if let Some(v) = obj.get(k) {
            consumed.insert(k);
            if summary.is_none()
                && let Some(s) = v.as_str().and_then(|s| compact_single_line(s, 96))
                && s != command
            {
                summary = Some(s);
            }
        }
    }

    let mut chips: Vec<ToolParamChip> = Vec::new();

    // Sandbox bypass
    let mut unsandboxed = false;
    for k in [
        "BypassSandbox",
        "bypassSandbox",
        "dangerouslyDisableSandbox",
    ] {
        if let Some(v) = obj.get(k) {
            consumed.insert(k);
            if v.as_bool() == Some(true) {
                unsandboxed = true;
            }
        }
    }
    if let Some(v) = obj.get("sandbox_permissions") {
        consumed.insert("sandbox_permissions");
        if let Some(sp) = v.as_str().map(str::trim)
            && !sp.is_empty()
            && sp != "use_default"
        {
            unsandboxed = unsandboxed || sp.contains("escalated");
            chips.push(ToolParamChip {
                key: "sandbox_permissions".to_owned(),
                label: sp.to_owned(),
                title: None,
                tone: ToolChipTone::Warn,
            });
        }
    }
    if unsandboxed {
        chips.push(ToolParamChip {
            key: "unsandboxed".to_owned(),
            label: "unsandboxed".to_owned(),
            title: Some("Executed outside sandbox".to_owned()),
            tone: ToolChipTone::Warn,
        });
    }

    // Background / daemon
    let mut background_label: Option<String> = None;
    for k in ["IsDaemon", "isDaemon", "run_in_background", "background"] {
        if let Some(v) = obj.get(k) {
            consumed.insert(k);
            if v.as_bool() == Some(true) {
                background_label = Some(if k.to_ascii_lowercase().contains("daemon") {
                    "daemon".to_owned()
                } else {
                    "background".to_owned()
                });
            }
        }
    }
    if let Some(ref bg) = background_label {
        chips.push(ToolParamChip {
            key: "background".to_owned(),
            label: bg.clone(),
            title: Some(if bg == "daemon" {
                "Long-running daemon process".to_owned()
            } else {
                "Background process".to_owned()
            }),
            tone: ToolChipTone::Accent,
        });
    }

    // Working directory
    let mut cwd: Option<String> = None;
    for k in [
        "cwd",
        "Cwd",
        "workdir",
        "working_directory",
        "dir_path",
        "directory",
    ] {
        if let Some(v) = obj.get(k) {
            consumed.insert(k);
            if cwd.is_none()
                && let Some(val) = v.as_str().map(str::trim)
                && !val.is_empty()
            {
                cwd = Some(val.to_owned());
            }
        }
    }
    if let Some(ref c) = cwd {
        chips.push(ToolParamChip {
            key: "cwd".to_owned(),
            label: compact_path(c),
            title: Some(c.clone()),
            tone: ToolChipTone::Default,
        });
    }

    // Additional permissions / network approval context
    if let Some(v) = obj.get("additionalPermissions") {
        consumed.insert("additionalPermissions");
        if let Some(summary_val) = compact_extra_value(v) {
            chips.push(ToolParamChip {
                key: "additionalPermissions".to_owned(),
                label: format!("+perms {summary_val}"),
                title: serde_json::to_string(v).ok(),
                tone: ToolChipTone::Warn,
            });
        }
    }
    if let Some(v) = obj.get("url")
        && let Some(u) = v.as_str().map(str::trim)
        && !u.is_empty()
    {
        consumed.insert("url");
        chips.push(ToolParamChip {
            key: "url".to_owned(),
            label: u.to_owned(),
            title: None,
            tone: ToolChipTone::Warn,
        });
    }

    // Timing & timeout parameters
    if let Some(v) = obj.get("NotificationTimeoutSeconds") {
        consumed.insert("NotificationTimeoutSeconds");
        if let Some(n) = v.as_u64()
            && n > 0
        {
            chips.push(ToolParamChip {
                key: "notify_timeout".to_owned(),
                label: format!("notify {n}s"),
                title: Some(format!("NotificationTimeoutSeconds: {n}")),
                tone: ToolChipTone::Default,
            });
        }
    }
    if let Some(v) = obj.get("timeout_sec") {
        consumed.insert("timeout_sec");
        if let Some(n) = v.as_u64() {
            chips.push(ToolParamChip {
                key: "timeout_sec".to_owned(),
                label: if n == 0 {
                    "async (0s)".to_owned()
                } else {
                    format!("timeout {n}s")
                },
                title: None,
                tone: ToolChipTone::Default,
            });
        }
    }
    for k in ["timeout_ms", "timeout"] {
        if let Some(v) = obj.get(k) {
            consumed.insert(k);
            if let Some(n) = v.as_u64()
                && n > 0
            {
                chips.push(ToolParamChip {
                    key: k.to_owned(),
                    label: format!("timeout {}", fmt_ms_or_sec(n)),
                    title: None,
                    tone: ToolChipTone::Default,
                });
            }
        }
    }
    if let Some(v) = obj.get("WaitMsBeforeAsync") {
        consumed.insert("WaitMsBeforeAsync");
        if let Some(n) = v.as_u64()
            && n > 0
        {
            chips.push(ToolParamChip {
                key: "wait".to_owned(),
                label: format!("wait {}", fmt_ms_or_sec(n)),
                title: Some(format!("WaitMsBeforeAsync: {n}ms")),
                tone: ToolChipTone::Default,
            });
        }
    }
    if let Some(v) = obj.get("kill_on_timeout") {
        consumed.insert("kill_on_timeout");
        if v.as_bool() == Some(true) {
            chips.push(ToolParamChip {
                key: "kill_on_timeout".to_owned(),
                label: "kill on timeout".to_owned(),
                title: None,
                tone: ToolChipTone::Default,
            });
        }
    }

    // Shell & TTY
    if let Some(v) = obj.get("shell") {
        consumed.insert("shell");
        if let Some(sh) = v.as_str().map(str::trim)
            && !sh.is_empty()
        {
            chips.push(ToolParamChip {
                key: "shell".to_owned(),
                label: format!("shell: {sh}"),
                title: None,
                tone: ToolChipTone::Default,
            });
        }
    }
    if let Some(v) = obj.get("tty") {
        consumed.insert("tty");
        if v.as_bool() == Some(true) {
            chips.push(ToolParamChip {
                key: "tty".to_owned(),
                label: "tty".to_owned(),
                title: None,
                tone: ToolChipTone::Default,
            });
        }
    }

    // Preserve any remaining unknown extra vendor parameters cleanly so nothing is hidden.
    for (k, v) in obj {
        if consumed.contains(k.as_str()) {
            continue;
        }
        let Some(formatted) = compact_extra_value(v) else {
            continue;
        };
        let label = if formatted == "true" {
            k.clone()
        } else {
            format!("{k}: {formatted}")
        };
        let title = v
            .as_str()
            .map(str::to_owned)
            .or_else(|| serde_json::to_string(v).ok());
        chips.push(ToolParamChip {
            key: format!("extra:{k}"),
            label,
            title,
            tone: ToolChipTone::Default,
        });
    }

    let command_first_line = first_non_empty_line(&command);
    Some((
        summary,
        ToolCallDetail::Shell {
            command,
            command_first_line,
            cwd,
            unsandboxed,
            background_label,
            chips,
        },
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn strips_shell_wrappers_and_normalizes_agy_codex_claude_shell_calls() {
        assert_eq!(
            strip_shell_wrapper("/bin/zsh -lc 'git status --short'"),
            "git status --short"
        );
        assert_eq!(
            strip_shell_wrapper(r#"bash -c "echo \"hello\"""#),
            r#"echo "hello""#
        );

        let agy_in = json!({
            "CommandLine": "ping -c 2 -W 1000 192.168.50.134",
            "BypassSandbox": true,
            "WaitMsBeforeAsync": 5000,
            "NotificationTimeoutSeconds": 30,
            "toolSummary": "Check camera LAN reachability"
        })
        .to_string();
        let meta = normalize_tool_call("run_command", "", Some(&agy_in));
        assert_eq!(meta.category, ToolCategory::Commands);
        assert_eq!(
            meta.summary.as_deref(),
            Some("Check camera LAN reachability")
        );
        match meta.detail.expect("shell detail") {
            ToolCallDetail::Shell {
                command,
                unsandboxed,
                chips,
                ..
            } => {
                assert_eq!(command, "ping -c 2 -W 1000 192.168.50.134");
                assert!(unsandboxed);
                assert!(
                    chips
                        .iter()
                        .any(|c| c.key == "wait" && c.label == "wait 5s")
                );
                assert!(
                    chips
                        .iter()
                        .any(|c| c.key == "notify_timeout" && c.label == "notify 30s")
                );
            }
            other => panic!("expected shell detail, got {other:?}"),
        }

        let codex_in = json!({
            "command": ["/bin/zsh", "-lc", "cargo test --workspace"],
            "cwd": "/Users/wenl/works/anix/anix-tui",
            "sandbox_permissions": "require_escalated",
            "custom_vendor_flag": "fast"
        })
        .to_string();
        let meta = normalize_tool_call("exec_command", "", Some(&codex_in));
        assert_eq!(meta.category, ToolCategory::Commands);
        match meta.detail.expect("codex shell detail") {
            ToolCallDetail::Shell {
                command,
                unsandboxed,
                cwd,
                chips,
                ..
            } => {
                assert_eq!(command, "cargo test --workspace");
                assert!(unsandboxed);
                assert_eq!(cwd.as_deref(), Some("/Users/wenl/works/anix/anix-tui"));
                assert!(chips.iter().any(|c| c.key == "extra:custom_vendor_flag"
                    && c.label == "custom_vendor_flag: fast"));
            }
            other => panic!("expected shell detail, got {other:?}"),
        }

        let claude_in = json!({
            "command": "npm run dev",
            "description": "Start dev server",
            "run_in_background": true,
            "timeout": 120000
        })
        .to_string();
        let meta = normalize_tool_call("Bash", "", Some(&claude_in));
        assert_eq!(meta.summary.as_deref(), Some("Start dev server"));
        match meta.detail.expect("claude shell detail") {
            ToolCallDetail::Shell {
                background_label,
                chips,
                ..
            } => {
                assert_eq!(background_label.as_deref(), Some("background"));
                assert!(chips.iter().any(|c| c.label == "timeout 120s"));
            }
            other => panic!("expected shell detail, got {other:?}"),
        }
    }

    #[test]
    fn normalizes_plan_tools_and_unwraps_shell_output() {
        let steps_in = json!({
            "steps": [
                { "title": "Inspect code", "status": "done" },
                { "title": "Refactor daemon", "status": "in_progress" },
                { "title": "Verify tests", "status": "pending" }
            ]
        })
        .to_string();
        let meta = normalize_tool_call("other", "update_steps", Some(&steps_in));
        assert_eq!(meta.category, ToolCategory::Plan);
        match meta.detail.expect("plan detail") {
            ToolCallDetail::Plan { steps, summary } => {
                assert_eq!(steps.len(), 3);
                assert_eq!(summary, "Refactor daemon (1/3)");
            }
            other => panic!("expected plan detail, got {other:?}"),
        }

        let raw_out = json!({ "stdout": "ok\n", "stderr": "warn\n" }).to_string();
        assert_eq!(unwrap_shell_output(&raw_out), "ok\n[stderr]\nwarn");
        let arbitrary_json = json!({ "ok": true, "node_id": "mb3" }).to_string();
        assert_eq!(unwrap_shell_output(&arbitrary_json), arbitrary_json);
    }

    #[test]
    fn classifies_tools_and_formats_tuple_model_labels() {
        assert_eq!(
            classify_tool_name("default_api:read_file", false),
            ToolCategory::Read
        );
        assert_eq!(
            classify_tool_name("mcp__anix__delegate", false),
            ToolCategory::Subagents
        );
        assert_eq!(
            classify_tool_name("call_mcp_tool", false),
            ToolCategory::Tools
        );
        assert_eq!(
            classify_tool_name("ask_question", true),
            ToolCategory::Questions
        );
        assert_eq!(
            format_model_display_label(r#"["deepseek-account","deepseek-flash"]"#),
            "deepseek-flash"
        );
        assert_eq!(
            format_model_display_label("openai/gpt-6.3-astra"),
            "gpt-6.3-astra"
        );
    }

    #[test]
    fn non_shell_structured_execute_calls_are_not_misclassified_as_shell() {
        // Codex ACP MCP call arrives with generic kind `execute` and `{server, tool, arguments}`.
        let mcp_in = json!({
            "server": "cua_repl",
            "tool": "js",
            "arguments": {
                "code": "await g.getAXStateAndScreenshot()",
                "title": "确认放大后的画布范围"
            }
        })
        .to_string();
        let meta = normalize_tool_call(
            "execute",
            "arguments={code, title}, server=cua_repl, tool=js",
            Some(&mcp_in),
        );
        assert_eq!(meta.category, ToolCategory::Tools);
        assert_eq!(meta.summary.as_deref(), Some("cua_repl.js"));
        assert!(meta.detail.is_none());

        // Arbitrary non-shell JSON tool labeled `execute` (e.g. REPL / API tool) also stays non-shell.
        let repl_in = json!({ "code": "print(1 + 1)", "title": "Math check" }).to_string();
        let repl_meta = normalize_tool_call("execute", "Math check", Some(&repl_in));
        assert_eq!(repl_meta.category, ToolCategory::Tools);
        assert!(repl_meta.detail.is_none());

        // Real shell call whose rawInput only carries terminal_info `cwd` still parses as Shell.
        let cwd_only = json!({ "cwd": "/repo" }).to_string();
        let shell_meta = normalize_tool_call("execute", "git status", Some(&cwd_only));
        assert_eq!(shell_meta.category, ToolCategory::Commands);
        match shell_meta.detail.expect("cwd-only shell detail") {
            ToolCallDetail::Shell { command, cwd, .. } => {
                assert_eq!(command, "git status");
                assert_eq!(cwd.as_deref(), Some("/repo"));
            }
            other => panic!("expected shell detail, got {other:?}"),
        }

        // Nested value preview shows actual key=val contents rather than bare `{code, title}`.
        let preview = compact_value_preview(
            &json!({ "title": "Inspect canvas", "code": "await g.shot()" }),
            64,
        )
        .expect("preview");
        assert!(preview.contains("Inspect canvas"));
        assert!(!preview.starts_with("{code"));
    }

    #[test]
    fn read_file_targeting_raster_image_classifies_as_read_image() {
        let png_in = json!({ "Path": "/tmp/axen_landing_now.png" }).to_string();
        let meta = normalize_tool_call("read_file", "/tmp/axen_landing_now.png", Some(&png_in));
        assert_eq!(meta.category, ToolCategory::ReadImage);

        let rs_in = json!({ "Path": "/tmp/main.rs" }).to_string();
        assert_eq!(
            normalize_tool_call("read_file", "/tmp/main.rs", Some(&rs_in)).category,
            ToolCategory::Read
        );

        // SVG stays regular Read (never auto-treated as safe inline raster image).
        let svg_in = json!({ "Path": "/tmp/logo.svg" }).to_string();
        assert_eq!(
            normalize_tool_call("read_file", "/tmp/logo.svg", Some(&svg_in)).category,
            ToolCategory::Read
        );
    }
}
