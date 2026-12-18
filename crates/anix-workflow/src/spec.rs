//! Comment-fenced workflow metadata parsing (`# --- anix-workflow ---` / `// --- anix-workflow ---`),
//! discovery across `./.anix/workflows/` and `~/.config/anix/workflows/`, and cross-platform
//! script execution command resolution.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Scope where a workflow definition was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowScope {
    /// Repository-local `./.anix/workflows/` — ALWAYS manual-run only (never auto-triggered).
    Project,
    /// User-global `~/.config/anix/workflows/`.
    User,
    /// Explicit script file path passed directly to `wf run`.
    Adhoc,
}

/// Restart policy when a running workflow's process dies unexpectedly (e.g. daemon restart).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnInterruptPolicy {
    #[default]
    Fail,
    Resume,
}

/// Typed declaration for a single workflow input parameter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowInputSpec {
    #[serde(default = "default_input_type")]
    pub input_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

fn default_input_type() -> String {
    "string".to_owned()
}

/// Parsed metadata block extracted from `# --- anix-workflow ---` or `// --- anix-workflow ---`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowMetadata {
    pub name: Option<String>,
    pub description: Option<String>,
    pub interpreter: Option<String>,
    #[serde(default)]
    pub on_interrupt: OnInterruptPolicy,
    #[serde(default)]
    pub inputs: BTreeMap<String, WorkflowInputSpec>,
    /// Non-empty when a script attempted to declare inline trigger fields (`schedule`/`webhook`/`hive_event`),
    /// which are ignored for security (triggers belong only in centralized `~/.config/anix/workflows.toml`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_trigger_warnings: Vec<String>,
}

/// Discovered workflow entry ready for listing or execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredWorkflow {
    pub name: String,
    pub path: PathBuf,
    pub scope: WorkflowScope,
    pub metadata: WorkflowMetadata,
}

fn strip_comment_prefix(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix('#') {
        Some(rest.strip_prefix(' ').unwrap_or(rest))
    } else if let Some(rest) = trimmed.strip_prefix("//") {
        Some(rest.strip_prefix(' ').unwrap_or(rest))
    } else {
        None
    }
}

fn unquote_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

fn parse_inline_input_spec(raw: &str) -> WorkflowInputSpec {
    let trimmed = raw.trim();
    let mut spec = WorkflowInputSpec::default();
    if let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        // Parse shallow key: value pairs separated by commas (respecting quotes).
        let mut pairs = Vec::new();
        let mut cur = String::new();
        let mut quote: Option<char> = None;
        for ch in inner.chars() {
            if let Some(q) = quote {
                cur.push(ch);
                if ch == q {
                    quote = None;
                }
            } else if ch == '"' || ch == '\'' {
                quote = Some(ch);
                cur.push(ch);
            } else if ch == ',' {
                pairs.push(std::mem::take(&mut cur));
            } else {
                cur.push(ch);
            }
        }
        if !cur.trim().is_empty() {
            pairs.push(cur);
        }
        for pair in pairs {
            if let Some((k, v)) = pair.split_once(':') {
                let val = unquote_scalar(v);
                match k.trim() {
                    "type" => spec.input_type = val,
                    "default" => spec.default = Some(val),
                    "required" => spec.required = val.eq_ignore_ascii_case("true"),
                    "description" => spec.description = Some(val),
                    _ => {}
                }
            }
        }
    } else if !trimmed.is_empty() {
        spec.default = Some(unquote_scalar(trimmed));
    }
    spec
}

/// Parse an optional `# --- anix-workflow ---` or `// --- anix-workflow ---` block near the top
/// of a workflow script (first 80 lines).
pub fn parse_workflow_metadata(source: &str) -> WorkflowMetadata {
    let mut meta = WorkflowMetadata::default();
    let mut in_fence = false;
    let mut in_inputs = false;

    for (idx, line) in source.lines().enumerate() {
        if !in_fence && idx > 80 {
            break;
        }
        if idx == 0 && line.starts_with("#!") {
            continue;
        }
        let Some(content) = strip_comment_prefix(line) else {
            if in_fence {
                break;
            }
            if !line.trim().is_empty() {
                break;
            }
            continue;
        };
        let t = content.trim();
        if !in_fence {
            if t == "--- anix-workflow ---" || t == "---anix-workflow---" {
                in_fence = true;
            }
            continue;
        }
        if t == "---" || t == "--- end ---" {
            break;
        }
        // Strip trailing inline comments outside quotes.
        let cleaned = strip_inline_comment(content);
        if cleaned.trim().is_empty() {
            continue;
        }
        let indent = cleaned.len() - cleaned.trim_start().len();
        if indent == 0 {
            in_inputs = false;
            let Some((key, val)) = cleaned.split_once(':') else {
                continue;
            };
            let k = key.trim();
            let v = val.trim();
            match k {
                "name" if !v.is_empty() => meta.name = Some(unquote_scalar(v)),
                "description" if !v.is_empty() => meta.description = Some(unquote_scalar(v)),
                "interpreter" if !v.is_empty() => meta.interpreter = Some(unquote_scalar(v)),
                "on_interrupt" => {
                    meta.on_interrupt = match unquote_scalar(v).to_ascii_lowercase().as_str() {
                        "resume" => OnInterruptPolicy::Resume,
                        _ => OnInterruptPolicy::Fail,
                    };
                }
                "inputs" => in_inputs = true,
                "schedule" | "cron" | "webhook" | "hive_event" | "triggers" => {
                    meta.ignored_trigger_warnings.push(format!(
                        "ignored inline trigger `{k}` in script (triggers must be enabled centrally in ~/.config/anix/workflows.toml)"
                    ));
                }
                _ => {}
            }
        } else if in_inputs && let Some((key, val)) = cleaned.trim().split_once(':') {
            let k = key.trim();
            if !k.is_empty() {
                meta.inputs
                    .insert(k.to_owned(), parse_inline_input_spec(val));
            }
        }
    }
    meta
}

