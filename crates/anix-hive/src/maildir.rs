//! Atomic POSIX Maildir primitives compatible with `anix-core` RFC §4.3.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hive_router::{MaildirEnvelope, MaildirHeaders};
use uuid::Uuid;

/// Default retention age for archived gateway `done/` & `.hive-replies/done/` envelopes (24h).
pub const DEFAULT_DONE_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// Default maximum file count retained in each archived `done/` directory.
pub const DEFAULT_DONE_MAX_FILES: usize = 200;
/// Default retention age for dead-letter queue envelopes (`dead_letter/{new,done}`, 72h).
pub const DEFAULT_DLQ_MAX_AGE: Duration = Duration::from_secs(72 * 3600);
/// Default maximum file count retained in each dead-letter queue directory.
pub const DEFAULT_DLQ_MAX_FILES: usize = 100;
/// Default retention age for orphaned temporary staging files inside `tmp/` (1h).
pub const DEFAULT_TMP_MAX_AGE: Duration = Duration::from_secs(3600);

/// Summary of files and bytes reclaimed by [`gc_gateway_dirs`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GatewayGcReport {
    pub inbox_done_removed: usize,
    pub reply_done_removed: usize,
    pub dlq_removed: usize,
    pub tmp_removed: usize,
    pub bytes_freed: u64,
}

impl GatewayGcReport {
    pub fn total_removed(&self) -> usize {
        self.inbox_done_removed
            + self.reply_done_removed
            + self.dlq_removed
            + self.tmp_removed
    }
}

fn gc_regular_files_in_dir(
    dir: &Path,
    now: SystemTime,
    max_age: Duration,
    max_files: Option<usize>,
) -> (usize, u64) {
    let Ok(rd) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut removed = 0usize;
    let mut bytes_freed = 0u64;
    let mut survivors: Vec<(SystemTime, OsString, PathBuf, u64)> = Vec::new();

    for entry in rd.flatten() {
        // Strictly regular files only: never follow symlinks or descend into subdirectories.
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let size = meta.len();
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let expired = now.duration_since(mtime).is_ok_and(|age| age >= max_age);
        if expired {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
                bytes_freed = bytes_freed.saturating_add(size);
            }
        } else {
            survivors.push((mtime, entry.file_name(), path, size));
        }
    }

    if let Some(cap) = max_files
        && survivors.len() > cap
    {
        // Delete oldest files first; tie-break deterministically by filename ascending.
        survivors.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let to_prune = survivors.len() - cap;
        for (_, _, path, size) in survivors.into_iter().take(to_prune) {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
                bytes_freed = bytes_freed.saturating_add(size);
            }
        }
    }

    (removed, bytes_freed)
}

