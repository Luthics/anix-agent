//! Atomic POSIX Maildir primitives compatible with `anix-core` RFC §4.3.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use hive_router::{MaildirEnvelope, MaildirHeaders};
use uuid::Uuid;

/// Ensure `<dir>` and `{tmp,new,cur,done}` exist (mode `0700` on Unix).
pub fn ensure_maildir(dir: &Path) -> io::Result<()> {
    workbench_proto::ensure_maildir(dir)
}

/// Atomically deliver an envelope into `<dir>/new/` (`tmp` -> `sync_data` -> `rename`).
pub fn deliver_maildir(dir: &Path, envelope: &MaildirEnvelope) -> io::Result<String> {
    workbench_proto::deliver_maildir_bytes(dir, "msg", envelope.format().as_bytes())
}

/// Claimed inbound Maildir message moved atomically from `new/` to `cur/`.
#[derive(Debug, Clone)]
pub struct ClaimedMessage {
    pub filename: String,
    pub envelope: MaildirEnvelope,
}

/// Claim all currently queued messages in `<dir>/new/` in deterministic sorted order.
pub fn claim_new(dir: &Path) -> io::Result<Vec<ClaimedMessage>> {
    let new_dir = dir.join("new");
    if !new_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut names: Vec<String> = fs::read_dir(&new_dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            if path.is_file() {
                e.file_name()
                    .into_string()
                    .ok()
                    .filter(|name| !name.starts_with('.'))
            } else {
                None
            }
        })
        .collect();
    names.sort();

    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let src = new_dir.join(&name);
        let dst = dir.join("cur").join(&name);
        if fs::rename(&src, &dst).is_err() {
            continue;
        }
        let raw = match fs::read_to_string(&dst) {
            Ok(s) => s,
            Err(_) => {
                let _ = fs::rename(&dst, dir.join("done").join(&name));
                continue;
            }
        };
        let envelope = MaildirEnvelope::parse(&raw, &name);
        out.push(ClaimedMessage {
            filename: name,
            envelope,
        });
    }
    Ok(out)
}

/// Move a claimed message from `cur/` to `done/`.
pub fn archive_done(dir: &Path, filename: &str) {
    let src = dir.join("cur").join(filename);
    let dst = dir.join("done").join(filename);
    let _ = fs::rename(src, dst);
}

/// Deliver a correlated reply to a caller's `Anix-Reply-To` Maildir (no-op if directory disappeared).
pub fn deliver_reply(
    reply_to_dir: &Path,
    in_reply_to: &str,
    from: &str,
    exit_code: i32,
    body: &str,
) -> io::Result<bool> {
    if !reply_to_dir.is_dir() {
        return Ok(false);
    }
    let env = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some(format!("reply_{}", Uuid::new_v4().simple())),
            reply_to: None,
            in_reply_to: Some(in_reply_to.to_owned()),
            from: Some(from.to_owned()),
            control: None,
            exit_code: Some(exit_code),
            media: Vec::new(),
            extra: Default::default(),
        },
        body: body.to_owned(),
    };
    deliver_maildir(reply_to_dir, &env)?;
    Ok(true)
}

/// Create a private temporary Maildir for synchronous `--wait` replies.
pub fn create_temp_reply_maildir() -> io::Result<PathBuf> {
    let base = std::env::temp_dir().join("anix-hive-replies");
    workbench_proto::ensure_dir_0700(&base)?;
    let dir = base.join(format!("reply-{}", Uuid::new_v4().simple()));
    ensure_maildir(&dir)?;
    Ok(dir)
}

/// Event-driven directory watcher (`kqueue` on macOS/BSD, `inotify` on Linux, sleep fallback on Windows)
/// that eliminates busy `thread::sleep` polling on Maildir `new/` queues.
#[derive(Debug)]
pub struct MultiDirWatcher {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    kq: std::os::unix::io::RawFd,
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    dir_fds: Vec<std::os::unix::io::RawFd>,
    #[cfg(target_os = "linux")]
    inotify_fd: std::os::unix::io::RawFd,
    #[cfg(unix)]
    wake_rd: std::os::unix::io::RawFd,
    #[cfg(unix)]
    wake_wr: std::os::unix::io::RawFd,
}