fn strip_inline_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let bytes = line.as_bytes();
    for (i, ch) in line.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == '#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
    }
    line
}

/// Default user workflows directory: `${XDG_CONFIG_HOME:-~/.config}/anix/workflows`.
pub fn user_workflows_dir() -> PathBuf {
    workbench_proto::xdg_config_root()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("anix")
        .join("workflows")
}

/// Project-local workflows directory: `<cwd>/.anix/workflows`.
pub fn project_workflows_dir(cwd: &Path) -> PathBuf {
    cwd.join(".anix").join("workflows")
}

fn derive_name_from_path(path: &Path, meta: &WorkflowMetadata) -> String {
    if let Some(ref n) = meta.name
        && !n.trim().is_empty()
    {
        return n.trim().to_owned();
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("workflow")
        .to_owned()
}

fn scan_dir(dir: &Path, scope: WorkflowScope, out: &mut Vec<DiscoveredWorkflow>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            !p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with('.'))
        })
        .collect();
    paths.sort();
    for path in paths {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let metadata = parse_workflow_metadata(&raw);
        let name = derive_name_from_path(&path, &metadata);
        out.push(DiscoveredWorkflow {
            name,
            path,
            scope,
            metadata,
        });
    }
}

/// Discover workflows in `./.anix/workflows/` (project, manual-only) and `~/.config/anix/workflows/`.
pub fn discover_workflows(cwd: &Path) -> Vec<DiscoveredWorkflow> {
    let mut out = Vec::new();
    scan_dir(
        &project_workflows_dir(cwd),
        WorkflowScope::Project,
        &mut out,
    );
    scan_dir(&user_workflows_dir(), WorkflowScope::User, &mut out);
    out
}

/// Resolve a workflow target (explicit file path, or workflow name in project/user directories).
pub fn resolve_workflow_target(target: &str, cwd: &Path) -> Result<DiscoveredWorkflow, String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("workflow name or script path must not be empty".to_owned());
    }
    let as_path = PathBuf::from(trimmed);
    let explicit_candidate = if as_path.is_absolute() {
        as_path
    } else {
        cwd.join(&as_path)
    };
    if explicit_candidate.is_file() {
        let raw = fs::read_to_string(&explicit_candidate)
            .map_err(|e| format!("failed reading `{}`: {e}", explicit_candidate.display()))?;
        let metadata = parse_workflow_metadata(&raw);
        let name = derive_name_from_path(&explicit_candidate, &metadata);
        let scope = if explicit_candidate.starts_with(project_workflows_dir(cwd)) {
            WorkflowScope::Project
        } else if explicit_candidate.starts_with(user_workflows_dir()) {
            WorkflowScope::User
        } else {
            WorkflowScope::Adhoc
        };
        return Ok(DiscoveredWorkflow {
            name,
            path: explicit_candidate,
            scope,
            metadata,
        });
    }
    let discovered = discover_workflows(cwd);
    if let Some(found) = discovered.into_iter().find(|w| {
        w.name.eq_ignore_ascii_case(trimmed)
            || w.path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(trimmed))
    }) {
        return Ok(found);
    }
    Err(format!(
        "workflow `{trimmed}` not found (checked file path, `./.anix/workflows/`, and `{}`)",
        user_workflows_dir().display()
    ))
}

/// Resolve CLI `--input k=v` pairs against the workflow's declared `inputs:` metadata.
pub fn resolve_inputs(
    meta: &WorkflowMetadata,
    cli_pairs: &[String],
) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    for (k, spec) in &meta.inputs {
        if let Some(ref def) = spec.default {
            values.insert(k.clone(), def.clone());
        }
    }
    for pair in cli_pairs {
        let Some((k, v)) = pair.split_once('=') else {
            return Err(format!("invalid --input `{pair}`: expected `KEY=VALUE`"));
        };
        let key = k.trim();
        if key.is_empty() {
            return Err(format!("invalid --input `{pair}`: empty key"));
        }
        values.insert(key.to_owned(), v.to_owned());
    }
    for (k, spec) in &meta.inputs {
        if spec.required && !values.contains_key(k) {
            return Err(format!(
                "missing required workflow input `{k}` (pass `--input {k}=...`)"
            ));
        }
    }
    Ok(values)
}

