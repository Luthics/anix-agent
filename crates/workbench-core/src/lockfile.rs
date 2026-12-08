//! Cross-process single-owner lock guarding a session's worker tree.
//!
//! Exactly one process may own (spawn) the `anix`/`anix-acp` workers of a given session at a
//! time. Additional frontends must *attach* to that owner instead of spawning duplicates, which
//! would otherwise steal Maildir messages, corrupt the shared WAL, and trip upstream ACP
//! single-prompt locks.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Locks already held by *this* process, keyed by session root, so that spawning several workers
/// inside one session (`main`, `w1`, ...) does not fight itself.
fn held() -> &'static Mutex<HashMap<PathBuf, Arc<SessionLock>>> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, Arc<SessionLock>>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Held for the lifetime of a worker: dropping (or process death) releases the OS lock.
#[derive(Debug)]
pub struct SessionLock {
    _file: File,
    path: PathBuf,
}

impl SessionLock {
    /// Lock file path for a session root (the directory containing `inbox/` and `main.wal.jsonl`).
    pub fn path_for(session_root: &Path) -> PathBuf {
        session_root.join("owner.lock")
    }

    /// Try to become the owning host for `session_root` (`role` is recorded for diagnostics).
    ///
    /// Returns [`io::ErrorKind::WouldBlock`] with a human-readable owner description when another
    /// process already holds the lock.
    pub fn acquire(session_root: &Path, role: &str) -> io::Result<Arc<Self>> {
        std::fs::create_dir_all(session_root)?;
        let path = Self::path_for(session_root);
        if let Ok(map) = held().lock()
            && let Some(existing) = map.get(&path)
        {
            return Ok(Arc::clone(existing));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        if !try_lock_exclusive(&file)? {
            let owner = read_owner(&path).unwrap_or_else(|| "another process".to_owned());
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "session `{}` is already owned by {owner}; attach to that host instead of \
                     starting a second worker",
                    session_root.display()
                ),
            ));
        }

        let mut f = &file;
        f.set_len(0)?;
        f.seek(SeekFrom::Start(0))?;
        writeln!(
            f,
            "pid={} role={role} host={}",
            std::process::id(),
            std::env::consts::OS
        )?;
        f.flush()?;

        let lock = Arc::new(Self { _file: file, path });
        if let Ok(mut map) = held().lock() {
            map.insert(lock.path.clone(), Arc::clone(&lock));
        }
        Ok(lock)
    }

    /// Recorded owner description (`pid=… role=…`).
    pub fn owner(&self) -> Option<String> {
        read_owner(&self.path)
    }
}

/// Cross-process single-host lock guarding a host socket pair (`host.sock` + `host.web.sock`)
/// so concurrent auto-daemon spawns never unlink a live daemon's socket.
#[derive(Debug)]
pub struct HostLock {
    _file: File,
    path: PathBuf,
}

impl HostLock {
    /// Acquire an exclusive non-blocking OS lock at `lock_path`.
    ///
    /// Returns [`io::ErrorKind::WouldBlock`] when another live host already holds `lock_path`.
    pub fn acquire(lock_path: &Path, role: &str) -> io::Result<Self> {
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;

        if !try_lock_exclusive(&file)? {
            let owner = read_owner(lock_path).unwrap_or_else(|| "another host".to_owned());
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("host socket is already owned by {owner}"),
            ));
        }

        let mut f = &file;
        f.set_len(0)?;
        f.seek(SeekFrom::Start(0))?;
        writeln!(
            f,
            "pid={} role={role} host={}",
            std::process::id(),
            std::env::consts::OS
        )?;
        f.flush()?;

        Ok(Self {
            _file: file,
            path: lock_path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn read_owner(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut buf = String::new();
    f.read_to_string(&mut buf).ok()?;
    let trimmed = buf.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Ok(false),
        _ => Err(err),
    }
}

#[cfg(windows)]
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: `file` is an open Win32 file handle and `overlapped` is zero-initialized.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Ok(false);
    }
    Err(err)
}

#[cfg(not(any(unix, windows)))]
fn try_lock_exclusive(_file: &File) -> io::Result<bool> {
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_lock_enforces_mutual_exclusion_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "anix-lock-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join("host.lock");

        let lock1 = HostLock::acquire(&lock_path, "host").expect("first lock succeeds");
        let err = HostLock::acquire(&lock_path, "host").expect_err("second lock must fail");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);

        drop(lock1);
        let _lock2 = HostLock::acquire(&lock_path, "host").expect("re-acquire after drop");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
