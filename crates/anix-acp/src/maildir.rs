//! Minimal POSIX Maildir reader/writer speaking `anix_proto::maildir::MaildirEnvelope`.
//!
//! Guarantees atomic delivery (`tmp/` -> `new/`) and atomic claim (`new/` -> `cur/`) so
//! `anix-acp bridge` interoperates seamlessly with `anix send --wait`, `--notify`, and `anix-agent`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anix_proto::maildir::MaildirEnvelope;

/// Ensure `<dir>/{tmp,new,cur,done}` exist (`0700` on Unix).
pub fn ensure_maildir(dir: &Path) -> io::Result<()> {
    workbench_proto::ensure_maildir(dir)
}

/// Atomically deliver an [`MaildirEnvelope`] into `<dir>/new/` via `tmp/` rename.
pub fn deliver(dir: &Path, env: &MaildirEnvelope) -> io::Result<PathBuf> {
    let filename = workbench_proto::deliver_maildir_bytes(dir, "anix", env.format().as_bytes())?;
    Ok(dir.join("new").join(filename))
}

/// Fast non-consuming check for whether at least one pending message exists in `<dir>/new/`.
pub fn has_new(dir: &Path) -> bool {
    let new_dir = dir.join("new");
    let Ok(entries) = fs::read_dir(&new_dir) else {
        return false;
    };
    entries.filter_map(|e| e.ok()).any(|de| {
        let p = de.path();
        p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.starts_with('.'))
    })
}

fn is_config_control(env: &MaildirEnvelope) -> bool {
    env.headers
        .control
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("set_config"))
}

fn is_steer_queued_control(env: &MaildirEnvelope) -> bool {
    env.headers
        .control
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("steer_queued"))
}

fn is_cancel_task_control(env: &MaildirEnvelope) -> bool {
    env.headers
        .control
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("cancel_task"))
}

/// Parsed payload of an `Anix-Control: cancel_task` Maildir envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelTaskControl {
    /// `"tool_call"` or `"terminal"`.
    pub kind: String,
    pub id: String,
}

/// Parse a `cancel_task` envelope body (`{"kind":"tool_call"|"terminal","id":"..."}`).
pub fn parse_cancel_task_control(body: &str) -> Option<CancelTaskControl> {
    let val: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    let id = val
        .get("id")
        .or_else(|| val.get("task_id"))
        .and_then(serde_json::Value::as_str)?
        .trim();
    if id.is_empty() {
        return None;
    }
    let kind = val
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("tool_call")
        .trim()
        .to_ascii_lowercase();
    Some(CancelTaskControl {
        kind,
        id: id.to_owned(),
    })
}

/// Non-consuming check for pending `Anix-Control: cancel_task` envelopes in `<dir>/new/`.
pub fn has_cancel_task_signal(dir: &Path) -> bool {
    let new_dir = dir.join("new");
    let Ok(entries) = fs::read_dir(&new_dir) else {
        return false;
    };
    for de in entries.filter_map(|e| e.ok()) {
        let p = de.path();
        if !p.is_file()
            || !p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.starts_with('.'))
        {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("msg");
        let env = MaildirEnvelope::parse(&raw, fname);
        if is_cancel_task_control(&env) {
            return true;
        }
    }
    false
}

/// Claim only `Anix-Control: cancel_task` envelopes from `<dir>/new/` into `<dir>/cur/`,
/// leaving normal prompts, `set_config`, and `steer_queued` signals untouched.
pub fn drain_cancel_task_controls(dir: &Path) -> io::Result<Vec<CancelTaskControl>> {
    let new_dir = dir.join("new");
    let cur_dir = dir.join("cur");
    if !new_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&new_dir)?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    entries.sort();

    let mut out = Vec::new();
    for src in entries {
        let Some(fname) = src.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let Ok(raw) = fs::read_to_string(&src) else {
            continue;
        };
        let parsed = MaildirEnvelope::parse(&raw, &fname);
        if !is_cancel_task_control(&parsed) {
            continue;
        }
        let dst = cur_dir.join(&fname);
        if fs::rename(&src, &dst).is_err() {
            continue;
        }
        if let Some(ctrl) = parse_cancel_task_control(&parsed.body) {
            out.push(ctrl);
        }
    }
    Ok(out)
}

fn is_explicit_steer_delivery(env: &MaildirEnvelope) -> bool {
    env.headers
        .extra
        .get("delivery")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("steer"))
}

/// Non-consuming check for whether `<dir>/new/` requests immediate mid-turn native steering.
///
/// Normal queued prompts (no `Anix-X-Delivery: steer` and no `Anix-Control: steer_queued`)
/// return `false` so they wait peacefully for the current turn to complete without disturbing
/// in-flight work.
pub fn has_immediate_steer_signal(dir: &Path) -> bool {
    let new_dir = dir.join("new");
    let Ok(entries) = fs::read_dir(&new_dir) else {
        return false;
    };
    for de in entries.filter_map(|e| e.ok()) {
        let p = de.path();
        if !p.is_file()
            || !p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.starts_with('.'))
        {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("msg");
        let env = MaildirEnvelope::parse(&raw, fname);
        if is_steer_queued_control(&env)
            || (!is_config_control(&env)
                && !is_cancel_task_control(&env)
                && is_explicit_steer_delivery(&env))
        {
            return true;
        }
    }
    false
}

