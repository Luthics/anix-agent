//! Unix (Linux / macOS / BSD) implementation of the `anix-agent` platform boundary.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::io::{FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use uuid::Uuid;

// ---------------------------------------------------------------------------
// Paths, Defaults & Filesystem Primitives
// ---------------------------------------------------------------------------

pub fn null_device() -> &'static str {
    "/dev/null"
}

pub fn discover_home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn default_runtime_dir() -> PathBuf {
    // SAFETY: `geteuid(2)` cannot fail.
    let uid = unsafe { libc::geteuid() };
    env::temp_dir().join(format!("anix-agent-{uid}"))
}

pub fn default_shell() -> String {
    env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".to_owned())
}

pub fn default_editor() -> &'static str {
    "vi"
}

pub fn canonicalize_display(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn ensure_dir_0700(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

pub fn open_private_file(opts: &mut OpenOptions, path: &Path) -> io::Result<File> {
    opts.mode(0o600).open(path)
}

pub fn open_exec_file(opts: &mut OpenOptions, path: &Path) -> io::Result<File> {
    opts.mode(0o755).open(path)
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn resolve_exe_candidate(candidate: &Path) -> Option<PathBuf> {
    is_executable(candidate).then(|| candidate.to_path_buf())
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
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("failed to chmod `{}`: {e}", tmp.display()))?;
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
    symlink(target, link_path).map_err(|e| {
        format!(
            "failed to symlink `{}` -> `{}`: {e}",
            link_path.display(),
            target.display()
        )
    })
}

pub fn copy_or_symlink(src: &Path, dst: &Path) -> io::Result<()> {
    let target = fs::read_link(src)?;
    symlink(target, dst)
}

pub fn is_hook_masked(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path)
        && target == Path::new("/dev/null")
    {
        return true;
    }
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0)
}

pub fn mask_hook(name: &str, hook_path: &Path) -> Result<String, String> {
    if let Some(parent) = hook_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // Only mask with `/dev/null` when safe (symlink or replaceable); refuse clobbering
    // non-symlink custom scripts silently.
    let is_symlink = fs::symlink_metadata(hook_path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if !is_symlink {
        return Err(format!(
            "`{name}` is a custom file (not a symlink); edit or mask manually"
        ));
    }
    let _ = fs::remove_file(hook_path);
    symlink("/dev/null", hook_path).map_err(|e| e.to_string())?;
    Ok(format!("masked `{name}` (/dev/null) — press c to /compact"))
}

pub fn enable_builtin_hook(hook_bin: &Path, hook_path: &Path) -> Result<(), String> {
    if let Some(parent) = hook_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if hook_path.exists() || fs::symlink_metadata(hook_path).is_ok() {
        fs::remove_file(hook_path).map_err(|e| e.to_string())?;
    }
    symlink(hook_bin, hook_path).map_err(|e| e.to_string())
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
    // SAFETY: `kill(pid, 0)` performs existence/permission check only and sends no signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        true
    } else {
        io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
}

pub fn signal_pid(pid: u32, sig: StopSignal) {
    if pid == 0 {
        return;
    }
    let raw_sig = match sig {
        StopSignal::Interrupt => libc::SIGINT,
        StopSignal::Terminate => libc::SIGTERM,
    };
    // SAFETY: Standard POSIX signal delivery to a known child PID.
    unsafe {
        libc::kill(pid as libc::pid_t, raw_sig);
    }
}

/// Replace the current process with `program args` on Unix (`execvp`), returning an exit code on error.
pub fn exec_or_run_command(program: &Path, args: &[String]) -> ExitCode {
    let err = Command::new(program).args(args).exec();
    eprintln!(
        "anix-agent approve-wrap: failed exec `{}`: {err}",
        program.display()
    );
    ExitCode::from(1)
}

pub fn run_external_editor(editor: &str, file: &Path) -> io::Result<ExitStatus> {
    let escaped = file.display().to_string().replace('"', "\\\"");
    Command::new("/bin/sh")
        .args(["-c", &format!("{editor} \"{escaped}\"")])
        .status()
}

pub fn supports_job_suspend() -> bool {
    true
}

pub fn suspend_self_to_shell() {
    // SAFETY: Standard POSIX job-control suspend; resumes cleanly when user runs `fg`.
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
}

/// Clear macOS/BSD `FLUSHO` output-discard latch in case `Ctrl+O` (`VDISCARD`) was hit while in
/// cooked mode (`$EDITOR` / `Ctrl+Z`), preventing silent stdout swallowing.
pub fn clear_tty_flusho() {
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDOUT_FILENO, &mut tio) == 0 && (tio.c_lflag & libc::FLUSHO) != 0
        {
            tio.c_lflag &= !libc::FLUSHO;
            let _ = libc::tcsetattr(libc::STDOUT_FILENO, libc::TCSANOW, &tio);
        }
    }
}

