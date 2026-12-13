export interface ShellParamChip {
  key: string;
  label: string;
  title?: string;
  tone: 'default' | 'warn' | 'accent';
}

export interface ParsedShellTool {
  command: string;
  commandFirstLine: string;
  summary?: string;
  cwd?: string;
  unsandboxed: boolean;
  backgroundLabel?: string;
  chips: ShellParamChip[];
}

const SHELL_TOOL_RE =
  /^(shell|bash|msh|execute|exec_command|run_command|run_shell_command|shell_command|terminal)$/i;

export function isShellToolName(name: string): boolean {
  return SHELL_TOOL_RE.test(name.trim());
}

/**
 * Normalize a human-readable tool summary into a crisp single-line label for row/group headers.
 */
export function compactToolSummary(raw: string, maxChars = 96): string {
  const clean = raw.replace(/\s+/g, ' ').trim();
  if (!clean) return '';
  return clean.length > maxChars ? `${clean.slice(0, maxChars - 1)}…` : clean;
}

/**
 * Extract an explicit `toolSummary` string from any tool's JSON input payload.
 */
export function extractToolSummary(input?: string | null): string | null {
  const trimmed = input?.trim();
  if (!trimmed || !trimmed.startsWith('{')) return null;
  try {
    const parsed = JSON.parse(trimmed);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null;
    const raw = (parsed as Record<string, unknown>).toolSummary;
    if (typeof raw !== 'string') return null;
    const clean = compactToolSummary(raw);
    return clean || null;
  } catch {
    return null;
  }
}

/**
 * Strip redundant login/shell wrappers (`/bin/zsh -lc "..."`, `bash -c '...'`) so
 * command previews and CMD blocks show the actual user command cleanly.
 */
export function stripShellWrapper(command: string): string {
  const trimmed = command.trim();
  const match = /^(?:\/(?:[^\s/]+\/)*)?(?:bash|zsh|sh|dash|fish)\s+(-[lci]+)\s+([\s\S]+)$/.exec(
    trimmed,
  );
  if (!match) return trimmed;
  const flag = match[1] ?? '';
  if (!flag.includes('c')) return trimmed;
  const rest = (match[2] ?? '').trim();
  if (!rest || rest.startsWith('-')) return trimmed;

  if (rest.length >= 2 && rest.startsWith("'") && rest.endsWith("'")) {
    const inner = rest.slice(1, -1);
    if (!inner.includes("'")) return inner;
  }
  if (rest.length >= 2 && rest.startsWith('"') && rest.endsWith('"')) {
    const inner = rest.slice(1, -1);
    let out = '';
    let valid = true;
    for (let i = 0; i < inner.length; i++) {
      const c = inner[i];
      if (c === '\\' && i + 1 < inner.length) {
        const next = inner[++i];
        if (next === '\n') continue;
        if (next === '$' || next === '`' || next === '"' || next === '\\') {
          out += next;
        } else {
          out += `\\${next}`;
        }
      } else if (c === '"') {
        valid = false;
        break;
      } else {
        out += c;
      }
    }
    if (valid) return out;
  }
  return rest;
}

function unwrapCommandValue(val: unknown): string | null {
  if (typeof val === 'string') {
    const t = val.trim();
    return t ? stripShellWrapper(t) : null;
  }
  if (Array.isArray(val)) {
    const strs = val.filter((v): v is string => typeof v === 'string');
    if (strs.length === 0) return null;
    if (strs.length === 3) {
      const bin = strs[0].split('/').pop() ?? strs[0];
      if (
        /^(bash|zsh|sh|dash|fish)$/.test(bin) &&
        /^-[lci]+$/.test(strs[1]) &&
        strs[1].includes('c')
      ) {
        return strs[2].trim();
      }
    }
    return stripShellWrapper(strs.join(' '));
  }
  return null;
}

function fmtMsOrSec(ms: number): string {
  if (ms >= 1000 && ms % 1000 === 0) return `${ms / 1000}s`;
  if (ms >= 1000) return `${(ms / 1000).toFixed(1)}s`;
  return `${ms}ms`;
}

function compactPath(raw: string): string {
  const clean = raw.replace(/\/+$/, '');
  if (clean.length <= 36) return clean || raw;
  const parts = clean.split('/').filter(Boolean);
  if (parts.length <= 2) return clean;
  return `…/${parts.slice(-2).join('/')}`;
}

