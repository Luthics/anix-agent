//! Windows (Win10 1809+ / Win11) implementation of the `anix-agent` platform boundary.

use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use uuid::Uuid;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, FALSE, FILETIME,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE, SYSTEMTIME, TRUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, PIPE_ACCESS_INBOUND, ReadFile,
};
use windows_sys::Win32::System::Console::{
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
    SetConsoleCP, SetConsoleMode, SetConsoleOutputCP,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows_sys::Win32::System::SystemInformation::{
    GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, GetSystemTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, ResetEvent, TerminateProcess,
    WaitForSingleObject,
};
use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

// Win32 `GetTimeZoneInformation` return constants.
const TIME_ZONE_ID_STANDARD: u32 = 1;
const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

// ---------------------------------------------------------------------------
// Paths, Defaults & Filesystem Primitives
// ---------------------------------------------------------------------------

pub fn null_device() -> &'static str {
    "NUL"
}

pub fn discover_home_dir() -> Option<PathBuf> {
    if let Some(v) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    if let Some(v) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    if let (Some(drive), Some(path)) = (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
        let mut combined = drive;
        combined.push(&path);
        if !combined.is_empty() {
            return Some(PathBuf::from(combined));
        }
    }
    None
}

pub fn default_runtime_dir() -> PathBuf {
    if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("anix").join("agent-run");
    }
    env::temp_dir().join("anix-agent-run")
}

pub fn default_shell() -> String {
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            if resolve_exe_candidate(&dir.join("pwsh")).is_some() {
                return "pwsh.exe".to_owned();
            }
        }
    }
    "powershell.exe".to_owned()
}

pub fn default_editor() -> &'static str {
    "notepad"
}

/// Canonicalize `path` and strip Windows verbatim `\\?\` prefix for clean display and tool interop.
pub fn canonicalize_display(path: &Path) -> PathBuf {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_prefix(canon)
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return PathBuf::from(rest);
        }
    }
    path
}

pub fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)
}

pub fn open_private_file(opts: &mut OpenOptions, path: &Path) -> io::Result<File> {
    opts.open(path)
}

pub fn open_exec_file(opts: &mut OpenOptions, path: &Path) -> io::Result<File> {
    opts.open(path)
}

pub fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "exe" | "cmd" | "bat" | "com" | "ps1"
        ),
        None => true,
    }
}

pub fn resolve_exe_candidate(candidate: &Path) -> Option<PathBuf> {
    if is_executable(candidate) {
        return Some(candidate.to_path_buf());
    }
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        let mut s = candidate.as_os_str().to_os_string();
        s.push(ext);
        let with_ext = PathBuf::from(s);
        if with_ext.is_file() {
            return Some(with_ext);
        }
    }
    None
}

pub fn atomic_install_exec(src: &Path, dst: &Path) -> Result<(), String> {
    let parent = dst
        .parent()
        .ok_or_else(|| format!("invalid destination path `{}`", dst.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory `{}`: {e}", parent.display()))?;
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("binary");
    let tmp = parent.join(format!(".{name}.upd.{}", Uuid::new_v4().simple()));
    fs::copy(src, &tmp).map_err(|e| {
        format!(
            "failed to copy `{}` -> `{}`: {e}",
            src.display(),
            tmp.display()
        )
    })?;
    // Move an existing (possibly running) `.exe` aside first so replacement succeeds on Windows.
    if dst.exists() {
        let old = parent.join(format!(".{name}.old.{}", std::process::id()));
        let _ = fs::remove_file(&old);
        let _ = fs::rename(dst, &old);
    }
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to replace `{}` atomically: {e}", dst.display())
    })
}

pub fn link_or_copy_alias(target: &Path, link_path: &Path) -> Result<(), String> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create `{}`: {e}", parent.display()))?;
    }
    if fs::symlink_metadata(link_path).is_ok() {
        fs::remove_file(link_path)
            .map_err(|e| format!("failed to remove old link `{}`: {e}", link_path.display()))?;
    }
    let resolved_target = if target.is_relative() {
        link_path
            .parent()
            .map(|p| p.join(target))
            .unwrap_or_else(|| target.to_path_buf())
    } else {
        target.to_path_buf()
    };
    fs::hard_link(&resolved_target, link_path)
        .or_else(|_| fs::copy(&resolved_target, link_path).map(|_| ()))
        .map_err(|e| {
            format!(
                "failed to link `{}` -> `{}`: {e}",
                link_path.display(),
                resolved_target.display()
            )
        })
}

