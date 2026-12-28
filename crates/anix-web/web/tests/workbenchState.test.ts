import { describe, expect, test } from 'bun:test';
import {
  ApiError,
  buildHiveStreamUrl,
  buildNodeFileTransferUrl,
  clearSessionsEtagCache,
  fetchSessions,
  getActiveApiNode,
  resolveMediaUrl,
  setActiveApiNode,
} from '../src/api';
import {
  BOT_PURE_ITEM_CAP,
  applyTimelinePatches,
  coalescePendingPatches,
  compactLiveTimeline,
  decodeWsMessageData,
  preserveHydratedItems,
  snapshotCacheKey,
} from '../src/hooks/useWorkbench';
import {
  clearBotDetailCache,
  evictCachedBotDetail,
  getCachedBotDetail,
  setCachedBotDetail,
  updateCachedBotDetail,
} from '../src/lib/botDetailCache';
import { copyTextToClipboard } from '../src/lib/clipboard';
import type { SessionListItem, TimelineItem } from '../src/types';

describe('useWorkbench timeline reducer & WS codec', () => {
  test('applyTimelinePatches handles all patch ops with monotonic seq guards', () => {
    const init: TimelineItem[] = [
      { kind: 'user_message', id: 'u1', seq: 1, worker_id: 'main', text: 'hi', queued: false },
    ];

    let state = applyTimelinePatches(init, [
      {
        op: 'append',
        item: {
          kind: 'assistant_message',
          id: 'a1',
          seq: 2,
          worker_id: 'main',
          text: 'Hel',
          streaming: true,
        },
      },
      { op: 'append_delta', id: 'a1', field: 'text', delta: 'lo', seq: 3 },
      { op: 'update_assistant_meta', id: 'a1', model: 'gpt-5', provider: 'openai', input_tokens: 120, output_tokens: 45, seq: 4 },
      { op: 'finalize', id: 'a1', seq: 5 },
      // Stale append with older seq must not overwrite newer item.
      {
        op: 'append',
        item: {
          kind: 'assistant_message',
          id: 'a1',
          seq: 2,
          worker_id: 'main',
          text: 'STALE',
          streaming: true,
        },
      },
    ]);

    expect(state.length).toBe(2);
    const a1 = state[1];
    expect(a1.kind).toBe('assistant_message');
    if (a1.kind === 'assistant_message') {
      expect(a1.text).toBe('Hello');
      expect(a1.streaming).toBe(false);
      expect(a1.model).toBe('gpt-5');
      expect(a1.provider).toBe('openai');
      expect(a1.input_tokens).toBe(120);
      expect(a1.output_tokens).toBe(45);
      expect(a1.seq).toBe(5);
    }

    // Tool call lifecycle: append -> input -> output -> waiting -> finish.
    state = applyTimelinePatches(state, [
      {
        op: 'append',
        item: {
          kind: 'tool_call',
          id: 't1',
          seq: 6,
          worker_id: 'main',
          call_id: 'c1',
          name: 'shell',
          cmd: 'ls',
          output: '',
          running: true,
        },
      },
      { op: 'update_tool_input', id: 't1', cmd: 'ls -la', seq: 7 },
      { op: 'update_tool_output', id: 't1', raw_output: 'file.rs\n', seq: 8 },
      { op: 'set_tool_waiting', id: 't1', waiting: true, seq: 9 },
      { op: 'finish_tool', id: 't1', exit_code: 0, duration_ms: 15, seq: 10 },
    ]);
    const t1 = state[2];
    expect(t1.kind).toBe('tool_call');
    if (t1.kind === 'tool_call') {
      expect(t1.cmd).toBe('ls -la');
      expect(t1.output).toBe('file.rs\n');
      expect(t1.waiting).toBe(false);
      expect(t1.running).toBe(false);
      expect(t1.exit_code).toBe(0);
      expect(t1.duration_ms).toBe(15);
    }

    // Reset replaces all items.
    const reset = applyTimelinePatches(state, [{ op: 'reset', items: init }]);
    expect(reset).toEqual(init);
  });

  test('coalescePendingPatches merges adjacent same-id append_delta and fast-path applies cleanly', () => {
    const queue: import('../src/types').TimelinePatch[] = [];
    coalescePendingPatches(queue, [
      { op: 'append_delta', id: 'a1', field: 'text', delta: 'foo', seq: 2 },
      { op: 'append_delta', id: 'a1', field: 'text', delta: 'bar', seq: 3 },
      { op: 'finalize', id: 'a1', seq: 4 },
    ]);
    expect(queue.length).toBe(2);
    expect(queue[0]).toEqual({ op: 'append_delta', id: 'a1', field: 'text', delta: 'foobar', seq: 3 });

    const base: TimelineItem[] = [
      { kind: 'assistant_message', id: 'a1', seq: 1, worker_id: 'main', text: 'start:', streaming: true },
    ];
    const next = applyTimelinePatches(base, [
      { op: 'append_delta', id: 'a1', field: 'text', delta: 'A', seq: 2 },
      { op: 'append_delta', id: 'a1', field: 'text', delta: 'B', seq: 3 },
      { op: 'append_delta', id: 'a1', field: 'text', delta: 'STALE', seq: 2 },
    ]);
    expect(next[0].kind === 'assistant_message' && next[0].text).toBe('start:AB');
    expect(next[0].seq).toBe(3);
  });

  test('compactLiveTimeline slims old settled payloads, preserves hydrated/tail items, and windows when following bottom', () => {
    const bigOut = 'X'.repeat(1200);
    const bigThink = 'T'.repeat(900);
    const items: TimelineItem[] = [
      { kind: 'user_message', id: 'u0', seq: 1, worker_id: 'main', text: 'goal', queued: false },
      { kind: 'tool_call', id: 't-old', seq: 2, worker_id: 'main', call_id: 'c0', name: 'shell', cmd: 'echo', output: bigOut, running: false },
      { kind: 'tool_call', id: 't-hydrated', seq: 3, worker_id: 'main', call_id: 'c1', name: 'shell', cmd: 'echo', output: bigOut, running: false },
      { kind: 'reasoning', id: 'r-old', seq: 4, worker_id: 'main', text: bigThink, streaming: false },
      { kind: 'tool_call', id: 't-tail', seq: 5, worker_id: 'main', call_id: 'c2', name: 'shell', cmd: 'echo', output: bigOut, running: false },
      { kind: 'assistant_message', id: 'a-tail', seq: 6, worker_id: 'main', text: 'summary', streaming: false },
    ];

    const resNoTrim = compactLiveTimeline(items, {
      allowWindowTrim: false,
      hydratedIds: new Set(['t-hydrated']),
      highWater: 4,
      keepItems: 3,
      keepFullTail: 2,
    });
    expect(resNoTrim.trimmed).toBe(false);
    expect(resNoTrim.items.length).toBe(6);
    const tOld = resNoTrim.items[1];
    const tHyd = resNoTrim.items[2];
    const rOld = resNoTrim.items[3];
    const tTail = resNoTrim.items[4];
    expect(tOld.kind === 'tool_call' && (tOld.omitted_bytes ?? 0) > 0 && tOld.output.length < 300).toBe(true);
    expect(tHyd.kind === 'tool_call' && !tHyd.omitted_bytes && tHyd.output.length === 1200).toBe(true);
    expect(rOld.kind === 'reasoning' && (rOld.omitted_bytes ?? 0) > 0 && rOld.text.length < 260).toBe(true);
    expect(tTail.kind === 'tool_call' && !tTail.omitted_bytes && tTail.output.length === 1200).toBe(true);

    const resTrim = compactLiveTimeline(items, {
      allowWindowTrim: true,
      highWater: 4,
      keepItems: 3,
      keepFullTail: 2,
    });
    expect(resTrim.trimmed).toBe(true);
    expect(resTrim.items.length).toBe(3);
    expect(resTrim.items[0].id).toBe('r-old');
  });

  test('preserveHydratedItems keeps hydrated tool/reasoning items across slim reconnects', () => {
    const prev: TimelineItem[] = [
      {
        kind: 'tool_call',
        id: 't1',
        seq: 10,
        worker_id: 'main',
        call_id: 'c1',
        name: 'shell',
        cmd: 'cat big.log',
        output: 'FULL HYDRATED OUTPUT',
        running: false,
      },
    ];
    const slimIncoming: TimelineItem[] = [
      {
        kind: 'tool_call',
        id: 't1',
        seq: 10,
        worker_id: 'main',
        call_id: 'c1',
        name: 'shell',
        cmd: 'cat big.log',
        output: 'FULL…',
        omitted_bytes: 2048,
        running: false,
      },
    ];
    const merged = preserveHydratedItems(prev, slimIncoming);
    expect(merged[0]).toEqual(prev[0]);

    // Newer seq from server replaces older hydrated copy.
    const newerSlim: TimelineItem[] = [{ ...slimIncoming[0], seq: 11 }];
    expect(preserveHydratedItems(prev, newerSlim)).toEqual(newerSlim);
  });

  test('decodeWsMessageData decodes plain strings, gzipped binary frames, and raw UTF-8 fallback', async () => {
    expect(await decodeWsMessageData('{"ok":true}')).toBe('{"ok":true}');

    const rawText = JSON.stringify({ type: 'ping', payload: '你好世界' });
    const gzStream = new Blob([rawText]).stream().pipeThrough(new CompressionStream('gzip'));
    const gzBuf = await new Response(gzStream).arrayBuffer();
    expect(await decodeWsMessageData(gzBuf)).toBe(rawText);
    expect(await decodeWsMessageData(new Blob([gzBuf]))).toBe(rawText);

    // Non-gzipped binary UTF-8 falls back cleanly.
    const plainBytes = new TextEncoder().encode('plain-binary').buffer;
    expect(await decodeWsMessageData(plainBytes)).toBe('plain-binary');
  });
});

