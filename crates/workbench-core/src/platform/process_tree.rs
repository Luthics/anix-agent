//! On-demand cross-platform OS process tree inspection and safe scoped subtree termination.
//!
//! Designed strictly for zero idle overhead:
//! - Never spawns background polling loops.
//! - Called only when a user or operator inspects live tasks (`/api/sessions/{id}/tasks`,
//!   `/api/runtime/tasks`) or explicitly terminates a hung descendant subprocess.
//! - Enforces strict ancestry verification before sending any signal so a request can NEVER
//!   terminate arbitrary system processes, `anix-agent daemon`, or shared ACP mux servers.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Snapshot of one live OS process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OsProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgid: Option<u32>,
    pub name: String,
    pub cmdline: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub elapsed_secs: u64,
    pub rss_kb: u64,
    pub cpu_pct: f32,
    pub state: String,
}

/// One grouped descendant process tree rooted at a direct child of an Anix-managed root PID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DescendantProcessTree {
    /// The Anix-owned root PID (worker bridge, dedicated ACP server, shared mux server, or plugin).
    pub root_pid: u32,
    /// The direct child PID under `root_pid` (e.g. `zsh -c ...`).
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub cmdline: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub elapsed_secs: u64,
    /// Aggregated RSS across `pid` and all its nested descendants (in KiB).
    pub total_rss_kb: u64,
    /// Aggregated CPU percentage across `pid` and all its nested descendants.
    pub total_cpu_pct: f32,
    pub state: String,
    /// Whether this process appears to be internal Anix plumbing (e.g. `anix-agent acp mcp`).
    pub is_helper: bool,
    /// Deepest/active child command if this process spawned nested children (e.g. `find ...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_child_cmdline: Option<String>,
    /// All nested descendant entries under `pid` (excluding `pid` itself).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<OsProcessEntry>,
}

/// Outcome of a scoped descendant subtree termination request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillSubtreeResult {
    pub target_pid: u32,
    pub signaled_pids: Vec<u32>,
    pub alive_after: bool,
    pub force: bool,
}

/// Returns `true` when `cmdline` is internal Anix ACP helper plumbing that should not be
/// misidentified as a hung user command or killed accidentally.
pub fn is_internal_helper_process(cmdline: &str) -> bool {
    let lower = cmdline.to_ascii_lowercase();
    (lower.contains("anix-agent") || lower.contains("anix-acp"))
        && (lower.contains(" acp mcp") || lower.ends_with(" acp mcp"))
}

/// Score how well an OS process command line matches a tracked tool/task command (`0` = no match).
pub fn score_cmd_match(proc_cmdline: &str, tool_cmd: &str) -> u32 {
    let p_norm = normalize_cmd_for_match(proc_cmdline);
    let t_norm = normalize_cmd_for_match(tool_cmd);
    if p_norm.len() < 4 || t_norm.len() < 4 {
        return 0;
    }
    if p_norm == t_norm {
        return 100;
    }
    if p_norm.contains(&t_norm) || t_norm.contains(&p_norm) {
        return 90;
    }
    // Compare first meaningful line (multiline shell commands often appear escaped or truncated in `ps`).
    let t_first = tool_cmd
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .map(normalize_cmd_for_match)
        .unwrap_or_default();
    if t_first.len() >= 8 && p_norm.contains(&t_first) {
        return 80;
    }
    let p_first = proc_cmdline
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(normalize_cmd_for_match)
        .unwrap_or_default();
    if p_first.len() >= 8 && t_norm.contains(&p_first) {
        return 75;
    }
    // Check shared distinctive prefix (>= 16 normalized chars).
    let shared_prefix = p_norm
        .chars()
        .zip(t_norm.chars())
        .take_while(|(a, b)| a == b)
        .count();
    if shared_prefix >= 16 {
        return 70;
    }
    // Token overlap for multi-argument commands (require at least 2 distinctive >=4-char tokens).
    let p_tokens: HashSet<&str> = p_norm
        .split_whitespace()
        .filter(|tok| tok.len() >= 4)
        .collect();
    let t_tokens: Vec<&str> = t_norm
        .split_whitespace()
        .filter(|tok| tok.len() >= 4)
        .collect();
    if t_tokens.len() >= 2 {
        let hits = t_tokens
            .iter()
            .filter(|tok| p_tokens.contains(**tok))
            .count();
        if hits >= 2 && hits * 100 / t_tokens.len() >= 60 {
            return 50 + ((hits * 20) / t_tokens.len()).min(20) as u32;
        }
    }
    0
}

