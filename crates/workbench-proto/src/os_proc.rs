//! Shared cross-platform OS process-tree lifecycle, Win32 Job Object guards, PID probes,
//! and kernel-enforced advisory file locks (`flock` / `LockFileEx`).
//!
//! Single source of truth reused by `workbench-core`, `anix-acp`, `anix-hive`, `anix-workflow`,
//! and `anix-web`.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
#[cfg(unix)]
use std::time::{Duration, Instant};

use crate::paths::ensure_dir_0700;

/// Open a file for appending with private `0600` permissions on Unix (creating parent dirs `0700`).
pub fn open_append_0600(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        ensure_dir_0700(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().create(true).append(true).open(path)
    }
}

/// Acquire an exclusive OS advisory lock (`flock` on Unix, `LockFileEx` on Windows).
/// Returns `Err(io::ErrorKind::WouldBlock)` when `non_blocking` is true and another process holds it.
#[cfg(unix)]
pub fn lock_file_exclusive(file: &File, non_blocking: bool) -> io::Result<()> {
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
pub fn lock_file_exclusive(file: &File, non_blocking: bool) -> io::Result<()> {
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

#[cfg(not(any(unix, windows)))]
pub fn lock_file_exclusive(_file: &File, _non_blocking: bool) -> io::Result<()> {
    Ok(())
}

/// Cross-platform exclusive OS file lock released automatically by the kernel on drop or crash.
#[derive(Debug)]
pub struct FileLock {
    _file: File,
}

impl FileLock {
    pub fn lock_exclusive(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        lock_file_exclusive(&file, false)?;
        Ok(Self { _file: file })
    }

    pub fn try_lock_exclusive(path: &Path) -> io::Result<Option<Self>> {
        let file = open_lock_file(path)?;
        match lock_file_exclusive(&file, true) {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err),
        }
    }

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

/// Place a child command in its own process group (Unix) and hide console windows (Windows)
/// so timeouts / cancellations terminate the entire child subtree without orphan grandchildren.
pub fn configure_child_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Win32 Job Object guard (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) attached to spawned child
/// processes so termination or parent crash atomically reaps every descendant. No-op on Unix.
#[derive(Debug)]
pub struct ChildTreeGuard {
    #[cfg(windows)]
    job: usize,
}

impl ChildTreeGuard {
    pub fn attach(child: &Child) -> Self {
        #[cfg(windows)]
        {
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
                    return Self { job: 0 };
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok_info = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                let proc_handle = child.as_raw_handle() as HANDLE;
                let ok_assign = if ok_info != 0 {
                    AssignProcessToJobObject(job, proc_handle)
                } else {
                    0
                };
                if ok_assign == 0 {
                    CloseHandle(job);
                    return Self { job: 0 };
                }
                Self { job: job as usize }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Self {}
        }
    }

    pub fn terminate_with_code(&self, exit_code: u32) {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            if self.job != 0 {
                // SAFETY: `self.job` is a live Job Object handle owned by `self`.
                unsafe {
                    let _ = TerminateJobObject(self.job as HANDLE, exit_code);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = exit_code;
        }
    }

    pub fn terminate(&self) {
        self.terminate_with_code(1);
    }
}

#[cfg(windows)]
impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        if self.job != 0 {
            // SAFETY: `self.job` is closed once on drop.
            unsafe {
                CloseHandle(self.job as HANDLE);
            }
            self.job = 0;
        }
    }
}

/// Child process bound to an isolated OS process tree (Unix process group or Windows Job Object).
#[derive(Debug)]
pub struct ManagedChild {
    pub child: Child,
    #[cfg(windows)]
    guard: ChildTreeGuard,
}

impl ManagedChild {
    pub fn spawn(mut cmd: Command) -> io::Result<Self> {
        configure_child_process_group(&mut cmd);
        let child = cmd.spawn()?;
        #[cfg(windows)]
        let guard = ChildTreeGuard::attach(&child);
        Ok(Self {
            child,
            #[cfg(windows)]
            guard,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn kill_tree(&mut self) {
        #[cfg(windows)]
        {
            self.guard.terminate_with_code(130);
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        #[cfg(not(windows))]
        {
            kill_child_tree(&mut self.child);
        }
    }
}

/// Terminate a child process spawned with [`configure_child_process_group`] and every descendant.
pub fn kill_child_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            // SAFETY: child was spawned with `process_group(0)` so its PGID equals its PID.
            unsafe {
                libc::killpg(pgid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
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
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(windows)]
    {
        use std::process::Stdio;
        let pid = child.id();
        let mut tk = Command::new("taskkill");
        tk.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child_process_group(&mut tk);
        let _ = tk.status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Best-effort check whether an OS PID is currently alive.
pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` probes process existence without delivering a signal.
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

/// Terminate an external PID (and its Unix process group / Windows Job tree on exit).
pub fn kill_pid_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    {
        let p = pid as libc::pid_t;
        // SAFETY: signal the target process group and PID.
        unsafe {
            let _ = libc::killpg(p, libc::SIGTERM);
            let _ = libc::kill(p, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < deadline && pid_is_alive(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        if pid_is_alive(pid) {
            unsafe {
                let _ = libc::killpg(p, libc::SIGKILL);
                let _ = libc::kill(p, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        use std::process::Stdio;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };
        // Reap the entire Windows process subtree (`/T /F`) so non-Job-Object external PIDs
        // never leave orphaned grandchildren behind, then fall back to direct `TerminateProcess`.
        let mut tk = Command::new("taskkill");
        tk.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child_process_group(&mut tk);
        let _ = tk.status();
        if pid_is_alive(pid) {
            // SAFETY: fallback termination of root PID if `taskkill` was unavailable.
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !h.is_null() {
                    let _ = TerminateProcess(h, 130);
                    CloseHandle(h);
                }
            }
        }
    }
}
