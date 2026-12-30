import { useCallback, useEffect, useRef, useState } from 'react';
import {
  ApiError,
  approveSession,
  buildWsUrl,
  createSession as apiCreateSession,
  deleteSession as apiDeleteSession,
  fetchHost,
  fetchSessionHistory,
  fetchSessions,
  fetchTimelineItem,
  forkSession as apiForkSession,
  markSessionRead,
  markSessionUnread,
  cancelSessionQueued,
  resolveSessionElicitation,
  sendSessionPrompt,
  steerSessionQueued,
  setActiveApiNode,
} from '../api';
import {
  deliverInteractionWithHotWsFallback,
  filterOptimisticallyResolved,
  formatApprovalDecisionForHttp,
  formatElicitationDecisionForHttp,
  isIdempotentResolvedError,
  PendingInteractionAckTracker,
  restoreRolledBackItem,
} from '../lib/approvalTransport';
import {
  clearSessionDraftInCache,
  createClientMessageId,
  formatDraftPreview,
  getTabDraftClientId,
  normalizeDraftText,
} from '../lib/draftSync';
import {
  appendOptimisticUserMessage,
  applyTimelinePatchesWithOptimistic,
  countAuthoritativeItems,
  createOptimisticUserMessage,
  latestAuthoritativeSeq,
  reconcileSnapshotWithOptimistic,
  removeOptimisticUserMessage,
  shouldInsertOptimisticUserMessage,
  stripOptimisticFromSnapshot,
} from '../lib/optimisticTimeline';
import {
  decideForegroundWsAction,
  deliverPromptWithHotWsFallback,
  PendingWsSendTracker,
} from '../lib/promptTransport';
import type {
  ApprovalDecision,
  ApprovalSummary,
  ClientCommand,
  CreateSessionRequest,
  ElicitationDecision,
  ElicitationSummary,
  HostInfo,
  ServerEvent,
  SessionListItem,
  SessionSnapshot,
  TimelineItem,
  TimelinePatch,
  TimelineView,
} from '../types';

export interface ToastMessage {
  id: number;
  kind: 'info' | 'error' | 'success';
  text: string;
}

export type WsStatus = 'connecting' | 'connected' | 'reconnecting';

export function applyTimelinePatches(items: TimelineItem[], patches: TimelinePatch[]): TimelineItem[] {
  if (patches.length === 0) return items;

  // O(1) fast path: all incoming patches are `append_delta` targeting the trailing item
  // (the overwhelming majority of frames during long streaming/persistent runs).
  if (items.length > 0) {
    const tailIdx = items.length - 1;
    const tail = items[tailIdx];
    if (tail.kind === 'reasoning' || tail.kind === 'assistant_message') {
      let allTailDeltas = true;
      let nextSeq = tail.seq;
      let deltaBuf = '';
      for (let i = 0; i < patches.length; i++) {
        const p = patches[i];
        if (p.op !== 'append_delta' || p.id !== tail.id) {
          allTailDeltas = false;
          break;
        }
        if (p.seq > nextSeq) {
          nextSeq = p.seq;
          deltaBuf += p.delta;
        }
      }
      if (allTailDeltas) {
        if (deltaBuf.length === 0 && nextSeq === tail.seq) return items;
        const next = items.slice();
        next[tailIdx] = { ...tail, seq: nextSeq, text: tail.text + deltaBuf, streaming: true };
        return next;
      }
    }
  }

  let next = items.slice();
  const idxById = new Map<string, number>();
  for (let i = 0; i < next.length; i++) {
    idxById.set(next[i].id, i);
  }

  for (const p of patches) {
    switch (p.op) {
      case 'reset': {
        next = p.items.slice();
        idxById.clear();
        for (let i = 0; i < next.length; i++) {
          idxById.set(next[i].id, i);
        }
        break;
      }
      case 'append': {
        const existing = idxById.get(p.item.id);
        if (existing !== undefined) {
          if (p.item.seq >= next[existing].seq) {
            next[existing] = p.item;
          }
        } else {
          idxById.set(p.item.id, next.length);
          next.push(p.item);
        }
        break;
      }
      case 'append_delta': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (
            p.seq > item.seq &&
            (item.kind === 'reasoning' || item.kind === 'assistant_message')
          ) {
            next[idx] = { ...item, seq: p.seq, text: item.text + p.delta, streaming: true };
          }
        }
        break;
      }
      case 'finalize': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (
            p.seq > item.seq &&
            (item.kind === 'reasoning' || item.kind === 'assistant_message')
          ) {
            next[idx] = { ...item, seq: p.seq, streaming: false };
          }
        }
        break;
      }
      case 'update_assistant_meta': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (p.seq > item.seq && item.kind === 'assistant_message') {
            next[idx] = {
              ...item,
              seq: p.seq,
              model: p.model ?? item.model,
              provider: p.provider ?? item.provider,
              input_tokens: p.input_tokens ?? item.input_tokens,
              output_tokens: p.output_tokens ?? item.output_tokens,
            };
          }
        }
        break;
      }
      case 'update_tool_input': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (p.seq > item.seq && item.kind === 'tool_call') {
            next[idx] = {
              ...item,
              seq: p.seq,
              cmd: p.cmd ?? item.cmd,
              input: p.input ?? item.input,
              meta: p.meta ?? item.meta,
            };
          }
        }
        break;
      }
      case 'update_tool_output': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (p.seq > item.seq && item.kind === 'tool_call') {
            next[idx] = { ...item, seq: p.seq, output: p.raw_output };
          }
        }
        break;
      }
      case 'set_tool_waiting': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (p.seq > item.seq && item.kind === 'tool_call') {
            next[idx] = { ...item, seq: p.seq, waiting: p.waiting };
          }
        }
        break;
      }
      case 'finish_tool': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (p.seq > item.seq && item.kind === 'tool_call') {
            next[idx] = {
              ...item,
              seq: p.seq,
              exit_code: p.exit_code,
              turn_id: p.turn_id,
              duration_ms: p.duration_ms,
              running: false,
              waiting: false,
            };
          }
        }
        break;
      }
    }
  }
  return next;
}

const DEFAULT_TURN_WINDOW = 15;
const DEFAULT_ITEM_CAP = 120;
export const BOT_PURE_ITEM_CAP = 40;
const SNAPSHOT_LRU_MAX = 24;
const SUPPORTS_WS_GZIP = typeof DecompressionStream === 'function';

function buildSubscribePayload(
  sessionId: string,
  view: TimelineView,
  expanded = false,
): ClientCommand {
  if (view === 'bot_pure') {
    return {
      type: 'subscribe',
      session_id: sessionId,
      limit_items: expanded ? undefined : BOT_PURE_ITEM_CAP,
      slim: true,
      view: 'bot_pure',
    };
  }
  return {
    type: 'subscribe',
    session_id: sessionId,
    limit_turns: expanded ? undefined : DEFAULT_TURN_WINDOW,
    limit_items: expanded ? undefined : DEFAULT_ITEM_CAP,
    slim: true,
    view: 'full',
  };
}

/**
 * Live-stream memory bounds for multi-hour persistent sessions:
 * - Settled `tool_call` / `reasoning` items older than `LIVE_KEEP_FULL_TAIL` are slimmed in place
 *   with `omitted_bytes` (clicking them transparently re-hydrates via `/items/:id`).
 * - When following the bottom of an unexpanded live stream, growing past `LIVE_ITEM_HIGH_WATER`
 *   slides the active window down to `LIVE_ITEM_KEEP` and marks `truncated = true` so earlier
 *   items remain one click away via "Show earlier history".
 */
export const LIVE_ITEM_HIGH_WATER = 420;
export const LIVE_ITEM_KEEP = 260;
export const LIVE_KEEP_FULL_TAIL = 24;
const LIVE_SLIM_REASONING_THRESHOLD = 480;
const LIVE_SLIM_REASONING_PREVIEW = 240;
const LIVE_SLIM_TOOL_INPUT_THRESHOLD = 1024;
const LIVE_SLIM_TOOL_INPUT_PREVIEW = 512;
const LIVE_SLIM_TOOL_OUTPUT_THRESHOLD = 512;
const LIVE_SLIM_TOOL_OUTPUT_PREVIEW = 256;
const PURE_DELTA_COALESCE_MS = 50;

export function coalescePendingPatches(target: TimelinePatch[], incoming: TimelinePatch[]): void {
  for (let i = 0; i < incoming.length; i++) {
    const p = incoming[i];
    const prev = target.length > 0 ? target[target.length - 1] : null;
    if (
      prev &&
      prev.op === 'append_delta' &&
      p.op === 'append_delta' &&
      prev.id === p.id &&
      prev.field === p.field &&
      p.seq > prev.seq
    ) {
      target[target.length - 1] = {
        ...prev,
        seq: p.seq,
        delta: prev.delta + p.delta,
      };
    } else {
      target.push(p);
    }
  }
}

export interface CompactLiveTimelineOptions {
  allowWindowTrim: boolean;
  hydratedIds?: ReadonlySet<string>;
  highWater?: number;
  keepItems?: number;
  keepFullTail?: number;
}

export function compactLiveTimeline(
  items: TimelineItem[],
  opts: CompactLiveTimelineOptions,
): { items: TimelineItem[]; trimmed: boolean } {
  const highWater = opts.highWater ?? LIVE_ITEM_HIGH_WATER;
  const keepItems = opts.keepItems ?? LIVE_ITEM_KEEP;
  const keepFullTail = opts.keepFullTail ?? LIVE_KEEP_FULL_TAIL;
  const hydrated = opts.hydratedIds;

  let trimmed = false;
  let working = items;

  if (opts.allowWindowTrim && working.length > highWater && keepItems > 0 && keepItems < working.length) {
    const rawCut = working.length - keepItems;
    let cut = rawCut;
    // Prefer slicing on a `user_message` boundary near `rawCut` without shrinking below half of `keepItems`.
    const maxSnap = working.length - Math.max(1, Math.floor(keepItems / 2));
    for (let i = rawCut; i < maxSnap; i++) {
      if (working[i].kind === 'user_message') {
        cut = i;
        break;
      }
    }
    working = working.slice(cut);
    trimmed = cut > 0;
  }

  const slimEnd = Math.max(0, working.length - keepFullTail);
  if (slimEnd === 0) {
    return { items: working, trimmed };
  }

  let slimmedArr: TimelineItem[] | null = null;
  for (let i = 0; i < slimEnd; i++) {
    const it = working[i];
    if (hydrated?.has(it.id)) continue;
    if (it.kind === 'reasoning') {
      if (it.streaming || (it.omitted_bytes ?? 0) > 0) continue;
      if (it.text.length <= LIVE_SLIM_REASONING_THRESHOLD) continue;
      const preview = `${it.text.slice(0, LIVE_SLIM_REASONING_PREVIEW)}…`;
      const omitted = it.text.length - LIVE_SLIM_REASONING_PREVIEW;
      if (!slimmedArr) slimmedArr = working.slice();
      slimmedArr[i] = { ...it, text: preview, omitted_bytes: omitted };
    } else if (it.kind === 'tool_call') {
      if (it.running || it.waiting || (it.omitted_bytes ?? 0) > 0) continue;
      const outLen = it.output?.length ?? 0;
      const inLen = it.input?.length ?? 0;
      if (outLen <= LIVE_SLIM_TOOL_OUTPUT_THRESHOLD && inLen <= LIVE_SLIM_TOOL_INPUT_THRESHOLD) {
        continue;
      }
      let omitted = 0;
      let nextOutput = it.output;
      if (it.output && outLen > LIVE_SLIM_TOOL_OUTPUT_THRESHOLD) {
        nextOutput = `${it.output.slice(0, LIVE_SLIM_TOOL_OUTPUT_PREVIEW)}…`;
        omitted += outLen - LIVE_SLIM_TOOL_OUTPUT_PREVIEW;
      }
      let nextInput = it.input;
      if (it.input && inLen > LIVE_SLIM_TOOL_INPUT_THRESHOLD) {
        nextInput = `${it.input.slice(0, LIVE_SLIM_TOOL_INPUT_PREVIEW)}…`;
        omitted += inLen - LIVE_SLIM_TOOL_INPUT_PREVIEW;
      }
      if (!slimmedArr) slimmedArr = working.slice();
      slimmedArr[i] = { ...it, output: nextOutput, input: nextInput, omitted_bytes: omitted };
    }
  }

  return { items: slimmedArr ?? working, trimmed };
}