pub fn init_console() {}

// ---------------------------------------------------------------------------
// Local IPC Transport (ApprovalServer <-> approve-wrap)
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
        let short_name = format!(
            "{prefix}-{}-{}.sock",
            std::process::id(),
            &Uuid::new_v4().simple().to_string()[..6]
        );
        // macOS `sun_path` limit is 104 bytes; fall back to shorter temp dir if needed.
        let base_dir = if runtime_dir.join(&short_name).as_os_str().len() < 96 {
            runtime_dir.to_path_buf()
        } else {
            default_runtime_dir()
        };
        ensure_dir_0700(&base_dir)?;
        let endpoint_path = base_dir.join(&short_name);
        let _ = fs::remove_file(&endpoint_path);

        let listener = UnixListener::bind(&endpoint_path)?;
        fs::set_permissions(&endpoint_path, fs::Permissions::from_mode(0o600))?;

        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else {
                    break;
                };
                on_conn(LocalIpcStream(stream));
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

#[derive(Debug)]
pub struct LocalIpcStream(UnixStream);

impl LocalIpcStream {
    pub fn connect(endpoint: &Path) -> io::Result<Self> {
        Ok(Self(UnixStream::connect(endpoint)?))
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
// Anix Worker Trace Transport (`--trace-fd 9` on Unix)
// ---------------------------------------------------------------------------

/// Prepared per-worker trace channel ready to attach to an `anix` child `Command`.
#[derive(Debug)]
pub struct PreparedTrace {
    read_fd: Option<RawFd>,
    write_fd: Option<RawFd>,
}

impl PreparedTrace {
    /// Allocate the trace channel and configure `cmd` (`--trace-fd 9` + FD `3..=8` isolation).
    pub fn prepare(cmd: &mut Command) -> io::Result<Self> {
        let (trace_r, trace_w) = create_pipe_cloexec()?;
        cmd.args(["--trace-fd", "9"]);
        // SAFETY: `pre_exec` invokes only async-signal-safe `dup2` / `fcntl` / `close`.
        // Isolates FDs `3..=8` so inherited host descriptors are never misread as `anix` extra input FDs.
        unsafe {
            cmd.pre_exec(move || {
                if trace_w != 9 {
                    if libc::dup2(trace_w, 9) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if trace_w > 9 {
                        let _ = libc::close(trace_w);
                    }
                } else {
                    let flags = libc::fcntl(9, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(9, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if trace_r > 9 {
                    let _ = libc::close(trace_r);
                }
                for fd in 3..=8 {
                    let _ = libc::close(fd);
                }
                Ok(())
            });
        }
        Ok(Self {
            read_fd: Some(trace_r),
            write_fd: Some(trace_w),
        })
    }

    /// Close parent's write end immediately after `cmd.spawn()` returns (success or failure).
    pub fn after_spawn_close_child_end(&mut self) {
        if let Some(w) = self.write_fd.take() {
            // SAFETY: `w` is exclusively owned by parent.
            unsafe {
                libc::close(w);
            }
        }
    }

    /// Spawn the background line reader thread consuming JSONL trace events from the child.
    pub fn start_reader(
        mut self,
        silenced: Arc<AtomicBool>,
        mut on_line: impl FnMut(String) + Send + 'static,
    ) {
        self.after_spawn_close_child_end();
        let Some(r) = self.read_fd.take() else {
            return;
        };
        // SAFETY: `r` is exclusively owned by this thread.
        let trace_file = unsafe { File::from_raw_fd(r) };
        thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let reader = BufReader::new(trace_file);
            for line_res in reader.lines() {
                if silenced.load(Ordering::Acquire) {
                    break;
                }
                let Ok(line) = line_res else { break };
                if silenced.load(Ordering::Acquire) {
                    break;
                }
                on_line(line);
            }
        });
    }
}

impl Drop for PreparedTrace {
    fn drop(&mut self) {
        if let Some(w) = self.write_fd.take() {
            // SAFETY: `w` is still owned by parent (e.g. spawn failed).
            unsafe {
                libc::close(w);
            }
        }
        if let Some(r) = self.read_fd.take() {
            // SAFETY: `r` is still owned by parent (e.g. spawn failed).
            unsafe {
                libc::close(r);
            }
        }
    }
}

fn create_pipe_cloexec() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element output buffer.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &fd in &fds {
        // SAFETY: `fd` was just returned by `pipe(2)`.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(err);
        }
    }
    Ok((fds[0], fds[1]))
}

// ---------------------------------------------------------------------------
// Host Telemetry & Local Time
// ---------------------------------------------------------------------------

pub fn detect_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid writable storage of length `buf.len()`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(raw) = std::str::from_utf8(&buf[..end]) {
            let clean = raw.trim().strip_suffix(".local").unwrap_or(raw.trim());
            if !clean.is_empty() {
                return clean.to_owned();
            }
        }
    }
    env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "localhost".to_owned())
}