fn normalize_cmd_for_match(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    // Strip common outer shell wrappers: `/bin/zsh -lc ...`, `zsh -c ...`, `bash -lc ...`, `sh -c ...`.
    for prefix in [
        "/bin/zsh -lc ",
        "/bin/zsh -c ",
        "zsh -lc ",
        "zsh -c ",
        "/bin/bash -lc ",
        "/bin/bash -c ",
        "bash -lc ",
        "bash -c ",
        "/bin/sh -c ",
        "sh -c ",
        "cmd /c ",
        "cmd.exe /c ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_owned();
            break;
        }
    }
    // Collapse whitespace & escaped `\012` (BSD ps newline encoding) and strip outer quotes.
    let s = s.replace("\\012", " ").replace(['\r', '\n', '\t'], " ");
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == '\'' || ch == '"' {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

/// Group all descendants of `root_pids` into top-level child trees under each root.
///
/// Any PID in `root_pids` or `stop_at_pids` is NOT traversed into as a child of another root
/// (preventing double-counting when e.g. a daemon spawned both a worker bridge and a mux server).
pub fn collect_descendant_trees(
    all: &[OsProcessEntry],
    root_pids: &[u32],
    stop_at_pids: &HashSet<u32>,
) -> Vec<DescendantProcessTree> {
    let by_pid: HashMap<u32, &OsProcessEntry> = all.iter().map(|e| (e.pid, e)).collect();
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in all {
        if entry.ppid != 0 && entry.ppid != entry.pid {
            children_map.entry(entry.ppid).or_default().push(entry.pid);
        }
    }
    let root_set: HashSet<u32> = root_pids.iter().copied().collect();
    let mut out = Vec::new();
    let mut seen_top: HashSet<u32> = HashSet::new();

    for &root_pid in root_pids {
        let Some(direct_children) = children_map.get(&root_pid) else {
            continue;
        };
        for &child_pid in direct_children {
            if root_set.contains(&child_pid)
                || stop_at_pids.contains(&child_pid)
                || !seen_top.insert(child_pid)
            {
                continue;
            }
            let Some(top) = by_pid.get(&child_pid) else {
                continue;
            };
            // BFS collect all nested descendants of `child_pid`.
            let mut nested: Vec<OsProcessEntry> = Vec::new();
            let mut visited: HashSet<u32> = HashSet::from([root_pid, child_pid]);
            let mut queue: VecDeque<u32> = VecDeque::new();
            queue.push_back(child_pid);
            let mut total_rss_kb = top.rss_kb;
            let mut total_cpu_pct = top.cpu_pct;

            while let Some(cur) = queue.pop_front() {
                if let Some(kids) = children_map.get(&cur) {
                    for &k in kids {
                        if root_set.contains(&k) || stop_at_pids.contains(&k) || !visited.insert(k)
                        {
                            continue;
                        }
                        if let Some(ke) = by_pid.get(&k) {
                            total_rss_kb = total_rss_kb.saturating_add(ke.rss_kb);
                            total_cpu_pct += ke.cpu_pct;
                            nested.push((*ke).clone());
                            queue.push_back(k);
                        }
                    }
                }
            }

            let active_child_cmdline = nested
                .iter()
                .filter(|c| !is_trivial_pipe_tail(&c.name))
                .max_by_key(|c| (c.elapsed_secs, c.rss_kb))
                .or_else(|| nested.first())
                .map(|c| c.cmdline.clone());

            let is_helper = is_internal_helper_process(&top.cmdline);
            out.push(DescendantProcessTree {
                root_pid,
                pid: top.pid,
                ppid: top.ppid,
                name: top.name.clone(),
                cmdline: top.cmdline.clone(),
                cwd: top.cwd.clone(),
                elapsed_secs: top.elapsed_secs,
                total_rss_kb,
                total_cpu_pct,
                state: top.state.clone(),
                is_helper,
                active_child_cmdline,
                children: nested,
            });
        }
    }
    out.sort_by(|a, b| b.elapsed_secs.cmp(&a.elapsed_secs).then(a.pid.cmp(&b.pid)));
    out
}

fn is_trivial_pipe_tail(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "head" | "tail" | "cat" | "tee" | "wc" | "tr" | "cut" | "sed"
    )
}