function compactExtraValue(val: unknown): string | null {
  if (val === null || val === undefined || val === '' || val === false) return null;
  if (typeof val === 'boolean') return 'true';
  if (typeof val === 'number') return String(val);
  if (typeof val === 'string') {
    const t = val.trim().replace(/\s+/g, ' ');
    if (!t) return null;
    return t.length > 44 ? `${t.slice(0, 41)}…` : t;
  }
  if (Array.isArray(val)) {
    if (val.length === 0) return null;
    if (val.every((x) => typeof x === 'string')) {
      const joined = val.join(' ');
      return joined.length > 44 ? `${joined.slice(0, 41)}…` : joined;
    }
    return `${val.length} items`;
  }
  if (typeof val === 'object') {
    const keys = Object.keys(val as Record<string, unknown>);
    if (keys.length === 0) return null;
    return `{${keys.slice(0, 3).join(', ')}${keys.length > 3 ? ', …' : ''}}`;
  }
  return null;
}

function firstNonEmptyLine(text: string): string {
  for (const line of text.split('\n')) {
    const t = line.trim();
    if (t) return t;
  }
  return text.trim();
}

function tryParseJsonObject(raw?: string | null): Record<string, unknown> | null {
  const trimmed = raw?.trim();
  if (!trimmed || !trimmed.startsWith('{')) return null;
  try {
    const parsed = JSON.parse(trimmed);
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      return parsed as Record<string, unknown>;
    }
  } catch {
    // Input may have been truncated at 4 KiB; fall back cleanly.
  }
  return null;
}

/**
 * Parse a shell tool call across ACP backends (`agy`, `codex-acp`, `claude-agent-acp`, `dsh`,
 * `gemini`, and native `anix`) into a clean command + structured parameter chips.
 */
