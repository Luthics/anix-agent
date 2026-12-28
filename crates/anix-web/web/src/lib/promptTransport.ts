import type { PromptDelivery, TimelineItem, TimelinePatch, WorkerSnapshot } from '../types';

/**
 * Maximum time to wait for a server confirmation frame (`timeline_patches` appending our
 * `user_message` or `workers_updated` enqueuing our `queued_prompts` entry) after transmitting
 * `send_prompt` over a hot WebSocket.
 * Kept tight at 1,000ms: backend `client_message_id` deduplication guarantees 0 duplicates even
 * if a slow WS frame arrives late, while cutting mobile half-open zombie-WS recovery in half.
 */
export const WS_SEND_ACK_TIMEOUT_MS = 1_000;

/** Background duration threshold after which a silent open WS is treated as suspect on wake. */
export const FOREGROUND_STALE_HIDDEN_MS = 15_000;
/** Inactivity threshold without any inbound server WS frame before proactively healing on wake. */
export const FOREGROUND_STALE_SILENCE_MS = 15_000;
/** Short background duration threshold that triggers a lightweight subscribe re-sync probe. */
export const FOREGROUND_PROBE_HIDDEN_MS = 3_000;

export type ForegroundWsAction = 'none' | 'reconnect' | 'probe_subscribe';

/**
 * Decide how to heal or probe the WebSocket when a browser tab returns to foreground
 * (`visibilitychange` -> `visible`) or the device regains connectivity (`online`).
 *
 * Mobile browsers frequently keep TCP sockets in `readyState === OPEN` after backgrounding or
 * carrier NAT handoffs even though the pipe is dead. Proactively reconnecting when hidden >= 15s
 * and silent >= 15s (or probing via subscribe + watchdog on shorter wakes) heals zombie sockets
 * BEFORE the user taps Send.
 */
export function decideForegroundWsAction(params: {
  wsOpen: boolean;
  hasActiveSession: boolean;
  hiddenForMs: number;
  silenceMs: number;
  isOnlineEvent: boolean;
}): ForegroundWsAction {
  if (!params.wsOpen) return 'reconnect';
  if (params.isOnlineEvent) {
    if (params.silenceMs >= FOREGROUND_STALE_SILENCE_MS) return 'reconnect';
    return params.hasActiveSession ? 'probe_subscribe' : 'none';
  }
  if (
    params.hiddenForMs >= FOREGROUND_STALE_HIDDEN_MS &&
    params.silenceMs >= FOREGROUND_STALE_SILENCE_MS
  ) {
    return 'reconnect';
  }
  if (
    params.hasActiveSession &&
    (params.hiddenForMs > FOREGROUND_PROBE_HIDDEN_MS ||
      params.silenceMs >= FOREGROUND_STALE_SILENCE_MS)
  ) {
    return 'probe_subscribe';
  }
  return 'none';
}

export type WsSendOutcome = 'acked' | 'timeout' | { error: string };

interface PendingWsSendEntry {
  sessionId: string;
  clientMessageId: string;
  textTrimmed: string;
  mediaIds: readonly string[];
  resolve: (outcome: WsSendOutcome) => void;
  timer: ReturnType<typeof setTimeout>;
}

/**
 * Tracks in-flight hot-WS `send_prompt` transmissions awaiting exact server confirmation.
 * Shared between `useWorkbench` and deterministic unit tests.
 */
export class PendingWsSendTracker {
  private readonly pending = new Map<string, PendingWsSendEntry>();

  register(
    sessionId: string,
    clientMessageId: string,
    opts?: { text?: string; mediaIds?: readonly string[]; timeoutMs?: number },
  ): Promise<WsSendOutcome> {
    const timeoutMs = opts?.timeoutMs ?? WS_SEND_ACK_TIMEOUT_MS;
    const textTrimmed = (opts?.text ?? '').trim();
    const mediaIds = opts?.mediaIds ?? [];

    const existing = this.pending.get(clientMessageId);
    if (existing) {
      clearTimeout(existing.timer);
      this.pending.delete(clientMessageId);
      existing.resolve('timeout');
    }

    return new Promise<WsSendOutcome>((resolve) => {
      const timer = setTimeout(() => {
        if (this.pending.delete(clientMessageId)) {
          resolve('timeout');
        }
      }, timeoutMs);
      this.pending.set(clientMessageId, {
        sessionId,
        clientMessageId,
        textTrimmed,
        mediaIds,
        resolve,
        timer,
      });
    });
  }

