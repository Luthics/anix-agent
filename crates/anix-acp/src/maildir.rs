//! Minimal POSIX Maildir reader/writer speaking `anix_proto::maildir::MaildirEnvelope`.
//!
//! Guarantees atomic delivery (`tmp/` -> `new/`) and atomic claim (`new/` -> `cur/`) so
//! `anix-acp bridge` interoperates seamlessly with `anix send --wait`, `--notify`, and `anix-agent`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anix_proto::maildir::MaildirEnvelope;
use uuid::Uuid;

/// Ensure `<dir>/{tmp,new,cur}` exist.
pub fn ensure_maildir(dir: &Path) -> io::Result<()> {
    for sub in ["tmp", "new", "cur"] {
        fs::create_dir_all(dir.join(sub))?;
    }
    Ok(())
}

/// Atomically deliver an [`MaildirEnvelope`] into `<dir>/new/` via `tmp/` rename.
pub fn deliver(dir: &Path, env: &MaildirEnvelope) -> io::Result<PathBuf> {
    ensure_maildir(dir)?;
    let filename = format!("{}.anix", Uuid::new_v4().simple());
    let tmp_path = dir.join("tmp").join(&filename);
    let new_path = dir.join("new").join(&filename);
    fs::write(&tmp_path, env.format().as_bytes())?;
    fs::rename(&tmp_path, &new_path)?;
    Ok(new_path)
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
}