/// Verify `target_pid` is strictly a descendant of `allowed_roots` (not a root/protected PID
/// itself) and collect `target_pid` plus all of its own descendants in deepest-first order.
pub fn resolve_killable_subtree(
    all: &[OsProcessEntry],
    allowed_roots: &[u32],
    protected_pids: &HashSet<u32>,
    target_pid: u32,
) -> Result<Vec<u32>, String> {
    if target_pid <= 1 || target_pid == std::process::id() {
        return Err(format!(
            "refusing to terminate system/host PID {target_pid}"
        ));
    }
    let root_set: HashSet<u32> = allowed_roots.iter().copied().collect();
    if root_set.contains(&target_pid) || protected_pids.contains(&target_pid) {
        return Err(format!(
            "refusing to terminate protected runtime PID {target_pid}"
        ));
    }

    let by_pid: HashMap<u32, &OsProcessEntry> = all.iter().map(|e| (e.pid, e)).collect();
    let Some(target_entry) = by_pid.get(&target_pid) else {
        return Err(format!("process PID {target_pid} is not running"));
    };
    if is_internal_helper_process(&target_entry.cmdline) {
        return Err(format!(
            "refusing to terminate internal Anix MCP helper PID {target_pid}"
        ));
    }

    // Walk upwards to verify strict ancestry under at least one allowed root.
    let mut cur = target_entry.ppid;
    let mut seen_up: HashSet<u32> = HashSet::from([target_pid]);
    let mut matched_root = false;
    while cur > 1 && seen_up.insert(cur) {
        if root_set.contains(&cur) {
            matched_root = true;
            break;
        }
        if protected_pids.contains(&cur) {
            break;
        }
        match by_pid.get(&cur) {
            Some(parent) => cur = parent.ppid,
            None => break,
        }
    }
    if !matched_root {
        return Err(format!(
            "PID {target_pid} is not a managed descendant of the permitted Anix runtime roots"
        ));
    }

    // Collect `target_pid` and all its descendants (BFS, then reversed so children die first).
    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in all {
        if entry.ppid != 0 && entry.ppid != entry.pid {
            children_map.entry(entry.ppid).or_default().push(entry.pid);
        }
    }
    let mut order: Vec<u32> = Vec::new();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<u32> = VecDeque::new();
    queue.push_back(target_pid);
    visited.insert(target_pid);

    while let Some(pid) = queue.pop_front() {
        order.push(pid);
        if let Some(kids) = children_map.get(&pid) {
            for &k in kids {
                if !root_set.contains(&k) && !protected_pids.contains(&k) && visited.insert(k) {
                    queue.push_back(k);
                }
            }
        }
    }
    order.reverse();
    Ok(order)
}

/// Safely terminate `target_pid` and all of its nested descendants after verifying strict
/// ownership under `allowed_roots`.
pub fn kill_scoped_descendant(
    allowed_roots: &[u32],
    protected_pids: &HashSet<u32>,
    target_pid: u32,
    force: bool,
) -> Result<KillSubtreeResult, String> {
    let all = snapshot_os_processes();
    let subtree = resolve_killable_subtree(&all, allowed_roots, protected_pids, target_pid)?;
    signal_subtree(&subtree, target_pid, force)
}

