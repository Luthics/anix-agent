//! Durable session-level asynchronous user input questions (`request_user_input_async`).
//!
//! Allows any Anix session (human root session, delegated subagent, or Always-On Bot) to ask
//! the human a non-blocking question that persists across turns and daemon restarts:
//! - The tool returns immediately (`{ accepted: true, request_id }`) without blocking the turn
//!   or preventing idle hibernation.
//! - The WebUI pins a persistent `ask_user` card above the chat composer for the session.
//! - When the user eventually answers (seconds or days later), the answer is delivered back into
//!   the session asynchronously (steering if busy, cold-waking if idle).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use workbench_proto::{ensure_dir_0700, write_file_atomic_0600, xdg_data_root};

const MAX_ARCHIVED_QUESTIONS: usize = 64;
static SEQ_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncQuestionStatus {
    Pending,
    Answered,
    Cancelled,
    Expired,
}

impl AsyncQuestionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Answered => "answered",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsyncQuestionRecord {
    pub id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub choices: Vec<String>,
    pub status: AsyncQuestionStatus,
    pub created_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at_unix: Option<u64>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn gen_question_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let mixed = nanos
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ seq.wrapping_mul(0xbf58_476d_1ce4_e5b9)
        ^ pid.wrapping_mul(0x94d0_49bb_1331_11eb);
    format!("q_{mixed:016x}")
}

fn sanitize_session_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return Err(format!("invalid session id `{raw}`"));
    }
    Ok(trimmed.to_owned())
}

/// Filesystem-backed store for session-scoped persistent async user questions.
#[derive(Debug, Clone)]
pub struct AsyncQuestionStore {
    root: PathBuf,
}

impl AsyncQuestionStore {
    pub fn open_default() -> Self {
        Self::new(
            xdg_data_root()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("anix-agent")
                .join("async-questions"),
        )
    }

    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn session_file(&self, session_id: &str) -> Result<PathBuf, String> {
        let clean = sanitize_session_id(session_id)?;
        Ok(self.root.join(format!("{clean}.json")))
    }

    fn load_raw(&self, path: &Path) -> Vec<AsyncQuestionRecord> {
        let Ok(raw) = fs::read_to_string(path) else {
            return Vec::new();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn save_raw(&self, path: &Path, items: &[AsyncQuestionRecord]) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            ensure_dir_0700(parent)
                .map_err(|e| format!("failed creating async questions dir: {e}"))?;
        }
        let body = serde_json::to_string_pretty(items)
            .map_err(|e| format!("failed serializing async questions: {e}"))?;
        write_file_atomic_0600(path, body.as_bytes())
            .map_err(|e| format!("failed writing async questions: {e}"))?;
        Ok(())
    }

