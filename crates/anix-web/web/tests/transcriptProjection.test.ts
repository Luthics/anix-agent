import { describe, expect, test } from 'bun:test';
import {
  classifyToolName,
  composeClosedSummary,
  findProjectedRowIndexForItem,
  projectTimelineRows,
} from '../src/lib/transcriptProjection';
import type { TimelineItem } from '../src/types';

let seqCounter = 1;
function base(id: string) {
  return { seq: seqCounter++, id, ts: '2026-12-13T04:00:00Z' };
}

function userMsg(id: string, text: string, steering = false): TimelineItem {
  return { ...base(id), kind: 'user_message', worker_id: 'main', text, steering };
}

function reasoning(id: string, text: string, streaming = false): TimelineItem {
  return { ...base(id), kind: 'reasoning', worker_id: 'main', text, streaming };
}

function tool(
  id: string,
  name: string,
  cmd: string,
  opts: Partial<Extract<TimelineItem, { kind: 'tool_call' }>> = {},
): TimelineItem {
  return {
    ...base(id),
    kind: 'tool_call',
    tool_call_id: `call-${id}`,
    worker_id: 'main',
    name,
    cmd,
    exit_code: opts.running ? null : 0,
    duration_ms: opts.running ? null : 400,
    running: false,
    waiting: false,
    ...opts,
  };
}

function assistant(id: string, text: string, streaming = false): TimelineItem {
  return { ...base(id), kind: 'assistant_message', worker_id: 'main', text, streaming };
}

function notice(
  id: string,
  text: string,
  severity: Extract<TimelineItem, { kind: 'notice' }>['severity'] = 'info',
): TimelineItem {
  return { ...base(id), kind: 'notice', text, severity };
}

describe('classifyToolName & composeClosedSummary', () => {
  test('classifies native, ACP, and namespaced tool names accurately', () => {
    expect(classifyToolName('default_api:read_file')).toBe('read');
    expect(classifyToolName('view_file')).toBe('read');
    expect(classifyToolName('functions.exec_command')).toBe('commands');
    expect(classifyToolName('shell')).toBe('commands');
    expect(classifyToolName('replace_file_content')).toBe('edit');
    expect(classifyToolName('apply_patch')).toBe('edit');
    expect(classifyToolName('write_to_file')).toBe('write');
    expect(classifyToolName('grep_search')).toBe('search');
    expect(classifyToolName('search_web')).toBe('web_search');
    expect(classifyToolName('read_url_content')).toBe('web_fetch');
    expect(classifyToolName('invoke_subagent')).toBe('subagents');
    expect(classifyToolName('update_steps')).toBe('plan');
    expect(classifyToolName('ask_question')).toBe('questions');
    expect(classifyToolName('mcp__custom__frobnicate')).toBe('tools');
    expect(classifyToolName('shell', true)).toBe('questions');
  });

  test('composes concise closed summaries from chronological unique categories', () => {
    expect(composeClosedSummary([reasoning('r1', 'checking') as never])).toEqual({
      title: 'Thought',
      category: 'thinking',
    });

    const single = composeClosedSummary([
      tool('t1', 'read_file', 'a.rs') as never,
      tool('t2', 'read_file', 'b.rs') as never,
    ]);
    expect(single).toEqual({ title: 'Read files', category: 'read' });

    const two = composeClosedSummary([
      tool('t1', 'grep_search', 'foo') as never,
      tool('t2', 'edit_file', 'a.rs') as never,
    ]);
    expect(two).toEqual({ title: 'Searched code and edited files', category: 'search' });

    const four = composeClosedSummary([
      tool('t1', 'grep_search', 'foo') as never,
      tool('t2', 'read_file', 'a.rs') as never,
      tool('t3', 'edit_file', 'a.rs') as never,
      tool('t4', 'run_command', 'cargo test') as never,
    ]);
    expect(four).toEqual({ title: 'Searched code, read files, and more', category: 'search' });
  });
});

