import { describe, expect, it } from 'bun:test';
import { fetchBotDetail, fetchBotDreamStatus, recoverBot, triggerBotDream } from '../src/api';
import {
  computeBotWorkingState,
  isBotPureTimelineItem,
  summarizeBotErrorNotice,
} from '../src/lib/botChatProjection';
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

  it('allows only error-severity notices in bot_pure and hides warning/info/muted notices', () => {
    const notices: TimelineItem[] = [
      {
        seq: 1,
        id: 'n-info',
        ts: '2026-12-28T15:03:00Z',
        kind: 'notice',
        severity: 'info',
        text: 'worker started',
      },
      {
        seq: 2,
        id: 'n-warn',
        ts: '2026-12-28T15:03:01Z',
        kind: 'notice',
        severity: 'warning',
        text: '⚠ routine warning',
      },
      {
        seq: 3,
        id: 'n-muted',
        ts: '2026-12-28T15:03:02Z',
        kind: 'notice',
        severity: 'muted',
        text: 'context warmed',
      },
      {
        seq: 4,
        id: 'n-err',
        ts: '2026-12-28T15:03:03Z',
        kind: 'notice',
        severity: 'error',
        text: '✗ [main] provider error (acp_poisoned_model_unrecoverable): failed to construct executor: unknown model key MODEL_PLACEHOLDER_M535',
      },
    ];
    expect(notices.filter(isBotPureTimelineItem).map((it) => it.id)).toEqual(['n-err']);
  });

  it('summarizes fatal Bot error notices into human-friendly categories and preserves details', () => {
    const modelErr = summarizeBotErrorNotice(
      '✗ [main] provider error (acp_poisoned_model_unrecoverable): ACP model session still failed after automatic reconnect recovery: failed to construct executor: unknown model key MODEL_PLACEHOLDER_M535',
    );
    expect(modelErr.kind).toBe('model_init');
    expect(modelErr.compactMessage.startsWith('ACP model session')).toBe(true);
    expect(modelErr.technicalDetail).toContain('MODEL_PLACEHOLDER_M535');

    const crashErr = summarizeBotErrorNotice('✗ [main] worker exited unexpectedly (exit code 137)');
    expect(crashErr.kind).toBe('worker_crash');
    expect(crashErr.compactMessage).toBe('worker exited unexpectedly (exit code 137)');

    const genericErr = summarizeBotErrorNotice('✗ [main] provider error: upstream timeout');
    expect(genericErr.kind).toBe('generic');
    expect(genericErr.compactMessage).toBe('upstream timeout');
    expect(genericErr.technicalDetail).toBe('✗ [main] provider error: upstream timeout');
  });

  it('keeps direct working state when retrying a human prompt after a trailing error notice', () => {
    const retriedBusy = computeBotWorkingState(
      makeSnapshot(
        [
          {
            seq: 1,
            id: 'u1',
            ts: '2026-12-28T15:03:00Z',
            kind: 'user_message',
            worker_id: 'main',
            text: 'check status',
            origin: { kind: 'human' },
          },
          {
            seq: 2,
            id: 'n-err',
            ts: '2026-12-28T15:03:05Z',
            kind: 'notice',
            severity: 'error',
            text: '✗ [main] provider error: failed to construct executor',
          },
        ],
        true,
      ),
    );
    expect(retriedBusy).toEqual({ showWorkingIndicator: true, workingInBackground: false });
  });

  it('recoverBot calls POST /api/bots/{id}/recover with local and remote node routing', async () => {
    const origFetch = globalThis.fetch;
    const calls: Array<{ url: string; method?: string; body?: string }> = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push({
        url: String(input),
        method: init?.method,
        body: typeof init?.body === 'string' ? init.body : undefined,
      });
      return new Response(
        JSON.stringify({
          ok: true,
          bot_id: '509',
          session_id: 's-live',
          recycled_mux: true,
          retried: true,
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      );
    }) as typeof fetch;

    try {
      const localRes = await recoverBot('509');
      expect(localRes.retried).toBe(true);
      await recoverBot('509', { retryLastPrompt: false }, 'debian-dev');
      expect(calls).toEqual([
        {
          url: '/api/bots/509/recover',
          method: 'POST',
          body: '{"retry_last_prompt":true}',
        },
        {
          url: '/api/nodes/debian-dev/api/bots/509/recover',
          method: 'POST',
          body: '{"retry_last_prompt":false}',
        },
      ]);
    } finally {
      globalThis.fetch = origFetch;
    }
  });

  it('fetchBotDreamStatus and triggerBotDream route locally and across remote nodes', async () => {
    const origFetch = globalThis.fetch;
    const calls: Array<{ url: string; method?: string; body?: string }> = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push({
        url: String(input),
        method: init?.method,
        body: typeof init?.body === 'string' ? init.body : undefined,
      });
      return new Response(
        JSON.stringify({
          ok: true,
          bot_id: 'chief',
          mode: 'light',
          status: 'skipped_no_signal',
          dry_run: false,
          running: false,
          dream_state: {
            last_dream_seq: 12,
            last_dream_at_unix: 1700000000,
            last_compact_at_unix: 0,
            last_rollover_at_unix: 0,
            consecutive_failures: 0,
            backoff_until_unix: 0,
          },
          policy: {
            enabled: true,
            idle_compact_secs: 900,
            compact_token_threshold: 200000,
            compact_cooldown_secs: 7200,
            idle_light_dream_secs: 1800,
            light_dream_interval_secs: 21600,
            light_dream_min_turns: 4,
            light_dream_turn_trigger: 20,
            idle_deep_dream_secs: 1200,
            rollover_token_threshold: 380000,
            rollover_turn_threshold: 250,
            rollover_max_session_age_secs: 604800,
            rollover_cooldown_secs: 21600,
          },
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      );
    }) as typeof fetch;

    try {
      const st = await fetchBotDreamStatus('chief', 'debian-dev');
      expect(st.running).toBe(false);
      expect(st.policy.rollover_token_threshold).toBe(380000);
      const run = await triggerBotDream('chief', { mode: 'auto', dry_run: false });
      expect(run.status).toBe('skipped_no_signal');
      expect(calls).toEqual([
        {
          url: '/api/nodes/debian-dev/api/bots/chief/dream-status',
          method: undefined,
          body: undefined,
        },
        {
          url: '/api/bots/chief/dream',
          method: 'POST',
          body: '{"mode":"auto","dry_run":false}',
        },
      ]);
    } finally {
      globalThis.fetch = origFetch;
    }
  });
});