describe('api.ts URL helpers & ETag/error handling', () => {
  test('URL builders respect activeApiNodeId and encode parameters', () => {
    setActiveApiNode('cdn-01');
    expect(getActiveApiNode()).toBe('cdn-01');
    expect(resolveMediaUrl('/api/media/m1')).toBe('/api/nodes/cdn-01/api/media/m1');
    expect(resolveMediaUrl('https://cdn.example.com/a.png')).toBe('https://cdn.example.com/a.png');
    expect(buildNodeFileTransferUrl('/tmp/a b.png', 'download', 'cdn-01', 's-1')).toBe(
      '/api/nodes/cdn-01/api/file?path=%2Ftmp%2Fa+b.png&download=true&session_id=s-1',
    );
    expect(buildHiveStreamUrl('100.64.0.1:19001')).toBe(
      '/api/hive/stream?entry=100.64.0.1%3A19001',
    );
    setActiveApiNode(null);
  });

  test('fetchSessions caches ETag, sends If-None-Match, handles 304, and parses ApiError JSON', async () => {
    clearSessionsEtagCache();
    const origFetch = globalThis.fetch;
    const sample: SessionListItem[] = [
      {
        id: 's-1',
        title: 'Test',
        cwd: '/tmp',
        updated_at: '2026-12-15T00:00:00Z',
        is_open: true,
        is_busy: false,
        has_unread: false,
        has_pending_approval: false,
        has_pending_elicitation: false,
        worker_count: 1,
      },
    ];
    let call = 0;
    let sawIfNoneMatch: string | null = null;
    globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
      call += 1;
      const hdrs = (init?.headers ?? {}) as Record<string, string>;
      if (call === 1) {
        return new Response(JSON.stringify(sample), {
          status: 200,
          headers: { 'content-type': 'application/json', etag: '"v1"' },
        });
      }
      if (call === 2) {
        sawIfNoneMatch = hdrs['If-None-Match'] ?? null;
        return new Response(null, { status: 304 });
      }
      return new Response(JSON.stringify({ error: 'auth required', auth_mode: 'pair' }), {
        status: 401,
        headers: { 'content-type': 'application/json' },
      });
    }) as typeof fetch;

    try {
      const first = await fetchSessions(null);
      expect(first).toEqual(sample);

      const second = await fetchSessions(null);
      expect(sawIfNoneMatch).toBe('"v1"');
      expect(second).toEqual(sample);

      let caught: unknown = null;
      try {
        await fetchSessions('remote-err');
      } catch (e) {
        caught = e;
      }
      expect(caught).toBeInstanceOf(ApiError);
      expect((caught as ApiError).status).toBe(401);
      expect((caught as ApiError).message).toBe('auth required');
      expect((caught as ApiError).authMode).toBe('pair');
    } finally {
      globalThis.fetch = origFetch;
      clearSessionsEtagCache();
    }
  });

  test('copyTextToClipboard degrades safely when clipboard and DOM are absent', async () => {
    const ok = await copyTextToClipboard('hello');
    expect(ok).toBe(false);
  });

  test('snapshotCacheKey isolates full and bot_pure views for the same (node, session)', () => {
    expect(BOT_PURE_ITEM_CAP).toBe(40);
    const fullKey = snapshotCacheKey('debian-dev', 's-bot-1', 'full');
    const pureKey = snapshotCacheKey('debian-dev', 's-bot-1', 'bot_pure');
    const localDefault = snapshotCacheKey(null, 's-bot-1');
    expect(fullKey).toBe('debian-dev:s-bot-1:full');
    expect(pureKey).toBe('debian-dev:s-bot-1:bot_pure');
    expect(fullKey).not.toBe(pureKey);
    expect(localDefault).toBe('__local__:s-bot-1:full');
  });

  test('botDetailCache caches, updates, and evicts per-(node, botId) across remounts', () => {
    clearBotDetailCache();
    const fakeDetail = {
      bot: { id: 'anix-agent', name: 'Anix Agent' },
      unread_count: 2,
      messages: [],
    } as any;
    setCachedBotDetail('debian-dev', 'anix-agent', fakeDetail);
    expect(getCachedBotDetail('debian-dev', 'anix-agent')?.bot.name).toBe('Anix Agent');
    expect(getCachedBotDetail(null, 'anix-agent')).toBeNull();

    updateCachedBotDetail('debian-dev', 'anix-agent', (prev) => ({ ...prev, unread_count: 0 }));
    expect(getCachedBotDetail('debian-dev', 'anix-agent')?.unread_count).toBe(0);

    evictCachedBotDetail('debian-dev', 'anix-agent');
    expect(getCachedBotDetail('debian-dev', 'anix-agent')).toBeNull();
    clearBotDetailCache();
  });
});