/// Claim pending non-config prompts requested for immediate steering (and consume any
/// `Anix-Control: steer_queued` signals) from `<dir>/new/` into `<dir>/cur/` in FIFO order.
///
/// - An empty `Anix-Control: steer_queued` claims all pending non-config prompts.
/// - Targeted `Anix-Control: steer_queued` IDs and direct `Anix-X-Delivery: steer` envelopes
///   are claimed without sweeping up unrelated sibling `Anix-X-Delivery: queue` prompts.
/// - Pure `set_config` envelopes always remain untouched in `<dir>/new/`.
pub fn drain_immediate_steers(dir: &Path) -> io::Result<Vec<MaildirEnvelope>> {
    let new_dir = dir.join("new");
    let cur_dir = dir.join("cur");
    if !new_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&new_dir)?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    entries.sort();

    let mut parsed_entries: Vec<(PathBuf, String, MaildirEnvelope)> =
        Vec::with_capacity(entries.len());
    let mut target_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut wildcard_steer = false;

    for src in entries {
        let Some(fname) = src.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let Ok(raw) = fs::read_to_string(&src) else {
            continue;
        };
        let parsed = MaildirEnvelope::parse(&raw, &fname);
        if is_config_control(&parsed) || is_cancel_task_control(&parsed) {
            continue;
        }
        if is_steer_queued_control(&parsed) {
            let ids: Vec<String> = parsed
                .body
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if ids.is_empty() {
                wildcard_steer = true;
            } else {
                target_ids.extend(ids);
            }
        }
        parsed_entries.push((src, fname, parsed));
    }

    let mut out = Vec::new();
    for (src, fname, parsed) in parsed_entries {
        let is_ctrl = is_steer_queued_control(&parsed);
        let should_claim = if is_ctrl || wildcard_steer || is_explicit_steer_delivery(&parsed) {
            true
        } else if !target_ids.is_empty() {
            parsed
                .headers
                .message_id
                .as_deref()
                .is_some_and(|id| target_ids.contains(id.trim()))
        } else {
            false
        };
        if !should_claim {
            continue;
        }
        let dst = cur_dir.join(&fname);
        if fs::rename(&src, &dst).is_err() {
            continue;
        }
        if !is_ctrl {
            out.push(parsed);
        }
    }
    Ok(out)
}

