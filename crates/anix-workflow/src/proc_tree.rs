//! Cross-platform process-tree lifecycle management (Unix `process_group` + `killpg`,
//! Windows Job Object `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `TerminateJobObject`)
//! and OS-level advisory file locks (`flock` / `LockFileEx`).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
#[cfg(unix)]
use std::time::{Duration, Instant};

/// Ensure a directory exists with private `0700` permissions on Unix.
pub fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Open a file for appending with private `0600` creation permissions on Unix.
pub fn open_append_0600(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        ensure_dir_0700(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().create(true).append(true).open(path)
    }
}

/// Cross-platform exclusive OS file lock that is automatically released by the kernel on
/// drop or unexpected process crash.
#[derive(Debug)]
pub struct FileLock {
    _file: File,
}

impl FileLock {
    /// Acquire a blocking exclusive lock on `path`.
    pub fn lock_exclusive(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        lock_file_os(&file, false)?;
        Ok(Self { _file: file })
    }

    /// Try to acquire a non-blocking exclusive lock on `path`.
    /// Returns `Ok(None)` if another process currently holds the lock.
    pub fn try_lock_exclusive(path: &Path) -> io::Result<Option<Self>> {
        let file = open_lock_file(path)?;
        match lock_file_os(&file, true) {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Check whether `path` is currently locked by another live process without blocking.
    pub fn is_locked_by_other(path: &Path) -> bool {
        if !path.exists() {
            return false;
        }
        matches!(Self::try_lock_exclusive(path), Ok(None))
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        ensure_dir_0700(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
    }
}

#[cfg(unix)]
fn lock_file_os(file: &File, non_blocking: bool) -> io::Result<()> {
    use std::os::unix::io::AsRawFd as _;
    let flags = if non_blocking {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_EX
    };
    loop {
        // SAFETY: `file` owns a valid open file descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), flags) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN)
        {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, err));
        }
        return Err(err);
    }
}

#[cfg(windows)]
fn lock_file_os(file: &File, non_blocking: bool) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let flags = if non_blocking {
        LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY
    } else {
        LOCKFILE_EXCLUSIVE_LOCK
    };
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // SAFETY: `file` owns a valid Win32 handle; `overlapped` is zero-initialized for byte offset 0.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            flags,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Err(io::Error::new(io::ErrorKind::WouldBlock, err));
    }
    Err(err)
}

#[cfg(windows)]
#[derive(Debug)]
struct WindowsJobHandle {
    raw: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl WindowsJobHandle {
    fn create_and_assign(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: Win32 Job Object creation and assignment to a valid child process handle.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set_ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set_ok == 0 {
                CloseHandle(job);
                return None;
            }
            let proc_handle = child.as_raw_handle() as HANDLE;
            if AssignProcessToJobObject(job, proc_handle) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self { raw: job })
        }
    }

    fn terminate(&self, exit_code: u32) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.raw` is a live Job Object handle owned by this struct.
        unsafe {
            let _ = TerminateJobObject(self.raw, exit_code);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobHandle {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        // SAFETY: `self.raw` is closed once on drop.
        unsafe {
            let _ = CloseHandle(self.raw);
        }
    }
}

/// Child process bound to an isolated OS process tree (Unix process group or Windows Job Object).
#[derive(Debug)]
pub struct ManagedChild {
    pub child: Child,
    #[cfg(windows)]
    job: Option<WindowsJobHandle>,
}

impl ManagedChild {
    /// Spawn `cmd` inside its own process group (Unix) or Job Object (Windows).
    pub fn spawn(mut cmd: Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
            let child = cmd.spawn()?;
            Ok(Self { child })
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
            let child = cmd.spawn()?;
            let job = WindowsJobHandle::create_and_assign(&child);
            Ok(Self { child, job })
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Cleanly terminate the child and every descendant in its process group / Job Object.
    pub fn kill_tree(&mut self) {
        #[cfg(unix)]
        {
            let pgid = self.child.id() as libc::pid_t;
            if pgid > 0 {
                // SAFETY: child was spawned with `process_group(0)` so its PGID equals its PID.
                unsafe {
                    libc::killpg(pgid, libc::SIGTERM);
                }
                let deadline = Instant::now() + Duration::from_millis(200);
                while Instant::now() < deadline {
                    if let Ok(Some(_)) = self.child.try_wait() {
                        unsafe {
                            libc::killpg(pgid, libc::SIGKILL);
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        #[cfg(windows)]
        {
            if let Some(ref job) = self.job {
                job.terminate(130);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Best-effort check whether an OS PID is currently alive.
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` only checks process existence/permission without delivering a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: Win32 handle queried and immediately closed.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok != 0 && code == STILL_ACTIVE as u32
        }
    }
}

/// Terminate an external workflow runner PID (and its Unix process group) for `wf cancel`.
pub fn kill_pid_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    {
        let p = pid as libc::pid_t;
        // SAFETY: signal the runner's process group and PID.
        unsafe {
            let _ = libc::killpg(p, libc::SIGTERM);
            let _ = libc::kill(p, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < deadline && is_pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        if is_pid_alive(pid) {
            unsafe {
                let _ = libc::killpg(p, libc::SIGKILL);
                let _ = libc::kill(p, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };
        // SAFETY: terminating the runner closes its Job Object handle (`KILL_ON_JOB_CLOSE`),
        // which cleanly reaps the entire script tree.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                let _ = TerminateProcess(h, 130);
                CloseHandle(h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn file_lock_is_mutually_exclusive_non_blocking() {
        let tmp = std::env::temp_dir().join(format!("anix-wf-lock-{}", Uuid::new_v4().simple()));
        ensure_dir_0700(&tmp).unwrap();
        let lock_path = tmp.join("step.lock");

        let guard = FileLock::try_lock_exclusive(&lock_path)
            .unwrap()
            .expect("first lock succeeds");
        assert!(FileLock::is_locked_by_other(&lock_path));
        assert!(
            FileLock::try_lock_exclusive(&lock_path).unwrap().is_none(),
            "second non-blocking lock must fail while held"
        );
        drop(guard);
        assert!(
            FileLock::try_lock_exclusive(&lock_path).unwrap().is_some(),
            "lock must be acquirable after drop"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}
