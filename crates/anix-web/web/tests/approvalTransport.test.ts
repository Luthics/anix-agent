import { describe, expect, test } from 'bun:test';
import {
  APPROVAL_WS_ACK_TIMEOUT_MS,
  PendingInteractionAckTracker,
  clampQueueIndex,
  deliverInteractionWithHotWsFallback,
  filterOptimisticallyResolved,
  formatApprovalDecisionForHttp,
  formatElicitationDecisionForHttp,
  isIdempotentResolvedError,
  restoreRolledBackItem,
  stepQueueIndex,
} from '../src/lib/approvalTransport';

describe('approvalTransport', () => {
  test('uses tight 1,000ms ACK timeout matching hot-WS prompt transport', () => {
    expect(APPROVAL_WS_ACK_TIMEOUT_MS).toBe(1_000);
  });

  test('formats approval & elicitation decisions accurately for HTTP fallback payloads', () => {
    expect(formatApprovalDecisionForHttp('apr-1', { action: 'allow_once' })).toEqual({
      approval_id: 'apr-1',
      action: 'allow_once',
    });
    expect(
      formatApprovalDecisionForHttp('apr-2', { action: 'deny', reason: 'Too risky' }),
    ).toEqual({
      approval_id: 'apr-2',
      action: 'deny',
      reason: 'Too risky',
    });
    expect(formatApprovalDecisionForHttp('apr-3', { action: 'edit', cmd: 'ls -la' })).toEqual({
      approval_id: 'apr-3',
      action: 'edit',
      cmd: 'ls -la',
    });
    expect(
      formatElicitationDecisionForHttp('elc-1', {
        action: 'accept',
        content: { target: 'staging' },
      }),
    ).toEqual({
      elicitation_id: 'elc-1',
      decision: { action: 'accept', content: { target: 'staging' } },
    });
  });

  test('filters in-flight optimistically resolved items and restores losslessly to exact slot', () => {
    const items = [
      { id: 'r1', title: 'First' },
      { id: 'r2', title: 'Second' },
      { id: 'r3', title: 'Third' },
    ];
    const inFlight = new Set(['r2']);
    const filtered = filterOptimisticallyResolved(items, inFlight, (x) => x.id);
    expect(filtered.map((x) => x.id)).toEqual(['r1', 'r3']);

    // Reference equality preserved when nothing matches
    const untouched = filterOptimisticallyResolved(items, new Set(['r99']), (x) => x.id);
    expect(untouched).toBe(items);

    // Lossless rollback restores r2 back to original index 1
    const restored = restoreRolledBackItem(filtered, items[1], 1, (x) => x.id);
    expect(restored.map((x) => x.id)).toEqual(['r1', 'r2', 'r3']);

    // Idempotent: restoring an already-present item does not duplicate it
    const dedup = restoreRolledBackItem(restored, items[1], 1, (x) => x.id);
    expect(dedup).toBe(restored);
  });

  test('classifies idempotent already-resolved errors vs genuine failures strictly', () => {
    expect(isIdempotentResolvedError({ status: 409, message: 'already resolved' })).toBe(true);
    expect(isIdempotentResolvedError(new Error('approval apr-1 not found or already resolved'))).toBe(
      true,
    );
    expect(isIdempotentResolvedError('request is no longer pending')).toBe(true);
    expect(isIdempotentResolvedError('already executing')).toBe(true);

    // Auth / permission / server / transport errors must NEVER be swallowed as idempotent!
    expect(isIdempotentResolvedError({ status: 403, message: 'forbidden: already resolved' })).toBe(
      false,
    );
    expect(isIdempotentResolvedError({ status: 401, message: 'unauthorized' })).toBe(false);
    expect(isIdempotentResolvedError({ status: 500, message: 'internal server error' })).toBe(
      false,
    );
    expect(isIdempotentResolvedError({ status: 0, message: 'network error' })).toBe(false);
    expect(isIdempotentResolvedError({ status: 408, message: 'timed out' })).toBe(false);
  });

  test('hot WS normal ACK resolves immediately with zero HTTP calls', async () => {
    const tracker = new PendingInteractionAckTracker();
    let httpCalls = 0;
    let reconnectCalls = 0;
    let sentJson = '';

    const promise = deliverInteractionWithHotWsFallback({
      kind: 'approval',
      sessionId: 's-1',
      itemId: 'apr-1',
      wsPayloadJson: JSON.stringify({ type: 'resolve_approval', approval_id: 'apr-1' }),
      canUseHotWs: true,
      sendWsJson: (json) => {
        sentJson = json;
        setTimeout(() => tracker.ack('approval', 's-1', 'apr-1'), 5);
      },
      tracker,
      forceReconnectWs: () => {
        reconnectCalls += 1;
      },
      sendHttp: async () => {
        httpCalls += 1;
        return { ok: true };
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
      wsAckTimeoutMs: 100,
    });

    const result = await promise;
    expect(result).toEqual({ ok: true, via: 'ws' });
    expect(sentJson).toContain('resolve_approval');
    expect(httpCalls).toBe(0);
    expect(reconnectCalls).toBe(0);
    expect(tracker.pendingCount).toBe(0);
  });

  test('acknowledges pending interaction when fresh authoritative snapshot omits the ID', async () => {
    const tracker = new PendingInteractionAckTracker();
    const p = tracker.register('elicitation', 's-2', 'elc-9', 500);
    const acked = tracker.ackMissingFromSnapshot('s-2', new Set(['apr-1']), new Set(['elc-other']));
    expect(acked).toBe(1);
    expect(await p).toBe('acked');
  });

  test('zombie WS ACK timeout automatically heals WS and falls back to idempotent HTTP', async () => {
    const tracker = new PendingInteractionAckTracker();
    let httpCalls = 0;
    let reconnectCalls = 0;

    const result = await deliverInteractionWithHotWsFallback({
      kind: 'elicitation',
      sessionId: 's-1',
      itemId: 'elc-1',
      wsPayloadJson: JSON.stringify({ type: 'resolve_elicitation', elicitation_id: 'elc-1' }),
      canUseHotWs: true,
      sendWsJson: () => {
        // Silent blackhole: socket is half-open and server never replies
      },
      tracker,
      forceReconnectWs: () => {
        reconnectCalls += 1;
      },
      sendHttp: async () => {
        httpCalls += 1;
        return { ok: true, already_resolved: false };
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
      wsAckTimeoutMs: 25,
    });

    expect(result).toEqual({ ok: true, via: 'ws_fallback_http', idempotent: false });
    expect(httpCalls).toBe(1);
    expect(reconnectCalls).toBe(1);
  });

  test('WS drop mid-flight immediately aborts waiter into HTTP fallback without waiting for timeout', async () => {
    const tracker = new PendingInteractionAckTracker();
    let httpCalls = 0;

    const t0 = Date.now();
    const result = await deliverInteractionWithHotWsFallback({
      kind: 'approval',
      sessionId: 's-1',
      itemId: 'apr-drop',
      wsPayloadJson: '{}',
      canUseHotWs: true,
      sendWsJson: () => {
        setTimeout(() => tracker.abortAllToFallback(), 10);
      },
      tracker,
      forceReconnectWs: () => {},
      sendHttp: async () => {
        httpCalls += 1;
        return { ok: true, already_resolved: true };
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
      wsAckTimeoutMs: 5_000,
    });

    expect(Date.now() - t0).toBeLessThan(1_000);
    expect(result).toEqual({ ok: true, via: 'ws_fallback_http', idempotent: true });
    expect(httpCalls).toBe(1);
  });

  test('idempotent HTTP 409 / already-resolved race succeeds without triggering rollback', async () => {
    const tracker = new PendingInteractionAckTracker();
    const result = await deliverInteractionWithHotWsFallback({
      kind: 'approval',
      sessionId: 's-1',
      itemId: 'apr-race',
      wsPayloadJson: '{}',
      canUseHotWs: false,
      sendWsJson: () => {},
      tracker,
      forceReconnectWs: () => {},
      sendHttp: async () => {
        throw Object.assign(new Error('approval apr-race already resolved'), { status: 409 });
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
    });

    expect(result).toEqual({ ok: true, via: 'http', idempotent: true });
  });

  test('genuine HTTP 403 / 500 failure returns ok=false so caller rolls back card losslessly', async () => {
    const tracker = new PendingInteractionAckTracker();
    const forbidden = await deliverInteractionWithHotWsFallback({
      kind: 'approval',
      sessionId: 's-1',
      itemId: 'apr-403',
      wsPayloadJson: '{}',
      canUseHotWs: false,
      sendWsJson: () => {},
      tracker,
      forceReconnectWs: () => {},
      sendHttp: async () => {
        throw Object.assign(new Error('Forbidden'), { status: 403 });
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
    });
    expect(forbidden.ok).toBe(false);
    expect(forbidden.error).toBe('Forbidden');

    const serverErr = await deliverInteractionWithHotWsFallback({
      kind: 'elicitation',
      sessionId: 's-1',
      itemId: 'elc-500',
      wsPayloadJson: '{}',
      canUseHotWs: false,
      sendWsJson: () => {},
      tracker,
      forceReconnectWs: () => {},
      sendHttp: async () => {
        throw Object.assign(new Error('Internal Server Error'), { status: 500 });
      },
      isTransientHttpErr: () => false,
      isAuthErr: () => false,
    });
    expect(serverErr.ok).toBe(false);
    expect(serverErr.error).toBe('Internal Server Error');
  });

  test('single-card queue index clamps & steps cleanly across dismissal and navigation', () => {
    expect(clampQueueIndex(0, 4)).toBe(0);
    expect(clampQueueIndex(3, 4)).toBe(3);
    // Dismissing the last card (4/4 -> total 3) smoothly falls back to 3/3 (index 2)
    expect(clampQueueIndex(3, 3)).toBe(2);
    // Dismissing the first card (1/4 -> total 3) stays at index 0 (new 1/3)
    expect(clampQueueIndex(0, 3)).toBe(0);
    expect(clampQueueIndex(-1, 2)).toBe(0);
    expect(clampQueueIndex(2, 0)).toBe(0);

    expect(stepQueueIndex(0, 1, 4)).toBe(1);
    expect(stepQueueIndex(3, 1, 4)).toBe(3);
    expect(stepQueueIndex(0, -1, 4)).toBe(0);
    expect(stepQueueIndex(2, -1, 4)).toBe(1);
  });
});
