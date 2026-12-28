import { describe, expect, it } from 'bun:test';
import {
  projectBotChat,
  projectBotNativeTimeline,
  projectBotPureChat,
} from '../src/lib/botChatProjection';
import type { BotMessageDto, SessionSnapshot } from '../src/types';

function makeSnapshot(items: SessionSnapshot['timeline']['items'], busy = false): SessionSnapshot {
  return {
    session_id: 's-live',
    title: '[bot] Helper',
    cwd: '/workspace',
    persisted: true,
    focused_worker: 'main',
    policy: 'auto',
    capabilities: {
      kind: { type: 'native_anix' },
      supports_wal_tree: true,
      supports_rewind: true,
      supports_fork: true,
      supports_compact: true,
      supports_worktree_isolation: false,
      available_models: [],
    },
    workers: [
      {
        worker_id: 'main',
        alive: true,
        busy,
        compacting: false,
        receiving_reasoning: false,
        provider: 'test',
        model: 'test-model',
        session_usage: { input_tokens: 0, output_tokens: 0 },
        total_turns: 1,
        total_tools: 0,
        active_tools: [],
        plan_steps: [],
        active_holds_count: 0,
        active_subagents_count: 0,
      },
    ],
    pending_approvals: [],
    timeline: {
      seq: items.length,
      items,
      truncated: false,
    },
  };
}

