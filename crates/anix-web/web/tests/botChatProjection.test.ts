import { describe, expect, it } from 'bun:test';
import { projectBotPureChat } from '../src/lib/botChatProjection';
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
  it('hides background workflow turns, reasoning, and tools while keeping pure human dialogue + proactive bot say', () => {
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
        id: 'hu-a1',
        ts: '2026-12-27T02:00:02Z',
        kind: 'assistant_message',
        worker_id: 'main',
        text: 'Let me run a quick command first.',
      },
      {
        seq: 7,
        id: 'hu-t1',
        ts: '2026-12-27T02:00:03Z',
        kind: 'tool_call',
        worker_id: 'main',
        tool_call_id: 'tc2',
        name: 'shell',
        cmd: 'ls',
      },
      {
        seq: 8,
        id: 'hu-a2',
        ts: '2026-12-27T02:00:04Z',
        kind: 'assistant_message',
        worker_id: 'main',
        text: 'All quiet — no new transcripts yet!',
      },
    ]);

    const botMessages: BotMessageDto[] = [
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
    expect(res.entries.map((e) => e.kind)).toEqual(['user', 'assistant', 'proactive']);
    expect(res.entries[0].text).toBe('hi, any updates?');
    // Only final assistant reply of human turn is kept, not intermediate narration.
    expect(res.entries[1].text).toBe('All quiet — no new transcripts yet!');
    expect(res.entries[2].text).toBe('Found 3 new meeting recordings and drafted the summary.');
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
});