export function snapshotCacheKey(
  nodeId: string | null,
  sessionId: string,
  view: TimelineView = 'full',
): string {
  return `${nodeId ?? '__local__'}:${sessionId}:${view}`;
}

export async function decodeWsMessageData(data: unknown): Promise<string | null> {
  if (typeof data === 'string') return data;
  if (!SUPPORTS_WS_GZIP) return null;
  try {
    if (data instanceof Blob) {
      const stream = data.stream().pipeThrough(new DecompressionStream('gzip'));
      return await new Response(stream).text();
    }
    if (data instanceof ArrayBuffer) {
      const stream = new Blob([data]).stream().pipeThrough(new DecompressionStream('gzip'));
      return await new Response(stream).text();
    }
  } catch {
    // Fallback: try decoding raw UTF-8 if binary frame wasn't gzip.
    try {
      if (data instanceof Blob) return await data.text();
      if (data instanceof ArrayBuffer) return new TextDecoder().decode(data);
    } catch {
      return null;
    }
  }
  return null;
}

/** Preserve already-hydrated full `tool_call` / `reasoning` items across slim reconnect snapshots. */
export function preserveHydratedItems(
  prevItems: TimelineItem[] | undefined,
  nextItems: TimelineItem[],
): TimelineItem[] {
  if (!prevItems || prevItems.length === 0) return nextItems;
  const hydratedById = new Map<string, TimelineItem>();
  for (const it of prevItems) {
    if (
      (it.kind === 'tool_call' || it.kind === 'reasoning') &&
      (it.omitted_bytes == null || it.omitted_bytes === 0)
    ) {
      hydratedById.set(it.id, it);
    }
  }
  if (hydratedById.size === 0) return nextItems;
  let changed = false;
  const merged = nextItems.map((it) => {
    if (
      (it.kind === 'tool_call' || it.kind === 'reasoning') &&
      (it.omitted_bytes ?? 0) > 0
    ) {
      const prev = hydratedById.get(it.id);
      if (prev && prev.kind === it.kind && prev.seq >= it.seq) {
        changed = true;
        return prev;
      }
    }
    return it;
  });
  return changed ? merged : nextItems;
}