describe('projectBotPureChat', () => {
  it('stays silent by default (hiding raw assistant_message) and interleaves multiple mid-turn bot say messages chronologically', () => {
    const snap = makeSnapshot([
      {
        seq: 1,
        id: 'bg-u1',
        ts: '2026-12-27T01:00:00Z',
        kind: 'user_message',
        worker_id: 'main',
        text: '[Bot Wakeup Event]\nCheck inbox',
        origin: { kind: 'workflow', run_id: 'bot:curator', step: 'ev_1' },
      },
      {
        seq: 2,
        id: 'bg-t1',
        ts: '2026-12-27T01:00:01Z',
        kind: 'tool_call',
        worker_id: 'main',
        tool_call_id: 'tc1',
        name: 'shell',
        cmd: 'ls /shared',
      },
      {
        seq: 3,
        id: 'bg-a1',
        ts: '2026-12-27T01:00:02Z',
        kind: 'assistant_message',
        worker_id: 'main',
        text: 'Nothing in /shared, staying silent.',
      },
      {
        seq: 4,
        id: 'hu-1',
        ts: '2026-12-27T02:00:00Z',
        kind: 'user_message',
        worker_id: 'main',
        text: 'hi, any updates?',
        origin: { kind: 'human' },
      },
      {
        seq: 5,
        id: 'hu-r1',
        ts: '2026-12-27T02:00:01Z',
        kind: 'reasoning',
        worker_id: 'main',
        text: 'Let me check quickly...',
      },
      {
        seq: 6,
        id: 'hu-t1',
        ts: '2026-12-27T02:00:03Z',
        kind: 'tool_call',
        worker_id: 'main',
        tool_call_id: 'tc2',
        name: 'shell',
        cmd: 'anix-agent bot say curator "Got it, checking logs now..."',
      },
      {
        seq: 7,
        id: 'hu-a2',
        ts: '2026-12-27T02:00:10Z',
        kind: 'assistant_message',
        worker_id: 'main',
        text: 'Internal summary that must NEVER leak into clean Bot chat.',
      },
    ]);

    const botMessages: BotMessageDto[] = [
      {
        id: 'bm_ack',
        bot_id: 'curator',
        kind: 'proactive',
        text: 'Got it, checking logs now...',
        level: 'ambient',
        created_at_unix: 1798336803,
        ts: '2026-12-27T02:00:03Z',
      },
      {
        id: 'bm_1',
        bot_id: 'curator',
        kind: 'proactive',
        title: 'Weekly digest ready',
        text: 'Found 3 new meeting recordings and drafted the summary.',
        level: 'ambient',
        goal_id: 'g_123',
        created_at_unix: 1798338000,
        ts: '2026-12-27T03:00:00Z',
      },
    ];

    const res = projectBotPureChat(botMessages, snap);
    expect(res.hiddenBackgroundTurns).toBe(1);
    // Raw assistant_message is suppressed; only human prompt + explicit bot say messages appear!
    expect(res.entries.map((e) => e.kind)).toEqual(['user', 'proactive', 'proactive']);
    expect(res.entries[0].text).toBe('hi, any updates?');
    expect(res.entries[1].text).toBe('Got it, checking logs now...');
    expect(res.entries[2].text).toBe('Found 3 new meeting recordings and drafted the summary.');
  });

  it('keeps silent direct turns completely clean without leaking raw output', () => {
    const snap = makeSnapshot(
      [
        {
          seq: 1,
          id: 'hu-1',
          ts: '2026-12-27T02:00:00Z',
          kind: 'user_message',
          worker_id: 'main',
          text: 'ping',
          origin: { kind: 'human' },
        },
        {
          seq: 2,
          id: 'hu-a1',
          ts: '2026-12-27T02:00:02Z',
          kind: 'assistant_message',
          worker_id: 'main',
          text: 'Internal thought without bot say.',
        },
      ],
      false,
    );

    const res = projectBotPureChat([], snap);
    expect(res.entries.map((e) => e.kind)).toEqual(['user']);
    expect(res.showWorkingIndicator).toBe(false);
  });

  it('preserves archived pre-rollover conversation seamlessly before live session messages', () => {
    const botMessages: BotMessageDto[] = [
      {
        id: 'bm_u1',
        bot_id: 'main',
        kind: 'archive_user',
        text: 'Old question',
        created_at_unix: 100,
        ts: '2026-12-26T10:00:00Z',
      },
      {
        id: 'bm_a1',
        bot_id: 'main',
        kind: 'archive_assistant',
        text: 'Old final answer',
        created_at_unix: 101,
        ts: '2026-12-26T10:00:10Z',
      },
      {
        id: 'bm_roll',
        bot_id: 'main',
        kind: 'rollover',
        text: 'Started fresh working session',
        previous_session_id: 's-old',
        session_id: 's-live',
        created_at_unix: 102,
        ts: '2026-12-26T11:00:00Z',
      },
    ];

    const snap = makeSnapshot([
      {
        seq: 1,
        id: 'u-new',
        ts: '2026-12-27T01:00:00Z',
        kind: 'user_message',
        worker_id: 'main',
        text: 'Continue our work',
        origin: { kind: 'human' },
      },
    ], true);

    const res = projectBotPureChat(botMessages, snap);
    expect(res.entries.map((e) => e.kind)).toEqual(['user', 'assistant', 'rollover', 'user']);
    expect(res.showWorkingIndicator).toBe(true);
    expect(res.workingInBackground).toBe(false);
  });

  it('preserves human steering messages injected into active background workflow turns (legacy fallback)', () => {
    const snap = makeSnapshot([
      {
        seq: 1,
        id: 'bg-wf-1',
        ts: '2026-12-28T10:00:00Z',
        kind: 'user_message',
        worker_id: 'main',
        text: '[Bot Wakeup Event]\nscheduled check',
        origin: { kind: 'workflow', run_id: 'bot:hm-opt', step: 'ev_1' },
      },
      {
        seq: 2,
        id: 'msg-83',
        ts: '2026-12-28T10:00:05Z',
        kind: 'user_message',
        worker_id: 'main',
        text: 'stop optimizing and report metrics now',
        origin: { kind: 'human' },
        steering: true,
      },
      {
        seq: 3,
        id: 'bg-a1',
        ts: '2026-12-28T10:00:09Z',
        kind: 'assistant_message',
        worker_id: 'main',
        text: 'internal only',
      },
    ]);

    const res = projectBotPureChat([], snap);
    expect(res.hiddenBackgroundTurns).toBe(1);
    expect(res.entries.map((e) => e.kind)).toEqual(['user']);
    expect(res.entries[0]?.text).toBe('stop optimizing and report metrics now');
  });

  it('projects native server-filtered view=bot_pure snapshots in a single pass preserving exact item IDs', () => {
    const snap = makeSnapshot([
      {
        seq: 1,
        id: 'rollover-1',
        ts: '2026-12-28T10:00:00Z',
        kind: 'bot_rollover',
        from_session_id: 's-prev',
        note: 'Fresh shift',
      },
      {
        seq: 2,
        id: 'msg-83',
        ts: '2026-12-28T10:01:00Z',
        kind: 'user_message',
        worker_id: 'main',
        text: 'steered prompt',
        origin: { kind: 'human' },
        steering: true,
      },
      {
        seq: 3,
        id: 'botsay-bm_99',
        ts: '2026-12-28T10:01:04Z',
        kind: 'bot_say',
        message_id: 'bm_99',
        text: 'Got it, metrics attached.',
        title: 'Metrics',
        level: 'interrupt',
        goal_id: 'g_42',
      },
    ]);
    snap.timeline.view = 'bot_pure';

    const res = projectBotChat([], snap);
    expect(res).toEqual(projectBotNativeTimeline(snap));
    expect(res.entries.map((e) => [e.kind, e.id])).toEqual([
      ['rollover', 'rollover-1'],
      ['user', 'msg-83'],
      ['proactive', 'botsay-bm_99'],
    ]);
    const proactive = res.entries[2];
    expect(proactive?.kind === 'proactive' ? proactive.goalId : null).toBe('g_42');
    expect(proactive?.kind === 'proactive' ? proactive.title : null).toBe('Metrics');
  });
});