export function parseShellToolCall(
  name: string,
  cmd?: string | null,
  input?: string | null,
): ParsedShellTool | null {
  const obj = tryParseJsonObject(input);
  const nameIsShell = isShellToolName(name);

  if (!obj) {
    if (!nameIsShell) return null;
    const rawCmd = (input?.trim() && !input.trim().startsWith('{') ? input.trim() : cmd?.trim()) || '';
    if (!rawCmd) return null;
    const unwrapped = stripShellWrapper(rawCmd);
    return {
      command: unwrapped,
      commandFirstLine: firstNonEmptyLine(unwrapped),
      unsandboxed: false,
      chips: [],
    };
  }

  let command: string | null = null;
  const consumed = new Set<string>();
  for (const k of ['CommandLine', 'command', 'cmd', 'script']) {
    if (k in obj) {
      consumed.add(k);
      if (command === null) {
        command = unwrapCommandValue(obj[k]);
      }
    }
  }
  if (!command) {
    if (!nameIsShell) return null;
    const fallback = cmd?.trim();
    if (!fallback) return null;
    command = stripShellWrapper(fallback);
  }

  // Summary / description
  let summary: string | undefined;
  for (const k of ['toolSummary', 'description', 'justification', 'reason']) {
    if (k in obj) {
      consumed.add(k);
      const val = typeof obj[k] === 'string' ? (obj[k] as string).trim() : '';
      if (val && !summary && val !== command) {
        summary = val;
      }
    }
  }

  const chips: ShellParamChip[] = [];

  // Sandbox bypass
  let unsandboxed = false;
  for (const k of ['BypassSandbox', 'bypassSandbox', 'dangerouslyDisableSandbox']) {
    if (k in obj) {
      consumed.add(k);
      if (obj[k] === true) unsandboxed = true;
    }
  }
  if ('sandbox_permissions' in obj) {
    consumed.add('sandbox_permissions');
    const sp = typeof obj.sandbox_permissions === 'string' ? obj.sandbox_permissions.trim() : '';
    if (sp && sp !== 'use_default') {
      unsandboxed = unsandboxed || sp.includes('escalated');
      chips.push({ key: 'sandbox_permissions', label: sp, tone: 'warn' });
    }
  }
  if (unsandboxed) {
    chips.push({
      key: 'unsandboxed',
      label: 'unsandboxed',
      title: 'Executed outside sandbox',
      tone: 'warn',
    });
  }

  // Background / daemon
  let backgroundLabel: string | undefined;
  for (const k of ['IsDaemon', 'isDaemon', 'run_in_background', 'background']) {
    if (k in obj) {
      consumed.add(k);
      if (obj[k] === true) {
        backgroundLabel = k.toLowerCase().includes('daemon') ? 'daemon' : 'background';
      }
    }
  }
  if (backgroundLabel) {
    chips.push({
      key: 'background',
      label: backgroundLabel,
      title: backgroundLabel === 'daemon' ? 'Long-running daemon process' : 'Background process',
      tone: 'accent',
    });
  }

  // Working directory
  let cwd: string | undefined;
  for (const k of ['cwd', 'Cwd', 'workdir', 'working_directory', 'dir_path', 'directory']) {
    if (k in obj) {
      consumed.add(k);
      const val = typeof obj[k] === 'string' ? (obj[k] as string).trim() : '';
      if (val && !cwd) cwd = val;
    }
  }
  if (cwd) {
    chips.push({
      key: 'cwd',
      label: compactPath(cwd),
      title: cwd,
      tone: 'default',
    });
  }

  // Additional permissions / network approval context
  if ('additionalPermissions' in obj) {
    consumed.add('additionalPermissions');
    const summaryVal = compactExtraValue(obj.additionalPermissions);
    if (summaryVal) {
      chips.push({
        key: 'additionalPermissions',
        label: `+perms ${summaryVal}`,
        title: JSON.stringify(obj.additionalPermissions),
        tone: 'warn',
      });
    }
  }
  if ('url' in obj && typeof obj.url === 'string' && obj.url.trim()) {
    consumed.add('url');
    chips.push({ key: 'url', label: obj.url.trim(), tone: 'warn' });
  }

  // Timing & timeout parameters
  if ('NotificationTimeoutSeconds' in obj) {
    consumed.add('NotificationTimeoutSeconds');
    if (typeof obj.NotificationTimeoutSeconds === 'number' && obj.NotificationTimeoutSeconds > 0) {
      chips.push({
        key: 'notify_timeout',
        label: `notify ${obj.NotificationTimeoutSeconds}s`,
        title: `NotificationTimeoutSeconds: ${obj.NotificationTimeoutSeconds}`,
        tone: 'default',
      });
    }
  }
  if ('timeout_sec' in obj) {
    consumed.add('timeout_sec');
    if (typeof obj.timeout_sec === 'number' && obj.timeout_sec >= 0) {
      chips.push({
        key: 'timeout_sec',
        label: obj.timeout_sec === 0 ? 'async (0s)' : `timeout ${obj.timeout_sec}s`,
        tone: 'default',
      });
    }
  }
  for (const k of ['timeout_ms', 'timeout']) {
    if (k in obj) {
      consumed.add(k);
      const n = obj[k];
      if (typeof n === 'number' && n > 0) {
        chips.push({
          key: k,
          label: `timeout ${fmtMsOrSec(n)}`,
          tone: 'default',
        });
      }
    }
  }
  if ('WaitMsBeforeAsync' in obj) {
    consumed.add('WaitMsBeforeAsync');
    if (typeof obj.WaitMsBeforeAsync === 'number' && obj.WaitMsBeforeAsync > 0) {
      chips.push({
        key: 'wait',
        label: `wait ${fmtMsOrSec(obj.WaitMsBeforeAsync)}`,
        title: `WaitMsBeforeAsync: ${obj.WaitMsBeforeAsync}ms`,
        tone: 'default',
      });
    }
  }
  if ('kill_on_timeout' in obj) {
    consumed.add('kill_on_timeout');
    if (obj.kill_on_timeout === true) {
      chips.push({ key: 'kill_on_timeout', label: 'kill on timeout', tone: 'default' });
    }
  }

  // Shell & TTY
  if ('shell' in obj) {
    consumed.add('shell');
    const sh = typeof obj.shell === 'string' ? obj.shell.trim() : '';
    if (sh) {
      chips.push({ key: 'shell', label: `shell: ${sh}`, tone: 'default' });
    }
  }
  if ('tty' in obj) {
    consumed.add('tty');
    if (obj.tty === true) {
      chips.push({ key: 'tty', label: 'tty', tone: 'default' });
    }
  }

  // Preserve ANY remaining unknown extra vendor parameters cleanly so nothing is hidden!
  for (const [k, v] of Object.entries(obj)) {
    if (consumed.has(k)) continue;
    const formatted = compactExtraValue(v);
    if (!formatted) continue;
    chips.push({
      key: `extra:${k}`,
      label: formatted === 'true' ? k : `${k}: ${formatted}`,
      title: typeof v === 'string' ? v : JSON.stringify(v),
      tone: 'default',
    });
  }

  return {
    command,
    commandFirstLine: firstNonEmptyLine(command),
    summary,
    cwd,
    unsandboxed,
    backgroundLabel,
    chips,
  };
}

/**
 * Unwrap legacy structured JSON shell output objects (`{ stdout, stderr, output }`) into readable
 * terminal text while leaving normal plain-text outputs untouched.
 */
export function formatShellOutput(raw?: string | null): string {
  if (!raw) return '';
  const trimmed = raw.trim();
  if (!trimmed.startsWith('{')) return raw;
  try {
    const parsed = JSON.parse(trimmed);
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      const obj = parsed as Record<string, unknown>;
      const stdout =
        typeof obj.stdout === 'string'
          ? obj.stdout
          : typeof obj.output === 'string'
            ? obj.output
            : typeof obj.aggregatedOutput === 'string'
              ? obj.aggregatedOutput
              : null;
      const stderr = typeof obj.stderr === 'string' ? obj.stderr : null;
      if (stdout !== null || stderr !== null) {
        return [stdout, stderr].filter((s): s is string => Boolean(s && s.length > 0)).join('\n');
      }
    }
  } catch {
    // Plain text that happens to start with `{` (e.g. JSON CLI output).
  }
  return raw;
}