  /**
   * Acknowledge matching pending hot-WS sends when `timeline_patches` appends a `user_message`
   * matching the submitted text, id, or uploaded media. Never falsely acks on previous turns'
   * assistant streaming chunks, tool events, or notices.
   */
  ackFromTimelinePatches(sessionId: string, patches: readonly TimelinePatch[]): number {
    if (this.pending.size === 0 || patches.length === 0) return 0;
    let acked = 0;
    for (const p of patches) {
      if (p.op !== 'append' || p.item.kind !== 'user_message') continue;
      const item = p.item;
      const itemText = (item.text ?? '').trim();
      const itemMediaIds = new Set((item.media ?? []).map((m) => m.id));
      for (const [cid, entry] of this.pending.entries()) {
        if (entry.sessionId !== sessionId) continue;
        const idMatch = item.id === entry.clientMessageId;
        const textMatch = entry.textTrimmed.length > 0 && itemText === entry.textTrimmed;
        const mediaMatch =
          entry.textTrimmed.length === 0 &&
          entry.mediaIds.length > 0 &&
          entry.mediaIds.some((mid) => itemMediaIds.has(mid));
        if (idMatch || textMatch || mediaMatch) {
          clearTimeout(entry.timer);
          this.pending.delete(cid);
          entry.resolve('acked');
          acked += 1;
          break; // consume one matching user_message per pending send
        }
      }
    }
    return acked;
  }

  /**
   * Acknowledge matching pending hot-WS sends when a fresh authoritative `snapshot` already
   * includes the submitted `user_message` (e.g. after rapid subscribe resync).
   */
  ackFromSnapshotItems(sessionId: string, items: readonly TimelineItem[]): number {
    if (this.pending.size === 0 || items.length === 0) return 0;
    let acked = 0;
    for (let i = items.length - 1; i >= 0; i -= 1) {
      const item = items[i];
      if (item.kind !== 'user_message' || item.optimistic) continue;
      if (item.origin && item.origin.kind !== 'human') continue;
      const itemText = (item.text ?? '').trim();
      const itemMediaIds = new Set((item.media ?? []).map((m) => m.id));
      for (const [cid, entry] of this.pending.entries()) {
        if (entry.sessionId !== sessionId) continue;
        const idMatch = item.id === entry.clientMessageId;
        const textMatch = entry.textTrimmed.length > 0 && itemText === entry.textTrimmed;
        const mediaMatch =
          entry.textTrimmed.length === 0 &&
          entry.mediaIds.length > 0 &&
          entry.mediaIds.some((mid) => itemMediaIds.has(mid));
        if (idMatch || textMatch || mediaMatch) {
          clearTimeout(entry.timer);
          this.pending.delete(cid);
          entry.resolve('acked');
          acked += 1;
          break;
        }
      }
      if (this.pending.size === 0) break;
    }
    return acked;
  }

  /**
   * Acknowledge matching pending hot-WS sends when `workers_updated` includes the prompt inside
   * `queued_prompts` (busy + queue delivery path). Never falsely acks on unrelated `busy: false`
   * transitions from previous turns.
   */
  ackFromWorkers(sessionId: string, workers: readonly WorkerSnapshot[]): number {
    if (this.pending.size === 0 || workers.length === 0) return 0;
    let acked = 0;
    for (const w of workers) {
      const queued = w.queued_prompts ?? [];
      if (queued.length === 0) continue;
      for (const q of queued) {
        const qText = (q.text ?? '').trim();
        for (const [cid, entry] of this.pending.entries()) {
          if (entry.sessionId !== sessionId) continue;
          const idMatch = q.id === entry.clientMessageId;
          const textMatch =
            !q.id.startsWith('cm_') &&
            entry.textTrimmed.length > 0 &&
            qText === entry.textTrimmed;
          if (idMatch || textMatch) {
            clearTimeout(entry.timer);
            this.pending.delete(cid);
            entry.resolve('acked');
            acked += 1;
            break;
          }
        }
      }
    }
    return acked;
  }

  /** Fail pending hot-WS sends when the server explicitly responds with `ServerEvent::Error`. */
  failSession(sessionId: string | null, message: string): number {
    let failed = 0;
    for (const [cid, entry] of this.pending.entries()) {
      if (sessionId !== null && entry.sessionId !== sessionId) continue;
      clearTimeout(entry.timer);
      this.pending.delete(cid);
      entry.resolve({ error: message });
      failed += 1;
    }
    return failed;
  }

  /** Immediately release a specific waiter into fallback mode (e.g. if `ws.send` throws synchronously). */
  abort(clientMessageId: string): boolean {
    const entry = this.pending.get(clientMessageId);
    if (!entry) return false;
    clearTimeout(entry.timer);
    this.pending.delete(clientMessageId);
    entry.resolve('timeout');
    return true;
  }

