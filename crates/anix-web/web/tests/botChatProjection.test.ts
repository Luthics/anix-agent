import { describe, expect, it } from 'bun:test';
import { fetchBotDetail } from '../src/api';
import { computeBotWorkingState, isBotPureTimelineItem } from '../src/lib/botChatProjection';
import type { SessionSnapshot, TimelineItem } from '../src/types';

function makeSnapshot(items: TimelineItem[], busy = false): SessionSnapshot {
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
    acp_replay_pending: false,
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
      view: 'bot_pure',
    },
  };
}

describe('single-track Bot timeline helpers', () => {
  it('filters strictly to direct human messages (incl. steering), bot_say, and bot_rollover', () => {
    const items: TimelineItem[] = [
      {
        seq: 1,
        id: 'wf-1',
        ts: '2026-12-28T10:00:00Z',
        kind: 'user_message',
        worker_id: 'main',
        text: '[Bot Wakeup Event]',
        origin: { kind: 'workflow', run_id: 'bot:curator', step: 'ev_1' },
      },
      {
        seq: 2,
        id: 'tc-1',
        ts: '2026-12-28T10:00:01Z',
        kind: 'tool_call',
        worker_id: 'main',
        tool_call_id: 'tc1',
        name: 'shell',
        cmd: 'ls',
      },
      {
        seq: 3,
        id: 'as-1',
        ts: '2026-12-28T10:00:02Z',
        kind: 'assistant_message',
        worker_id: 'main',
        text: 'internal hidden output',
      },
      {
        seq: 4,
        id: 'rollover-1',
        ts: '2026-12-28T10:01:00Z',
        kind: 'bot_rollover',
        from_session_id: 's-prev',
        note: 'Fresh shift',
      },
      {
        seq: 5,
        id: 'msg-83',
        ts: '2026-12-28T10:02:00Z',
        kind: 'user_message',
        worker_id: 'main',
        text: 'steered mid-workflow',
        origin: { kind: 'human' },
        steering: true,
      },
      {
        seq: 6,
        id: 'botmsg-bm_1',
        ts: '2026-12-28T10:02:05Z',
        kind: 'bot_say',
        message_id: 'bm_1',
        text: 'Copy that!',
        level: 'ambient',
      },
    ];

    const pure = items.filter(isBotPureTimelineItem);
    expect(pure.map((it) => [it.kind, it.id])).toEqual([
      ['bot_rollover', 'rollover-1'],
      ['user_message', 'msg-83'],
      ['bot_say', 'botmsg-bm_1'],
    ]);
  });

  it('derives direct vs background working indicator state cleanly', () => {
    const idle = computeBotWorkingState(makeSnapshot([], false));
    expect(idle).toEqual({ showWorkingIndicator: false, workingInBackground: false });

    const directBusy = computeBotWorkingState(
      makeSnapshot(
        [
          {
            seq: 1,
            id: 'u1',
            ts: '2026-12-28T10:00:00Z',
            kind: 'user_message',
            worker_id: 'main',
            text: 'check status',
            origin: { kind: 'human' },
          },
        ],
        true,
      ),
    );
    expect(directBusy).toEqual({ showWorkingIndicator: true, workingInBackground: false });

    const bgBusy = computeBotWorkingState(
      makeSnapshot(
        [
          {
            seq: 1,
            id: 'botmsg-bm_1',
            ts: '2026-12-28T10:00:00Z',
            kind: 'bot_say',
            message_id: 'bm_1',
            text: 'previous update',
          },
        ],
        true,
      ),
    );
    expect(bgBusy).toEqual({ showWorkingIndicator: true, workingInBackground: true });
  });

  it('fetchBotDetail passes include_messages=0 by default to drop redundant message payloads', async () => {
    const origFetch = globalThis.fetch;
    let seenUrl = '';
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      seenUrl = String(input);
      return new Response(JSON.stringify({ bot: { id: 'demo' }, messages: [] }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    }) as typeof fetch;

    try {
      await fetchBotDetail('demo', null);
      expect(seenUrl).toBe('/api/bots/demo?include_messages=0');

      await fetchBotDetail('demo', 'debian-dev', { includeMessages: true });
      expect(seenUrl).toBe('/api/nodes/debian-dev/api/bots/demo');
    } finally {
      globalThis.fetch = origFetch;
    }
  });
});