export function useWorkbench(
  activeNodeId: string | null = null,
  initialSessionId: string | null = null,
) {
  const [host, setHost] = useState<HostInfo | null>(null);
  const [sessions, setSessions] = useState<SessionListItem[]>([]);
  const [sessionsLoadedNodeId, setSessionsLoadedNodeId] = useState<string | null | undefined>(
    undefined,
  );
  const [snapshot, setSnapshot] = useState<SessionSnapshot | null>(null);
  const [snapshotNodeId, setSnapshotNodeId] = useState<string | null | undefined>(undefined);
  const [wsStatus, setWsStatus] = useState<WsStatus>('connecting');
  const [authRequired, setAuthRequired] = useState(false);
  const [authEpoch, setAuthEpoch] = useState(0);
  const [toasts, setToasts] = useState<ToastMessage[]>([]);
  const [switchingSessionId, setSwitchingSessionId] = useState<string | null>(initialSessionId);
  const [loadingEarlier, setLoadingEarlier] = useState(false);
  const [sendingPrompt, setSendingPrompt] = useState(false);
  const [nodeError, setNodeError] = useState<{ status: number; message: string } | null>(null);
  const [retryEpoch, setRetryEpoch] = useState(0);
  const [sessionsChangedSeq, setSessionsChangedSeq] = useState(0);

  const wsRef = useRef<WebSocket | null>(null);
  const activeNodeIdRef = useRef<string | null>(activeNodeId);
  const nodeEpochRef = useRef<number>(0);
  const sessionsCacheRef = useRef<Map<string, SessionListItem[]>>(new Map());
  const hostCacheRef = useRef<Map<string, HostInfo>>(new Map());
  const snapshotCacheRef = useRef<Map<string, { snapshot: SessionSnapshot; lastSeq: number }>>(
    new Map(),
  );
  const snapshotRef = useRef<SessionSnapshot | null>(null);
  const loadingEarlierRef = useRef(false);
  const hydratingItemsRef = useRef<Set<string>>(new Set());
  const pendingRevalidateSidRef = useRef<string | null>(null);
  const revalidateWatchdogRef = useRef<{ retry: number | null; heal: number | null }>({
    retry: null,
    heal: null,
  });
  const hiddenAtRef = useRef<number | null>(null);
  const primedTargetRef = useRef<{
    nodeId: string | null;
    sessionId: string;
    view: TimelineView;
  } | null>(
    initialSessionId
      ? { nodeId: activeNodeId, sessionId: initialSessionId, view: 'full' }
      : null,
  );
  const hasSnapshotRef = useRef(false);
  const snapshotSessionIdRef = useRef<string | null>(null);
  const snapshotViewRef = useRef<TimelineView>('full');
  const activeSessionIdRef = useRef<string | null>(initialSessionId);
  const activeViewRef = useRef<TimelineView>('full');
  const stopWsReconnectRef = useRef(false);
  const expandedSessionsRef = useRef<Set<string>>(new Set());
  const manualHistorySessionsRef = useRef<Set<string>>(new Set());
  const hydratedItemIdsRef = useRef<Set<string>>(new Set());
  const followingBottomRef = useRef<boolean>(true);
  const lastSeqRef = useRef<number>(0);
  const pendingPatchesRef = useRef<Map<string, TimelinePatch[]>>(new Map());
  const rafRef = useRef<number | null>(null);
  const patchTimerRef = useRef<number | null>(null);
  const lastPatchFlushAtRef = useRef<number>(0);
  const toastSeqRef = useRef(1);
  const refreshTimerRef = useRef<number | null>(null);
  const sessionsRefreshInflightEpochRef = useRef<number | null>(null);
  const sessionsRefreshPendingRef = useRef<{ includeHost: boolean } | null>(null);
  const lastSessionsRefreshAtRef = useRef<number>(0);
  const wsNodeRef = useRef<string | null | undefined>(undefined);
  const lastWsFrameAtRef = useRef<number>(0);
  const wsSendTrackerRef = useRef<PendingWsSendTracker>(new PendingWsSendTracker());
  const interactionAckTrackerRef = useRef<PendingInteractionAckTracker>(
    new PendingInteractionAckTracker(),
  );
  const optimisticResolvedApprovalsRef = useRef<Map<string, Set<string>>>(new Map());
  const optimisticResolvedElicitationsRef = useRef<Map<string, Set<string>>>(new Map());
  const inFlightSendsRef = useRef<number>(0);
  const sendChainsRef = useRef<Map<string, Promise<unknown>>>(new Map());
  const forceReconnectRef = useRef<(() => void) | null>(null);

  const interactionSessionKey = (nodeId: string | null, sessionId: string) =>
    `${nodeId ?? '__local__'}:${sessionId}`;

  const applyOptimisticInteractionFilter = useCallback(
    (nodeId: string | null, snap: SessionSnapshot): SessionSnapshot => {
      const sKey = interactionSessionKey(nodeId, snap.session_id);
      const nextApprovals = filterOptimisticallyResolved(
        snap.pending_approvals,
        optimisticResolvedApprovalsRef.current.get(sKey),
        (a) => a.approval_id,
      );
      const rawElicitations = snap.pending_elicitations ?? [];
      const nextElicitations = filterOptimisticallyResolved(
        rawElicitations,
        optimisticResolvedElicitationsRef.current.get(sKey),
        (e) => e.elicitation_id,
      );
      if (nextApprovals === snap.pending_approvals && nextElicitations === rawElicitations) {
        return snap;
      }
      return {
        ...snap,
        pending_approvals: nextApprovals,
        pending_elicitations: nextElicitations,
      };
    },
    [],
  );

  const putSnapshotCache = useCallback(
    (
      nodeId: string | null,
      snap: SessionSnapshot,
      seq: number,
      viewOverride?: TimelineView,
    ) => {
      const cleanSnap = stripOptimisticFromSnapshot(snap);
      const view: TimelineView = viewOverride ?? cleanSnap.timeline.view ?? activeViewRef.current;
      const key = snapshotCacheKey(nodeId, cleanSnap.session_id, view);
      const map = snapshotCacheRef.current;
      map.delete(key);
      map.set(key, { snapshot: cleanSnap, lastSeq: seq });
      while (map.size > SNAPSHOT_LRU_MAX) {
        const oldest = map.keys().next().value;
        if (oldest === undefined) break;
        map.delete(oldest);
      }
    },
    [],
  );

  const getSnapshotCache = useCallback(
    (nodeId: string | null, sessionId: string, view: TimelineView = 'full') => {
      const key = snapshotCacheKey(nodeId, sessionId, view);
      const map = snapshotCacheRef.current;
      const hit = map.get(key);
      if (!hit) return null;
      map.delete(key);
      map.set(key, hit);
      return hit;
    },
    [],
  );

  snapshotRef.current = snapshot;

  // Keep global api.ts prefix synchronized before any requests fire
  activeNodeIdRef.current = activeNodeId;
  setActiveApiNode(activeNodeId);

  const pushToast = useCallback((text: string, kind: ToastMessage['kind'] = 'info') => {
    const id = toastSeqRef.current++;
    setToasts((prev) => [...prev.slice(-3), { id, kind, text }]);
    window.setTimeout(() => {
      setToasts((prev) => prev.filter((t) => t.id !== id));
    }, 4500);
  }, []);

  const dismissToast = useCallback((id: number) => {
    setToasts((prev) => prev.filter((t) => t.id !== id));
  }, []);

  const markPaired = useCallback(() => {
    setAuthRequired(false);
    setNodeError(null);
    setAuthEpoch((n) => n + 1);
  }, []);

  const markRead = useCallback(
    async (sessionId: string): Promise<void> => {
      if (!sessionId) return;
      const cacheKey = activeNodeId ?? '__local__';
      setSessions((prev) => {
        const next = prev.map((s) =>
          s.id === sessionId && s.has_unread ? { ...s, has_unread: false } : s,
        );
        sessionsCacheRef.current.set(cacheKey, next);
        return next;
      });
      try {
        await markSessionRead(sessionId, activeNodeId);
      } catch {
        // ignore transient errors; backend state remains authoritative on next refresh
      }
    },
    [activeNodeId],
  );

  const markUnread = useCallback(
    async (sessionId: string): Promise<boolean> => {
      if (!sessionId) return false;
      const cacheKey = activeNodeId ?? '__local__';
      setSessions((prev) => {
        const next = prev.map((s) =>
          s.id === sessionId ? { ...s, has_unread: true } : s,
        );
        sessionsCacheRef.current.set(cacheKey, next);
        return next;
      });
      try {
        await markSessionUnread(sessionId, activeNodeId);
        return true;
      } catch (err) {
        const msg = err instanceof Error ? err.message : 'Failed to mark session unread';
        pushToast(msg, 'error');
        return false;
      }
    },
    [activeNodeId, pushToast],
  );

  const retryNode = useCallback(() => {
    setNodeError(null);
    setRetryEpoch((n) => n + 1);
  }, []);

  const primeTargetSession = useCallback(
    (nodeId: string | null, sessionId: string, view: TimelineView = 'full') => {
      primedTargetRef.current = { nodeId, sessionId, view };
    },
    [],
  );

  const runRefreshSessions = useCallback(
    async (includeHost: boolean) => {
      const SESSIONS_REFRESH_COOLDOWN_MS = 800;
      const epoch = nodeEpochRef.current;
      const targetNode = activeNodeId;
      if (sessionsRefreshInflightEpochRef.current === epoch) {
        const prev = sessionsRefreshPendingRef.current;
        sessionsRefreshPendingRef.current = {
          includeHost: includeHost || Boolean(prev?.includeHost),
        };
        return;
      }
      sessionsRefreshInflightEpochRef.current = epoch;
      try {
        if (includeHost) {
          const [list, info] = await Promise.all([
            fetchSessions(targetNode),
            fetchHost(targetNode),
          ]);
          // Discard stale responses if user already switched to another node or retried.
          if (nodeEpochRef.current !== epoch) return;
          const cacheKey = targetNode ?? '__local__';
          sessionsCacheRef.current.set(cacheKey, list);
          hostCacheRef.current.set(cacheKey, info);
          setSessions(list);
          setSessionsLoadedNodeId(targetNode);
          setHost(info);
          setAuthRequired(false);
          setNodeError(null);
        } else {
          const list = await fetchSessions(targetNode);
          if (nodeEpochRef.current !== epoch) return;
          const cacheKey = targetNode ?? '__local__';
          sessionsCacheRef.current.set(cacheKey, list);
          setSessions(list);
          setSessionsLoadedNodeId(targetNode);
          setAuthRequired(false);
          setNodeError(null);
        }
      } catch (err) {
        if (nodeEpochRef.current !== epoch) return;
        if (err instanceof ApiError && err.status === 401 && targetNode === null) {
          setAuthRequired(true);
        } else if (err instanceof ApiError && err.status !== 0 && err.status !== 408) {
          setNodeError({ status: err.status, message: err.message });
        }
      } finally {
        if (sessionsRefreshInflightEpochRef.current === epoch) {
          sessionsRefreshInflightEpochRef.current = null;
          lastSessionsRefreshAtRef.current = Date.now();
          const pending = sessionsRefreshPendingRef.current;
          sessionsRefreshPendingRef.current = null;
          if (pending && nodeEpochRef.current === epoch && refreshTimerRef.current === null) {
            refreshTimerRef.current = window.setTimeout(() => {
              refreshTimerRef.current = null;
              void runRefreshSessions(pending.includeHost);
            }, SESSIONS_REFRESH_COOLDOWN_MS);
          }
        }
      }
    },
    [activeNodeId],
  );

  const refreshSessions = useCallback(() => runRefreshSessions(true), [runRefreshSessions]);

  const hostRefreshTimerRef = useRef<number | null>(null);
  const refreshHost = useCallback(async () => {
    const epoch = nodeEpochRef.current;
    const targetNode = activeNodeIdRef.current;
    try {
      const info = await fetchHost(targetNode);
      if (nodeEpochRef.current !== epoch) return;
      const cacheKey = targetNode ?? '__local__';
      hostCacheRef.current.set(cacheKey, info);
      setHost(info);
    } catch {
      // ignore transient refresh failures
    }
  }, []);

  const scheduleRefreshHost = useCallback(() => {
    if (hostRefreshTimerRef.current !== null) return;
    hostRefreshTimerRef.current = window.setTimeout(() => {
      hostRefreshTimerRef.current = null;
      void refreshHost();
    }, 150);
  }, [refreshHost]);

  const scheduleRefreshSessions = useCallback(() => {
    const SESSIONS_REFRESH_COOLDOWN_MS = 800;
    const epoch = nodeEpochRef.current;
    if (sessionsRefreshInflightEpochRef.current === epoch) {
      const prev = sessionsRefreshPendingRef.current;
      sessionsRefreshPendingRef.current = { includeHost: Boolean(prev?.includeHost) };
      return;
    }
    if (refreshTimerRef.current !== null) return;
    const elapsed = Date.now() - lastSessionsRefreshAtRef.current;
    const delay = Math.max(200, SESSIONS_REFRESH_COOLDOWN_MS - elapsed);
    refreshTimerRef.current = window.setTimeout(() => {
      refreshTimerRef.current = null;
      void runRefreshSessions(false);
    }, delay);
  }, [runRefreshSessions]);

  const forkActiveSession = useCallback(
    async (
      sessionId: string,
      opts: { leaf_id?: number; title?: string } = {},
    ): Promise<SessionSnapshot> => {
      const epoch = nodeEpochRef.current;
      const targetNode = activeNodeIdRef.current;
      const forked = await apiForkSession(sessionId, opts, targetNode);
      if (nodeEpochRef.current !== epoch) return forked;
      activeSessionIdRef.current = forked.session_id;
      activeViewRef.current = 'full';
      snapshotSessionIdRef.current = forked.session_id;
      snapshotViewRef.current = 'full';
      hasSnapshotRef.current = true;
      lastSeqRef.current = 0;
      pendingPatchesRef.current.clear();
      setSwitchingSessionId(null);
      setSnapshot(forked);
      setSnapshotNodeId(targetNode);
      putSnapshotCache(targetNode, forked, 0, 'full');
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify(buildSubscribePayload(forked.session_id, 'full')));
      }
      scheduleRefreshSessions();
      return forked;
    },
    [putSnapshotCache, scheduleRefreshSessions],
  );

  const setTimelineFollowingBottom = useCallback((following: boolean) => {
    followingBottomRef.current = following;
  }, []);

  const flushPendingPatches = useCallback(() => {
    rafRef.current = null;
    if (patchTimerRef.current !== null) {
      window.clearTimeout(patchTimerRef.current);
      patchTimerRef.current = null;
    }
    lastPatchFlushAtRef.current = performance.now();
    const sid = activeSessionIdRef.current;
    if (!sid) {
      pendingPatchesRef.current.clear();
      return;
    }
    const batch = pendingPatchesRef.current.get(sid);
    pendingPatchesRef.current.clear();
    if (!batch || batch.length === 0) return;

    setSnapshot((prev) => {
      if (!prev || prev.session_id !== sid) return prev;
      const hadReset = batch.some((p) => p.op === 'reset');
      if (hadReset) {
        manualHistorySessionsRef.current.delete(sid);
        hydratedItemIdsRef.current.clear();
      }
      const patched = applyTimelinePatchesWithOptimistic(
        prev.timeline.items,
        batch,
        applyTimelinePatches,
      );
      const lastSeq = batch[batch.length - 1];
      const seq = 'seq' in lastSeq ? lastSeq.seq : lastSeq.item.seq;
      const deltaLen =
        countAuthoritativeItems(patched) - countAuthoritativeItems(prev.timeline.items);
      const prevTotal = prev.timeline.total_items ?? countAuthoritativeItems(prev.timeline.items);
      const allowWindowTrim =
        !hadReset &&
        deltaLen > 0 &&
        followingBottomRef.current &&
        !expandedSessionsRef.current.has(sid) &&
        !manualHistorySessionsRef.current.has(sid);
      const compacted = compactLiveTimeline(patched, {
        allowWindowTrim,
        hydratedIds: hydratedItemIdsRef.current,
      });
      const nextSnap: SessionSnapshot = {
        ...prev,
        timeline: {
          seq,
          items: compacted.items,
          truncated: hadReset ? false : prev.timeline.truncated || compacted.trimmed,
          total_items: hadReset ? compacted.items.length : Math.max(compacted.items.length, prevTotal + deltaLen),
          view: prev.timeline.view,
        },
      };
      putSnapshotCache(
        activeNodeIdRef.current,
        nextSnap,
        lastSeqRef.current,
        prev.timeline.view ?? activeViewRef.current,
      );
      return nextSnap;
    });
  }, [putSnapshotCache]);

  const queuePatches = useCallback(
    (sessionId: string, patches: TimelinePatch[]) => {
      if (sessionId !== activeSessionIdRef.current) return;
      let existing = pendingPatchesRef.current.get(sessionId);
      if (existing) {
        coalescePendingPatches(existing, patches);
      } else {
        existing = [];
        coalescePendingPatches(existing, patches);
        pendingPatchesRef.current.set(sessionId, existing);
      }
      const hasStructural = patches.some((p) => p.op !== 'append_delta');
      if (hasStructural) {
        if (patchTimerRef.current !== null) {
          window.clearTimeout(patchTimerRef.current);
          patchTimerRef.current = null;
        }
        if (rafRef.current === null) {
          rafRef.current = window.requestAnimationFrame(flushPendingPatches);
        }
        return;
      }
      if (rafRef.current !== null || patchTimerRef.current !== null) return;
      const elapsed = performance.now() - lastPatchFlushAtRef.current;
      if (elapsed >= PURE_DELTA_COALESCE_MS) {
        rafRef.current = window.requestAnimationFrame(flushPendingPatches);
      } else {
        patchTimerRef.current = window.setTimeout(() => {
          patchTimerRef.current = null;
          if (rafRef.current === null) {
            rafRef.current = window.requestAnimationFrame(flushPendingPatches);
          }
        }, Math.max(4, Math.ceil(PURE_DELTA_COALESCE_MS - elapsed)));
      }
    },
    [flushPendingPatches],
  );

  const sendCommand = useCallback(
    (cmd: ClientCommand): boolean => {
      const ws = wsRef.current;
      if (!ws || ws.readyState !== WebSocket.OPEN) {
        if (!authRequired) {
          pushToast('Not connected to server — retrying…', 'error');
        }
        return false;
      }
      ws.send(JSON.stringify(cmd));
      return true;
    },
    [authRequired, pushToast],
  );

  const syncSessionDraft = useCallback(
    (sessionId: string, rawText: string, expectedNodeId: string | null) => {
      const text = normalizeDraftText(rawText);
      const preview = formatDraftPreview(text);
      const clientId = getTabDraftClientId();
      for (const view of ['full', 'bot_pure'] as const) {
        const cached = getSnapshotCache(expectedNodeId, sessionId, view);
        if (cached) {
          putSnapshotCache(
            expectedNodeId,
            {
              ...cached.snapshot,
              draft_text: text,
              draft_source_client_id: text ? clientId : null,
            },
            cached.lastSeq,
            view,
          );
        }
      }
      if (activeNodeIdRef.current === expectedNodeId) {
        setSessions((prev) => {
          let changed = false;
          const next = prev.map((item) => {
            if (item.id !== sessionId) return item;
            if ((item.draft_preview ?? null) === preview) return item;
            changed = true;
            return { ...item, draft_preview: preview };
          });
          if (!changed) return prev;
          sessionsCacheRef.current.set(expectedNodeId ?? '__local__', next);
          return next;
        });
        const ws = wsRef.current;
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(
            JSON.stringify({
              type: 'set_draft',
              session_id: sessionId,
              text,
              client_id: clientId,
            }),
          );
        }
      }
    },
    [getSnapshotCache, putSnapshotCache],
  );

  const clearRevalidateWatchdog = useCallback(() => {
    pendingRevalidateSidRef.current = null;
    if (revalidateWatchdogRef.current.retry !== null) {
      window.clearTimeout(revalidateWatchdogRef.current.retry);
      revalidateWatchdogRef.current.retry = null;
    }
    if (revalidateWatchdogRef.current.heal !== null) {
      window.clearTimeout(revalidateWatchdogRef.current.heal);
      revalidateWatchdogRef.current.heal = null;
    }
  }, []);

  const armRevalidateWatchdog = useCallback(
    (sessionId: string) => {
      clearRevalidateWatchdog();
      pendingRevalidateSidRef.current = sessionId;
      revalidateWatchdogRef.current.retry = window.setTimeout(() => {
        if (pendingRevalidateSidRef.current !== sessionId) return;
        if (activeSessionIdRef.current !== sessionId) return;
        const ws = wsRef.current;
        if (ws && ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify(buildSubscribePayload(sessionId, activeViewRef.current)));
        } else {
          forceReconnectRef.current?.();
        }
      }, 3500);
      revalidateWatchdogRef.current.heal = window.setTimeout(() => {
        if (pendingRevalidateSidRef.current !== sessionId) return;
        if (activeSessionIdRef.current !== sessionId) return;
        // No fresh snapshot arrived after retry => socket is likely half-open/stalled; reconnect cleanly.
        forceReconnectRef.current?.();
      }, 7500);
    },
    [clearRevalidateWatchdog],
  );

  const selectSession = useCallback(
    (sessionId: string, opts?: { view?: TimelineView }) => {
      const targetView: TimelineView = opts?.view ?? 'full';
      if (
        activeSessionIdRef.current === sessionId &&
        activeViewRef.current === targetView &&
        snapshot?.session_id === sessionId &&
        snapshotViewRef.current === targetView &&
        switchingSessionId === null
      ) {
        return;
      }
      activeSessionIdRef.current = sessionId;
      activeViewRef.current = targetView;
      followingBottomRef.current = true;
      hydratedItemIdsRef.current.clear();
      // Always reset session seq cursor on explicit switch and request an authoritative slim
      // snapshot (stale-while-revalidate): cached preview renders in 0ms while the ~15 KB fresh
      // snapshot guarantees zero missed messages and zero `since_seq` / `SessionsChanged` races.
      lastSeqRef.current = 0;
      pendingPatchesRef.current.clear();
      const targetNode = activeNodeIdRef.current;
      const cached = getSnapshotCache(targetNode, sessionId, targetView);
      if (cached) {
        const filteredSnap = applyOptimisticInteractionFilter(targetNode, cached.snapshot);
        snapshotSessionIdRef.current = sessionId;
        snapshotViewRef.current = targetView;
        hasSnapshotRef.current = true;
        setSnapshot(filteredSnap);
        setSnapshotNodeId(targetNode);
        setSwitchingSessionId(null);
      } else {
        setSwitchingSessionId(sessionId);
      }
      armRevalidateWatchdog(sessionId);
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify(buildSubscribePayload(sessionId, targetView)));
      } else if (!ws || ws.readyState !== WebSocket.CONNECTING) {
        // If WS is closed/reconnecting, kick it immediately; if already CONNECTING, `ws.onopen`
        // detects `activeSessionIdRef.current !== bootSessionId` or view mismatch and subscribes.
        forceReconnectRef.current?.();
      }
    },
    [
      snapshot?.session_id,
      switchingSessionId,
      getSnapshotCache,
      armRevalidateWatchdog,
      applyOptimisticInteractionFilter,
    ],
  );

  const resolveApproval = useCallback(
    async (
      sessionId: string,
      approvalId: string,
      decision: ApprovalDecision,
    ): Promise<boolean> => {
      const targetNode = activeNodeIdRef.current;
      const sKey = interactionSessionKey(targetNode, sessionId);

      // Capture removed item + exact index for lossless rollback if server genuinely fails.
      let removedItem: ApprovalSummary | null = null;
      let originalIndex = 0;
      const curSnap = snapshotRef.current;
      if (curSnap && curSnap.session_id === sessionId) {
        const idx = curSnap.pending_approvals.findIndex((a) => a.approval_id === approvalId);
        if (idx >= 0) {
          removedItem = curSnap.pending_approvals[idx];
          originalIndex = idx;
        }
      }
      if (!removedItem) {
        for (const view of ['full', 'bot_pure'] as const) {
          const cached = getSnapshotCache(targetNode, sessionId, view);
          if (!cached) continue;
          const idx = cached.snapshot.pending_approvals.findIndex(
            (a) => a.approval_id === approvalId,
          );
          if (idx >= 0) {
            removedItem = cached.snapshot.pending_approvals[idx];
            originalIndex = idx;
            break;
          }
        }
      }

      // Mark in-flight so concurrent snapshots / events cannot flash the dismissed card back.
      let inFlightSet = optimisticResolvedApprovalsRef.current.get(sKey);
      if (!inFlightSet) {
        inFlightSet = new Set();
        optimisticResolvedApprovalsRef.current.set(sKey, inFlightSet);
      }
      inFlightSet.add(approvalId);

      // 0ms optimistic removal from live snapshot + all view caches.
      setSnapshot((prev) => {
        if (!prev || prev.session_id !== sessionId) return prev;
        if (!prev.pending_approvals.some((a) => a.approval_id === approvalId)) return prev;
        return {
          ...prev,
          pending_approvals: prev.pending_approvals.filter((a) => a.approval_id !== approvalId),
        };
      });
      for (const view of ['full', 'bot_pure'] as const) {
        const cached = getSnapshotCache(targetNode, sessionId, view);
        if (cached?.snapshot.pending_approvals.some((a) => a.approval_id === approvalId)) {
          putSnapshotCache(
            targetNode,
            {
              ...cached.snapshot,
              pending_approvals: cached.snapshot.pending_approvals.filter(
                (a) => a.approval_id !== approvalId,
              ),
            },
            cached.lastSeq,
            view,
          );
        }
      }

      const clearInFlight = () => {
        const set = optimisticResolvedApprovalsRef.current.get(sKey);
        if (!set) return;
        set.delete(approvalId);
        if (set.size === 0) optimisticResolvedApprovalsRef.current.delete(sKey);
      };

      const isTransientErr = (err: unknown) =>
        err instanceof ApiError &&
        (err.status === 0 ||
          err.status === 408 ||
          err.status === 502 ||
          err.status === 503 ||
          err.status === 504);

      try {
        const ws = wsRef.current;
        const canUseHotWs = Boolean(
          ws &&
            ws.readyState === WebSocket.OPEN &&
            wsNodeRef.current === targetNode &&
            activeSessionIdRef.current === sessionId,
        );
        const result = await deliverInteractionWithHotWsFallback({
          kind: 'approval',
          sessionId,
          itemId: approvalId,
          wsPayloadJson: JSON.stringify({
            type: 'resolve_approval',
            session_id: sessionId,
            approval_id: approvalId,
            decision,
          }),
          canUseHotWs,
          sendWsJson: (json) => {
            const liveWs = wsRef.current;
            if (!liveWs || liveWs.readyState !== WebSocket.OPEN) {
              throw new Error('WebSocket closed');
            }
            liveWs.send(json);
          },
          tracker: interactionAckTrackerRef.current,
          forceReconnectWs: () => forceReconnectRef.current?.(),
          sendHttp: () =>
            approveSession(
              sessionId,
              formatApprovalDecisionForHttp(approvalId, decision),
              targetNode,
            ),
          isTransientHttpErr: isTransientErr,
          isAuthErr: (err) =>
            err instanceof ApiError && err.status === 401 && targetNode === null,
        });

        clearInFlight();

        if (result.ok) {
          return true;
        }

        // Lossless rollback on genuine failure (403 / 500 / unreachable network).
        if (removedItem) {
          const itemToRestore = removedItem;
          if (activeNodeIdRef.current === targetNode) {
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== sessionId) return prev;
              const nextApprovals = restoreRolledBackItem(
                prev.pending_approvals,
                itemToRestore,
                originalIndex,
                (a) => a.approval_id,
              );
              if (nextApprovals === prev.pending_approvals) return prev;
              return { ...prev, pending_approvals: nextApprovals };
            });
          }
          for (const view of ['full', 'bot_pure'] as const) {
            const cached = getSnapshotCache(targetNode, sessionId, view);
            if (!cached) continue;
            const nextApprovals = restoreRolledBackItem(
              cached.snapshot.pending_approvals,
              itemToRestore,
              originalIndex,
              (a) => a.approval_id,
            );
            if (nextApprovals !== cached.snapshot.pending_approvals) {
              putSnapshotCache(
                targetNode,
                { ...cached.snapshot, pending_approvals: nextApprovals },
                cached.lastSeq,
                view,
              );
            }
          }
        }

        if (result.authRequired) {
          setAuthRequired(true);
        } else {
          pushToast(result.error || 'Failed to resolve approval', 'error');
        }
        return false;
      } catch (err) {
        clearInFlight();
        const msg = err instanceof Error ? err.message : 'Failed to resolve approval';
        pushToast(msg, 'error');
        return false;
      }
    },
    [getSnapshotCache, putSnapshotCache, pushToast],
  );

  const resolveElicitation = useCallback(
    async (
      sessionId: string,
      elicitationId: string,
      decision: ElicitationDecision,
    ): Promise<boolean> => {
      const targetNode = activeNodeIdRef.current;
      const sKey = interactionSessionKey(targetNode, sessionId);

      let removedItem: ElicitationSummary | null = null;
      let originalIndex = 0;
      const curSnap = snapshotRef.current;
      if (curSnap && curSnap.session_id === sessionId) {
        const list = curSnap.pending_elicitations ?? [];
        const idx = list.findIndex((e) => e.elicitation_id === elicitationId);
        if (idx >= 0) {
          removedItem = list[idx];
          originalIndex = idx;
        }
      }
      if (!removedItem) {
        for (const view of ['full', 'bot_pure'] as const) {
          const cached = getSnapshotCache(targetNode, sessionId, view);
          if (!cached) continue;
          const list = cached.snapshot.pending_elicitations ?? [];
          const idx = list.findIndex((e) => e.elicitation_id === elicitationId);
          if (idx >= 0) {
            removedItem = list[idx];
            originalIndex = idx;
            break;
          }
        }
      }

      let inFlightSet = optimisticResolvedElicitationsRef.current.get(sKey);
      if (!inFlightSet) {
        inFlightSet = new Set();
        optimisticResolvedElicitationsRef.current.set(sKey, inFlightSet);
      }
      inFlightSet.add(elicitationId);

      // 0ms optimistic removal from live snapshot + all view caches.
      setSnapshot((prev) => {
        if (!prev || prev.session_id !== sessionId) return prev;
        const list = prev.pending_elicitations ?? [];
        if (!list.some((e) => e.elicitation_id === elicitationId)) return prev;
        return {
          ...prev,
          pending_elicitations: list.filter((e) => e.elicitation_id !== elicitationId),
        };
      });
      for (const view of ['full', 'bot_pure'] as const) {
        const cached = getSnapshotCache(targetNode, sessionId, view);
        const list = cached?.snapshot.pending_elicitations ?? [];
        if (cached && list.some((e) => e.elicitation_id === elicitationId)) {
          putSnapshotCache(
            targetNode,
            {
              ...cached.snapshot,
              pending_elicitations: list.filter((e) => e.elicitation_id !== elicitationId),
            },
            cached.lastSeq,
            view,
          );
        }
      }

      const clearInFlight = () => {
        const set = optimisticResolvedElicitationsRef.current.get(sKey);
        if (!set) return;
        set.delete(elicitationId);
        if (set.size === 0) optimisticResolvedElicitationsRef.current.delete(sKey);
      };

      const isTransientErr = (err: unknown) =>
        err instanceof ApiError &&
        (err.status === 0 ||
          err.status === 408 ||
          err.status === 502 ||
          err.status === 503 ||
          err.status === 504);

      try {
        const ws = wsRef.current;
        const canUseHotWs = Boolean(
          ws &&
            ws.readyState === WebSocket.OPEN &&
            wsNodeRef.current === targetNode &&
            activeSessionIdRef.current === sessionId,
        );
        const result = await deliverInteractionWithHotWsFallback({
          kind: 'elicitation',
          sessionId,
          itemId: elicitationId,
          wsPayloadJson: JSON.stringify({
            type: 'resolve_elicitation',
            session_id: sessionId,
            elicitation_id: elicitationId,
            decision,
          }),
          canUseHotWs,
          sendWsJson: (json) => {
            const liveWs = wsRef.current;
            if (!liveWs || liveWs.readyState !== WebSocket.OPEN) {
              throw new Error('WebSocket closed');
            }
            liveWs.send(json);
          },
          tracker: interactionAckTrackerRef.current,
          forceReconnectWs: () => forceReconnectRef.current?.(),
          sendHttp: () =>
            resolveSessionElicitation(
              sessionId,
              formatElicitationDecisionForHttp(elicitationId, decision),
              targetNode,
            ),
          isTransientHttpErr: isTransientErr,
          isAuthErr: (err) =>
            err instanceof ApiError && err.status === 401 && targetNode === null,
        });

        clearInFlight();

        if (result.ok) {
          return true;
        }

        if (removedItem) {
          const itemToRestore = removedItem;
          if (activeNodeIdRef.current === targetNode) {
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== sessionId) return prev;
              const list = prev.pending_elicitations ?? [];
              const nextElicitations = restoreRolledBackItem(
                list,
                itemToRestore,
                originalIndex,
                (e) => e.elicitation_id,
              );
              if (nextElicitations === list) return prev;
              return { ...prev, pending_elicitations: nextElicitations };
            });
          }
          for (const view of ['full', 'bot_pure'] as const) {
            const cached = getSnapshotCache(targetNode, sessionId, view);
            if (!cached) continue;
            const list = cached.snapshot.pending_elicitations ?? [];
            const nextElicitations = restoreRolledBackItem(
              list,
              itemToRestore,
              originalIndex,
              (e) => e.elicitation_id,
            );
            if (nextElicitations !== list) {
              putSnapshotCache(
                targetNode,
                { ...cached.snapshot, pending_elicitations: nextElicitations },
                cached.lastSeq,
                view,
              );
            }
          }
        }

        if (result.authRequired) {
          setAuthRequired(true);
        } else {
          pushToast(result.error || 'Failed to resolve prompt', 'error');
        }
        return false;
      } catch (err) {
        clearInFlight();
        const msg = err instanceof Error ? err.message : 'Failed to resolve prompt';
        pushToast(msg, 'error');
        return false;
      }
    },
    [getSnapshotCache, putSnapshotCache, pushToast],
  );

  /**
   * Hot-WS first, idempotent-HTTP-fallback prompt delivery:
   * - When the persistent WS is open on `targetNode` and subscribed to `sessionId`, sends
   *   `ClientCommand::SendPrompt` immediately with `client_message_id` (zero extra cross-node HTTP/APQT RTT).
   * - If no confirming server event arrives within `WS_SEND_ACK_TIMEOUT_MS` (half-open mobile WS)
   *   or the WS closes/isn't open, seamlessly falls back to `POST /api/sessions/{id}/send` with the
   *   EXACT SAME `client_message_id` (100% deduplicated on the backend) and triggers WS reconnect.
   * - Chains sends FIFO per session without locking out follow-up input in the composer.
   */
  const sendPrompt = useCallback(
    async (
      sessionId: string,
      workerId: string | undefined,
      text: string,
      mediaIds: string[] = [],
      delivery: 'queue' | 'steer' = 'queue',
      visualUi?: boolean,
      clientMessageId?: string,
    ): Promise<boolean> => {
      const targetNode = activeNodeIdRef.current;
      const effectiveClientMessageId = clientMessageId?.trim() || createClientMessageId();
      const chainKey = `${targetNode ?? '__local__'}:${sessionId}`;

      // 0ms optimistic bubble insertion (WeChat-grade instant feedback):
      // Synchronously append a client-only `user_message` before chaining network delivery when
      // the prompt targets the timeline directly (`!workerBusy || delivery === 'steer'`), without
      // mutating `lastSeqRef`, server `timeline.seq`, or `snapshotCacheRef`.
      let optimisticInserted = false;
      const curSnap = snapshotRef.current;
      if (curSnap && curSnap.session_id === sessionId) {
        const effectiveWorkerId = workerId ?? curSnap.focused_worker ?? 'main';
        const targetWorker =
          curSnap.workers.find((w) => w.worker_id === effectiveWorkerId) ?? curSnap.workers[0];
        const workerBusy = Boolean(targetWorker?.busy);
        const supportsNativeSteer = Boolean(curSnap.capabilities.supports_native_steer);
        if (
          shouldInsertOptimisticUserMessage({
            workerBusy,
            delivery,
            supportsNativeSteer,
            text,
            mediaIds,
          })
        ) {
          optimisticInserted = true;
          const optItem = createOptimisticUserMessage({
            clientMessageId: effectiveClientMessageId,
            workerId: effectiveWorkerId,
            text,
            steering: workerBusy && delivery === 'steer',
            afterServerSeq: latestAuthoritativeSeq(
              curSnap.timeline.items,
              curSnap.timeline.seq,
            ),
          });
          setSnapshot((prev) => {
            if (!prev || prev.session_id !== sessionId) return prev;
            const nextItems = appendOptimisticUserMessage(prev.timeline.items, optItem);
            if (nextItems === prev.timeline.items) return prev;
            return {
              ...prev,
              timeline: {
                ...prev.timeline,
                items: nextItems,
              },
            };
          });
        }
      }

      const rollbackOptimisticBubble = () => {
        if (!optimisticInserted) return;
        setSnapshot((prev) => {
          if (!prev || prev.session_id !== sessionId) return prev;
          const nextItems = removeOptimisticUserMessage(
            prev.timeline.items,
            effectiveClientMessageId,
          );
          if (nextItems === prev.timeline.items) return prev;
          return {
            ...prev,
            timeline: {
              ...prev.timeline,
              items: nextItems,
            },
          };
        });
      };

      const clearLocalSessionDraft = () => {
        clearSessionDraftInCache(snapshotCacheRef.current, targetNode, sessionId);
        if (
          activeNodeIdRef.current === targetNode &&
          snapshotRef.current?.session_id === sessionId &&
          (snapshotRef.current.draft_text ?? '') !== ''
        ) {
          setSnapshot((prev) =>
            prev && prev.session_id === sessionId ? { ...prev, draft_text: '' } : prev,
          );
        }
        if (activeNodeIdRef.current === targetNode) {
          setSessions((prev) => {
            let changed = false;
            const next = prev.map((item) => {
              if (item.id !== sessionId) return item;
              if ((item.draft_preview ?? null) === null) return item;
              changed = true;
              return { ...item, draft_preview: null };
            });
            if (!changed) return prev;
            sessionsCacheRef.current.set(targetNode ?? '__local__', next);
            return next;
          });
        }
      };

      const isTransientErr = (err: unknown) =>
        err instanceof ApiError &&
        (err.status === 0 ||
          err.status === 408 ||
          err.status === 502 ||
          err.status === 503 ||
          err.status === 504);

      const attemptHttp = () =>
        sendSessionPrompt(
          sessionId,
          {
            text,
            worker_id: workerId ?? null,
            media_ids: mediaIds,
            delivery,
            client_message_id: effectiveClientMessageId,
            ...(visualUi !== undefined ? { visual_ui: visualUi } : {}),
          },
          targetNode,
        );

      const runSend = async (): Promise<boolean> => {
        inFlightSendsRef.current += 1;
        setSendingPrompt(true);
        try {
          const ws = wsRef.current;
          const canUseHotWs = Boolean(
            ws &&
              ws.readyState === WebSocket.OPEN &&
              wsNodeRef.current === targetNode &&
              activeSessionIdRef.current === sessionId,
          );
          const result = await deliverPromptWithHotWsFallback({
            sessionId,
            workerId,
            text,
            mediaIds,
            delivery,
            visualUi,
            clientMessageId: effectiveClientMessageId,
            canUseHotWs,
            sendWsJson: (json) => {
              const liveWs = wsRef.current;
              if (!liveWs || liveWs.readyState !== WebSocket.OPEN) {
                throw new Error('WebSocket closed');
              }
              liveWs.send(json);
            },
            tracker: wsSendTrackerRef.current,
            forceReconnectWs: () => forceReconnectRef.current?.(),
            sendHttp: async () => {
              await attemptHttp();
            },
            isTransientHttpErr: isTransientErr,
            isAuthErr: (err) =>
              err instanceof ApiError && err.status === 401 && targetNode === null,
            isLegacyMediaFallbackErr: (err) =>
              err instanceof ApiError &&
              (err.status === 400 || err.status === 404) &&
              mediaIds.length > 0,
          });

          if (result.authRequired) {
            rollbackOptimisticBubble();
            setAuthRequired(true);
            return false;
          }
          if (!result.ok) {
            rollbackOptimisticBubble();
            const msg = result.error || 'Network error';
            pushToast(`Send failed (${msg})`, 'error');
            return false;
          }

          // If delivered over HTTP while WS wasn't open, nudge WS reconnect so authoritative
          // snapshot/reply stream catches up promptly.
          if (
            result.via === 'http' &&
            activeNodeIdRef.current === targetNode &&
            wsRef.current?.readyState !== WebSocket.OPEN
          ) {
            forceReconnectRef.current?.();
          }
          clearLocalSessionDraft();
          return true;
        } finally {
          inFlightSendsRef.current = Math.max(0, inFlightSendsRef.current - 1);
          setSendingPrompt(inFlightSendsRef.current > 0);
        }
      };

      const prevChain = sendChainsRef.current.get(chainKey) ?? Promise.resolve();
      const nextPromise = prevChain.catch(() => {}).then(runSend);
      sendChainsRef.current.set(chainKey, nextPromise);
      nextPromise.finally(() => {
        if (sendChainsRef.current.get(chainKey) === nextPromise) {
          sendChainsRef.current.delete(chainKey);
        }
      });
      return nextPromise;
    },
    [pushToast],
  );

  const steerQueued = useCallback(
    async (sessionId: string, workerId?: string, messageId?: string): Promise<boolean> => {
      const targetNode = activeNodeIdRef.current;
      try {
        await steerSessionQueued(sessionId, workerId ?? null, messageId ?? null, targetNode);
        return true;
      } catch (err) {
        if (err instanceof ApiError && err.status === 401 && targetNode === null) {
          setAuthRequired(true);
          return false;
        }
        const msg = err instanceof Error ? err.message : 'Failed to steer queued message';
        pushToast(msg, 'error');
        return false;
      }
    },
    [pushToast],
  );

  const cancelQueued = useCallback(
    async (sessionId: string, messageId: string, workerId?: string): Promise<boolean> => {
      const targetNode = activeNodeIdRef.current;
      try {
        await cancelSessionQueued(sessionId, messageId, workerId ?? null, targetNode);
        return true;
      } catch (err) {
        if (err instanceof ApiError && err.status === 401 && targetNode === null) {
          setAuthRequired(true);
          return false;
        }
        const msg = err instanceof Error ? err.message : 'Failed to remove queued message';
        pushToast(msg, 'error');
        return false;
      }
    },
    [pushToast],
  );

  const loadEarlierHistory = useCallback(async () => {
    const sid = activeSessionIdRef.current;
    const curSnap = snapshotRef.current;
    if (!sid || !curSnap || curSnap.session_id !== sid || loadingEarlierRef.current) return;
    const beforeId = curSnap.timeline.items[0]?.id;
    const targetNode = activeNodeIdRef.current;
    const targetView: TimelineView = curSnap.timeline.view ?? activeViewRef.current;
    const epoch = nodeEpochRef.current;
    loadingEarlierRef.current = true;
    setLoadingEarlier(true);
    try {
      const page = await fetchSessionHistory(
        sid,
        beforeId,
        targetView === 'bot_pure'
          ? {
              limitItems: BOT_PURE_ITEM_CAP,
              slim: true,
              view: 'bot_pure',
            }
          : {
              limitTurns: DEFAULT_TURN_WINDOW,
              limitItems: DEFAULT_ITEM_CAP,
              slim: true,
              view: 'full',
            },
        targetNode,
      );
      if (
        nodeEpochRef.current !== epoch ||
        activeSessionIdRef.current !== sid ||
        activeViewRef.current !== targetView
      ) {
        return;
      }
      setSnapshot((prev) => {
        if (!prev || prev.session_id !== sid) return prev;
        const existingIds = new Set(prev.timeline.items.map((it) => it.id));
        const freshOlder = page.items.filter((it) => !existingIds.has(it.id));
        const mergedItems = freshOlder.length > 0
          ? [...freshOlder, ...prev.timeline.items]
          : prev.timeline.items;
        const nextSnap: SessionSnapshot = {
          ...prev,
          timeline: {
            ...prev.timeline,
            items: mergedItems,
            truncated: page.has_more,
            total_items: Math.max(page.total_items, mergedItems.length),
          },
        };
        manualHistorySessionsRef.current.add(sid);
        if (!page.has_more) {
          expandedSessionsRef.current.add(sid);
        }
        putSnapshotCache(targetNode, nextSnap, lastSeqRef.current, targetView);
        return nextSnap;
      });
    } catch (err) {
      if (nodeEpochRef.current !== epoch || activeSessionIdRef.current !== sid) return;
      if (err instanceof ApiError && err.status === 404) {
        // Older remote daemon without `/history` endpoint: fall back to full WS subscribe.
        expandedSessionsRef.current.add(sid);
        lastSeqRef.current = 0;
        pendingPatchesRef.current.clear();
        sendCommand({ type: 'subscribe', session_id: sid, view: targetView });
      } else {
        const msg = err instanceof Error ? err.message : 'Failed loading earlier history';
        pushToast(msg, 'error');
      }
    } finally {
      loadingEarlierRef.current = false;
      setLoadingEarlier(false);
    }
  }, [putSnapshotCache, sendCommand, pushToast]);

  const hydrateTimelineItem = useCallback(
    async (itemId: string) => {
      const sid = activeSessionIdRef.current;
      if (!sid || !itemId) return;
      const targetNode = activeNodeIdRef.current;
      const inflightKey = `${targetNode ?? '__local__'}:${sid}:${itemId}`;
      if (hydratingItemsRef.current.has(inflightKey)) return;
      hydratingItemsRef.current.add(inflightKey);
      const epoch = nodeEpochRef.current;
      try {
        const fullItem = await fetchTimelineItem(sid, itemId, targetNode);
        if (nodeEpochRef.current !== epoch || activeSessionIdRef.current !== sid) return;
        hydratedItemIdsRef.current.add(itemId);
        setSnapshot((prev) => {
          if (!prev || prev.session_id !== sid) return prev;
          const idx = prev.timeline.items.findIndex((it) => it.id === itemId);
          if (idx < 0) return prev;
          const nextItems = prev.timeline.items.slice();
          nextItems[idx] = { ...fullItem, seq: Math.max(fullItem.seq, nextItems[idx].seq) };
          const nextSnap: SessionSnapshot = {
            ...prev,
            timeline: {
              ...prev.timeline,
              items: nextItems,
            },
          };
          putSnapshotCache(targetNode, nextSnap, lastSeqRef.current);
          return nextSnap;
        });
      } catch {
        // Keep preview intact on transient network failure; user can collapse/re-expand to retry.
      } finally {
        hydratingItemsRef.current.delete(inflightKey);
      }
    },
    [putSnapshotCache],
  );

  const createNewSession = useCallback(
    async (req: CreateSessionRequest) => {
      const epoch = nodeEpochRef.current;
      const created = await apiCreateSession(req);
      if (nodeEpochRef.current !== epoch) return created;
      activeSessionIdRef.current = created.session_id;
      activeViewRef.current = 'full';
      snapshotSessionIdRef.current = created.session_id;
      snapshotViewRef.current = 'full';
      hasSnapshotRef.current = true;
      lastSeqRef.current = 0;
      pendingPatchesRef.current.clear();
      setSwitchingSessionId(null);
      setSnapshot(created);
      setSnapshotNodeId(activeNodeIdRef.current);
      putSnapshotCache(activeNodeIdRef.current, created, 0, 'full');
      // Subscribe via WS so live ACP RunStart / SessionReplay / streaming patches arrive.
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify(buildSubscribePayload(created.session_id, 'full')));
      }
      scheduleRefreshSessions();
      return created;
    },
    [scheduleRefreshSessions, putSnapshotCache],
  );

  const removeSession = useCallback(
    async (sessionId: string) => {
      const epoch = nodeEpochRef.current;
      const targetNode = activeNodeIdRef.current;
      const cacheKey = targetNode ?? '__local__';
      await apiDeleteSession(sessionId, targetNode);
      if (nodeEpochRef.current !== epoch) return;
      snapshotCacheRef.current.delete(snapshotCacheKey(targetNode, sessionId, 'full'));
      snapshotCacheRef.current.delete(snapshotCacheKey(targetNode, sessionId, 'bot_pure'));
      setSessions((prev) => {
        const next = prev.filter((s) => s.id !== sessionId);
        sessionsCacheRef.current.set(cacheKey, next);
        return next;
      });
      pushToast('Session deleted', 'info');
    },
    [pushToast],
  );

  // Reset state & reload metadata when target device changes
  useEffect(() => {
    const epoch = ++nodeEpochRef.current;
    stopWsReconnectRef.current = false;
    setActiveApiNode(activeNodeId);
    const primedEntry =
      primedTargetRef.current && primedTargetRef.current.nodeId === activeNodeId
        ? primedTargetRef.current
        : null;
    const primed = primedEntry?.sessionId ?? null;
    const primedView: TimelineView = primedEntry?.view ?? 'full';
    if (primedEntry) {
      primedTargetRef.current = null;
    }
    activeSessionIdRef.current = primed;
    activeViewRef.current = primedView;
    pendingPatchesRef.current.clear();
    loadingEarlierRef.current = false;
    setLoadingEarlier(false);
    const cacheKey = activeNodeId ?? '__local__';
    const cachedSessions = sessionsCacheRef.current.get(cacheKey);
    const cachedHost = hostCacheRef.current.get(cacheKey);
    const cachedSnap = primed ? getSnapshotCache(activeNodeId, primed, primedView) : null;
    // Always reset `lastSeqRef` on cross-node switch so the new WS handshake fetches a fresh
    // authoritative slim snapshot (stale-while-revalidate) while cached preview renders in 0ms.
    lastSeqRef.current = 0;
    if (cachedSnap && primed) {
      const filteredSnap = applyOptimisticInteractionFilter(activeNodeId, cachedSnap.snapshot);
      snapshotSessionIdRef.current = primed;
      snapshotViewRef.current = primedView;
      hasSnapshotRef.current = true;
      setSwitchingSessionId(null);
      setSnapshot(filteredSnap);
      setSnapshotNodeId(activeNodeId);
      armRevalidateWatchdog(primed);
    } else {
      snapshotSessionIdRef.current = null;
      snapshotViewRef.current = primedView;
      hasSnapshotRef.current = false;
      setSwitchingSessionId(primed);
      setSnapshot(null);
      setSnapshotNodeId(undefined);
      if (primed) {
        armRevalidateWatchdog(primed);
      } else {
        clearRevalidateWatchdog();
      }
    }
    // Keep previous sessions locally only as fallback, and leave `sessionsLoadedNodeId` unset
    // until fresh `fetchSessions` resolves so stale local cache never overwrites fresher
    // cluster-polled sessions in `useClusterSessions`.
    setSessions(cachedSessions ?? []);
    setSessionsLoadedNodeId(undefined);
    // Clear `host` for uncached remote nodes so previous node's cwd/models never leak.
    setHost(cachedHost ?? null);
    setNodeError(null);

    let cancelled = false;
    const handleNodeFetchError = (err: unknown) => {
      if (cancelled || nodeEpochRef.current !== epoch) return;
      if (
        err instanceof ApiError &&
        err.status === 401 &&
        (activeNodeId === null || err.authMode === 'pairing')
      ) {
        setAuthRequired(true);
      } else if (err instanceof ApiError) {
        if (err.status === 401 || err.status === 403) {
          stopWsReconnectRef.current = true;
        }
        setNodeError({ status: err.status, message: err.message });
      } else if (err instanceof Error) {
        setNodeError({ status: 0, message: err.message });
      }
    };
    void fetchHost(activeNodeId)
      .then((info) => {
        if (!cancelled && nodeEpochRef.current === epoch) {
          hostCacheRef.current.set(cacheKey, info);
          setHost(info);
          setAuthRequired(false);
          setNodeError(null);
        }
      })
      .catch(handleNodeFetchError);
    void fetchSessions(activeNodeId)
      .then((list) => {
        if (!cancelled && nodeEpochRef.current === epoch) {
          sessionsCacheRef.current.set(cacheKey, list);
          setSessions(list);
          setSessionsLoadedNodeId(activeNodeId);
          setNodeError(null);
        }
      })
      .catch(handleNodeFetchError);
    return () => {
      cancelled = true;
    };
  }, [activeNodeId, authEpoch, retryEpoch]);

  // Persistent auto-reconnecting WebSocket (re-opens whenever activeNodeId or authEpoch changes)
  useEffect(() => {
    if (authRequired) {
      wsRef.current?.close();
      wsRef.current = null;
      return;
    }
    let closed = false;
    let attempt = 0;
    let hasOpenedOnce = false;
    let reconnectTimer: number | null = null;

    const connect = () => {
      if (closed || stopWsReconnectRef.current) return;
      setWsStatus(attempt === 0 ? 'connecting' : 'reconnecting');
      const prevWs = wsRef.current;
      if (prevWs) {
        prevWs.onopen = null;
        prevWs.onmessage = null;
        prevWs.onclose = null;
        prevWs.onerror = null;
        prevWs.close();
      }
      // Pass target `session_id`, slim/window limits, and `gz=1` right on the WS handshake URL so
      // the remote node delivers an authoritative slim snapshot immediately with zero unsolicited
      // default-session dump and zero extra subscribe RTT. Only pass `since_seq` on an in-place
      // reconnect (`attempt > 0`) when we aren't revalidating a stale switch.
      const bootSessionId = activeSessionIdRef.current;
      const bootView = activeViewRef.current;
      const bootSinceSeq =
        attempt > 0 &&
        bootSessionId &&
        pendingRevalidateSidRef.current !== bootSessionId &&
        lastSeqRef.current > 0
          ? lastSeqRef.current
          : undefined;
      const ws = new WebSocket(
        buildWsUrl(activeNodeId, {
          sessionId: bootSessionId,
          sinceSeq: bootSinceSeq,
          limitTurns: bootView === 'bot_pure' ? undefined : DEFAULT_TURN_WINDOW,
          limitItems: bootView === 'bot_pure' ? BOT_PURE_ITEM_CAP : DEFAULT_ITEM_CAP,
          slim: true,
          gz: SUPPORTS_WS_GZIP,
          view: bootView,
        }),
      );
      wsRef.current = ws;
      wsNodeRef.current = activeNodeId;

      let pendingQueuedFrames = 0;
      let msgQueue: Promise<void> = Promise.resolve();

      ws.onopen = () => {
        if (closed || wsRef.current !== ws) return;
        lastWsFrameAtRef.current = Date.now();
        const wasReconnect = hasOpenedOnce;
        hasOpenedOnce = true;
        attempt = 0;
        setWsStatus('connected');
        const wanted = activeSessionIdRef.current;
        const wantedView = activeViewRef.current;
        // Only send an explicit `subscribe` if the user switched sessions or views while WS was
        // still connecting (otherwise the handshake URL already subscribed to `bootSessionId`).
        if (wanted && (wanted !== bootSessionId || wantedView !== bootView)) {
          lastSeqRef.current = 0;
          armRevalidateWatchdog(wanted);
          ws.send(JSON.stringify(buildSubscribePayload(wanted, wantedView)));
        }
        // Only re-fetch host/sessions on actual reconnects; initial open already fetched them.
        if (wasReconnect) {
          void refreshSessions();
        }
      };

      const processServerJson = (rawText: string) => {
        if (closed || wsRef.current !== ws) return;
        let msg: ServerEvent;
        try {
          msg = JSON.parse(rawText) as ServerEvent;
        } catch {
          return;
        }
        if (typeof msg._seq === 'number') {
          const sid =
            msg.type === 'snapshot'
              ? msg.snapshot.session_id
              : 'session_id' in msg
                ? msg.session_id
                : null;
          if (msg.type === 'snapshot') {
            if (activeSessionIdRef.current === null || sid === activeSessionIdRef.current) {
              lastSeqRef.current = msg._seq;
            }
          } else if (
            // Never advance `lastSeqRef` from global `sessions_changed` (`sid === null`),
            // otherwise a global broadcast can overtake session-scoped patches and drop them!
            sid !== null &&
            (sid === activeSessionIdRef.current || activeSessionIdRef.current === null)
          ) {
            if (msg._seq > lastSeqRef.current) {
              lastSeqRef.current = msg._seq;
            } else if (msg._seq > 0 && msg._seq <= lastSeqRef.current) {
              if (msg.type === 'timeline_patches') {
                return;
              }
            }
          }
        }
        switch (msg.type) {
          case 'snapshot': {
            const incoming = msg.snapshot;
            // Ignore stale in-flight snapshots from a previous view after rapid `bot_pure` <-> `full` toggle.
            if (incoming.timeline.view && incoming.timeline.view !== activeViewRef.current) {
              break;
            }
            if (
              activeSessionIdRef.current === null ||
              activeSessionIdRef.current === incoming.session_id
            ) {
              const resolvedView: TimelineView = incoming.timeline.view ?? activeViewRef.current;
              const prevSame =
                snapshotRef.current?.session_id === incoming.session_id &&
                snapshotViewRef.current === resolvedView
                  ? snapshotRef.current.timeline.items
                  : getSnapshotCache(activeNodeId, incoming.session_id, resolvedView)?.snapshot
                      .timeline.items;
              const hydratedItems = preserveHydratedItems(prevSame, incoming.timeline.items);
              const mergedItems = reconcileSnapshotWithOptimistic(prevSame, hydratedItems);
              interactionAckTrackerRef.current.ackMissingFromSnapshot(
                incoming.session_id,
                new Set(incoming.pending_approvals.map((a) => a.approval_id)),
                new Set((incoming.pending_elicitations ?? []).map((e) => e.elicitation_id)),
              );
              const baseSnap: SessionSnapshot =
                mergedItems === incoming.timeline.items
                  ? incoming
                  : {
                      ...incoming,
                      timeline: { ...incoming.timeline, items: mergedItems },
                    };
              const snap = applyOptimisticInteractionFilter(activeNodeId, baseSnap);
              activeSessionIdRef.current = snap.session_id;
              snapshotSessionIdRef.current = snap.session_id;
              snapshotViewRef.current = resolvedView;
              hasSnapshotRef.current = true;
              pendingPatchesRef.current.clear();
              clearRevalidateWatchdog();
              setSwitchingSessionId(null);
              setNodeError(null);
              setSnapshot(snap);
              setSnapshotNodeId(activeNodeId);
              putSnapshotCache(activeNodeId, snap, lastSeqRef.current, resolvedView);
              wsSendTrackerRef.current.ackFromSnapshotItems(
                snap.session_id,
                incoming.timeline.items,
              );
              wsSendTrackerRef.current.ackFromWorkers(snap.session_id, snap.workers);
            }
            break;
          }
          case 'timeline_patches': {
            wsSendTrackerRef.current.ackFromTimelinePatches(msg.session_id, msg.patches);
            queuePatches(msg.session_id, msg.patches);
            break;
          }
          case 'workers_updated': {
            wsSendTrackerRef.current.ackFromWorkers(msg.session_id, msg.workers);
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              const nextSnap: SessionSnapshot = {
                ...prev,
                focused_worker: msg.focused_worker,
                policy: msg.policy,
                capabilities: msg.capabilities,
                acp_replay_pending: msg.acp_replay_pending,
                workers: msg.workers,
              };
              putSnapshotCache(activeNodeId, nextSnap, lastSeqRef.current);
              return nextSnap;
            });
            break;
          }
          case 'draft_updated': {
            const preview = formatDraftPreview(msg.text);
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              if (typeof prev.draft_rev === 'number' && msg.rev < prev.draft_rev) return prev;
              const nextSnap: SessionSnapshot = {
                ...prev,
                draft_text: msg.text,
                draft_rev: msg.rev,
                draft_source_client_id: msg.text === '' ? null : (msg.source_client_id ?? null),
              };
              putSnapshotCache(activeNodeId, nextSnap, lastSeqRef.current);
              return nextSnap;
            });
            setSessions((prev) => {
              let changed = false;
              const next = prev.map((item) => {
                if (item.id !== msg.session_id) return item;
                if ((item.draft_preview ?? null) === preview) return item;
                changed = true;
                return { ...item, draft_preview: preview };
              });
              if (!changed) return prev;
              sessionsCacheRef.current.set(activeNodeId ?? '__local__', next);
              return next;
            });
            break;
          }
          case 'approval_requested': {
            const sKey = interactionSessionKey(activeNodeId, msg.session_id);
            if (optimisticResolvedApprovalsRef.current.get(sKey)?.has(msg.approval.approval_id)) {
              break;
            }
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              const exists = prev.pending_approvals.some(
                (a) => a.approval_id === msg.approval.approval_id,
              );
              const pending_approvals = exists
                ? prev.pending_approvals
                : [...prev.pending_approvals, msg.approval];
              const nextSnap = { ...prev, pending_approvals };
              putSnapshotCache(activeNodeId, nextSnap, lastSeqRef.current);
              return nextSnap;
            });
            break;
          }
          case 'approval_resolved': {
            interactionAckTrackerRef.current.ack('approval', msg.session_id, msg.approval_id);
            const sKey = interactionSessionKey(activeNodeId, msg.session_id);
            const optSet = optimisticResolvedApprovalsRef.current.get(sKey);
            if (optSet) {
              optSet.delete(msg.approval_id);
              if (optSet.size === 0) optimisticResolvedApprovalsRef.current.delete(sKey);
            }
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              const nextSnap = {
                ...prev,
                pending_approvals: prev.pending_approvals.filter(
                  (a) => a.approval_id !== msg.approval_id,
                ),
              };
              putSnapshotCache(activeNodeId, nextSnap, lastSeqRef.current);
              return nextSnap;
            });
            break;
          }
          case 'elicitation_requested': {
            const sKey = interactionSessionKey(activeNodeId, msg.session_id);
            if (
              optimisticResolvedElicitationsRef.current
                .get(sKey)
                ?.has(msg.elicitation.elicitation_id)
            ) {
              break;
            }
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              const existing = prev.pending_elicitations ?? [];
              const exists = existing.some(
                (e) => e.elicitation_id === msg.elicitation.elicitation_id,
              );
              const pending_elicitations = exists ? existing : [...existing, msg.elicitation];
              const nextSnap = { ...prev, pending_elicitations };
              putSnapshotCache(activeNodeId, nextSnap, lastSeqRef.current);
              return nextSnap;
            });
            break;
          }
          case 'elicitation_resolved': {
            interactionAckTrackerRef.current.ack(
              'elicitation',
              msg.session_id,
              msg.elicitation_id,
            );
            const sKey = interactionSessionKey(activeNodeId, msg.session_id);
            const optSet = optimisticResolvedElicitationsRef.current.get(sKey);
            if (optSet) {
              optSet.delete(msg.elicitation_id);
              if (optSet.size === 0) optimisticResolvedElicitationsRef.current.delete(sKey);
            }
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              const nextSnap = {
                ...prev,
                pending_elicitations: (prev.pending_elicitations ?? []).filter(
                  (e) => e.elicitation_id !== msg.elicitation_id,
                ),
              };
              putSnapshotCache(activeNodeId, nextSnap, lastSeqRef.current);
              return nextSnap;
            });
            break;
          }
          case 'sessions_changed': {
            setSessionsChangedSeq((n) => n + 1);
            scheduleRefreshSessions();
            break;
          }
          case 'host_changed': {
            scheduleRefreshHost();
            break;
          }
          case 'error': {
            const errSid = msg.session_id ?? null;
            wsSendTrackerRef.current.failSession(errSid, msg.message);
            const failedInteractions = interactionAckTrackerRef.current.failSession(
              errSid,
              msg.message,
            );
            const targetsCurrent =
              errSid === null ||
              activeSessionIdRef.current === null ||
              errSid === activeSessionIdRef.current;
            if (failedInteractions === 0 || !isIdempotentResolvedError(msg.message)) {
              if (failedInteractions === 0) {
                pushToast(msg.message, 'error');
              }
            }
            if (!targetsCurrent) break;
            setSwitchingSessionId(null);
            if (!hasSnapshotRef.current && activeSessionIdRef.current !== null) {
              // Deep-linked URL session no longer exists: fall back cleanly to default session.
              activeSessionIdRef.current = null;
              forceReconnectRef.current?.();
            } else if (
              hasSnapshotRef.current &&
              snapshotSessionIdRef.current &&
              activeSessionIdRef.current !== snapshotSessionIdRef.current
            ) {
              // Failed switching to a missing session while another session is still rendered:
              // re-anchor `activeSessionIdRef` and re-subscribe so the rendered session stays live.
              const prevSid = snapshotSessionIdRef.current;
              const prevView = snapshotViewRef.current;
              activeSessionIdRef.current = prevSid;
              activeViewRef.current = prevView;
              if (ws.readyState === WebSocket.OPEN) {
                const isExpanded = expandedSessionsRef.current.has(prevSid);
                ws.send(JSON.stringify(buildSubscribePayload(prevSid, prevView, isExpanded)));
              }
            }
            break;
          }
        }
      };

      ws.onmessage = (ev) => {
        if (closed || wsRef.current !== ws) return;
        lastWsFrameAtRef.current = Date.now();
        // Fast synchronous path ONLY when the async decode queue is completely empty.
        if (pendingQueuedFrames === 0 && typeof ev.data === 'string') {
          processServerJson(ev.data);
          return;
        }
        const rawData = ev.data;
        pendingQueuedFrames += 1;
        msgQueue = msgQueue
          .then(async () => {
            const text = await decodeWsMessageData(rawData);
            if (text !== null) {
              processServerJson(text);
            }
          })
          .catch(() => {
            // Never allow one malformed frame to reject and stall the WS message queue.
          })
          .finally(() => {
            pendingQueuedFrames = Math.max(0, pendingQueuedFrames - 1);
          });
      };

      ws.onclose = () => {
        if (wsRef.current !== ws) return;
        wsRef.current = null;
        wsNodeRef.current = undefined;
        wsSendTrackerRef.current.abortAllToFallback();
        interactionAckTrackerRef.current.abortAllToFallback();
        if (closed || stopWsReconnectRef.current) return;
        attempt += 1;
        setWsStatus('reconnecting');
        const delay = Math.min(8000, 400 * Math.pow(1.6, Math.min(attempt, 7)));
        reconnectTimer = window.setTimeout(connect, delay);
      };

      ws.onerror = () => {
        // onclose will trigger reconnect
      };
    };

    const forceReconnect = () => {
      if (closed) return;
      if (reconnectTimer !== null) {
        window.clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
      attempt = 0;
      connect();
    };
    forceReconnectRef.current = forceReconnect;

    const handleForegroundHealth = (isOnlineEvent: boolean) => {
      if (closed) return;
      if (
        !isOnlineEvent &&
        typeof document !== 'undefined' &&
        document.visibilityState === 'hidden'
      ) {
        hiddenAtRef.current = Date.now();
        return;
      }
      const now = Date.now();
      const hiddenForMs =
        hiddenAtRef.current !== null ? Math.max(0, now - hiddenAtRef.current) : 0;
      hiddenAtRef.current = null;
      const silenceMs =
        lastWsFrameAtRef.current > 0 ? Math.max(0, now - lastWsFrameAtRef.current) : 0;
      const cur = wsRef.current;
      const sid = activeSessionIdRef.current;
      const action = decideForegroundWsAction({
        wsOpen: Boolean(cur && cur.readyState === WebSocket.OPEN),
        hasActiveSession: Boolean(sid),
        hiddenForMs,
        silenceMs,
        isOnlineEvent,
      });
      if (action === 'reconnect') {
        forceReconnect();
        return;
      }
      if (action === 'probe_subscribe' && sid && cur && cur.readyState === WebSocket.OPEN) {
        lastSeqRef.current = 0;
        armRevalidateWatchdog(sid);
        try {
          cur.send(JSON.stringify(buildSubscribePayload(sid, activeViewRef.current)));
        } catch {
          forceReconnect();
        }
      }
    };
    const onOnline = () => handleForegroundHealth(true);
    const onVisibilityChange = () => handleForegroundHealth(false);
    window.addEventListener('online', onOnline);
    document.addEventListener('visibilitychange', onVisibilityChange);

    connect();
    return () => {
      closed = true;
      forceReconnectRef.current = null;
      clearRevalidateWatchdog();
      window.removeEventListener('online', onOnline);
      document.removeEventListener('visibilitychange', onVisibilityChange);
      if (reconnectTimer !== null) window.clearTimeout(reconnectTimer);
      if (rafRef.current !== null) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      if (patchTimerRef.current !== null) {
        window.clearTimeout(patchTimerRef.current);
        patchTimerRef.current = null;
      }
      if (refreshTimerRef.current !== null) {
        window.clearTimeout(refreshTimerRef.current);
        refreshTimerRef.current = null;
      }
      if (hostRefreshTimerRef.current !== null) {
        window.clearTimeout(hostRefreshTimerRef.current);
        hostRefreshTimerRef.current = null;
      }
      const cur = wsRef.current;
      if (cur) {
        cur.onopen = null;
        cur.onmessage = null;
        cur.onclose = null;
        cur.onerror = null;
        cur.close();
        wsRef.current = null;
      }
      wsNodeRef.current = undefined;
      wsSendTrackerRef.current.abortAllToFallback();
      interactionAckTrackerRef.current.abortAllToFallback();
    };
  }, [
    activeNodeId,
    authEpoch,
    retryEpoch,
    authRequired,
    pushToast,
    queuePatches,
    refreshSessions,
    scheduleRefreshSessions,
    scheduleRefreshHost,
    getSnapshotCache,
    putSnapshotCache,
    armRevalidateWatchdog,
    clearRevalidateWatchdog,
    applyOptimisticInteractionFilter,
  ]);

  return {
    host,
    sessions,
    sessionsLoaded: sessionsLoadedNodeId === activeNodeId,
    snapshot: snapshotNodeId === activeNodeId ? snapshot : null,
    snapshotNodeId,
    wsStatus,
    authRequired,
    nodeError,
    markPaired,
    retryNode,
    toasts,
    switchingSessionId,
    loadingEarlier,
    sendingPrompt,
    primeTargetSession,
    sendCommand,
    syncSessionDraft,
    sendPrompt,
    resolveApproval,
    resolveElicitation,
    steerQueued,
    cancelQueued,
    selectSession,
    markRead,
    markUnread,
    forkActiveSession,
    loadEarlierHistory,
    hydrateTimelineItem,
    setTimelineFollowingBottom,
    createNewSession,
    removeSession,
    refreshSessions,
    refreshHost,
    sessionsChangedSeq,
    pushToast,
    dismissToast,
  };
}