/// Resolve `(program, args)` to launch a workflow script cleanly on Unix and Windows.
///
/// On Windows, `.sh` scripts MUST declare `# interpreter: ...` in metadata to avoid Git Bash vs
/// WSL ambiguity (fail-closed).
pub fn resolve_script_invocation(
    script_path: &Path,
    meta: &WorkflowMetadata,
    windows_mode: bool,
) -> Result<(String, Vec<String>), String> {
    let script_str = script_path.display().to_string();
    if let Some(ref interp) = meta.interpreter {
        let tokens: Vec<String> = interp.split_whitespace().map(str::to_owned).collect();
        if let Some((prog, rest)) = tokens.split_first() {
            let mut args = rest.to_vec();
            args.push(script_str);
            return Ok((prog.clone(), args));
        }
    }

    let ext = script_path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    if windows_mode {
        return match ext.as_str() {
            "sh" | "bash" => Err(format!(
                "cannot execute `{script_str}` on Windows without explicit `# interpreter:` metadata (e.g. `# interpreter: bash` or `# interpreter: pwsh`) to avoid Git Bash vs WSL ambiguity"
            )),
            "ps1" => Ok((
                "powershell".to_owned(),
                vec![
                    "-NoProfile".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-File".into(),
                    script_str,
                ],
            )),
            "cmd" | "bat" => Ok(("cmd".to_owned(), vec!["/D".into(), "/C".into(), script_str])),
            "py" => Ok(("python".to_owned(), vec![script_str])),
            "ts" => Ok(("bun".to_owned(), vec![script_str])),
            "js" | "mjs" => Ok(("node".to_owned(), vec![script_str])),
            "exe" => Ok((script_str, Vec::new())),
            _ => Err(format!(
                "unsupported workflow extension `.{ext}` on Windows without explicit `# interpreter:` metadata"
            )),
        };
    }

    // Unix: prefer direct execution if executable with shebang, else extension fallback.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(md) = fs::metadata(script_path)
            && md.permissions().mode() & 0o111 != 0
            && fs::read_to_string(script_path)
                .map(|s| s.starts_with("#!"))
                .unwrap_or(false)
        {
            return Ok((script_str, Vec::new()));
        }
    }

    match ext.as_str() {
        "sh" | "" => Ok(("sh".to_owned(), vec![script_str])),
        "bash" => Ok(("bash".to_owned(), vec![script_str])),
        "py" => Ok(("python3".to_owned(), vec![script_str])),
        "ts" => Ok(("bun".to_owned(), vec![script_str])),
        "js" | "mjs" => Ok(("node".to_owned(), vec![script_str])),
        _ => Ok((script_str, Vec::new())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comment_fenced_metadata_and_flags_inline_triggers() {
        let src = r#"#!/usr/bin/env bash
# --- anix-workflow ---
# name: goal-fix
# description: "Verify and fix loop"
# interpreter: bash
# on_interrupt: resume
# schedule: "0 2 * * *"
# inputs:
#   node: { type: string, default: "luthics-yii", required: true }
#   rounds: { type: number, default: 5 }
# ---
set -euo pipefail
echo hi
"#;
        let meta = parse_workflow_metadata(src);
        assert_eq!(meta.name.as_deref(), Some("goal-fix"));
        assert_eq!(meta.description.as_deref(), Some("Verify and fix loop"));
        assert_eq!(meta.interpreter.as_deref(), Some("bash"));
        assert_eq!(meta.on_interrupt, OnInterruptPolicy::Resume);
        assert_eq!(meta.inputs.len(), 2);
        assert_eq!(meta.inputs["node"].default.as_deref(), Some("luthics-yii"));
        assert!(meta.inputs["node"].required);
        assert_eq!(meta.inputs["rounds"].default.as_deref(), Some("5"));
        assert_eq!(meta.ignored_trigger_warnings.len(), 1);
    }

    #[test]
    fn windows_refuses_sh_without_explicit_interpreter() {
        let meta = WorkflowMetadata::default();
        let err = resolve_script_invocation(Path::new("flow.sh"), &meta, true)
            .expect_err("Windows .sh without interpreter must fail-closed");
        assert!(err.contains("interpreter"));

        let meta_explicit = WorkflowMetadata {
            interpreter: Some("bash".into()),
            ..Default::default()
        };
        let (prog, args) =
            resolve_script_invocation(Path::new("flow.sh"), &meta_explicit, true).unwrap();
        assert_eq!(prog, "bash");
        assert_eq!(args, vec!["flow.sh"]);
    }
}