pub fn copy_or_symlink(src: &Path, dst: &Path) -> io::Result<()> {
    if let Ok(target) = fs::read_link(src)
        && std::os::windows::fs::symlink_file(&target, dst).is_ok()
    {
        return Ok(());
    }
    fs::copy(src, dst).map(|_| ())
}

pub fn is_hook_masked(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path)
        && (target == Path::new("/dev/null") || target == Path::new("NUL"))
    {
        return true;
    }
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0)
}

pub fn mask_hook(name: &str, hook_path: &Path) -> Result<String, String> {
    if let Some(parent) = hook_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let is_symlink = fs::symlink_metadata(hook_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    let is_builtin = matches!(name, "10-agents-md" | "15-memory" | "20-skills" | "30-tips");
    if !is_symlink && !is_builtin {
        return Err(format!(
            "`{name}` is a custom file; edit or replace with an empty mask file manually"
        ));
    }
    let _ = fs::remove_file(hook_path);
    fs::write(hook_path, b"").map_err(|e| e.to_string())?;
    Ok(format!(
        "masked `{name}` (0-byte mask) — press c to /compact"
    ))
}

pub fn enable_builtin_hook(hook_bin: &Path, hook_path: &Path) -> Result<(), String> {
    link_or_copy_alias(hook_bin, hook_path)
}

// ---------------------------------------------------------------------------
// Process, Signal & Shell Execution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopSignal {
    Interrupt,
    Terminate,
}

pub fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: `OpenProcess` + `GetExitCodeProcess` probes liveness; handle is closed immediately.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
        if h.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(h, &mut exit_code);
        CloseHandle(h);
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }
}

