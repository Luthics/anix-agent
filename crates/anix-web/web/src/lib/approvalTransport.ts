import type { ApprovalDecision, ElicitationDecision } from '../types';

/**
 * Maximum time to wait for a server confirmation event (`approval_resolved` /
 * `elicitation_resolved` or authoritative `snapshot` omitting the item) after
 * sending a resolution over a hot WebSocket before falling back to idempotent HTTP
 * and triggering a zombie-WS reconnect.
 */
export const APPROVAL_WS_ACK_TIMEOUT_MS = 1_000;

export type InteractionKind = 'approval' | 'elicitation';
export type InteractionWsOutcome = 'acked' | 'timeout' | { error: string };

export interface ApproveSessionHttpPayload {
  approval_id: string;
  action: ApprovalDecision['action'];
  reason?: string;
  cmd?: string;
}

export interface ResolveElicitationHttpPayload {
  elicitation_id: string;
  decision: ElicitationDecision;
}

export function formatApprovalDecisionForHttp(
  approvalId: string,
  decision: ApprovalDecision,
): ApproveSessionHttpPayload {
  switch (decision.action) {
    case 'deny':
    case 'abort':
      return {
        approval_id: approvalId,
        action: decision.action,
        reason: decision.reason,
      };
    case 'edit':
      return {
        approval_id: approvalId,
        action: decision.action,
        cmd: decision.cmd,
      };
    case 'allow_once':
    case 'allow_always_session':
    case 'allow_always_persistent':
      return {
        approval_id: approvalId,
        action: decision.action,
      };
  }
}

export function formatElicitationDecisionForHttp(
  elicitationId: string,
  decision: ElicitationDecision,
): ResolveElicitationHttpPayload {
  return {
    elicitation_id: elicitationId,
    decision,
  };
}

/**
 * Returns true when an error indicates the approval / elicitation / question / bot request was
 * already resolved (e.g. a hot WS frame beat the HTTP fallback, or another tab answered first).
 *
 * Explicitly returns false for authentication, permission, server, timeout, or transport errors
 * (`status` 0 / 401 / 403 / 408 / 5xx) so genuine failures always trigger lossless rollback.
 */
export function isIdempotentResolvedError(err: unknown): boolean {
  let status: number | undefined;
  let message = '';
  if (typeof err === 'string') {
    message = err;
  } else if (err && typeof err === 'object') {
    if ('status' in err && typeof (err as { status?: unknown }).status === 'number') {
      status = (err as { status: number }).status;
    }
    if (err instanceof Error) {
      message = err.message;
    } else if ('message' in err && typeof (err as { message?: unknown }).message === 'string') {
      message = (err as { message: string }).message;
    }
  }

  if (
    status !== undefined &&
    (status === 0 || status === 401 || status === 403 || status === 408 || status >= 500)
  ) {
    return false;
  }
  if (status === 409) {
    return true;
  }
  return /already\s+resolved|not\s+found\s+or\s+already\s+resolved|no\s+longer\s+pending|already\s+answered|already\s+cancell?ed|already\s+executing|not\s+pending/i.test(
    message,
  );
}

/**
 * Filter out any items currently in-flight optimistic resolution so concurrent polls or snapshots
 * cannot briefly flash a dismissed card back onto screen.
 * Preserves the original array reference when nothing is filtered out.
 */
export function filterOptimisticallyResolved<T>(
  items: readonly T[],
  resolvedIds: ReadonlySet<string> | undefined,
  getId: (item: T) => string,
): T[] {
  if (!resolvedIds || resolvedIds.size === 0 || items.length === 0) {
    return items as T[];
  }
  let changed = false;
  const out: T[] = [];
  for (let i = 0; i < items.length; i += 1) {
    const item = items[i];
    if (resolvedIds.has(getId(item))) {
      changed = true;
    } else {
      out.push(item);
    }
  }
  return changed ? out : (items as T[]);
}

/**
 * Losslessly restore an optimistically dismissed item back to its original slot if the server
 * request genuinely failed. Idempotent: if an item with the same ID is already present, returns
 * the existing array reference untouched.
 */