#[cfg(unix)]
fn signal_subtree(
    subtree_pids: &[u32],
    target_pid: u32,
    force: bool,
) -> Result<KillSubtreeResult, String> {
    let first_sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    let mut signaled = Vec::new();
    for &pid in subtree_pids {
        // SAFETY: `libc::kill` on a validated positive managed descendant PID.
        let rc = unsafe { libc::kill(pid as libc::pid_t, first_sig) };
        if rc == 0 {
            signaled.push(pid);
        }
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if !super::pid_is_alive(target_pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if force && super::pid_is_alive(target_pid) {
        for &pid in subtree_pids {
            // SAFETY: follow-up `SIGKILL` on verified subtree PIDs.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Ok(KillSubtreeResult {
        target_pid,
        signaled_pids: signaled,
        alive_after: super::pid_is_alive(target_pid),
        force,
    })
}

#[cfg(windows)]
fn signal_subtree(
    subtree_pids: &[u32],
    target_pid: u32,
    force: bool,
) -> Result<KillSubtreeResult, String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

    let mut signaled = Vec::new();
    for &pid in subtree_pids {
        // SAFETY: Opening verified managed descendant PID for termination and closing handle.
        let h = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if !h.is_null() {
            let ok = unsafe { TerminateProcess(h, 1) };
            unsafe {
                CloseHandle(h);
            }
            if ok != 0 {
                signaled.push(pid);
            }
        }
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if !super::pid_is_alive(target_pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(KillSubtreeResult {
        target_pid,
        signaled_pids: signaled,
        alive_after: super::pid_is_alive(target_pid),
        force,
    })
}

/// Snapshot all visible OS processes on demand.
pub fn snapshot_os_processes() -> Vec<OsProcessEntry> {
    #[cfg(target_os = "linux")]
    {
        snapshot_linux_proc()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        snapshot_bsd_ps()
    }
    #[cfg(windows)]
    {
        snapshot_windows_cim()
    }
}

#[cfg(target_os = "linux")]
fn snapshot_linux_proc() -> Vec<OsProcessEntry> {
    use std::fs;

    let uptime_secs: f64 = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);
    // SAFETY: `sysconf` with `_SC_CLK_TCK` / `_SC_PAGESIZE` is always safe on Linux.
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let page_kb = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64) / 1024;

    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for de in entries.filter_map(|e| e.ok()) {
        let fname = de.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let base = de.path();
        let Ok(stat_raw) = fs::read_to_string(base.join("stat")) else {
            continue;
        };
        let Some(open_paren) = stat_raw.find('(') else {
            continue;
        };
        let Some(close_paren) = stat_raw.rfind(')') else {
            continue;
        };
        if close_paren <= open_paren || close_paren + 2 >= stat_raw.len() {
            continue;
        }
        let comm = stat_raw[open_paren + 1..close_paren].to_owned();
        let fields: Vec<&str> = stat_raw[close_paren + 2..].split_whitespace().collect();
        // Fields after `)`: 0=state, 1=ppid, 2=pgrp, ..., 11=utime, 12=stime, ..., 19=starttime, 21=rss
        if fields.len() < 22 {
            continue;
        }
        let state = fields[0].to_owned();
        let ppid = fields[1].parse::<u32>().unwrap_or(0);
        let pgid = fields[2].parse::<u32>().ok();
        let utime = fields[11].parse::<u64>().unwrap_or(0) as f64;
        let stime = fields[12].parse::<u64>().unwrap_or(0) as f64;
        let starttime = fields[19].parse::<u64>().unwrap_or(0) as f64;
        let rss_pages = fields[21].parse::<i64>().unwrap_or(0).max(0) as u64;
        let rss_kb = rss_pages.saturating_mul(page_kb);

        let elapsed_f = (uptime_secs - (starttime / clk_tck)).max(0.0);
        let elapsed_secs = elapsed_f as u64;
        let cpu_pct = if elapsed_f >= 1.0 {
            (((utime + stime) / clk_tck) / elapsed_f * 100.0) as f32
        } else {
            0.0
        };

        let cmdline = fs::read(base.join("cmdline"))
            .ok()
            .map(|bytes| {
                let text = bytes
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ");
                truncate_cmdline(&text, 2048)
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| comm.clone());

        let cwd = fs::read_link(base.join("cwd"))
            .ok()
            .map(|p| p.display().to_string());

        out.push(OsProcessEntry {
            pid,
            ppid,
            pgid,
            name: comm,
            cmdline,
            cwd,
            elapsed_secs,
            rss_kb,
            cpu_pct,
            state,
        });
    }
    out
}

#[cfg(all(unix, not(target_os = "linux")))]
fn snapshot_bsd_ps() -> Vec<OsProcessEntry> {
    use std::process::{Command, Stdio};

    let Ok(output) = Command::new("/bin/ps")
        .args([
            "-ax",
            "-o",
            "pid=,ppid=,pgid=,pcpu=,rss=,etime=,stat=,command=",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_bsd_ps_output(&stdout)
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn parse_bsd_ps_output(stdout: &str) -> Vec<OsProcessEntry> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Split into 7 whitespace tokens + remainder command string.
        let mut rest = trimmed;
        let mut cols = [""; 7];
        let mut ok = true;
        for slot in &mut cols {
            rest = rest.trim_start();
            let Some(pos) = rest.find(char::is_whitespace) else {
                ok = false;
                break;
            };
            *slot = &rest[..pos];
            rest = &rest[pos..];
        }
        if !ok {
            continue;
        }
        let cmdline = truncate_cmdline(rest.trim(), 2048);
        let Ok(pid) = cols[0].parse::<u32>() else {
            continue;
        };
        let ppid = cols[1].parse::<u32>().unwrap_or(0);
        let pgid = cols[2].parse::<u32>().ok();
        let cpu_pct = cols[3].parse::<f32>().unwrap_or(0.0);
        let rss_kb = cols[4].parse::<u64>().unwrap_or(0);
        let elapsed_secs = parse_ps_etime_secs(cols[5]);
        let state = cols[6].to_owned();
        let first_arg = cmdline.split_whitespace().next().unwrap_or("");
        let name = first_arg
            .rsplit('/')
            .next()
            .unwrap_or(first_arg)
            .trim_start_matches('-')
            .to_owned();

        out.push(OsProcessEntry {
            pid,
            ppid,
            pgid,
            name,
            cmdline,
            cwd: None,
            elapsed_secs,
            rss_kb,
            cpu_pct,
            state,
        });
    }
    out
}

/// Parse POSIX/BSD `ps` `etime` (`[[dd-]hh:]mm:ss`) into seconds.
pub fn parse_ps_etime_secs(raw: &str) -> u64 {
    let s = raw.trim();
    let (days, hms) = match s.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().unwrap_or(0), rest),
        None => (0, s),
    };
    let parts: Vec<u64> = hms
        .split(':')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect();
    let secs = match parts.as_slice() {
        [m, sec] => m.saturating_mul(60).saturating_add(*sec),
        [h, m, sec] => h
            .saturating_mul(3600)
            .saturating_add(m.saturating_mul(60))
            .saturating_add(*sec),
        [sec] => *sec,
        _ => 0,
    };
    days.saturating_mul(86_400).saturating_add(secs)
}

#[cfg(windows)]
fn snapshot_windows_cim() -> Vec<OsProcessEntry> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let ps_cmd = "Get-CimInstance Win32_Process | ForEach-Object { $age = 0; if ($_.CreationDate) { $age = [int][Math]::Max(0, ((Get-Date) - $_.CreationDate).TotalSeconds) }; [PSCustomObject]@{ pid=$_.ProcessId; ppid=$_.ParentProcessId; name=$_.Name; cmd=$_.CommandLine; rss=[uint64]([Math]::Floor($_.WorkingSetSize / 1024)); age=$age } } | ConvertTo-Json -Compress";
    let Ok(output) = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
        return Vec::new();
    };
    let items: Vec<&serde_json::Value> = match &val {
        serde_json::Value::Array(arr) => arr.iter().collect(),
        serde_json::Value::Object(_) => vec![&val],
        _ => return Vec::new(),
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(pid) = item.get("pid").and_then(|v| v.as_u64()).map(|v| v as u32) else {
            continue;
        };
        let ppid = item.get("ppid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let cmdline = item
            .get("cmd")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| truncate_cmdline(s, 2048))
            .unwrap_or_else(|| name.clone());
        let rss_kb = item.get("rss").and_then(|v| v.as_u64()).unwrap_or(0);
        let elapsed_secs = item.get("age").and_then(|v| v.as_u64()).unwrap_or(0);
        out.push(OsProcessEntry {
            pid,
            ppid,
            pgid: None,
            name,
            cmdline,
            cwd: None,
            elapsed_secs,
            rss_kb,
            cpu_pct: 0.0,
            state: "R".to_owned(),
        });
    }
    out
}