pub fn signal_pid(pid: u32, _sig: StopSignal) {
    if pid == 0 {
        return;
    }
    // SAFETY: Terminates a known child worker/subagent PID owned by this session.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, FALSE, pid);
        if !h.is_null() {
            let _ = TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

/// Win32 Job Object guard (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) attached to spawned child
/// workers so killing a worker or exiting/terminating the host daemon atomically reaps the entire
/// descendant process tree (`anix.exe`, `anix-provider-*.exe`, shell tools) with zero orphans.
#[derive(Debug)]
pub struct ChildTreeGuard {
    job: usize,
}

impl ChildTreeGuard {
    pub fn attach(child: &std::process::Child) -> Self {
        use std::os::windows::io::AsRawHandle;

        // SAFETY: Creates an anonymous Win32 Job Object configured with
        // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assigns `child`'s process handle to it.
        // If assignment fails (e.g. restricted nested job environment), the handle is closed
        // cleanly and `ChildTreeGuard` degrades safely to `job == 0`.
        unsafe {
            let job = CreateJobObjectW(ptr::null(), ptr::null());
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

    pub fn terminate(&self) {
        if self.job == 0 {
            return;
        }
        // SAFETY: `self.job` is a live Job Object handle owned by `self`.
        unsafe {
            let _ = TerminateJobObject(self.job as HANDLE, 1);
        }
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if self.job != 0 {
            // SAFETY: Closing a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` releases the
            // kernel handle and terminates any lingering descendant processes.
            unsafe {
                CloseHandle(self.job as HANDLE);
            }
            self.job = 0;
        }
    }
}

/// Run `program args` synchronously on Windows and propagate its exit code.
pub fn exec_or_run_command(program: &Path, args: &[String]) -> ExitCode {
    match Command::new(program).args(args).status() {
        Ok(st) => ExitCode::from((st.code().unwrap_or(1) & 0xFF) as u8),
        Err(err) => {
            eprintln!(
                "anix-agent approve-wrap: failed executing `{}`: {err}",
                program.display()
            );
            ExitCode::from(1)
        }
    }
}

pub fn run_external_editor(editor: &str, file: &Path) -> io::Result<ExitStatus> {
    let tokens = split_editor_args(editor);
    let prog = tokens.first().map(String::as_str).unwrap_or("notepad");
    let extra = if tokens.len() > 1 { &tokens[1..] } else { &[] };

    let resolved = resolve_on_path(prog).unwrap_or_else(|| PathBuf::from(prog));
    let is_batch = resolved
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));

    if is_batch {
        Command::new("cmd.exe")
            .arg("/C")
            .arg(&resolved)
            .args(extra)
            .arg(file)
            .status()
    } else {
        Command::new(&resolved).args(extra).arg(file).status()
    }
}

fn split_editor_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn resolve_on_path(prog: &str) -> Option<PathBuf> {
    let p = Path::new(prog);
    if prog.contains('/') || prog.contains('\\') {
        return resolve_exe_candidate(p);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        if let Some(found) = resolve_exe_candidate(&dir.join(prog)) {
            return Some(found);
        }
    }
    None
}

pub fn supports_job_suspend() -> bool {
    false
}

pub fn suspend_self_to_shell() {}

pub fn clear_tty_flusho() {}

/// Ensure UTF-8 codepage (`65001`) and ANSI VT processing on legacy Windows `conhost.exe`.
pub fn init_console() {
    const CP_UTF8: u32 = 65001;
    // SAFETY: Configuring console UTF-8 codepages and enabling VT output processing is safe
    // and silently ignored when stdout is redirected or already configured (e.g. Windows Terminal).
    unsafe {
        let _ = SetConsoleCP(CP_UTF8);
        let _ = SetConsoleOutputCP(CP_UTF8);
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if !h.is_null() && h != INVALID_HANDLE_VALUE {
            let mut mode: u32 = 0;
            if GetConsoleMode(h, &mut mode) != 0 && (mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING) == 0
            {
                let _ = SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Local IPC Transport (ApprovalServer <-> approve-wrap via Authenticated Loopback TCP)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct LocalIpcServer {
    endpoint_path: PathBuf,
}

impl LocalIpcServer {
    pub fn bind(
        runtime_dir: &Path,
        prefix: &str,
        on_conn: impl Fn(LocalIpcStream) + Send + 'static,
    ) -> io::Result<Self> {
        ensure_dir_0700(runtime_dir)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let secret_token = Uuid::new_v4().simple().to_string();

        let endpoint_path = runtime_dir.join(format!(
            "{prefix}-{}-{}.ipc",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..6]
        ));
        fs::write(&endpoint_path, format!("{addr} {secret_token}\n"))?;

        let on_conn = Arc::new(Mutex::new(on_conn));
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else {
                    break;
                };
                let expected = secret_token.clone();
                let handler = Arc::clone(&on_conn);
                // Authenticate each connection on its own thread with a tight read timeout so a
                // stalled/unauthenticated local peer can never block legitimate approval traffic.
                thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let Some(auth_line) = read_line_unbuffered(&mut stream, 128) else {
                        return;
                    };
                    if auth_line.strip_prefix("AUTH ") != Some(expected.as_str()) {
                        return;
                    }
                    let _ = stream.set_read_timeout(None);
                    if let Ok(cb) = handler.lock() {
                        cb(LocalIpcStream(stream));
                    }
                });
            }
        });

        Ok(Self { endpoint_path })
    }

    pub fn endpoint_path(&self) -> &Path {
        &self.endpoint_path
    }
}

impl Drop for LocalIpcServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.endpoint_path);
    }
}

/// Read a single `\n`-terminated header line byte-by-byte without over-reading payload bytes.
fn read_line_unbuffered(stream: &mut TcpStream, max_bytes: usize) -> Option<String> {
    let mut buf = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if byte[0] != b'\r' {
                    buf.push(byte[0]);
                }
                if buf.len() > max_bytes {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    String::from_utf8(buf).ok()
}

#[derive(Debug)]
pub struct LocalIpcStream(TcpStream);

impl LocalIpcStream {
    pub fn connect(endpoint: &Path) -> io::Result<Self> {
        let raw = fs::read_to_string(endpoint)?;
        let mut parts = raw.split_whitespace();
        let (Some(addr), Some(token)) = (parts.next(), parts.next()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed IPC descriptor `{}`", endpoint.display()),
            ));
        };
        let mut stream = TcpStream::connect(addr)?;
        writeln!(stream, "AUTH {token}")?;
        stream.flush()?;
        Ok(Self(stream))
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }
}

impl Read for LocalIpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for LocalIpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

// ---------------------------------------------------------------------------
// Anix Worker Trace Transport (`ANIX_TRACE_PIPE` Overlapped Named Pipe)
// ---------------------------------------------------------------------------

struct OwnedHandle(HANDLE);