/// Prune expired and excess archived/DLQ/orphan-tmp files under a Hive gateway Maildir root.
///
/// Strictly leaves active `new/` and `cur/` queues untouched (except `dead_letter/new`, which
/// holds terminal dead-letter archives) and only removes regular files without following symlinks.
pub fn gc_gateway_dirs(
    inbox_dir: &Path,
    now: SystemTime,
    done_max_age: Duration,
    done_max_files: usize,
    dlq_max_age: Duration,
    dlq_max_files: usize,
) -> GatewayGcReport {
    let mut report = GatewayGcReport::default();

    let (n, b) = gc_regular_files_in_dir(
        &inbox_dir.join("done"),
        now,
        done_max_age,
        Some(done_max_files),
    );
    report.inbox_done_removed = n;
    report.bytes_freed = report.bytes_freed.saturating_add(b);

    let reply_root = inbox_dir.join(".hive-replies");
    let (n, b) = gc_regular_files_in_dir(
        &reply_root.join("done"),
        now,
        done_max_age,
        Some(done_max_files),
    );
    report.reply_done_removed = n;
    report.bytes_freed = report.bytes_freed.saturating_add(b);

    let dlq_root = inbox_dir.join("dead_letter");
    for sub in ["new", "done"] {
        let (n, b) = gc_regular_files_in_dir(
            &dlq_root.join(sub),
            now,
            dlq_max_age,
            Some(dlq_max_files),
        );
        report.dlq_removed += n;
        report.bytes_freed = report.bytes_freed.saturating_add(b);
    }

    for tmp_dir in [
        inbox_dir.join("tmp"),
        reply_root.join("tmp"),
        dlq_root.join("tmp"),
    ] {
        let (n, b) = gc_regular_files_in_dir(&tmp_dir, now, DEFAULT_TMP_MAX_AGE, None);
        report.tmp_removed += n;
        report.bytes_freed = report.bytes_freed.saturating_add(b);
    }

    report
}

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
    let names = workbench_proto::list_maildir_new(dir)?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if let Some(raw) = workbench_proto::claim_maildir_file(dir, &name) {
            let envelope = MaildirEnvelope::parse(&raw, &name);
            out.push(ClaimedMessage {
                filename: name,
                envelope,
            });
        }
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

    #[test]
    fn gc_gateway_dirs_prunes_by_age_and_cap_while_preserving_active_queues() {
        let root = std::env::temp_dir().join(format!("ax-hive-gc-{}", Uuid::new_v4().simple()));
        let reply_dir = root.join(".hive-replies");
        let dlq_dir = root.join("dead_letter");
        ensure_maildir(&root).unwrap();
        ensure_maildir(&reply_dir).unwrap();
        ensure_maildir(&dlq_dir).unwrap();

        let now = SystemTime::now();
        let write_stamped = |dir: &Path, name: &str, payload: &[u8], age: Duration| {
            let p = dir.join(name);
            let f = fs::File::create(&p).unwrap();
            {
                use std::io::Write;
                (&f).write_all(payload).unwrap();
            }
            f.set_modified(now.checked_sub(age).unwrap()).unwrap();
            p
        };

        // 1. Active `new/` and `cur/` queues MUST be 100% preserved even if 10 days old.
        let very_old = Duration::from_secs(10 * 24 * 3600);
        let active_new = write_stamped(&root.join("new"), "active_new.msg", b"keep-new", very_old);
        let active_cur = write_stamped(&root.join("cur"), "active_cur.msg", b"keep-cur", very_old);
        let reply_new = write_stamped(
            &reply_dir.join("new"),
            "reply_new.msg",
            b"keep-rnew",
            very_old,
        );
        let reply_cur = write_stamped(
            &reply_dir.join("cur"),
            "reply_cur.msg",
            b"keep-rcur",
            very_old,
        );
        let dlq_cur = write_stamped(&dlq_dir.join("cur"), "dlq_cur.msg", b"keep-dcur", very_old);

        // 2. `inbox/done`: 2 expired (>24h) + 4 fresh with cap=2 -> prune 2 expired + 2 oldest fresh.
        let done_dir = root.join("done");
        let d_exp1 = write_stamped(&done_dir, "d_exp1.msg", b"123456", Duration::from_secs(30 * 3600));
        let d_exp2 = write_stamped(&done_dir, "d_exp2.msg", b"123456", Duration::from_secs(25 * 3600));
        let d_old_fresh = write_stamped(&done_dir, "d_fresh_a.msg", b"aaaa", Duration::from_secs(400));
        let d_mid_fresh = write_stamped(&done_dir, "d_fresh_b.msg", b"bbbb", Duration::from_secs(300));
        let d_keep1 = write_stamped(&done_dir, "d_fresh_c.msg", b"cccc", Duration::from_secs(200));
        let d_keep2 = write_stamped(&done_dir, "d_fresh_d.msg", b"dddd", Duration::from_secs(100));

        // Symlink in `done/` MUST NOT be removed or followed.
        #[cfg(unix)]
        let (sym_target, sym_link) = {
            let t = root.join("outside.txt");
            fs::write(&t, b"target").unwrap();
            let l = done_dir.join("sym.msg");
            std::os::unix::fs::symlink(&t, &l).unwrap();
            (t, l)
        };

        // 3. `.hive-replies/done`: 1 expired + 3 fresh with cap=2 -> prune 2, keep 2 newest.
        let rdone = reply_dir.join("done");
        let r_exp = write_stamped(&rdone, "r_exp.msg", b"rrrr", Duration::from_secs(48 * 3600));
        let r_old = write_stamped(&rdone, "r_a.msg", b"rrrr", Duration::from_secs(500));
        let r_keep1 = write_stamped(&rdone, "r_b.msg", b"rrrr", Duration::from_secs(200));
        let r_keep2 = write_stamped(&rdone, "r_c.msg", b"rrrr", Duration::from_secs(100));

        // 4. `dead_letter/new` (1 expired + 3 fresh, cap=2) and `dead_letter/done` (1 expired + 1 fresh).
        let dlq_new = dlq_dir.join("new");
        let dlq_n_exp = write_stamped(&dlq_new, "dn_exp.msg", b"dddd", Duration::from_secs(90 * 3600));
        let dlq_n_old = write_stamped(&dlq_new, "dn_a.msg", b"dddd", Duration::from_secs(600));
        let dlq_n_keep1 = write_stamped(&dlq_new, "dn_b.msg", b"dddd", Duration::from_secs(300));
        let dlq_n_keep2 = write_stamped(&dlq_new, "dn_c.msg", b"dddd", Duration::from_secs(100));
        let dlq_done = dlq_dir.join("done");
        let dlq_d_exp = write_stamped(&dlq_done, "dd_exp.msg", b"dddd", Duration::from_secs(80 * 3600));
        let dlq_d_keep = write_stamped(&dlq_done, "dd_keep.msg", b"dddd", Duration::from_secs(60));

        // 5. Orphan `tmp/` files (>1h pruned, <1h preserved) across all 3 sub-maildirs.
        let t1_exp = write_stamped(&root.join("tmp"), "t1_old.tmp", b"ttt", Duration::from_secs(7200));
        let t1_keep = write_stamped(&root.join("tmp"), "t1_new.tmp", b"ttt", Duration::from_secs(60));
        let t2_exp = write_stamped(&reply_dir.join("tmp"), "t2_old.tmp", b"ttt", Duration::from_secs(7200));
        let t2_keep = write_stamped(&reply_dir.join("tmp"), "t2_new.tmp", b"ttt", Duration::from_secs(60));
        let t3_exp = write_stamped(&dlq_dir.join("tmp"), "t3_old.tmp", b"ttt", Duration::from_secs(7200));
        let t3_keep = write_stamped(&dlq_dir.join("tmp"), "t3_new.tmp", b"ttt", Duration::from_secs(60));

        let rep = gc_gateway_dirs(
            &root,
            now,
            DEFAULT_DONE_MAX_AGE,
            2,
            DEFAULT_DLQ_MAX_AGE,
            2,
        );

        assert_eq!(rep.inbox_done_removed, 4);
        assert_eq!(rep.reply_done_removed, 2);
        assert_eq!(rep.dlq_removed, 3);
        assert_eq!(rep.tmp_removed, 3);
        assert_eq!(rep.total_removed(), 12);
        assert!(rep.bytes_freed > 0);

        // Active queues 100% preserved.
        for kept in [
            &active_new,
            &active_cur,
            &reply_new,
            &reply_cur,
            &dlq_cur,
            &d_keep1,
            &d_keep2,
            &r_keep1,
            &r_keep2,
            &dlq_n_keep1,
            &dlq_n_keep2,
            &dlq_d_keep,
            &t1_keep,
            &t2_keep,
            &t3_keep,
        ] {
            assert!(kept.is_file(), "expected file to be preserved: {}", kept.display());
        }

        // Expired & over-cap files removed.
        for gone in [
            &d_exp1,
            &d_exp2,
            &d_old_fresh,
            &d_mid_fresh,
            &r_exp,
            &r_old,
            &dlq_n_exp,
            &dlq_n_old,
            &dlq_d_exp,
            &t1_exp,
            &t2_exp,
            &t3_exp,
        ] {
            assert!(!gone.exists(), "expected file to be pruned: {}", gone.display());
        }

        #[cfg(unix)]
        {
            assert!(sym_target.is_file());
            assert!(fs::symlink_metadata(&sym_link).is_ok());
        }

        let _ = fs::remove_dir_all(&root);
    }
}