pub fn local_time_hm_hms() -> (String, String) {
    // SAFETY: `tm` is zero-initialized and passed to POSIX `localtime_r`.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&now, &mut tm).is_null() {
            let h = tm.tm_hour.clamp(0, 23);
            let m = tm.tm_min.clamp(0, 59);
            let s = tm.tm_sec.clamp(0, 60);
            return (format!("{h:02}:{m:02}"), format!("{h:02}:{m:02}:{s:02}"));
        }
    }
    ("--:--".to_owned(), "--:--:--".to_owned())
}

pub fn local_tz_offset_secs(unix_secs: i64) -> i32 {
    #[allow(deprecated)]
    let t = unix_secs as libc::time_t;
    // SAFETY: `tm` is zero-initialized and passed exclusively to POSIX `localtime_r`.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t, &mut tm).is_null() {
            return tm.tm_gmtoff as i32;
        }
    }
    0
}

pub fn sample_load_1m() -> Option<f64> {
    let mut avg = [0.0f64; 1];
    // SAFETY: `avg` is a 1-element writable slice.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
    if n == 1 && avg[0].is_finite() && avg[0] >= 0.0 {
        return Some(avg[0]);
    }
    None
}

fn fallback_load_cpu_pct(load_1m: Option<f64>) -> Option<u64> {
    let load = load_1m?;
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0);
    Some(((load / cores) * 100.0).round().clamp(0.0, 100.0) as u64)
}

#[cfg(target_os = "macos")]
fn mach_host_port() -> u32 {
    use std::sync::OnceLock;
    static HOST_PORT: OnceLock<u32> = OnceLock::new();
    unsafe extern "C" {
        fn mach_host_self() -> u32;
    }
    *HOST_PORT.get_or_init(|| unsafe { mach_host_self() })
}