// SAFETY: Win32 pipe/event `HANDLE`s are kernel handles safely transferable across threads.
unsafe impl Send for OwnedHandle {}

impl std::fmt::Debug for OwnedHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("OwnedHandle").field(&self.0).finish()
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: Exclusively owned Win32 kernel handle.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// Prepared per-worker Win32 Named Pipe trace channel ready to attach to an `anix` child.
#[derive(Debug)]
pub struct PreparedTrace {
    pipe: Option<OwnedHandle>,
}

impl PreparedTrace {
    /// Synchronously create the Named Pipe server instance before spawning `anix.exe` so the
    /// child can never race `CreateNamedPipeW`, and advertise it via `ANIX_TRACE_PIPE`.
    pub fn prepare(cmd: &mut Command) -> io::Result<Self> {
        let pipe_name = format!(
            r"\\.\pipe\anix-trace-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        );
        let wide: Vec<u16> = OsStr::new(&pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide` is a valid NUL-terminated UTF-16 pipe name.
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                0,
                65_536,
                0,
                ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(io::Error::last_os_error());
        }

        cmd.env("ANIX_TRACE_PIPE", &pipe_name);
        Ok(Self {
            pipe: Some(OwnedHandle(handle)),
        })
    }

    /// No-op on Windows (the child opens its own client handle to `ANIX_TRACE_PIPE`).
    pub fn after_spawn_close_child_end(&mut self) {}

    /// Spawn the background overlapped line reader thread consuming JSONL trace events.
    pub fn start_reader(
        mut self,
        silenced: Arc<AtomicBool>,
        mut on_line: impl FnMut(String) + Send + 'static,
    ) {
        let Some(pipe) = self.pipe.take() else {
            return;
        };
        thread::spawn(move || {
            serve_overlapped_pipe(pipe, &silenced, &mut on_line);
        });
    }
}

fn serve_overlapped_pipe(
    pipe: OwnedHandle,
    silenced: &AtomicBool,
    on_line: &mut impl FnMut(String),
) {
    // SAFETY: Creates an unnamed manual-reset Win32 event closed by `OwnedHandle::drop`.
    let event_raw = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
    if event_raw.is_null() {
        return;
    }
    let event = OwnedHandle(event_raw);

    // 1. Wait for client connection with periodic silence polling so crashed/stopped workers
    //    never leak a blocked reader thread.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = event.0;
    // SAFETY: Valid overlapped pipe handle and event-backed `OVERLAPPED` struct.
    let conn_rc = unsafe { ConnectNamedPipe(pipe.0, &mut ov) };
    let connected = if conn_rc != 0 {
        true
    } else {
        // SAFETY: Reading last Win32 error immediately after `ConnectNamedPipe`.
        let err = unsafe { GetLastError() };
        match err {
            ERROR_PIPE_CONNECTED | ERROR_NO_DATA => true,
            ERROR_IO_PENDING => wait_overlapped_cancellable(pipe.0, event.0, &mut ov, silenced)
                .map(|_| true)
                .unwrap_or(false),
            _ => false,
        }
    };

    if !connected {
        return;
    }

    // 2. Stream JSONL lines via overlapped `ReadFile`.
    let mut line_buf = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if silenced.load(Ordering::Acquire) {
            break;
        }
        // SAFETY: Valid manual-reset event handle.
        unsafe {
            ResetEvent(event.0);
        }
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = event.0;
        let mut read_n: u32 = 0;

        // SAFETY: `buf` remains live and pinned on this stack frame until I/O completes or is cancelled.
        let rc = unsafe {
            ReadFile(
                pipe.0,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read_n,
                &mut ov,
            )
        };
        let n = if rc != 0 {
            read_n as usize
        } else {
            // SAFETY: Reading last Win32 error immediately after `ReadFile`.
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                match wait_overlapped_cancellable(pipe.0, event.0, &mut ov, silenced) {
                    Some(bytes) => bytes as usize,
                    None => break,
                }
            } else {
                break;
            }
        };

        if n == 0 {
            break;
        }
        line_buf.extend_from_slice(&buf[..n]);
        while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
            let mut raw: Vec<u8> = line_buf.drain(..=pos).collect();
            if raw.last() == Some(&b'\n') {
                raw.pop();
            }
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            if !silenced.load(Ordering::Acquire) {
                on_line(String::from_utf8_lossy(&raw).into_owned());
            }
        }
    }

    if !line_buf.is_empty() && !silenced.load(Ordering::Acquire) {
        on_line(String::from_utf8_lossy(&line_buf).into_owned());
    }

    // SAFETY: Pipe handle is valid; closed on `pipe` drop right after.
    unsafe {
        let _ = DisconnectNamedPipe(pipe.0);
    }
}

/// Wait for an overlapped Win32 pipe operation while polling `silenced` every 100ms.
/// Cancels and drains the pending I/O before returning `None` so stack buffers stay sound.
fn wait_overlapped_cancellable(
    pipe: HANDLE,
    event: HANDLE,
    ov: &mut OVERLAPPED,
    silenced: &AtomicBool,
) -> Option<u32> {
    loop {
        // SAFETY: Valid event handle.
        let wait = unsafe { WaitForSingleObject(event, 100) };
        if wait == WAIT_OBJECT_0 {
            let mut transferred: u32 = 0;
            // SAFETY: Overlapped operation has signaled completion.
            let ok = unsafe { GetOverlappedResult(pipe, ov, &mut transferred, FALSE) };
            return (ok != 0).then_some(transferred);
        }
        if wait != WAIT_TIMEOUT {
            return None;
        }
        if silenced.load(Ordering::Acquire) {
            // SAFETY: Cancel pending I/O and wait synchronously for kernel to release `ov`/buffer.
            unsafe {
                let _ = CancelIoEx(pipe, ov);
                let mut dummy: u32 = 0;
                let _ = GetOverlappedResult(pipe, ov, &mut dummy, TRUE);
            }
            return None;
        }
    }
}

// ---------------------------------------------------------------------------
// Host Telemetry & Local Time
// ---------------------------------------------------------------------------

pub fn detect_hostname() -> String {
    env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

pub fn local_time_hm_hms() -> (String, String) {
    // SAFETY: `SYSTEMTIME` is plain POD written by Win32 `GetLocalTime`.
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        GetLocalTime(&mut st);
    }
    let h = st.wHour.min(23);
    let m = st.wMinute.min(59);
    let s = st.wSecond.min(59);
    (format!("{h:02}:{m:02}"), format!("{h:02}:{m:02}:{s:02}"))
}

pub fn local_tz_offset_secs(_unix_secs: i64) -> i32 {
    // SAFETY: `TIME_ZONE_INFORMATION` is plain POD written by Win32 `GetTimeZoneInformation`.
    let mut tzi: TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
    let mode = unsafe { GetTimeZoneInformation(&mut tzi) };
    let extra = match mode {
        TIME_ZONE_ID_STANDARD => tzi.StandardBias,
        TIME_ZONE_ID_DAYLIGHT => tzi.DaylightBias,
        _ => 0,
    };
    // Win32 defines `UTC = local + Bias` (minutes), so RFC-style `local - UTC` negates it.
    -(tzi.Bias.saturating_add(extra)).saturating_mul(60)
}

pub fn sample_load_1m() -> Option<f64> {
    None
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

pub fn sample_cpu_pct(_load_1m: Option<f64>) -> Option<u64> {
    static PREV_TIMES: Mutex<Option<(u64, u64)>> = Mutex::new(None);

    let mut idle = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: Valid writable `FILETIME` pointers passed to `GetSystemTimes`.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    // Note: Win32 `kernel` time includes `idle` time.
    let cur_idle = filetime_to_u64(idle);
    let cur_total = filetime_to_u64(kernel).saturating_add(filetime_to_u64(user));

    let prev = {
        let mut guard = PREV_TIMES.lock().ok()?;
        let old = *guard;
        *guard = Some((cur_total, cur_idle));
        old
    };
    let (prev_total, prev_idle) = prev?;
    let dt = cur_total.saturating_sub(prev_total);
    let di = cur_idle.saturating_sub(prev_idle);
    if dt == 0 {
        return None;
    }
    let busy = dt.saturating_sub(di);
    Some(((busy.saturating_mul(100)) / dt).min(100))
}

pub fn sample_mem_pct() -> Option<u64> {
    // SAFETY: `MEMORYSTATUSEX` is plain POD initialized with `dwLength`.
    let mut st: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    st.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut st) } != 0 {
        Some((st.dwMemoryLoad as u64).min(100))
    } else {
        None
    }
}