describe('projectTimelineRows', () => {
  const sampleCompletedTurn: TimelineItem[] = [
    userMsg('u1', 'Fix the bug'),
    reasoning('r1', 'Let me inspect the code first.'),
    tool('t1', 'read_file', 'src/main.rs', { duration_ms: 200 }),
    assistant('a1', 'Found the root cause, applying fix now.'),
    tool('t2', 'edit_file', 'src/main.rs', { duration_ms: 300 }),
    tool('t3', 'run_command', 'cargo test', { duration_ms: 1500 }),
    assistant('a2', 'All tests pass!'),
  ];

  test('detailed mode returns flat original items unchanged', () => {
    const rows = projectTimelineRows({
      items: sampleCompletedTurn,
      isBusy: false,
      mode: 'detailed',
      foldedReplies: 'all',
      expandedTurnIds: new Set(),
      expandedGroupIds: new Set(),
    });
    expect(rows.length).toBe(sampleCompletedTurn.length);
    expect(rows.every((r) => r.kind === 'item')).toBe(true);
  });

  test('compact & standard modes fold completed turn work while keeping all assistant replies by default', () => {
    for (const mode of ['compact', 'standard'] as const) {
      const rows = projectTimelineRows({
        items: sampleCompletedTurn,
        isBusy: false,
        mode,
        foldedReplies: 'all',
        expandedTurnIds: new Set(),
        expandedGroupIds: new Set(),
      });

      expect(rows.map((r) => r.kind)).toEqual(['item', 'turn_summary', 'item', 'item']);
      expect(rows[0].kind === 'item' && rows[0].item.id).toBe('u1');
      expect(rows[1].kind === 'turn_summary' && rows[1].title).toBe(
        'Read files, edited files, and ran commands',
      );
      expect(rows[1].kind === 'turn_summary' && rows[1].toolCount).toBe(3);
      expect(rows[1].kind === 'turn_summary' && rows[1].durationMs).toBe(2000);
      expect(rows[1].kind === 'turn_summary' && rows[1].open).toBe(false);
      expect(rows[2].kind === 'item' && rows[2].item.id).toBe('a1');
      expect(rows[3].kind === 'item' && rows[3].item.id).toBe('a2');
    }
  });

  test('foldedReplies=final keeps only the final assistant reply outside folded turn', () => {
    const rows = projectTimelineRows({
      items: sampleCompletedTurn,
      isBusy: false,
      mode: 'compact',
      foldedReplies: 'final',
      expandedTurnIds: new Set(),
      expandedGroupIds: new Set(),
    });

    expect(rows.map((r) => r.kind)).toEqual(['item', 'turn_summary', 'item']);
    expect(rows[2].kind === 'item' && rows[2].item.id).toBe('a2');
  });

  test('expanding a multi-burst completed turn reveals its process groups and intermediate replies in order', () => {
    const rows = projectTimelineRows({
      items: sampleCompletedTurn,
      isBusy: false,
      mode: 'compact',
      foldedReplies: 'final',
      expandedTurnIds: new Set(['turn:u1']),
      expandedGroupIds: new Set(),
    });

    expect(rows.map((r) => r.kind)).toEqual([
      'item', // u1
      'turn_summary', // open
      'process_group', // r1 + t1
      'item', // a1
      'process_group', // t2 + t3
      'item', // a2
    ]);
    expect(rows[1].kind === 'turn_summary' && rows[1].open).toBe(true);
    expect(rows[2].kind === 'process_group' && rows[2].groupKey).toBe('group:r1');
    expect(rows[4].kind === 'process_group' && rows[4].groupKey).toBe('group:t2');

    // Expanding group:t2 appends its individual items directly as virtualized nested rows
    const expanded = projectTimelineRows({
      items: sampleCompletedTurn,
      isBusy: false,
      mode: 'compact',
      foldedReplies: 'all',
      expandedTurnIds: new Set(['turn:u1']),
      expandedGroupIds: new Set(['group:t2']),
    });
    expect(expanded.map((r) => (r.kind === 'item' ? r.item.id : r.key))).toEqual([
      'u1',
      'turn:u1',
      'group:r1',
      'a1',
      'group:t2',
      't2',
      't3',
      'a2',
    ]);
  });

  test('expanding a single-burst completed turn exposes its items directly without double-click nesting', () => {
    const singleBurst: TimelineItem[] = [
      userMsg('u1', 'Read Cargo.toml'),
      reasoning('r1', 'Opening Cargo.toml'),
      tool('t1', 'read_file', 'Cargo.toml'),
      assistant('a1', 'Here are the dependencies.'),
    ];

    const collapsed = projectTimelineRows({
      items: singleBurst,
      isBusy: false,
      mode: 'compact',
      foldedReplies: 'all',
      expandedTurnIds: new Set(),
      expandedGroupIds: new Set(),
    });
    expect(collapsed.map((r) => r.kind)).toEqual(['item', 'turn_summary', 'item']);

    const expanded = projectTimelineRows({
      items: singleBurst,
      isBusy: false,
      mode: 'compact',
      foldedReplies: 'all',
      expandedTurnIds: new Set(['turn:u1']),
      expandedGroupIds: new Set(),
    });
    expect(expanded.map((r) => (r.kind === 'item' ? r.item.id : r.key))).toEqual([
      'u1',
      'turn:u1',
      'r1',
      't1',
      'a1',
    ]);
  });

  test('active/running turn is never folded into turn_summary and collapses active burst into live process_group', () => {
    const liveItems: TimelineItem[] = [
      userMsg('u1', 'Run tests'),
      reasoning('r1', 'Running cargo test suite...'),
      tool('t1', 'read_file', 'Cargo.toml'),
      tool('t2', 'run_command', 'cargo test --workspace', { running: true }),
    ];

    const rows = projectTimelineRows({
      items: liveItems,
      isBusy: true,
      mode: 'compact',
      foldedReplies: 'all',
      expandedTurnIds: new Set(),
      expandedGroupIds: new Set(),
    });

    expect(rows.map((r) => r.kind)).toEqual(['item', 'process_group']);
    const grp = rows[1];
    expect(grp.kind).toBe('process_group');
    if (grp.kind === 'process_group') {
      expect(grp.running).toBe(true);
      expect(grp.category).toBe('commands');
      expect(grp.liveTitle).toBe('Running commands');
      expect(grp.liveDetail).toBe('cargo test --workspace');
      expect(grp.toolCount).toBe(2);
      expect(grp.reasoningCount).toBe(1);
    }
  });

  test('error-only turn without assistant reply stays unfolded for immediate visibility', () => {
    const failedTurn: TimelineItem[] = [
      userMsg('u1', 'Deploy'),
      tool('t1', 'run_command', 'deploy.sh', { exit_code: 1 }),
      notice('n1', 'Worker terminated with error', 'error'),
    ];

    const rows = projectTimelineRows({
      items: failedTurn,
      isBusy: false,
      mode: 'compact',
      foldedReplies: 'all',
      expandedTurnIds: new Set(),
      expandedGroupIds: new Set(),
    });

    expect(rows.map((r) => r.kind)).toEqual(['item', 'process_group', 'item']);
    expect(rows[1].kind === 'process_group' && rows[1].failedCount).toBe(1);
  });

  test('promotes toolSummary to ProcessGroupRow liveTitle and single-tool closedTitle', () => {
    const pingInput = JSON.stringify({
      CommandLine: 'ping -c 2 -W 1000 192.168.50.134; ipconfig getifaddr en0',
      BypassSandbox: true,
      WaitMsBeforeAsync: 5000,
      toolSummary: 'Check camera LAN reachability',
    });
    const liveItems: TimelineItem[] = [
      userMsg('u1', 'Check camera'),
      tool('t1', 'run_command', 'ping -c 2 -W 1000 192.168.50.134', {
        input: pingInput,
        running: true,
      }),
    ];
    const liveRows = projectTimelineRows({
      items: liveItems,
      isBusy: true,
      mode: 'standard',
      foldedReplies: 'all',
      expandedTurnIds: new Set(),
      expandedGroupIds: new Set(),
    });
    const grp = liveRows[1];
    expect(grp.kind).toBe('process_group');
    if (grp.kind === 'process_group') {
      expect(grp.liveTitle).toBe('Check camera LAN reachability');
      expect(grp.liveDetail).toBe('ping -c 2 -W 1000 192.168.50.134; ipconfig getifaddr en0');
      expect(grp.closedTitle).toBe('Check camera LAN reachability');
    }
  });

  test('findProjectedRowIndexForItem locates folded member items for scroll anchoring', () => {
    const rows = projectTimelineRows({
      items: sampleCompletedTurn,
      isBusy: false,
      mode: 'compact',
      foldedReplies: 'all',
      expandedTurnIds: new Set(),
      expandedGroupIds: new Set(),
    });

    expect(findProjectedRowIndexForItem(rows, 'u1')).toBe(0);
    expect(findProjectedRowIndexForItem(rows, 't2')).toBe(1);
    expect(findProjectedRowIndexForItem(rows, 'a2')).toBe(3);
  });
});