#[cfg(unix)]
fn make_wake_pipe() -> io::Result<(std::os::unix::io::RawFd, std::os::unix::io::RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: Standard POSIX `pipe(2)` writing 2 descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &fd in &fds {
        // SAFETY: Setting CLOEXEC and NONBLOCK on freshly created pipe FDs.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
            let fl = libc::fcntl(fd, libc::F_GETFL);
            if fl >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
    }
    Ok((fds[0], fds[1]))
}

impl MultiDirWatcher {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    pub fn watch(dirs: &[&Path]) -> io::Result<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        // SAFETY: `kqueue(2)` creates a new kernel event queue FD.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            let flags = libc::fcntl(kq, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(kq, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
        let (wake_rd, wake_wr) = match make_wake_pipe() {
            Ok(pair) => pair,
            Err(e) => {
                unsafe { libc::close(kq) };
                return Err(e);
            }
        };

        let mut dir_fds = Vec::with_capacity(dirs.len());
        let mut changes = Vec::with_capacity(dirs.len() + 1);

        changes.push(libc::kevent {
            ident: wake_rd as usize,
            filter: libc::EVFILT_READ,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        });

        for dir in dirs {
            let c_path = CString::new(dir.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
            // SAFETY: Opening existing directory read-only with O_EVTONLY/O_RDONLY.
            #[cfg(target_os = "macos")]
            let open_flags = libc::O_EVTONLY | libc::O_CLOEXEC;
            #[cfg(not(target_os = "macos"))]
            let open_flags = libc::O_RDONLY | libc::O_CLOEXEC;
            let fd = unsafe { libc::open(c_path.as_ptr(), open_flags) };
            if fd < 0 {
                continue;
            }
            dir_fds.push(fd);
            changes.push(libc::kevent {
                ident: fd as usize,
                filter: libc::EVFILT_VNODE,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: libc::NOTE_WRITE | libc::NOTE_RENAME | libc::NOTE_EXTEND,
                data: 0,
                udata: std::ptr::null_mut(),
            });
        }

        // SAFETY: Registering event list with valid kqueue descriptor.
        let rc = unsafe {
            libc::kevent(
                kq,
                changes.as_ptr(),
                changes.len() as libc::c_int,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                for fd in dir_fds {
                    libc::close(fd);
                }
                libc::close(wake_rd);
                libc::close(wake_wr);
                libc::close(kq);
            }
            return Err(err);
        }

        Ok(Self {
            kq,
            dir_fds,
            wake_rd,
            wake_wr,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn watch(dirs: &[&Path]) -> io::Result<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        // SAFETY: Standard Linux `inotify_init1`.
        let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if inotify_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let (wake_rd, wake_wr) = match make_wake_pipe() {
            Ok(pair) => pair,
            Err(e) => {
                unsafe { libc::close(inotify_fd) };
                return Err(e);
            }
        };
        for dir in dirs {
            if let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) {
                // SAFETY: Valid C string path and inotify descriptor.
                unsafe {
                    let _ = libc::inotify_add_watch(
                        inotify_fd,
                        c_path.as_ptr(),
                        libc::IN_CREATE | libc::IN_MOVED_TO,
                    );
                }
            }
        }
        Ok(Self {
            inotify_fd,
            wake_rd,
            wake_wr,
        })
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "linux"
    )))]
    pub fn watch(_dirs: &[&Path]) -> io::Result<Self> {
        Ok(Self {})
    }

    /// Return a clonable cross-thread trigger that immediately wakes [`Self::wait`].
    #[cfg(unix)]
    pub fn wake_fd(&self) -> std::os::unix::io::RawFd {
        self.wake_wr
    }

    /// Wait until any watched directory changes, the wake pipe fires, or `timeout` elapses.
    pub fn wait(&self, timeout: std::time::Duration) {
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd"
        ))]
        {
            let ts = libc::timespec {
                tv_sec: timeout.as_secs() as libc::time_t,
                tv_nsec: timeout.subsec_nanos() as libc::c_long,
            };
            let mut events: [libc::kevent; 8] = unsafe { std::mem::zeroed() };
            // SAFETY: Valid kqueue descriptor and stack event array.
            let n = unsafe {
                libc::kevent(
                    self.kq,
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    &ts,
                )
            };
            if n > 0 {
                let mut drain = [0u8; 64];
                loop {
                    // SAFETY: Non-blocking drain of wake pipe.
                    let r =
                        unsafe { libc::read(self.wake_rd, drain.as_mut_ptr().cast(), drain.len()) };
                    if r <= 0 {
                        break;
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            let mut pfds = [
                libc::pollfd {
                    fd: self.inotify_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake_rd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
            // SAFETY: Valid pollfd array.
            let n = unsafe { libc::poll(pfds.as_mut_ptr(), 2, ms) };
            if n > 0 {
                let mut buf = [0u8; 512];
                loop {
                    let r =
                        unsafe { libc::read(self.inotify_fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if r <= 0 {
                        break;
                    }
                }
                loop {
                    let r = unsafe { libc::read(self.wake_rd, buf.as_mut_ptr().cast(), buf.len()) };
                    if r <= 0 {
                        break;
                    }
                }
            }
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "linux"
        )))]
        {
            std::thread::sleep(timeout);
        }
    }
}

impl Drop for MultiDirWatcher {
    fn drop(&mut self) {
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd"
        ))]
        unsafe {
            for &fd in &self.dir_fds {
                libc::close(fd);
            }
            libc::close(self.kq);
        }
        #[cfg(target_os = "linux")]
        unsafe {
            libc::close(self.inotify_fd);
        }
        #[cfg(unix)]
        unsafe {
            libc::close(self.wake_rd);
            libc::close(self.wake_wr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deliver_claim_fifo_and_archive_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ax-hive-md-{}", Uuid::new_v4().simple()));
        let env1 = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("node-a".into()),
                message_id: Some("m-1".into()),
                ..Default::default()
            },
            body: "first payload".into(),
        };
        let env2 = MaildirEnvelope {
            headers: MaildirHeaders {
                from: Some("node-b".into()),
                message_id: Some("m-2".into()),
                ..Default::default()
            },
            body: "second payload".into(),
        };

        let f1 = deliver_maildir(&dir, &env1).expect("deliver 1");
        let f2 = deliver_maildir(&dir, &env2).expect("deliver 2");
        // Hidden files must be ignored by claim_new.
        fs::write(dir.join("new").join(".hidden"), b"ignore").unwrap();
        // Corrupt non-UTF8 file must be quarantined to done/ rather than stalling the inbox.
        fs::write(dir.join("new").join("zzz-corrupt.msg"), [0xFF, 0xFE, 0x00]).unwrap();

        let claimed = claim_new(&dir).expect("claim_new");
        assert_eq!(claimed.len(), 2);
        assert_eq!(claimed[0].filename, f1);
        assert_eq!(claimed[0].envelope.body, "first payload");
        assert_eq!(claimed[1].filename, f2);
        assert_eq!(claimed[1].envelope.body, "second payload");
        assert!(dir.join("done").join("zzz-corrupt.msg").is_file());

        archive_done(&dir, &f1);
        assert!(dir.join("done").join(&f1).is_file());
        assert!(!dir.join("cur").join(&f1).exists());

        // Missing reply directory returns Ok(false) without panicking.
        let missing = dir.join("nonexistent-reply-dir");
        assert!(!deliver_reply(&missing, "m-1", "n1", 0, "ok").expect("deliver_reply missing"));

        let _ = fs::remove_dir_all(&dir);
    }
}