    /// List all questions for a session (newest first), expiring any timed-out pending items.
    pub fn list(&self, session_id: &str) -> Result<Vec<AsyncQuestionRecord>, String> {
        let path = self.session_file(session_id)?;
        let mut items = self.load_raw(&path);
        let now = now_unix_secs();
        let mut changed = false;
        for q in &mut items {
            if q.status == AsyncQuestionStatus::Pending
                && let Some(exp) = q.expires_at_unix
                && now >= exp
            {
                q.status = AsyncQuestionStatus::Expired;
                q.resolved_at_unix = Some(now);
                changed = true;
            }
        }
        if changed {
            let _ = self.save_raw(&path, &items);
        }
        items.sort_by(|a, b| {
            let pa = matches!(a.status, AsyncQuestionStatus::Pending);
            let pb = matches!(b.status, AsyncQuestionStatus::Pending);
            pb.cmp(&pa)
                .then_with(|| b.created_at_unix.cmp(&a.created_at_unix))
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(items)
    }

    /// Create and persist a new pending async question for a session.
    pub fn create(
        &self,
        session_id: &str,
        bot_id: Option<String>,
        title: String,
        prompt: String,
        choices: Vec<String>,
        timeout_secs: Option<u64>,
    ) -> Result<AsyncQuestionRecord, String> {
        let clean_sid = sanitize_session_id(session_id)?;
        let clean_title = title.trim().to_owned();
        if clean_title.is_empty() {
            return Err("question `title` is required".to_owned());
        }
        let clean_choices: Vec<String> = choices
            .into_iter()
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty())
            .take(12)
            .collect();
        let now = now_unix_secs();
        let expires_at_unix = timeout_secs
            .filter(|&s| s > 0)
            .map(|s| now.saturating_add(s));
        let rec = AsyncQuestionRecord {
            id: gen_question_id(),
            session_id: clean_sid.clone(),
            bot_id: bot_id.map(|b| b.trim().to_owned()).filter(|b| !b.is_empty()),
            title: clean_title,
            prompt: prompt.trim().to_owned(),
            choices: clean_choices,
            status: AsyncQuestionStatus::Pending,
            created_at_unix: now,
            expires_at_unix,
            answer: None,
            answered_by: None,
            resolved_at_unix: None,
        };
        let path = self.session_file(&clean_sid)?;
        let mut items = self.load_raw(&path);
        items.push(rec.clone());
        prune_archived(&mut items);
        self.save_raw(&path, &items)?;
        Ok(rec)
    }

    /// Resolve a pending async question (`answer` or `cancel`). Returns `Err` if missing or
    /// already resolved.
    pub fn resolve(
        &self,
        session_id: &str,
        question_id: &str,
        cancel: bool,
        answer: Option<String>,
        resolved_by: &str,
    ) -> Result<AsyncQuestionRecord, String> {
        let path = self.session_file(session_id)?;
        let mut items = self.load_raw(&path);
        let now = now_unix_secs();
        let Some(rec) = items.iter_mut().find(|q| q.id == question_id) else {
            return Err(format!("NOT_FOUND: question `{question_id}` not found"));
        };
        if rec.status != AsyncQuestionStatus::Pending {
            return Err(format!(
                "CONFLICT: question `{question_id}` already {}",
                rec.status.as_str()
            ));
        }
        if cancel {
            rec.status = AsyncQuestionStatus::Cancelled;
            rec.answer = answer.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        } else {
            let clean_ans = answer
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "BAD_REQUEST: non-empty `answer` is required".to_owned())?;
            rec.status = AsyncQuestionStatus::Answered;
            rec.answer = Some(clean_ans);
        }
        rec.answered_by = Some(resolved_by.trim().to_owned());
        rec.resolved_at_unix = Some(now);
        let out = rec.clone();
        prune_archived(&mut items);
        self.save_raw(&path, &items)?;
        Ok(out)
    }
}

fn prune_archived(items: &mut Vec<AsyncQuestionRecord>) {
    let mut pending = Vec::new();
    let mut done = Vec::new();
    for q in items.drain(..) {
        if q.status == AsyncQuestionStatus::Pending {
            pending.push(q);
        } else {
            done.push(q);
        }
    }
    done.sort_by_key(|a| std::cmp::Reverse(a.created_at_unix));
    done.truncate(MAX_ARCHIVED_QUESTIONS);
    items.extend(pending);
    items.extend(done);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn async_question_lifecycle_persists_resolves_and_prevents_double_reply() {
        let tmp = std::env::temp_dir().join(format!(
            "anix-async-q-test-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let store = AsyncQuestionStore::new(tmp.clone());

        let q = store
            .create(
                "s-demo1234",
                Some("materials-curator".into()),
                "Merge weekly notes?".into(),
                "Found 2 new transcripts.".into(),
                vec!["Merge now".into(), "Later".into()],
                Some(3600),
            )
            .expect("create");
        assert_eq!(q.status, AsyncQuestionStatus::Pending);
        assert_eq!(q.choices.len(), 2);

        let listed = store.list("s-demo1234").expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, q.id);

        let resolved = store
            .resolve(
                "s-demo1234",
                &q.id,
                false,
                Some("Merge now".into()),
                "human:webui",
            )
            .expect("resolve");
        assert_eq!(resolved.status, AsyncQuestionStatus::Answered);
        assert_eq!(resolved.answer.as_deref(), Some("Merge now"));

        let second = store.resolve(
            "s-demo1234",
            &q.id,
            false,
            Some("Again".into()),
            "human:webui",
        );
        assert!(second.unwrap_err().starts_with("CONFLICT:"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
