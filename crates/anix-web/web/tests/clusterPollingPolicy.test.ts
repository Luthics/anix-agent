import { describe, expect, test } from 'bun:test';
import {
  BOTS_FALLBACK_POLL_INTERVAL_MS,
  BOTS_SSE_SAFETY_RECONCILE_MS,
  BOTS_VISIBILITY_THROTTLE_MS,
  QUESTIONS_BUSY_FALLBACK_LEGACY_MS,
  QUESTIONS_BUSY_FALLBACK_SSE_MS,
  QUESTIONS_EVENT_THROTTLE_MS,
  QUESTIONS_VISIBILITY_THROTTLE_MS,
  computeQuestionsEventDelayMs,
  isNotificationInboxLikelyCompacted,
  resolveClusterBotsPollIntervalMs,
  resolveQuestionsFallbackIntervalMs,
  shouldRefreshBotsOnVisibility,
  shouldRefreshQuestionsForNodeEvent,
  shouldRefreshQuestionsOnVisibility,
  shouldRunLegacyBotSessionsBridge,
} from '../src/lib/clusterPollingPolicy';

describe('clusterPollingPolicy', () => {
  test('useClusterBots disables 15s polling when SSE is live and preserves 15s fallback when offline', () => {
    expect(resolveClusterBotsPollIntervalMs(true)).toBe(BOTS_SSE_SAFETY_RECONCILE_MS);
    expect(resolveClusterBotsPollIntervalMs(true)).toBe(180_000);
    expect(resolveClusterBotsPollIntervalMs(false)).toBe(BOTS_FALLBACK_POLL_INTERVAL_MS);
    expect(resolveClusterBotsPollIntervalMs(false)).toBe(15_000);
  });

  test('useClusterBots throttles visibilitychange refreshes to >=30s when SSE is live', () => {
    const t0 = 1_000_000;
    // Live SSE: skip within 30s window, allow at >=30s.
    expect(shouldRefreshBotsOnVisibility(t0, t0 + 5_000, true)).toBe(false);
    expect(shouldRefreshBotsOnVisibility(t0, t0 + BOTS_VISIBILITY_THROTTLE_MS - 1, true)).toBe(
      false,
    );
    expect(shouldRefreshBotsOnVisibility(t0, t0 + BOTS_VISIBILITY_THROTTLE_MS, true)).toBe(true);
    // Initial unset timestamp allows fetch.
    expect(shouldRefreshBotsOnVisibility(0, t0, true)).toBe(true);
    // Legacy daemon without SSE: immediate visibility refresh preserved.
    expect(shouldRefreshBotsOnVisibility(t0, t0 + 1_000, false)).toBe(true);
  });

  test('legacy node_sessions compatibility bridge skips bots_gen-capable nodes while keeping legacy nodes working', () => {
    const capable = new Set<string>(['debian-dev', 'cdn-01']);
    const t0 = 100_000;

    // Modern node registered via `cluster_init.bots_gen_nodes` or `node_bots_changed` is skipped from frame 0.
    expect(
      shouldRunLegacyBotSessionsBridge({
        nodeId: 'debian-dev',
        botsGenCapableNodes: capable,
        hasBotSession: true,
        prevSyncAtMs: 0,
        nowMs: t0,
      }),
    ).toBe(false);

    // Modern node advertising `has_bots_gen: true` directly on its first `node_sessions` frame is also skipped immediately.
    expect(
      shouldRunLegacyBotSessionsBridge({
        nodeId: 'vm-0-2-centos',
        botsGenCapableNodes: new Set<string>(),
        hasBotSession: true,
        prevSyncAtMs: 0,
        nowMs: t0,
        eventHasBotsGen: true,
      }),
    ).toBe(false);

    // Older peer without `bots_gen` (e.g. un-upgraded mb3) still triggers when it owns bots and >= 2.5s elapsed.
    expect(
      shouldRunLegacyBotSessionsBridge({
        nodeId: 'luthicszhao-mb3',
        botsGenCapableNodes: capable,
        hasBotSession: true,
        prevSyncAtMs: 0,
        nowMs: t0,
      }),
    ).toBe(true);

    // Respects 2.5s throttle even for legacy peers.
    expect(
      shouldRunLegacyBotSessionsBridge({
        nodeId: 'luthicszhao-mb3',
        botsGenCapableNodes: capable,
        hasBotSession: true,
        prevSyncAtMs: t0,
        nowMs: t0 + 2_499,
      }),
    ).toBe(false);
    expect(
      shouldRunLegacyBotSessionsBridge({
        nodeId: 'luthicszhao-mb3',
        botsGenCapableNodes: capable,
        hasBotSession: true,
        prevSyncAtMs: t0,
        nowMs: t0 + 2_500,
      }),
    ).toBe(true);

    // Peers with no bot sessions are never polled by the bridge.
    expect(
      shouldRunLegacyBotSessionsBridge({
        nodeId: 'luthicszhao-mb3',
        botsGenCapableNodes: capable,
        hasBotSession: false,
        prevSyncAtMs: 0,
        nowMs: t0,
      }),
    ).toBe(false);
  });

  test('/questions eliminates idle polling and throttles event & visibility refreshes', () => {
    // Idle sessions NEVER schedule a periodic interval regardless of SSE status.
    expect(resolveQuestionsFallbackIntervalMs(false, true)).toBeNull();
    expect(resolveQuestionsFallbackIntervalMs(false, false)).toBeNull();

    // Busy sessions keep only low-frequency safety net (45s with SSE, 15s without SSE).
    expect(resolveQuestionsFallbackIntervalMs(true, true)).toBe(QUESTIONS_BUSY_FALLBACK_SSE_MS);
    expect(resolveQuestionsFallbackIntervalMs(true, true)).toBe(45_000);
    expect(resolveQuestionsFallbackIntervalMs(true, false)).toBe(QUESTIONS_BUSY_FALLBACK_LEGACY_MS);

    // Event throttle enforces 800ms coalescing delay.
    const t0 = 50_000;
    expect(computeQuestionsEventDelayMs(0, t0)).toBe(0);
    expect(computeQuestionsEventDelayMs(t0, t0 + 200)).toBe(QUESTIONS_EVENT_THROTTLE_MS - 200);
    expect(computeQuestionsEventDelayMs(t0, t0 + QUESTIONS_EVENT_THROTTLE_MS)).toBe(0);

    // Visibility refresh requires >= 15s elapsed.
    expect(shouldRefreshQuestionsOnVisibility(t0, t0 + 5_000)).toBe(false);
    expect(shouldRefreshQuestionsOnVisibility(t0, t0 + QUESTIONS_VISIBILITY_THROTTLE_MS)).toBe(
      true,
    );

    // Node filter matches only the node hosting the currently viewed session.
    expect(shouldRefreshQuestionsForNodeEvent('debian-dev', 'debian-dev', 'cdn-01')).toBe(true);
    expect(shouldRefreshQuestionsForNodeEvent('luthics-yii', 'debian-dev', 'cdn-01')).toBe(false);
    expect(shouldRefreshQuestionsForNodeEvent('cdn-01', null, 'cdn-01')).toBe(true);
    expect(shouldRefreshQuestionsForNodeEvent('debian-dev', null, 'cdn-01')).toBe(false);
  });

  test('detects compacted SSE notification slices cleanly', () => {
    expect(isNotificationInboxLikelyCompacted([{ body: 'Short text' }], 1)).toBe(false);
    expect(isNotificationInboxLikelyCompacted([{ body: 'Truncated preview…' }], 1)).toBe(true);
    expect(isNotificationInboxLikelyCompacted([{ body: 'Short' }], 5)).toBe(true);
    const thirty = Array.from({ length: 30 }, () => ({ body: 'ok' }));
    expect(isNotificationInboxLikelyCompacted(thirty, 2)).toBe(true);
  });
});
