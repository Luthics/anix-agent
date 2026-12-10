import { useCallback, useEffect, useRef, useState } from 'react';
import {
  ApiError,
  buildWsUrl,
  createSession as apiCreateSession,
  deleteSession as apiDeleteSession,
  fetchHost,
  fetchSessions,
  markSessionRead,
  sendSessionPrompt,
  setActiveApiNode,
} from '../api';
import type {
  ClientCommand,
  CreateSessionRequest,
  HostInfo,
  ServerEvent,
  SessionListItem,
  SessionSnapshot,
  TimelineItem,
  TimelinePatch,
} from '../types';

export interface ToastMessage {
  id: number;
  kind: 'info' | 'error' | 'success';
  text: string;
}

export type WsStatus = 'connecting' | 'connected' | 'reconnecting';

function applyTimelinePatches(items: TimelineItem[], patches: TimelinePatch[]): TimelineItem[] {
  if (patches.length === 0) return items;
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
          next[existing] = p.item;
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
          if (item.kind === 'reasoning' || item.kind === 'assistant_message') {
            next[idx] = { ...item, seq: p.seq, text: item.text + p.delta, streaming: true };
          }
        }
        break;
      }
      case 'finalize': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (item.kind === 'reasoning' || item.kind === 'assistant_message') {
            next[idx] = { ...item, seq: p.seq, streaming: false };
          }
        }
        break;
      }
      case 'update_assistant_meta': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (item.kind === 'assistant_message') {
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
      case 'update_tool_output': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (item.kind === 'tool_call') {
            next[idx] = { ...item, seq: p.seq, output: p.raw_output };
          }
        }
        break;
      }
      case 'set_tool_waiting': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (item.kind === 'tool_call') {
            next[idx] = { ...item, seq: p.seq, waiting: p.waiting };
          }
        }
        break;
      }
      case 'finish_tool': {
        const idx = idxById.get(p.id);
        if (idx !== undefined) {
          const item = next[idx];
          if (item.kind === 'tool_call') {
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

const DEFAULT_TURN_WINDOW = 30;

export function useWorkbench(
  activeNodeId: string | null = null,
  initialSessionId: string | null = null,
) {
  const [host, setHost] = useState<HostInfo | null>(null);
  const [sessions, setSessions] = useState<SessionListItem[]>([]);
  const [snapshot, setSnapshot] = useState<SessionSnapshot | null>(null);
  const [wsStatus, setWsStatus] = useState<WsStatus>('connecting');
  const [authRequired, setAuthRequired] = useState(false);
  const [authEpoch, setAuthEpoch] = useState(0);
  const [toasts, setToasts] = useState<ToastMessage[]>([]);
  const [switchingSessionId, setSwitchingSessionId] = useState<string | null>(initialSessionId);
  const [sendingPrompt, setSendingPrompt] = useState(false);
  const [nodeError, setNodeError] = useState<{ status: number; message: string } | null>(null);
  const [retryEpoch, setRetryEpoch] = useState(0);

  const wsRef = useRef<WebSocket | null>(null);
  const activeNodeIdRef = useRef<string | null>(activeNodeId);
  const nodeEpochRef = useRef<number>(0);
  const primedTargetRef = useRef<{ nodeId: string | null; sessionId: string } | null>(
    initialSessionId ? { nodeId: activeNodeId, sessionId: initialSessionId } : null,
  );
  const hasSnapshotRef = useRef(false);
  const activeSessionIdRef = useRef<string | null>(initialSessionId);
  const expandedSessionsRef = useRef<Set<string>>(new Set());
  const lastSeqRef = useRef<number>(0);
  const pendingPatchesRef = useRef<Map<string, TimelinePatch[]>>(new Map());
  const rafRef = useRef<number | null>(null);
  const toastSeqRef = useRef(1);
  const refreshTimerRef = useRef<number | null>(null);
  const sendingPromptRef = useRef(false);
  const forceReconnectRef = useRef<(() => void) | null>(null);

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
    (sessionId: string) => {
      if (!sessionId) return;
      setSessions((prev) =>
        prev.map((s) => (s.id === sessionId && s.has_unread ? { ...s, has_unread: false } : s)),
      );
      void markSessionRead(sessionId, activeNodeId).catch(() => {
        // ignore transient errors; backend state remains authoritative on next refresh
      });
    },
    [activeNodeId],
  );

  const retryNode = useCallback(() => {
    setNodeError(null);
    setRetryEpoch((n) => n + 1);
  }, []);

  const primeTargetSession = useCallback((nodeId: string | null, sessionId: string) => {
    primedTargetRef.current = { nodeId, sessionId };
  }, []);

  const refreshSessions = useCallback(async () => {
    const epoch = nodeEpochRef.current;
    const targetNode = activeNodeId;
    try {
      const [list, info] = await Promise.all([
        fetchSessions(targetNode),
        fetchHost(targetNode),
      ]);
      // Discard stale responses if user already switched to another node or retried.
      if (nodeEpochRef.current !== epoch) return;
      setSessions(list);
      setHost(info);
      setAuthRequired(false);
      setNodeError(null);
    } catch (err) {
      if (nodeEpochRef.current !== epoch) return;
      if (err instanceof ApiError && err.status === 401) {
        setAuthRequired(true);
      } else if (err instanceof ApiError && err.status !== 0 && err.status !== 408) {
        setNodeError({ status: err.status, message: err.message });
      }
    }
  }, [activeNodeId]);

  const scheduleRefreshSessions = useCallback(() => {
    if (refreshTimerRef.current !== null) return;
    refreshTimerRef.current = window.setTimeout(() => {
      refreshTimerRef.current = null;
      void refreshSessions();
    }, 180);
  }, [refreshSessions]);

  const flushPendingPatches = useCallback(() => {
    rafRef.current = null;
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
      const items = applyTimelinePatches(prev.timeline.items, batch);
      const lastSeq = batch[batch.length - 1];
      const seq = 'seq' in lastSeq ? lastSeq.seq : lastSeq.item.seq;
      const deltaLen = items.length - prev.timeline.items.length;
      const prevTotal = prev.timeline.total_items ?? prev.timeline.items.length;
      return {
        ...prev,
        timeline: {
          seq,
          items,
          truncated: hadReset ? false : prev.timeline.truncated,
          total_items: hadReset ? items.length : Math.max(items.length, prevTotal + deltaLen),
        },
      };
    });
  }, []);

  const queuePatches = useCallback(
    (sessionId: string, patches: TimelinePatch[]) => {
      if (sessionId !== activeSessionIdRef.current) return;
      const existing = pendingPatchesRef.current.get(sessionId);
      if (existing) {
        existing.push(...patches);
      } else {
        pendingPatchesRef.current.set(sessionId, patches.slice());
      }
      if (rafRef.current === null) {
        rafRef.current = window.requestAnimationFrame(flushPendingPatches);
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

  const selectSession = useCallback(
    (sessionId: string) => {
      if (
        activeSessionIdRef.current === sessionId &&
        snapshot?.session_id === sessionId &&
        switchingSessionId === null
      ) {
        return;
      }
      activeSessionIdRef.current = sessionId;
      lastSeqRef.current = 0;
      pendingPatchesRef.current.clear();
      setSwitchingSessionId(sessionId);
      const limit = expandedSessionsRef.current.has(sessionId) ? undefined : DEFAULT_TURN_WINDOW;
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: 'subscribe', session_id: sessionId, limit_turns: limit }));
      } else {
        // WS is still connecting or reconnecting; `ws.onopen` will automatically subscribe to
        // `activeSessionIdRef.current` without dropping the user's selection.
        forceReconnectRef.current?.();
      }
    },
    [snapshot?.session_id, switchingSessionId],
  );

  /**
   * Reliable, server-acknowledged prompt delivery over HTTP (`POST /api/sessions/{id}/send`)
   * with 1 automatic retry on transient network timeout/drop. Never discards user input until
   * the server confirms receipt (`200 OK`).
   */
  const sendPrompt = useCallback(
    async (
      sessionId: string,
      workerId: string | undefined,
      text: string,
      mediaIds: string[] = [],
    ): Promise<boolean> => {
      if (sendingPromptRef.current) return false;
      sendingPromptRef.current = true;
      setSendingPrompt(true);
      const targetNode = activeNodeIdRef.current;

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
          { text, worker_id: workerId ?? null, media_ids: mediaIds },
          targetNode,
        );

      try {
        try {
          await attemptHttp();
        } catch (firstErr) {
          if (firstErr instanceof ApiError && firstErr.status === 401) {
            setAuthRequired(true);
            return false;
          }
          // Legacy pre-media HTTP fallback when sending image-only prompt to an older node.
          if (
            firstErr instanceof ApiError &&
            (firstErr.status === 400 || firstErr.status === 404) &&
            mediaIds.length > 0 &&
            wsRef.current?.readyState === WebSocket.OPEN
          ) {
            wsRef.current.send(
              JSON.stringify({
                type: 'send_prompt',
                session_id: sessionId,
                worker_id: workerId,
                text,
                media_ids: mediaIds,
              }),
            );
            return true;
          }
          if (isTransientErr(firstErr)) {
            await new Promise((r) => window.setTimeout(r, 650));
            await attemptHttp();
          } else {
            throw firstErr;
          }
        }

        // If WS was momentarily disconnected during a mobile wake, nudge reconnect so live
        // streaming patches resume right away.
        if (!wsRef.current || wsRef.current.readyState !== WebSocket.OPEN) {
          forceReconnectRef.current?.();
        }
        return true;
      } catch (err) {
        const msg = err instanceof Error ? err.message : 'Network error';
        pushToast(`Send failed (${msg}) — draft kept, tap Send to retry`, 'error');
        return false;
      } finally {
        sendingPromptRef.current = false;
        setSendingPrompt(false);
      }
    },
    [pushToast],
  );

  const loadFullHistory = useCallback(() => {
    const sid = activeSessionIdRef.current;
    if (!sid) return;
    expandedSessionsRef.current.add(sid);
    lastSeqRef.current = 0;
    pendingPatchesRef.current.clear();
    sendCommand({ type: 'subscribe', session_id: sid });
  }, [sendCommand]);

  // Watchdog for slow/lossy networks: if switching sessions stalls waiting for snapshot,
  // re-send `subscribe` after 4s and force a clean WS reconnect after 9s.
  useEffect(() => {
    if (!switchingSessionId) return;
    const sid = switchingSessionId;
    const retryTimer = window.setTimeout(() => {
      if (activeSessionIdRef.current !== sid) return;
      const ws = wsRef.current;
      const limit = expandedSessionsRef.current.has(sid) ? undefined : DEFAULT_TURN_WINDOW;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: 'subscribe', session_id: sid, limit_turns: limit }));
      } else {
        forceReconnectRef.current?.();
      }
    }, 4000);
    const healTimer = window.setTimeout(() => {
      if (activeSessionIdRef.current !== sid) return;
      forceReconnectRef.current?.();
    }, 9000);
    return () => {
      window.clearTimeout(retryTimer);
      window.clearTimeout(healTimer);
    };
  }, [switchingSessionId]);

  const createNewSession = useCallback(
    async (req: CreateSessionRequest) => {
      const epoch = nodeEpochRef.current;
      const created = await apiCreateSession(req);
      if (nodeEpochRef.current !== epoch) return created;
      activeSessionIdRef.current = created.session_id;
      hasSnapshotRef.current = true;
      lastSeqRef.current = 0;
      pendingPatchesRef.current.clear();
      setSwitchingSessionId(null);
      setSnapshot(created);
      // Subscribe via WS so live ACP RunStart / SessionReplay / streaming patches arrive.
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: 'subscribe', session_id: created.session_id }));
      }
      scheduleRefreshSessions();
      return created;
    },
    [scheduleRefreshSessions],
  );

  const removeSession = useCallback(
    async (sessionId: string) => {
      await apiDeleteSession(sessionId);
      setSessions((prev) => prev.filter((s) => s.id !== sessionId));
      pushToast('Session deleted', 'info');
    },
    [pushToast],
  );

  // Reset state & reload metadata when target device changes
  useEffect(() => {
    const epoch = ++nodeEpochRef.current;
    setActiveApiNode(activeNodeId);
    const primed =
      primedTargetRef.current && primedTargetRef.current.nodeId === activeNodeId
        ? primedTargetRef.current.sessionId
        : null;
    if (primed) {
      primedTargetRef.current = null;
    }
    activeSessionIdRef.current = primed;
    hasSnapshotRef.current = false;
    lastSeqRef.current = 0;
    pendingPatchesRef.current.clear();
    setSwitchingSessionId(primed);
    setSnapshot(null);
    setSessions([]);
    setHost(null);
    setNodeError(null);

    let cancelled = false;
    const handleNodeFetchError = (err: unknown) => {
      if (cancelled || nodeEpochRef.current !== epoch) return;
      if (err instanceof ApiError && err.status === 401) {
        setAuthRequired(true);
      } else if (err instanceof ApiError) {
        setNodeError({ status: err.status, message: err.message });
      } else if (err instanceof Error) {
        setNodeError({ status: 0, message: err.message });
      }
    };
    void fetchHost(activeNodeId)
      .then((info) => {
        if (!cancelled && nodeEpochRef.current === epoch) {
          setHost(info);
          setAuthRequired(false);
          setNodeError(null);
        }
      })
      .catch(handleNodeFetchError);
    void fetchSessions(activeNodeId)
      .then((list) => {
        if (!cancelled && nodeEpochRef.current === epoch) {
          setSessions(list);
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
    let reconnectTimer: number | null = null;

    const connect = () => {
      if (closed) return;
      setWsStatus(attempt === 0 ? 'connecting' : 'reconnecting');
      const prevWs = wsRef.current;
      if (prevWs) {
        prevWs.onopen = null;
        prevWs.onmessage = null;
        prevWs.onclose = null;
        prevWs.onerror = null;
        prevWs.close();
      }
      const ws = new WebSocket(buildWsUrl(activeNodeId));
      wsRef.current = ws;

      ws.onopen = () => {
        if (closed || wsRef.current !== ws) return;
        attempt = 0;
        setWsStatus('connected');
        const wanted = activeSessionIdRef.current;
        if (wanted) {
          const since = lastSeqRef.current > 0 ? lastSeqRef.current : undefined;
          const limit = expandedSessionsRef.current.has(wanted) ? undefined : DEFAULT_TURN_WINDOW;
          ws.send(
            JSON.stringify({
              type: 'subscribe',
              session_id: wanted,
              since_seq: since,
              limit_turns: limit,
            }),
          );
        }
        void fetchHost(activeNodeId)
          .then((info) => {
            if (!closed && wsRef.current === ws) setHost(info);
          })
          .catch(() => {});
        void refreshSessions();
      };

      ws.onmessage = (ev) => {
        if (closed || wsRef.current !== ws) return;
        let msg: ServerEvent;
        try {
          msg = JSON.parse(ev.data as string) as ServerEvent;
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
          const matchesActive =
            msg.type === 'snapshot'
              ? activeSessionIdRef.current === null || sid === activeSessionIdRef.current
              : !sid || sid === activeSessionIdRef.current || activeSessionIdRef.current === null;
          if (matchesActive) {
            if (msg.type === 'snapshot') {
              // Always adopt the authoritative snapshot cursor (including after a daemon restart
              // where server `_seq` resets below our previous `lastSeqRef.current`).
              lastSeqRef.current = msg._seq;
            } else if (msg._seq > lastSeqRef.current) {
              lastSeqRef.current = msg._seq;
            } else if (msg._seq > 0 && msg._seq < lastSeqRef.current) {
              // Daemon restarted and sequence counter rolled back; request a full snapshot.
              lastSeqRef.current = 0;
              const curSid = activeSessionIdRef.current;
              if (curSid && ws.readyState === WebSocket.OPEN) {
                const limit = expandedSessionsRef.current.has(curSid)
                  ? undefined
                  : DEFAULT_TURN_WINDOW;
                ws.send(
                  JSON.stringify({
                    type: 'subscribe',
                    session_id: curSid,
                    limit_turns: limit,
                  }),
                );
              }
            }
          }
        }
        switch (msg.type) {
          case 'snapshot': {
            const snap = msg.snapshot;
            if (
              activeSessionIdRef.current === null ||
              activeSessionIdRef.current === snap.session_id
            ) {
              activeSessionIdRef.current = snap.session_id;
              hasSnapshotRef.current = true;
              pendingPatchesRef.current.clear();
              setSwitchingSessionId(null);
              setNodeError(null);
              setSnapshot(snap);
            }
            break;
          }
          case 'timeline_patches': {
            queuePatches(msg.session_id, msg.patches);
            break;
          }
          case 'workers_updated': {
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              return {
                ...prev,
                focused_worker: msg.focused_worker,
                policy: msg.policy,
                capabilities: msg.capabilities,
                acp_replay_pending: msg.acp_replay_pending,
                workers: msg.workers,
              };
            });
            break;
          }
          case 'approval_requested': {
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              const exists = prev.pending_approvals.some(
                (a) => a.approval_id === msg.approval.approval_id,
              );
              const pending_approvals = exists
                ? prev.pending_approvals
                : [...prev.pending_approvals, msg.approval];
              return { ...prev, pending_approvals };
            });
            break;
          }
          case 'approval_resolved': {
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              return {
                ...prev,
                pending_approvals: prev.pending_approvals.filter(
                  (a) => a.approval_id !== msg.approval_id,
                ),
              };
            });
            break;
          }
          case 'elicitation_requested': {
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              const existing = prev.pending_elicitations ?? [];
              const exists = existing.some(
                (e) => e.elicitation_id === msg.elicitation.elicitation_id,
              );
              const pending_elicitations = exists ? existing : [...existing, msg.elicitation];
              return { ...prev, pending_elicitations };
            });
            break;
          }
          case 'elicitation_resolved': {
            setSnapshot((prev) => {
              if (!prev || prev.session_id !== msg.session_id) return prev;
              return {
                ...prev,
                pending_elicitations: (prev.pending_elicitations ?? []).filter(
                  (e) => e.elicitation_id !== msg.elicitation_id,
                ),
              };
            });
            break;
          }
          case 'sessions_changed': {
            scheduleRefreshSessions();
            break;
          }
          case 'error': {
            setSwitchingSessionId(null);
            pushToast(msg.message, 'error');
            // If an initial deep-linked URL session no longer exists (no snapshot loaded yet),
            // clear the missing target and reconnect cleanly to load the node's default session.
            if (!hasSnapshotRef.current && activeSessionIdRef.current !== null) {
              activeSessionIdRef.current = null;
              forceReconnectRef.current?.();
            }
            break;
          }
        }
      };

      ws.onclose = () => {
        if (wsRef.current !== ws) return;
        wsRef.current = null;
        if (closed) return;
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

    const onOnlineOrWake = () => {
      if (closed) return;
      if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
      const cur = wsRef.current;
      if (!cur || cur.readyState === WebSocket.CLOSED || cur.readyState === WebSocket.CLOSING) {
        forceReconnect();
      }
    };
    window.addEventListener('online', onOnlineOrWake);
    document.addEventListener('visibilitychange', onOnlineOrWake);

    connect();
    return () => {
      closed = true;
      forceReconnectRef.current = null;
      window.removeEventListener('online', onOnlineOrWake);
      document.removeEventListener('visibilitychange', onOnlineOrWake);
      if (reconnectTimer !== null) window.clearTimeout(reconnectTimer);
      if (rafRef.current !== null) window.cancelAnimationFrame(rafRef.current);
      if (refreshTimerRef.current !== null) window.clearTimeout(refreshTimerRef.current);
      const cur = wsRef.current;
      if (cur) {
        cur.onopen = null;
        cur.onmessage = null;
        cur.onclose = null;
        cur.onerror = null;
        cur.close();
        wsRef.current = null;
      }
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
  ]);

  return {
    host,
    sessions,
    snapshot,
    wsStatus,
    authRequired,
    nodeError,
    markPaired,
    retryNode,
    toasts,
    switchingSessionId,
    sendingPrompt,
    primeTargetSession,
    sendCommand,
    sendPrompt,
    selectSession,
    markRead,
    loadFullHistory,
    createNewSession,
    removeSession,
    refreshSessions,
    pushToast,
    dismissToast,
  };
}