export function restoreRolledBackItem<T>(
  items: readonly T[],
  item: T,
  originalIndex: number,
  getId: (entry: T) => string,
): T[] {
  const id = getId(item);
  if (items.some((existing) => getId(existing) === id)) {
    return items as T[];
  }
  const idx = Math.max(0, Math.min(originalIndex, items.length));
  const next = items.slice();
  next.splice(idx, 0, item);
  return next;
}

/**
 * Clamp a 0-based active card index cleanly into `[0, total - 1]` whenever pending cards
 * are optimistically dismissed or refreshed so single-card queue views never go out of bounds.
 */
export function clampQueueIndex(currentIndex: number, total: number): number {
  if (total <= 0 || currentIndex < 0) return 0;
  if (currentIndex >= total) return total - 1;
  return currentIndex;
}

/** Step a 0-based active card index forward/backward within `[0, total - 1]`. */
export function stepQueueIndex(currentIndex: number, delta: number, total: number): number {
  if (total <= 1) return 0;
  return clampQueueIndex(clampQueueIndex(currentIndex, total) + delta, total);
}

interface PendingInteractionEntry {
  kind: InteractionKind;
  sessionId: string;
  itemId: string;
  resolve: (outcome: InteractionWsOutcome) => void;
  timer: ReturnType<typeof setTimeout>;
}

function interactionKey(kind: InteractionKind, sessionId: string, itemId: string): string {
  return `${kind}:${sessionId}:${itemId}`;
}

/**
 * Tracks in-flight hot-WS `resolve_approval` / `resolve_elicitation` commands awaiting server
 * acknowledgement (`approval_resolved` / `elicitation_resolved` or authoritative `snapshot`).
 */
export class PendingInteractionAckTracker {
  private readonly pending = new Map<string, PendingInteractionEntry>();

  register(
    kind: InteractionKind,
    sessionId: string,
    itemId: string,
    timeoutMs: number = APPROVAL_WS_ACK_TIMEOUT_MS,
  ): Promise<InteractionWsOutcome> {
    const key = interactionKey(kind, sessionId, itemId);
    const existing = this.pending.get(key);
    if (existing) {
      clearTimeout(existing.timer);
      this.pending.delete(key);
      existing.resolve('timeout');
    }
    return new Promise<InteractionWsOutcome>((resolve) => {
      const timer = setTimeout(() => {
        if (this.pending.delete(key)) {
          resolve('timeout');
        }
      }, timeoutMs);
      this.pending.set(key, { kind, sessionId, itemId, resolve, timer });
    });
  }

  ack(kind: InteractionKind, sessionId: string, itemId: string): boolean {
    const key = interactionKey(kind, sessionId, itemId);
    const entry = this.pending.get(key);
    if (!entry) return false;
    clearTimeout(entry.timer);
    this.pending.delete(key);
    entry.resolve('acked');
    return true;
  }

  /**
   * When an authoritative `snapshot` arrives for `sessionId`, acknowledge any pending interaction
   * whose ID is no longer in the server's pending list.
   */
  ackMissingFromSnapshot(
    sessionId: string,
    pendingApprovalIds: ReadonlySet<string>,
    pendingElicitationIds: ReadonlySet<string>,
  ): number {
    if (this.pending.size === 0) return 0;
    let acked = 0;
    for (const [key, entry] of this.pending.entries()) {
      if (entry.sessionId !== sessionId) continue;
      const stillPending =
        entry.kind === 'approval'
          ? pendingApprovalIds.has(entry.itemId)
          : pendingElicitationIds.has(entry.itemId);
      if (!stillPending) {
        clearTimeout(entry.timer);
        this.pending.delete(key);
        entry.resolve('acked');
        acked += 1;
      }
    }
    return acked;
  }

  failSession(sessionId: string | null, message: string): number {
    if (this.pending.size === 0) return 0;
    let failed = 0;
    for (const [key, entry] of this.pending.entries()) {
      if (sessionId !== null && entry.sessionId !== sessionId) continue;
      clearTimeout(entry.timer);
      this.pending.delete(key);
      entry.resolve({ error: message });
      failed += 1;
    }
    return failed;
  }