fn truncate_cmdline(raw: &str, max_chars: usize) -> String {
    let mut out: String = raw.chars().take(max_chars).collect();
    if raw.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_proc(
        pid: u32,
        ppid: u32,
        name: &str,
        cmdline: &str,
        elapsed_secs: u64,
    ) -> OsProcessEntry {
        OsProcessEntry {
            pid,
            ppid,
            pgid: Some(pid),
            name: name.to_owned(),
            cmdline: cmdline.to_owned(),
            cwd: None,
            elapsed_secs,
            rss_kb: 1024,
            cpu_pct: 1.5,
            state: "S".to_owned(),
        }
    }

    #[test]
    fn parses_bsd_ps_output_and_etime_formats() {
        assert_eq!(parse_ps_etime_secs("05:12"), 312);
        assert_eq!(parse_ps_etime_secs("01:09:53"), 4193);
        assert_eq!(
            parse_ps_etime_secs("2-03:04:05"),
            2 * 86400 + 3 * 3600 + 4 * 60 + 5
        );

        let sample = "52466 51988 52466  0.0  4096 01:09:53 SNs+ zsh -c echo \"=== MAC SPOTLIGHT & FIND ===\"\n52476 52466 52466  1.2  8192 01:09:51 SN+  find /Users/wenl -maxdepth 4\n";
        let rows = parse_bsd_ps_output(sample);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pid, 52466);
        assert_eq!(rows[0].ppid, 51988);
        assert_eq!(rows[0].elapsed_secs, 4193);
        assert_eq!(rows[0].name, "zsh");
        assert_eq!(rows[1].pid, 52476);
        assert_eq!(rows[1].rss_kb, 8192);
    }

    #[test]
    fn groups_descendants_matches_cmd_and_enforces_kill_boundaries() {
        let all = vec![
            mk_proc(
                67205,
                1,
                "anix-agent",
                "/usr/local/bin/anix-agent daemon",
                9000,
            ),
            mk_proc(
                51988,
                67205,
                "agy",
                "/Users/wenl/.local/bin/agy acp --stdio",
                4500,
            ),
            mk_proc(
                52001,
                51988,
                "anix-agent",
                "/Users/wenl/.local/bin/anix-agent acp mcp",
                4490,
            ),
            mk_proc(
                52466,
                51988,
                "zsh",
                "zsh -c echo \"=== MAC SPOTLIGHT & FIND ===\"\\012find /Users/wenl",
                4193,
            ),
            mk_proc(52476, 52466, "find", "find /Users/wenl -maxdepth 4", 4191),
            mk_proc(52477, 52466, "head", "head -n 30", 4191),
            mk_proc(99999, 1, "unrelated", "/usr/bin/sleep 999", 500),
        ];

        let trees = collect_descendant_trees(&all, &[51988], &HashSet::from([67205]));
        assert_eq!(trees.len(), 2);
        let hung = trees.iter().find(|t| t.pid == 52466).unwrap();
        assert!(!hung.is_helper);
        assert_eq!(hung.children.len(), 2);
        assert_eq!(hung.total_rss_kb, 3072);
        assert_eq!(
            hung.active_child_cmdline.as_deref(),
            Some("find /Users/wenl -maxdepth 4")
        );
        let helper = trees.iter().find(|t| t.pid == 52001).unwrap();
        assert!(helper.is_helper);

        assert!(
            score_cmd_match(
                &hung.cmdline,
                "echo \"=== MAC SPOTLIGHT & FIND ===\"\nmdfind foo\nfind /Users/wenl"
            ) >= 80
        );

        let protected = HashSet::from([67205, 51988]);
        // Allowed: killing the hung shell kills children deepest-first before the shell itself.
        let subtree = resolve_killable_subtree(&all, &[51988], &protected, 52466).unwrap();
        assert_eq!(subtree.last().copied(), Some(52466));
        assert!(subtree.contains(&52476));
        assert!(subtree.contains(&52477));
        assert!(!subtree.contains(&51988));

        // Denied: killing root mux, daemon, MCP helper, or unrelated PID.
        assert!(resolve_killable_subtree(&all, &[51988], &protected, 51988).is_err());
        assert!(resolve_killable_subtree(&all, &[51988], &protected, 67205).is_err());
        assert!(resolve_killable_subtree(&all, &[51988], &protected, 52001).is_err());
        assert!(resolve_killable_subtree(&all, &[51988], &protected, 99999).is_err());
    }
}
