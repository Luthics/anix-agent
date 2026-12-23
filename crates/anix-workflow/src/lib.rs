//! POSIX-native best-effort durable workflow engine (`anix-agent wf`).
//!
//! Design contract:
//! - **Best-effort durable, at-least-once**: workflows are ordinary executable scripts
//!   (`sh`/`bash`/`python3`/`bun`/etc.) wrapped in a `0600` append-only step journal
//!   (`steps.jsonl`) with `flock` + `fsync`.
//! - **Replay & Drift Safety**: steps are keyed by `(step_key, per_key_ordinal)` so loops
//!   advance deterministically and distinct parallel `& wait` branches never collide; on
//!   `argv_hash` mismatch, replay fails fast (`drift_detected`) unless explicitly resumed
//!   with `--from-drift`.
//! - **Process-Tree Suspend**: `wf ask` never relies on brittle shell exit codes to pause a
//!   script; the runner observes `control/suspend.json` and terminates the script process tree
//!   (Unix `killpg` / Windows Job Object `KILL_ON_JOB_CLOSE`), keeping the journal as the
//!   single source of truth.
//! - **No Implicit Project Triggers**: scripts in `./.anix/workflows/` are manual-run only.

pub mod ask;
pub mod cli;
pub mod config;
pub mod proc_tree;
pub mod runner;
pub mod spec;
pub mod step;
pub mod store;
pub mod wait;

use sha2::{Digest, Sha256};

/// Current fail-closed journal schema version (line 1 header in `steps.jsonl`).
pub const JOURNAL_VERSION: u32 = 1;

/// Reserved Layer 3 environment variable namespace (stripped by Layer 1 `anix-core` when
/// spawning child shells, and guarded against nested `wf step`/`wf ask` calls).
pub const ENV_WF_RUN_ID: &str = "ANIX_WF_RUN_ID";
pub const ENV_WF_NAME: &str = "ANIX_WF_NAME";
pub const ENV_WF_ATTEMPT_ID: &str = "ANIX_WF_ATTEMPT_ID";
pub const ENV_WF_STEP_KEY: &str = "ANIX_WF_STEP_KEY";
pub const ENV_WF_DIR: &str = "ANIX_WF_DIR";
pub const ENV_WF_INPUT_FILE: &str = "ANIX_WF_INPUT_FILE";
pub const ENV_WF_HOME: &str = "ANIX_WF_HOME";
pub const ENV_WF_DEPTH: &str = "ANIX_WF_DEPTH";
pub const ENV_WF_FROM_DRIFT: &str = "ANIX_WF_FROM_DRIFT";
pub const ENV_WF_TRIGGER_KIND: &str = "ANIX_WF_TRIGGER_KIND";
pub const ENV_WF_RUNNER_ACTIVE: &str = "ANIX_WF_RUNNER_ACTIVE";
pub const ENV_WF_MAX_POLICY: &str = "ANIX_WF_MAX_POLICY";

/// Maximum nested workflow invocation depth before failing closed.
pub const MAX_WF_DEPTH: u32 = 4;

/// Maximum inline cached stdout size in `steps.jsonl` before spilling to `artifacts/`.
pub const MAX_INLINE_STDOUT_BYTES: usize = 1024 * 1024;

/// Maximum allowed length for a user-provided step key.
pub const MAX_STEP_KEY_LEN: usize = 64;

/// Validate a user-supplied step key: `[A-Za-z0-9._-]`, 1..=64 chars, never containing `#`.
pub fn validate_step_key(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("step key must not be empty".to_owned());
    }
    if trimmed.len() > MAX_STEP_KEY_LEN {
        return Err(format!(
            "step key `{trimmed}` exceeds maximum length of {MAX_STEP_KEY_LEN} characters"
        ));
    }
    if trimmed == "." || trimmed == ".." {
        return Err(format!("step key `{trimmed}` must not be `.` or `..`"));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "invalid step key `{trimmed}`: only `[A-Za-z0-9._-]` are allowed (no `#` or whitespace)"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Compute lowercase hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Remove unsafe bidi overrides and non-whitespace control characters from prompt text before
/// persisting or forwarding to HITL / UI channels.
pub fn sanitize_display_text(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            let is_bidi = matches!(
                c,
                '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{061C}'
            );
            let is_bad_ctrl = c.is_control() && !matches!(c, '\n' | '\t');
            !is_bidi && !is_bad_ctrl
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_key_validation_rejects_hash_spaces_traversal_and_long_names() {
        assert_eq!(validate_step_key("verify").unwrap(), "verify");
        assert_eq!(
            validate_step_key("build_linux-1.2").unwrap(),
            "build_linux-1.2"
        );
        assert!(validate_step_key("").is_err());
        assert!(validate_step_key("x#1").is_err());
        assert!(validate_step_key("has space").is_err());
        assert!(validate_step_key("../escape").is_err());
        assert!(validate_step_key("..").is_err());
        assert!(validate_step_key(&"a".repeat(65)).is_err());
    }

    #[test]
    fn sanitize_display_text_strips_bidi_and_control_chars_keeping_newlines() {
        let dirty = "Ship \u{202E}evil\u{0007}\nnext\tline";
        assert_eq!(sanitize_display_text(dirty), "Ship evil\nnext\tline");
    }
}