  abort(kind: InteractionKind, sessionId: string, itemId: string): boolean {
    const key = interactionKey(kind, sessionId, itemId);
    const entry = this.pending.get(key);
    if (!entry) return false;
    clearTimeout(entry.timer);
    this.pending.delete(key);
    entry.resolve('timeout');
    return true;
  }

  abortAllToFallback(): number {
    if (this.pending.size === 0) return 0;
    let released = 0;
    for (const [key, entry] of this.pending.entries()) {
      clearTimeout(entry.timer);
      this.pending.delete(key);
      entry.resolve('timeout');
      released += 1;
    }
    return released;
  }

  get pendingCount(): number {
    return this.pending.size;
  }
}

export interface DeliverInteractionParams {
  kind: InteractionKind;
  sessionId: string;
  itemId: string;
  wsPayloadJson: string;
  canUseHotWs: boolean;
  sendWsJson: (json: string) => void;
  tracker: PendingInteractionAckTracker;
  forceReconnectWs: () => void;
  sendHttp: () => Promise<{ ok?: boolean; already_resolved?: boolean } | void>;
  isTransientHttpErr: (err: unknown) => boolean;
  isAuthErr: (err: unknown) => boolean;
  wsAckTimeoutMs?: number;
  httpRetryDelayMs?: number;
}

export interface DeliverInteractionResult {
  ok: boolean;
  via: 'ws' | 'http' | 'ws_fallback_http';
  idempotent?: boolean;
  authRequired?: boolean;
  error?: string;
}

/**
 * Deliver an approval or elicitation resolution using hot WS first (0 extra proxy handshake
 * latency) with automatic 1,000ms zombie-WS detection + idempotent HTTP fallback + WS heal.
 */
export async function deliverInteractionWithHotWsFallback(
  params: DeliverInteractionParams,
): Promise<DeliverInteractionResult> {
  const {
    kind,
    sessionId,
    itemId,
    wsPayloadJson,
    canUseHotWs,
    sendWsJson,
    tracker,
    forceReconnectWs,
    sendHttp,
    isTransientHttpErr,
    isAuthErr,
    wsAckTimeoutMs = APPROVAL_WS_ACK_TIMEOUT_MS,
    httpRetryDelayMs = 450,
  } = params;

  let fellBackFromWs = false;

  if (canUseHotWs) {
    const ackPromise = tracker.register(kind, sessionId, itemId, wsAckTimeoutMs);
    let sentOverWs = true;
    try {
      sendWsJson(wsPayloadJson);
    } catch {
      sentOverWs = false;
      tracker.abort(kind, sessionId, itemId);
    }
    if (sentOverWs) {
      const outcome = await ackPromise;
      if (outcome === 'acked') {
        return { ok: true, via: 'ws' };
      }
      if (typeof outcome === 'object' && 'error' in outcome) {
        if (isIdempotentResolvedError(outcome.error)) {
          return { ok: true, via: 'ws', idempotent: true };
        }
        return { ok: false, via: 'ws', error: outcome.error };
      }
    }
    fellBackFromWs = true;
    forceReconnectWs();
  }

  const via = fellBackFromWs ? 'ws_fallback_http' : 'http';
  try {
    let res: { ok?: boolean; already_resolved?: boolean } | void;
    try {
      res = await sendHttp();
    } catch (firstErr) {
      if (isIdempotentResolvedError(firstErr)) {
        return { ok: true, via, idempotent: true };
      }
      if (isAuthErr(firstErr)) {
        return { ok: false, via, authRequired: true };
      }
      if (isTransientHttpErr(firstErr)) {
        await new Promise((r) => setTimeout(r, httpRetryDelayMs));
        res = await sendHttp();
      } else {
        throw firstErr;
      }
    }

    if (!canUseHotWs) {
      forceReconnectWs();
    }
    return {
      ok: true,
      via,
      idempotent: Boolean(res && typeof res === 'object' && res.already_resolved),
    };
  } catch (err) {
    if (isIdempotentResolvedError(err)) {
      return { ok: true, via, idempotent: true };
    }
    if (isAuthErr(err)) {
      return { ok: false, via, authRequired: true };
    }
    const msg = err instanceof Error ? err.message : 'Network error';
    return { ok: false, via, error: msg };
  }
}
