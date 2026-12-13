import { describe, expect, it } from 'bun:test';
import { formatShellOutput, parseShellToolCall, stripShellWrapper } from '../src/lib/shellTool';

describe('stripShellWrapper', () => {
  it('unwraps /bin/zsh -lc and bash -c wrappers while preserving inner command', () => {
    expect(stripShellWrapper('/bin/zsh -lc "git status -sb && echo \\"ok\\""')).toBe(
      'git status -sb && echo "ok"',
    );
    expect(stripShellWrapper("bash -c 'cargo test --workspace'")).toBe('cargo test --workspace');
    expect(stripShellWrapper('rg -n foo src')).toBe('rg -n foo src');
  });
});

describe('parseShellToolCall', () => {
  it('parses agy run_command parameters into clean command, summary, and chips', () => {
    const input = JSON.stringify({
      CommandLine: 'cargo test --workspace',
      BypassSandbox: true,
      IsDaemon: false,
      WaitMsBeforeAsync: 10000,
      NotificationTimeoutSeconds: 120,
      toolSummary: 'Run Rust unit tests',
    });
    const parsed = parseShellToolCall('run_command', 'cargo test --workspace', input);
    expect(parsed).not.toBeNull();
    expect(parsed?.command).toBe('cargo test --workspace');
    expect(parsed?.summary).toBe('Run Rust unit tests');
    expect(parsed?.unsandboxed).toBe(true);
    expect(parsed?.backgroundLabel).toBeUndefined();
    expect(parsed?.chips.map((c) => c.label)).toEqual(['unsandboxed', 'notify 120s', 'wait 10s']);
  });

  it('parses codex exec_command with /bin/zsh -lc wrapper, cwd, and unknown future vendor params', () => {
    const input = JSON.stringify({
      command: '/bin/zsh -lc "pwd\ngit status -sb"',
      cwd: '/Users/wenl/.local/share/anix/worktrees/sub-1',
      tty: true,
      login: true,
      max_output_tokens: 4000,
    });
    const parsed = parseShellToolCall('exec_command', '/bin/zsh -lc "pwd"', input);
    expect(parsed).not.toBeNull();
    expect(parsed?.command).toBe('pwd\ngit status -sb');
    expect(parsed?.commandFirstLine).toBe('pwd');
    expect(parsed?.cwd).toBe('/Users/wenl/.local/share/anix/worktrees/sub-1');
    expect(parsed?.chips.map((c) => c.label)).toEqual([
      '…/worktrees/sub-1',
      'tty',
      'login',
      'max_output_tokens: 4000',
    ]);
  });

  it('parses claude Bash background & timeout params cleanly', () => {
    const input = JSON.stringify({
      command: 'bun run dev',
      description: 'Start local dev server',
      timeout: 30000,
      run_in_background: true,
    });
    const parsed = parseShellToolCall('Bash', 'bun run dev', input);
    expect(parsed?.summary).toBe('Start local dev server');
    expect(parsed?.backgroundLabel).toBe('background');
    expect(parsed?.chips.map((c) => c.label)).toEqual(['background', 'timeout 30s']);
  });

  it('returns null for non-shell tools without shell command keys', () => {
    expect(
      parseShellToolCall('read_file', '/tmp/a.rs', JSON.stringify({ Path: '/tmp/a.rs', StartLine: 1 })),
    ).toBeNull();
  });
});

describe('formatShellOutput', () => {
  it('unwraps structured stdout/stderr JSON while keeping arbitrary JSON CLI output intact', () => {
    expect(formatShellOutput(JSON.stringify({ stdout: 'ok\n', stderr: 'warn' }))).toBe('ok\n\nwarn');
    expect(formatShellOutput('{"version":"1.0.0"}')).toBe('{"version":"1.0.0"}');
  });
});
