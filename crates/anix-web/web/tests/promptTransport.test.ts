import { describe, expect, test } from 'bun:test';
import {
  deliverPromptWithHotWsFallback,
  PendingWsSendTracker,
} from '../src/lib/promptTransport';
import type { TimelinePatch, WorkerSnapshot } from '../src/types';

function makeUserMessagePatch(id: string, text: string): TimelinePatch {
  return {
    op: 'append',
    item: {
      seq: 1,
      id,
      ts: '2026-12-28T12:00:00Z',
      kind: 'user_message',
      worker_id: 'main',
      text,
      origin: { kind: 'human' },
      steering: false,
      media: [],
    },
  };
}

function makeAssistantPatch(text: string): TimelinePatch {
  return {
    op: 'append',
    item: {
      seq: 2,
      id: 'a-1',
      ts: '2026-12-28T12:00:01Z',
      kind: 'assistant_message',
      worker_id: 'main',
      text,
      streaming: false,
    },
  };
}

describe('promptTransport: hot-WS first + zombie-WS idempotent HTTP fallback', () => {
  test('delivers via hot WebSocket with client_message_id when matching user_message patch confirms (zero HTTP calls)', async () => {
    const tracker = new PendingWsSendTracker();
    const wsSent: string[] = [];
    let httpCalls = 0;
    let reconnects = 0;

    const promise = deliverPromptWithHotWsFallback({
      sessionId: 's-bot-1',
      workerId: 'main',
      text: 'hello over hot ws',
      mediaIds: [],
      delivery: 'steer',
      visualUi: true,
      clientMessageId: 'cm_ws_fast_01',
      canUseHotWs: true,
      sendWsJson: (json) => {
        wsSent.push(json);
        // Simulate server confirming via `timeline_patches` appending our `user_message` 5ms later.
        setTimeout(
          () =>
            tracker.ackFromTimelinePatches('s-bot-1', [
              makeUserMessagePatch('u-1', 'hello over hot ws'),
            ]),
          5,
        );
      },
      tracker,
      forceReconnectWs: () => {
        reconnects += 1;
      },
      sendHttp: async () => {
        httpCalls += 1;
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
      wsAckTimeoutMs: 200,
    });

    const res = await promise;
    expect(res).toEqual({ ok: true, via: 'ws' });
    expect(httpCalls).toBe(0);
    expect(reconnects).toBe(0);
    expect(tracker.pendingCount).toBe(0);
    expect(wsSent.length).toBe(1);
    const parsed = JSON.parse(wsSent[0]);
    expect(parsed).toEqual({
      type: 'send_prompt',
      session_id: 's-bot-1',
      worker_id: 'main',
      text: 'hello over hot ws',
      media_ids: [],
      delivery: 'steer',
      client_message_id: 'cm_ws_fast_01',
      visual_ui: true,
    });
  });

  test('never falsely acks on unrelated assistant patches or idle worker updates during half-open zombie WS', async () => {
    const tracker = new PendingWsSendTracker();
    const httpSentIds: string[] = [];
    let reconnects = 0;

    const res = await deliverPromptWithHotWsFallback({
      sessionId: 's-bot-2',
      text: 'weak mobile network',
      mediaIds: [],
      delivery: 'steer',
      clientMessageId: 'cm_zombie_02',
      canUseHotWs: true,
      sendWsJson: () => {
        // Previous turn finishes streaming on server -> MUST NOT falsely ack the dropped prompt!
        setTimeout(() => {
          tracker.ackFromTimelinePatches('s-bot-2', [makeAssistantPatch('previous turn finished')]);
          tracker.ackFromWorkers('s-bot-2', [
            { worker_id: 'main', busy: false, queued_prompts: [] } as unknown as WorkerSnapshot,
          ]);
        }, 5);
      },
      tracker,
      forceReconnectWs: () => {
        reconnects += 1;
      },
      sendHttp: async () => {
        httpSentIds.push('cm_zombie_02');
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
      wsAckTimeoutMs: 40,
    });

    expect(res).toEqual({ ok: true, via: 'ws_fallback_http' });
    expect(httpSentIds).toEqual(['cm_zombie_02']);
    expect(reconnects).toBe(1);
    expect(tracker.pendingCount).toBe(0);
  });

  test('acks busy+queue delivery immediately when workers_updated contains matching queued_prompts id', async () => {
    const tracker = new PendingWsSendTracker();
    let httpCalls = 0;

    const res = await deliverPromptWithHotWsFallback({
      sessionId: 's-busy-1',
      text: 'queued follow-up',
      mediaIds: [],
      delivery: 'queue',
      clientMessageId: 'cm_queued_09',
      canUseHotWs: true,
      sendWsJson: () => {
        setTimeout(() => {
          tracker.ackFromWorkers('s-busy-1', [
            {
              worker_id: 'main',
              busy: true,
              queued_prompts: [
                { id: 'cm_queued_09', text: 'queued follow-up', origin: { kind: 'human' } },
              ],
            } as unknown as WorkerSnapshot,
          ]);
        }, 5);
      },
      tracker,
      forceReconnectWs: () => {},
      sendHttp: async () => {
        httpCalls += 1;
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
      wsAckTimeoutMs: 200,
    });

    expect(res).toEqual({ ok: true, via: 'ws' });
    expect(httpCalls).toBe(0);
  });

  test('aborts hot-WS wait immediately when socket drops mid-flight and succeeds over HTTP fallback', async () => {
    const tracker = new PendingWsSendTracker();
    let httpCalls = 0;
    let reconnects = 0;
    const t0 = Date.now();

    const res = await deliverPromptWithHotWsFallback({
      sessionId: 's-bot-3',
      text: 'socket dropped',
      mediaIds: [],
      delivery: 'queue',
      clientMessageId: 'cm_drop_03',
      canUseHotWs: true,
      sendWsJson: () => {
        setTimeout(() => tracker.abortAllToFallback(), 10);
      },
      tracker,
      forceReconnectWs: () => {
        reconnects += 1;
      },
      sendHttp: async () => {
        httpCalls += 1;
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
      wsAckTimeoutMs: 2_000,
    });

    expect(res).toEqual({ ok: true, via: 'ws_fallback_http' });
    expect(Date.now() - t0).toBeLessThan(500);
    expect(httpCalls).toBe(1);
    expect(reconnects).toBe(1);
  });

  test('surfaces explicit server WS rejection without duplicate HTTP submission', async () => {
    const tracker = new PendingWsSendTracker();
    let httpCalls = 0;

    const res = await deliverPromptWithHotWsFallback({
      sessionId: 's-denied',
      text: 'forbidden',
      mediaIds: [],
      delivery: 'queue',
      clientMessageId: 'cm_err_04',
      canUseHotWs: true,
      sendWsJson: () => {
        setTimeout(() => tracker.failSession('s-denied', 'session not found'), 5);
      },
      tracker,
      forceReconnectWs: () => {},
      sendHttp: async () => {
        httpCalls += 1;
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
      wsAckTimeoutMs: 200,
    });

    expect(res).toEqual({ ok: false, via: 'ws', error: 'session not found' });
    expect(httpCalls).toBe(0);
  });

  test('uses HTTP directly when WS is disconnected and retries once on transient HTTP 502', async () => {
    const tracker = new PendingWsSendTracker();
    let httpCalls = 0;
    let reconnects = 0;

    const res = await deliverPromptWithHotWsFallback({
      sessionId: 's-http-1',
      text: 'offline wake',
      mediaIds: [],
      delivery: 'queue',
      clientMessageId: 'cm_http_05',
      canUseHotWs: false,
      sendWsJson: () => {
        throw new Error('must not call ws when disconnected');
      },
      tracker,
      forceReconnectWs: () => {
        reconnects += 1;
      },
      sendHttp: async () => {
        httpCalls += 1;
        if (httpCalls === 1) throw Object.assign(new Error('502'), { status: 502 });
      },
      isTransientHttpErr: (err) => (err as { status?: number })?.status === 502,
      isAuthErr: () => false,
      httpRetryDelayMs: 10,
    });

    expect(res).toEqual({ ok: true, via: 'http' });
    expect(httpCalls).toBe(2);
    expect(reconnects).toBe(1);
  });
});
