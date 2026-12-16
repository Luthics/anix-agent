//! OS launcher script tokenization, argument migration, and refresh detection shared by
//! `service.rs` across macOS LaunchAgents, Linux systemd units, and Windows startup `.vbs` scripts.

use std::path::{Path, PathBuf};

/// Tokenize a legacy OS launcher file (`.plist`, `.service`, or Windows `.vbs`) into an ordered
/// sequence of CLI arguments so upgrades can preserve user settings (`--bind`, `--no-auth`,
/// `--dev-ui`, `--cwd`) without manual reinstall.
pub(crate) fn tokenize_launcher_args(raw: &str) -> Vec<String> {
    // macOS plist XML: extract `<string>...</string>` elements inside `<array>...</array>`.
    if raw.contains("<plist") && raw.contains("<key>ProgramArguments</key>") {
        let mut out = Vec::new();
        let start = raw.find("<key>ProgramArguments</key>").unwrap_or(0);
        let slice = &raw[start..];
        let end = slice.find("</array>").unwrap_or(slice.len());
        let array_block = &slice[..end];
        let mut rest = array_block;
        while let Some(open) = rest.find("<string>") {
            let after_open = &rest[open + 8..];
            let Some(close) = after_open.find("</string>") else {
                break;
            };
            let val = after_open[..close]
                .replace("&quot;", "\"")
                .replace("&gt;", ">")
                .replace("&lt;", "<")
                .replace("&amp;", "&");
            out.push(val);
            rest = &after_open[close + 9..];
        }
        return out;
    }

    // Extract the command line payload from systemd `ExecStart=...` or Windows VBS `shell.Run "..."`.
    let cmdline = if let Some(line) = raw
        .lines()
        .find(|l| l.trim_start().starts_with("ExecStart="))
    {
        line.trim_start()
            .trim_start_matches("ExecStart=")
            .trim()
            .to_owned()
    } else if let Some(line) = raw.lines().find(|l| l.contains("shell.Run")) {
        // Unescape VBScript `""` -> `"` inside the first string literal passed to `shell.Run`.
        if let Some(first_q) = line.find('"') {
            let rest = &line[first_q + 1..];
            let body = rest.rsplit_once("\",").map(|(lhs, _)| lhs).unwrap_or(rest);
            body.replace("\"\"", "\"")
        } else {
            line.to_owned()
        }
    } else {
        raw.to_owned()
    };

    // Split shell-style quoted/unquoted tokens.
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = cmdline.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
            }
            '\\' if in_quotes && chars.peek() == Some(&'"') => {
                let _ = chars.next();
                cur.push('"');
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Extract an explicit `--socket <path>` / `--socket=<path>` argument from an installed OS launcher.
pub fn parse_launcher_socket(raw: &str) -> Option<PathBuf> {
    let tokens = tokenize_launcher_args(raw);
    let mut i = 0usize;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "--socket" => {
                if let Some(v) = tokens.get(i + 1)
                    && !v.trim().is_empty()
                {
                    return Some(PathBuf::from(v.trim()));
                }
            }
            arg if arg.starts_with("--socket=") => {
                let v = arg.trim_start_matches("--socket=").trim();
                if !v.is_empty() {
                    return Some(PathBuf::from(v));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Encode a Windows `.vbs` launcher as UTF-16LE with BOM so `wscript.exe` decodes non-ASCII
/// usernames/paths identically regardless of the Windows system ANSI code page.
pub fn encode_utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + s.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]);
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

pub fn launcher_text_needs_refresh(raw: &str, exe: &Path, log_marker: Option<&str>) -> bool {
    if !raw.contains("--service") {
        return true;
    }
    let exe_str = exe.display().to_string();
    if !exe_str.is_empty() && !raw.contains(&exe_str) {
        return true;
    }
    if let Some(marker) = log_marker
        && !raw.contains(marker)
    {
        return true;
    }
    false
}