#[cfg(target_os = "macos")]
pub fn sample_cpu_pct(load_1m: Option<f64>) -> Option<u64> {
    use std::sync::Mutex;

    const HOST_CPU_LOAD_INFO: i32 = 3;
    const HOST_CPU_LOAD_INFO_COUNT: u32 = 4;

    #[repr(C)]
    #[derive(Default)]
    struct HostCpuLoadInfo {
        cpu_ticks: [u32; 4], // [user, system, idle, nice]
    }

    unsafe extern "C" {
        fn host_statistics(
            host_priv: u32,
            flavor: i32,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> i32;
    }

    static PREV_TICKS: Mutex<Option<[u32; 4]>> = Mutex::new(None);

    let mut info = HostCpuLoadInfo::default();
    let mut count = HOST_CPU_LOAD_INFO_COUNT;
    let kr = unsafe {
        host_statistics(
            mach_host_port(),
            HOST_CPU_LOAD_INFO,
            (&mut info as *mut HostCpuLoadInfo).cast::<i32>(),
            &mut count,
        )
    };
    if kr != 0 {
        return fallback_load_cpu_pct(load_1m);
    }
    let cur = info.cpu_ticks;
    let prev = {
        let mut guard = PREV_TICKS.lock().ok()?;
        let old = *guard;
        *guard = Some(cur);
        old
    };
    let Some(prev) = prev else {
        return fallback_load_cpu_pct(load_1m);
    };
    let d_user = cur[0].wrapping_sub(prev[0]) as u64;
    let d_sys = cur[1].wrapping_sub(prev[1]) as u64;
    let d_idle = cur[2].wrapping_sub(prev[2]) as u64;
    let d_nice = cur[3].wrapping_sub(prev[3]) as u64;
    let busy = d_user + d_sys + d_nice;
    let total = busy + d_idle;
    if total == 0 {
        return fallback_load_cpu_pct(load_1m);
    }
    Some(((busy * 100) / total).min(100))
}

#[cfg(target_os = "linux")]
pub fn sample_cpu_pct(load_1m: Option<f64>) -> Option<u64> {
    use std::sync::Mutex;

    static PREV_STAT: Mutex<Option<(u64, u64)>> = Mutex::new(None);

    let raw = fs::read_to_string("/proc/stat").ok()?;
    let line = raw.lines().next()?.strip_prefix("cpu ")?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if vals.len() < 4 {
        return fallback_load_cpu_pct(load_1m);
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();
    let prev = {
        let mut guard = PREV_STAT.lock().ok()?;
        let old = *guard;
        *guard = Some((total, idle));
        old
    };
    let Some((prev_total, prev_idle)) = prev else {
        return fallback_load_cpu_pct(load_1m);
    };
    let dt = total.saturating_sub(prev_total);
    let di = idle.saturating_sub(prev_idle);
    if dt == 0 {
        return fallback_load_cpu_pct(load_1m);
    }
    Some(((dt.saturating_sub(di) * 100) / dt).min(100))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn sample_cpu_pct(load_1m: Option<f64>) -> Option<u64> {
    fallback_load_cpu_pct(load_1m)
}

#[cfg(target_os = "macos")]
pub fn sample_mem_pct() -> Option<u64> {
    const HOST_VM_INFO64: i32 = 4;

    #[repr(C)]
    #[derive(Default)]
    struct VmStats64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    unsafe extern "C" {
        fn host_statistics64(
            host_priv: u32,
            flavor: i32,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> i32;
    }

    let mut total_mem: u64 = 0;
    let mut mem_len = std::mem::size_of::<u64>();
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut total_mem as *mut u64).cast::<libc::c_void>(),
            &mut mem_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || total_mem == 0 {
        return None;
    }
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    let mut vm = VmStats64::default();
    let mut count = (std::mem::size_of::<VmStats64>() / std::mem::size_of::<u32>()) as u32;
    let kr = unsafe {
        host_statistics64(
            mach_host_port(),
            HOST_VM_INFO64,
            (&mut vm as *mut VmStats64).cast::<i32>(),
            &mut count,
        )
    };
    if kr != 0 {
        return None;
    }
    let used_pages = vm.internal_page_count.saturating_sub(vm.purgeable_count) as u64
        + vm.wire_count as u64
        + vm.compressor_page_count as u64;
    let used_bytes = used_pages.saturating_mul(page_size as u64);
    Some(((used_bytes.saturating_mul(100)) / total_mem).min(100))
}

#[cfg(target_os = "linux")]
pub fn sample_mem_pct() -> Option<u64> {
    let raw = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        }
    }
    let total = total_kb?;
    let avail = avail_kb?;
    if total == 0 {
        return None;
    }
    let used = total.saturating_sub(avail);
    Some(((used * 100) / total).min(100))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn sample_mem_pct() -> Option<u64> {
    None
}