  /** Immediately release all pending waiters into HTTP fallback when the WebSocket drops/resets. */
  abortAllToFallback(): number {
    let released = 0;
    for (const [cid, entry] of this.pending.entries()) {
      clearTimeout(entry.timer);
      this.pending.delete(cid);
      entry.resolve('timeout');
      released += 1;
    }
    return released;
  }

  get pendingCount(): number {
    return this.pending.size;
  }
}

export interface DeliverPromptParams {
  sessionId: string;
  workerId?: string;
  text: string;
  mediaIds: string[];
  delivery: PromptDelivery;
  visualUi?: boolean;
  clientMessageId: string;
  canUseHotWs: boolean;
  sendWsJson: (json: string) => void;
  tracker: PendingWsSendTracker;
  forceReconnectWs: () => void;
  sendHttp: () => Promise<void>;
  isTransientHttpErr: (err: unknown) => boolean;
  isAuthErr: (err: unknown) => boolean;
  isLegacyMediaFallbackErr?: (err: unknown) => boolean;
  wsAckTimeoutMs?: number;
  httpRetryDelayMs?: number;
}

export interface DeliverPromptResult {
  ok: boolean;
  via: 'ws' | 'http' | 'ws_fallback_http';
  authRequired?: boolean;
  error?: string;
}

/**
 * Deliver a prompt with hot-WS first (0 extra proxy handshake overhead on cross-node mobile links)
 * and automatic idempotent HTTP POST fallback sharing the exact same `clientMessageId`.
 */
export async function deliverPromptWithHotWsFallback(
  params: DeliverPromptParams,
): Promise<DeliverPromptResult> {
  const {
    sessionId,
    workerId,
    text,
    mediaIds,
    delivery,
    visualUi,
    clientMessageId,
    canUseHotWs,
    sendWsJson,
    tracker,
    forceReconnectWs,
    sendHttp,
    isTransientHttpErr,
    isAuthErr,
    isLegacyMediaFallbackErr,
    wsAckTimeoutMs = WS_SEND_ACK_TIMEOUT_MS,
    httpRetryDelayMs = 650,
  } = params;

  const wsPayload = JSON.stringify({
    type: 'send_prompt',
    session_id: sessionId,
    ...(workerId !== undefined ? { worker_id: workerId } : {}),
    text,
    media_ids: mediaIds,
    delivery,
    client_message_id: clientMessageId,
    ...(visualUi !== undefined ? { visual_ui: visualUi } : {}),
  });

  let fellBackFromWs = false;

  if (canUseHotWs) {
    const ackPromise = tracker.register(sessionId, clientMessageId, {
      text,
      mediaIds,
      timeoutMs: wsAckTimeoutMs,
    });
    let sentOverWs = true;
    try {
      sendWsJson(wsPayload);
    } catch {
      sentOverWs = false;
      tracker.abort(clientMessageId);
    }
    if (sentOverWs) {
      const outcome = await ackPromise;
      if (outcome === 'acked') {
        return { ok: true, via: 'ws' };
      }
      if (typeof outcome === 'object' && 'error' in outcome) {
        return { ok: false, via: 'ws', error: outcome.error };
      }
    }
    // Zombie/half-open WS timed out or dropped before server confirmed -> heal WS & fall back to HTTP.
    fellBackFromWs = true;
    forceReconnectWs();
  }

  try {
    try {
      await sendHttp();
    } catch (firstErr) {
      if (isAuthErr(firstErr)) {
        return { ok: false, via: fellBackFromWs ? 'ws_fallback_http' : 'http', authRequired: true };
      }
      if (!fellBackFromWs && isLegacyMediaFallbackErr?.(firstErr) && canUseHotWs) {
        sendWsJson(wsPayload);
        return { ok: true, via: 'ws' };
      }
      if (isTransientHttpErr(firstErr)) {
        await new Promise((r) => setTimeout(r, httpRetryDelayMs));
        await sendHttp();
      } else {
        throw firstErr;
      }
    }

    if (!canUseHotWs) {
      forceReconnectWs();
    }
    return { ok: true, via: fellBackFromWs ? 'ws_fallback_http' : 'http' };
  } catch (err) {
    if (isAuthErr(err)) {
      return { ok: false, via: fellBackFromWs ? 'ws_fallback_http' : 'http', authRequired: true };
    }
    const msg = err instanceof Error ? err.message : 'Network error';
    return {
      ok: false,
      via: fellBackFromWs ? 'ws_fallback_http' : 'http',
      error: msg,
    };
  }
}