/// Claim and parse all currently pending files in `<dir>/new/` (sorted lexicographically),
/// moving each file atomically into `<dir>/cur/`.
pub fn drain_new(dir: &Path) -> io::Result<Vec<MaildirEnvelope>> {
    let new_dir = dir.join("new");
    let cur_dir = dir.join("cur");
    if !new_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&new_dir)?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    entries.sort();

    let mut out = Vec::with_capacity(entries.len());
    for src in entries {
        let Some(fname) = src.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let dst = cur_dir.join(&fname);
        // Atomic claim; ignore race if another reader already moved it.
        if fs::rename(&src, &dst).is_err() {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&dst) {
            out.push(MaildirEnvelope::parse(&raw, &fname));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anix_proto::maildir::MaildirHeaders;
    use uuid::Uuid;

    #[test]
    fn has_new_detects_only_non_hidden_pending_envelopes() {
        let dir = std::env::temp_dir().join(format!("anix-maildir-{}", Uuid::new_v4().simple()));
        ensure_maildir(&dir).unwrap();
        assert!(!has_new(&dir));

        // Hidden temp files must be ignored.
        fs::write(dir.join("new").join(".hidden"), b"tmp").unwrap();
        assert!(!has_new(&dir));

        let env = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("user".into()),
                ..Default::default()
            },
            body: "steer now".into(),
        };
        deliver(&dir, &env).unwrap();
        assert!(has_new(&dir));

        let drained = drain_new(&dir).unwrap();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].body.trim(), "steer now");
        assert!(!has_new(&dir));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn immediate_steer_ignores_queued_and_config_envelopes_until_explicit_steer() {
        let dir =
            std::env::temp_dir().join(format!("anix-maildir-cfg-{}", Uuid::new_v4().simple()));
        ensure_maildir(&dir).unwrap();

        let cfg = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("anix-agent".into()),
                control: Some("set_config".into()),
                ..Default::default()
            },
            body: r#"{"model":"gemini-3"}"#.into(),
        };
        deliver(&dir, &cfg).unwrap();
        assert!(has_new(&dir));
        assert!(!has_immediate_steer_signal(&dir));

        // Normal queued prompt must NOT trigger immediate steering.
        let queued = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("user".into()),
                extra: [("delivery".into(), "queue".into())].into_iter().collect(),
                ..Default::default()
            },
            body: "wait for next turn".into(),
        };
        deliver(&dir, &queued).unwrap();
        assert!(!has_immediate_steer_signal(&dir));

        // Promoting via `Anix-Control: steer_queued` triggers drain and leaves `set_config` intact.
        let promote = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("anix-agent".into()),
                control: Some("steer_queued".into()),
                ..Default::default()
            },
            body: String::new(),
        };
        deliver(&dir, &promote).unwrap();
        assert!(has_immediate_steer_signal(&dir));

        let drained = drain_immediate_steers(&dir).unwrap();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].body.trim(), "wait for next turn");
        assert!(!has_immediate_steer_signal(&dir));
        // `set_config` envelope must still be waiting in `new/` for the next cycle boundary.
        let remaining = drain_new(&dir).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].headers.control.as_deref(), Some("set_config"));

        // Direct `Anix-X-Delivery: steer` prompt also triggers immediate steering.
        let direct = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("user".into()),
                extra: [("delivery".into(), "steer".into())].into_iter().collect(),
                ..Default::default()
            },
            body: "steer right now".into(),
        };
        deliver(&dir, &direct).unwrap();
        assert!(has_immediate_steer_signal(&dir));
        let drained2 = drain_immediate_steers(&dir).unwrap();
        assert_eq!(drained2.len(), 1);
        assert_eq!(drained2[0].body.trim(), "steer right now");

        // Targeted `steer_queued` with a specific `message_id` claims ONLY that prompt and leaves siblings queued.
        let q1 = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("ui_q1".into()),
                extra: [("delivery".into(), "queue".into())].into_iter().collect(),
                ..Default::default()
            },
            body: "first queued".into(),
        };
        let q2 = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("ui_q2".into()),
                extra: [("delivery".into(), "queue".into())].into_iter().collect(),
                ..Default::default()
            },
            body: "second queued".into(),
        };
        let target_ctl = MaildirEnvelope {
            headers: MaildirHeaders {
                control: Some("steer_queued".into()),
                ..Default::default()
            },
            body: "ui_q2".into(),
        };
        deliver(&dir, &q1).unwrap();
        deliver(&dir, &q2).unwrap();
        deliver(&dir, &target_ctl).unwrap();

        assert!(has_immediate_steer_signal(&dir));
        let targeted = drain_immediate_steers(&dir).unwrap();
        assert_eq!(targeted.len(), 1);
        assert_eq!(targeted[0].headers.message_id.as_deref(), Some("ui_q2"));
        assert!(!has_immediate_steer_signal(&dir));
        // Sibling `ui_q1` must still be waiting safely in `new/`.
        let remaining = drain_new(&dir).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].headers.message_id.as_deref(), Some("ui_q1"));

        // Direct `Anix-X-Delivery: steer` (e.g. subagent wakeup) claims ONLY itself and preserves
        // any sibling `Anix-X-Delivery: queue` human prompt waiting in `new/`.
        let queued_human = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("ui_q_human".into()),
                from: Some("user".into()),
                extra: [("delivery".into(), "queue".into())].into_iter().collect(),
                ..Default::default()
            },
            body: "do this after current turn".into(),
        };
        let subagent_steer = MaildirEnvelope {
            headers: MaildirHeaders {
                message_id: Some("sub_done_1".into()),
                from: Some("anix-origin:subagent|event=completed|sid=s-child".into()),
                extra: [("delivery".into(), "steer".into())].into_iter().collect(),
                ..Default::default()
            },
            body: "[Subagent Turn Completed]".into(),
        };
        deliver(&dir, &queued_human).unwrap();
        deliver(&dir, &subagent_steer).unwrap();
        assert!(has_immediate_steer_signal(&dir));
        let steer_only = drain_immediate_steers(&dir).unwrap();
        assert_eq!(steer_only.len(), 1);
        assert_eq!(
            steer_only[0].headers.message_id.as_deref(),
            Some("sub_done_1")
        );
        assert!(!has_immediate_steer_signal(&dir));
        let kept_human = drain_new(&dir).unwrap();
        assert_eq!(kept_human.len(), 1);
        assert_eq!(
            kept_human[0].headers.message_id.as_deref(),
            Some("ui_q_human")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_task_control_drains_without_touching_queued_prompts() {
        let dir =
            std::env::temp_dir().join(format!("anix-maildir-cancel-{}", Uuid::new_v4().simple()));
        ensure_maildir(&dir).unwrap();

        let queued = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("user".into()),
                message_id: Some("msg_1".into()),
                ..Default::default()
            },
            body: "keep waiting".into(),
        };
        let cancel_ctrl = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("anix-agent".into()),
                control: Some("cancel_task".into()),
                ..Default::default()
            },
            body: r#"{"kind":"terminal","id":"term_42"}"#.into(),
        };
        deliver(&dir, &queued).unwrap();
        deliver(&dir, &cancel_ctrl).unwrap();

        assert!(!has_immediate_steer_signal(&dir));
        assert!(has_cancel_task_signal(&dir));
        let drained = drain_cancel_task_controls(&dir).unwrap();
        assert_eq!(
            drained,
            vec![CancelTaskControl {
                kind: "terminal".into(),
                id: "term_42".into(),
            }]
        );
        assert!(!has_cancel_task_signal(&dir));

        let remaining = drain_new(&dir).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].body.trim(), "keep waiting");
        let _ = fs::remove_dir_all(&dir);
    }
}
