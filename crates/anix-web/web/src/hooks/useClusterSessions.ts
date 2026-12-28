import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchSessions } from '../api';
import { type HiveActiveWindow, hiveWindowToMs } from './useDisplayPrefs';
import { isOnlineWorkbenchGateway } from '../lib/lightNode';
import type { GlobalMeshNode, SessionListItem } from '../types';

export interface ClusterSessionEntry {
  /** `null` means local daemon (`activeNodeId === null`), otherwise remote Hive gateway ID. */
  hostNodeId: string | null;
  /** Display/canonical gateway ID (always a non-empty string, e.g. `luthicszhao-mb3`). */
  nodeId: string;
  isLocal: boolean;
  session: SessionListItem;
}

export function parseIsoMs(iso: string | undefined | null): number {
  if (!iso) return 0;
  const ms = Date.parse(iso);
  return Number.isFinite(ms) ? ms : 0;
}

/**
 * Merge a node's real-time hot sessions with lazily-fetched archived (`include_archived=1`)
 * sessions. Live hot metadata always wins for any overlapping session ID so busy/unread/open
 * state stays authoritative while older dormant sessions appear seamlessly in Directory / Cmd+K.
 */
export function mergeNodeSessionLists(
  hot: readonly SessionListItem[],
  archived: readonly SessionListItem[],
): SessionListItem[] {
  if (archived.length === 0) return [...hot];
  if (hot.length === 0) return [...archived];
  const seen = new Set<string>();
  const out: SessionListItem[] = [];
  for (const s of hot) {
    seen.add(s.id);
    out.push(s);
  }
  for (const s of archived) {
    if (seen.has(s.id)) continue;
    seen.add(s.id);
    out.push(s);
  }
  return out;
}

/**
 * Gate on-demand `include_archived=1` history loading so default Pure IM mode sends 0 archive
 * requests and only triggers when entering Directory view or opening Cmd+K.
 */
export function shouldLoadArchivedClusterSessions(params: {
  authRequired: boolean;
  conversationsListMode: 'im' | 'directory';
  commandPaletteOpen: boolean;
}): boolean {
  if (params.authRequired) return false;
  return params.conversationsListMode === 'directory' || params.commandPaletteOpen;
}

export function isAutomatedSubsession(s: SessionListItem): boolean {
  return Boolean(
    s.parent_session_id?.trim() || s.delegated_by?.trim() || s.muted_in_sidebar,
  );
}

export function isSessionActionableUnread(
  s: SessionListItem,
  includeAutomated = false,
): boolean {
  if (!s.has_unread || s.is_busy) return false;
  return includeAutomated || !isAutomatedSubsession(s);
}

export function isSessionNeedsAttention(
  s: SessionListItem,
  includeAutomated = false,
): boolean {
  return Boolean(
    s.has_pending_approval ||
      s.has_pending_elicitation ||
      isSessionActionableUnread(s, includeAutomated),
  );
}

export function isSessionPriority(s: SessionListItem): boolean {
  return Boolean(
    s.has_pending_approval ||
      s.has_pending_elicitation ||
      s.has_unread ||
      s.is_busy,
  );
}

export function sessionPriorityRank(s: SessionListItem): number {
  if (s.has_pending_approval) return 400;
  if (s.has_pending_elicitation) return 350;
  // Match renderTriageCard: an actively running session is always in the running tier (180),
  // even if a stale `has_unread` flag is still set, so clicking it never causes a rank drop.
  if (s.is_busy) return 180;
  if (s.has_unread) return 250;
  return 0;
}

export interface PriorityFeedResult {
  attentionEntries: ClusterSessionEntry[];
  pinnedEntries: ClusterSessionEntry[];
  runningEntries: ClusterSessionEntry[];
  timeBuckets: Array<{ label: string; items: ClusterSessionEntry[] }>;
  /** All unread non-busy entries across the filtered scope (including hidden automated ones) for "Mark all read". */
  clearableUnreadEntries: ClusterSessionEntry[];
  hiddenAutomatedCount: number;
  hiddenAutomatedRunningCount: number;
  hiddenAutomatedUnreadCount: number;
}

/**
 * Partition cluster sessions for the Priority Inbox view:
 * 1. Filters out automated subagent / workflow clutter by default (`showAutomated = false`),
 *    while ALWAYS surfacing blocked approvals/elicitations, pinned sessions, and the active session.
 * 2. Splits into stable, non-jumping tiers: `Needs Attention`, `Pinned`, `Running`, and time buckets.
 * 3. Holds a recently clicked `stickyAttentionKey` in place while selected so clearing its unread
 *    dot never shifts the list under the user's cursor.
 */
export function partitionPriorityFeed(params: {
  entries: ClusterSessionEntry[];
  pinnedSessionSet: Set<string>;
  showAutomated: boolean;
  activeCompositeId: string | null;
  stickyAttentionKey: string | null;
  stableOrder: Map<string, { rank: number; sortMs: number }>;
  timeBucketLabel: (iso: string) => string;
}): PriorityFeedResult {
  const {
    entries,
    pinnedSessionSet,
    showAutomated,
    activeCompositeId,
    stickyAttentionKey,
    stableOrder,
    timeBucketLabel,
  } = params;

  const attentionEntries: ClusterSessionEntry[] = [];
  const pinnedEntries: ClusterSessionEntry[] = [];
  const runningEntries: ClusterSessionEntry[] = [];
  const rest: ClusterSessionEntry[] = [];
  const clearableUnreadEntries: ClusterSessionEntry[] = [];

  let hiddenAutomatedCount = 0;
  let hiddenAutomatedRunningCount = 0;
  let hiddenAutomatedUnreadCount = 0;

  for (const entry of entries) {
    const s = entry.session;
    const cid = `${entry.nodeId}:${s.id}`;
    const isAuto = isAutomatedSubsession(s);
    const isPinned = pinnedSessionSet.has(cid);
    const isSelected = cid === activeCompositeId;
    const isBlocked = Boolean(s.has_pending_approval || s.has_pending_elicitation);

    if (s.has_unread && !s.is_busy) {
      clearableUnreadEntries.push(entry);
    }

    if (!showAutomated && isAuto && !isBlocked && !isPinned && !isSelected) {
      hiddenAutomatedCount += 1;
      if (s.is_busy) hiddenAutomatedRunningCount += 1;
      else if (s.has_unread) hiddenAutomatedUnreadCount += 1;
      continue;
    }

    const isStickyActive = Boolean(stickyAttentionKey && cid === stickyAttentionKey && isSelected);
    const needsAttn = isSessionNeedsAttention(s, showAutomated) || isStickyActive;
    if (needsAttn) {
      attentionEntries.push(entry);
    } else if (isPinned) {
      pinnedEntries.push(entry);
    } else if (s.is_busy) {
      runningEntries.push(entry);
    } else {
      rest.push(entry);
    }
  }

  const sortByStableTier = (a: ClusterSessionEntry, b: ClusterSessionEntry, stickyFallbackRank: number) => {
    const aCid = `${a.nodeId}:${a.session.id}`;
    const bCid = `${b.nodeId}:${b.session.id}`;
    const ar = sessionPriorityRank(a.session) || (aCid === stickyAttentionKey ? stickyFallbackRank : 0);
    const br = sessionPriorityRank(b.session) || (bCid === stickyAttentionKey ? stickyFallbackRank : 0);
    if (ar !== br) return br - ar;
    const aSortMs = stableOrder.get(aCid)?.sortMs ?? parseIsoMs(a.session.updated_at);
    const bSortMs = stableOrder.get(bCid)?.sortMs ?? parseIsoMs(b.session.updated_at);
    return (
      bSortMs - aSortMs ||
      a.nodeId.localeCompare(b.nodeId) ||
      a.session.id.localeCompare(b.session.id)
    );
  };

  attentionEntries.sort((a, b) => sortByStableTier(a, b, 250));

  pinnedEntries.sort((a, b) => {
    const ab = a.session.is_busy ? 1 : 0;
    const bb = b.session.is_busy ? 1 : 0;
    if (ab !== bb) return bb - ab;
    return (
      parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at) ||
      a.nodeId.localeCompare(b.nodeId) ||
      a.session.id.localeCompare(b.session.id)
    );
  });

  runningEntries.sort((a, b) => sortByStableTier(a, b, 180));

  rest.sort(
    (a, b) =>
      parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at) ||
      a.nodeId.localeCompare(b.nodeId) ||
      a.session.id.localeCompare(b.session.id),
  );

  const timeBuckets: Array<{ label: string; items: ClusterSessionEntry[] }> = [];
  const bucketMap = new Map<string, ClusterSessionEntry[]>();
  for (const entry of rest) {
    const label = timeBucketLabel(entry.session.updated_at);
    let arr = bucketMap.get(label);
    if (!arr) {
      arr = [];
      bucketMap.set(label, arr);
      timeBuckets.push({ label, items: arr });
    }
    arr.push(entry);
  }

  return {
    attentionEntries,
    pinnedEntries,
    runningEntries,
    timeBuckets,
    clearableUnreadEntries,
    hiddenAutomatedCount,
    hiddenAutomatedRunningCount,
    hiddenAutomatedUnreadCount,
  };
}

function filterAndSortActive(
  list: SessionListItem[],
  activeWindow: HiveActiveWindow,
  nowMs: number,
): SessionListItem[] {
  const winMs = hiveWindowToMs(activeWindow);
  return list
    .filter((s) => {
      if (
        s.is_busy ||
        s.has_pending_approval ||
        Boolean(s.has_pending_elicitation) ||
        Boolean(s.has_unread)
      ) {
        return true;
      }
      if (winMs === null) return true; // 'all'
      if (winMs === 0) return Boolean(s.is_open); // 'live'
      const ts = Date.parse(s.updated_at);
      return !Number.isNaN(ts) && nowMs - ts <= winMs;
    })
    .sort((a, b) => {
      const ar = sessionPriorityRank(a);
      const br = sessionPriorityRank(b);
      if (ar !== br) return br - ar;
      return parseIsoMs(b.updated_at) - parseIsoMs(a.updated_at) || a.id.localeCompare(b.id);
    });
}

/**
 * Single shared cross-node session aggregator backing:
 * - Sidebar (All-Nodes Project Tree & Priority Triage Inbox)
 * - Global Command Palette (`⌘K`)
 * - HiveCanvas orbiting agent mini-hexagons
 *
 * Bounded concurrency (4) + visibility-aware polling ensures zero duplicate requests
 * and stays safe even at 100+ Hive nodes.
 */
export function useClusterSessions(
  gateways: GlobalMeshNode[],
  enabled: boolean,
  selectedHiveNodeId: string | null,
  currentSessions: SessionListItem[],
  currentSessionsLoaded: boolean,
  activeNodeId: string | null,
  localNodeIdFallback: string | null,
  hiveActiveWindow: HiveActiveWindow = '24h',
  streamSessionsByNode?: Record<string, SessionListItem[]>,
  streamLive = false,
) {
  const [remoteByNode, setRemoteByNode] = useState<Record<string, SessionListItem[]>>({});
  const [archivedByNode, setArchivedByNode] = useState<Record<string, SessionListItem[]>>({});
  const [archivedLoading, setArchivedLoading] = useState(false);
  const [archivedSyncProgress, setArchivedSyncProgress] = useState<{
    done: number;
    total: number;
  } | null>(null);
  const [syncProgress, setSyncProgress] = useState<{ done: number; total: number } | null>(null);
  const [windowNowMs, setWindowNowMs] = useState<number>(() => Date.now());
  useEffect(() => {
    const id = window.setInterval(() => setWindowNowMs(Date.now()), 60_000);
    return () => window.clearInterval(id);
  }, []);
  const inflightRef = useRef(false);
  const pendingForceRef = useRef(false);
  const pageOffsetRef = useRef(0);
  const archivedInflightRef = useRef<Promise<void> | null>(null);
  const archivedLoadedAtRef = useRef<number>(0);
  const archivedLoadedTargetKeyRef = useRef<string>('');
  const activeNodeIdRef = useRef<string | null>(activeNodeId);
  activeNodeIdRef.current = activeNodeId;
  const gatewaysRef = useRef<GlobalMeshNode[]>(gateways);
  gatewaysRef.current = gateways;
  const enabledRef = useRef(enabled);
  enabledRef.current = enabled;
  const selectedHiveNodeIdRef = useRef<string | null>(selectedHiveNodeId);
  selectedHiveNodeIdRef.current = selectedHiveNodeId;
  const localGatewayIdRef = useRef<string>('local');

  const localGatewayId = useMemo(
    () => gateways.find((g) => g.is_local)?.id ?? localNodeIdFallback ?? 'local',
    [gateways, localNodeIdFallback],
  );
  localGatewayIdRef.current = localGatewayId;

  // Persist loaded live sessions for the current active node into the cross-node cache so
  // switching away to another node never wipes the previous node's sessions from the sidebar.
  // Also evict the temporary `'local'` placeholder key once the real gateway ID resolves.
  useEffect(() => {
    if (!currentSessionsLoaded) return;
    const liveHostId = activeNodeId ?? localGatewayId;
    if (!liveHostId) return;
    setRemoteByNode((prev) => {
      const hasOrphanLocal = liveHostId !== 'local' && activeNodeId === null && 'local' in prev;
      if (prev[liveHostId] === currentSessions && !hasOrphanLocal) return prev;
      const next = { ...prev, [liveHostId]: currentSessions };
      if (hasOrphanLocal) delete next.local;
      return next;
    });
  }, [currentSessionsLoaded, currentSessions, activeNodeId, localGatewayId]);

  // Stable fingerprint of online workbench-capable gateways so effects don't thrash on every SSE tick.
  const targetKey = useMemo(() => {
    const targets = gateways
      .filter((g) => isOnlineWorkbenchGateway(g))
      .map((g) => `${g.id}:${g.is_local ? '1' : '0'}`)
      .sort();
    return targets.join('|');
  }, [gateways]);

  // Stable identity across Hive SSE ticks (reads latest gateways/selection via refs) so neither
  // `useEffect` nor `CommandPaletteModal` ever thrashes on SSE ticks.
  const pollRemote = useCallback(async (force = false) => {
    if (!enabledRef.current && !force) return;
    if (inflightRef.current) {
      if (force) pendingForceRef.current = true;
      return;
    }
    if (!force && typeof document !== 'undefined' && document.visibilityState !== 'visible') {
      return;
    }
    const onlineWb = gatewaysRef.current.filter((g) => isOnlineWorkbenchGateway(g));
    if (onlineWb.length === 0) return;

    const curActiveNodeId = activeNodeIdRef.current;
    const curSelectedHive = selectedHiveNodeIdRef.current;
    const prioritized = [...onlineWb]
      .filter(
        (gw) =>
          !(
            (gw.is_local && curActiveNodeId === null) ||
            (!gw.is_local && curActiveNodeId === gw.id)
          ),
      )
      .sort((a, b) => {
        if (a.id === curSelectedHive) return -1;
        if (b.id === curSelectedHive) return 1;
        if (a.is_local) return -1;
        if (b.is_local) return 1;
        return a.id.localeCompare(b.id);
      });
    const BATCH_LIMIT = 24;
    let batch: GlobalMeshNode[];
    if (prioritized.length <= BATCH_LIMIT) {
      batch = prioritized;
      pageOffsetRef.current = 0;
    } else {
      // Always include top-priority selected/local gateway, then round-robin the rest so 25+ nodes never starve.
      const head = prioritized.slice(0, 2);
      const rest = prioritized.slice(2);
      const start = pageOffsetRef.current % rest.length;
      const slice: GlobalMeshNode[] = [];
      for (let i = 0; i < Math.min(BATCH_LIMIT - head.length, rest.length); i++) {
        slice.push(rest[(start + i) % rest.length]);
      }
      pageOffsetRef.current = (start + slice.length) % rest.length;
      batch = [...head, ...slice];
    }
    if (batch.length === 0) {
      setSyncProgress(null);
      return;
    }

    inflightRef.current = true;
    setSyncProgress({ done: 0, total: batch.length });
    try {
      const next: Record<string, SessionListItem[]> = {};
      const CONCURRENCY = 4;
      let cursor = 0;
      let done = 0;

      const worker = async () => {
        while (cursor < batch.length) {
          const idx = cursor++;
          const gw = batch[idx];
          try {
            const list = await fetchSessions(gw.is_local ? null : gw.id);
            next[gw.id] = list;
          } catch {
            // Preserve previously cached sessions on transient network/relay timeout.
          } finally {
            done++;
            setSyncProgress({ done, total: batch.length });
          }
        }
      };

      await Promise.all(
        Array.from({ length: Math.min(CONCURRENCY, batch.length) }, () => worker()),
      );

      if (Object.keys(next).length > 0) {
        setRemoteByNode((prev) => ({ ...prev, ...next }));
      }
    } finally {
      inflightRef.current = false;
      setSyncProgress(null);
      if (pendingForceRef.current) {
        pendingForceRef.current = false;
        void pollRemote(true);
      }
    }
  }, []);

  useEffect(() => {
    // When `/api/cluster/events` SSE is live, the server pushes all online nodes' session updates
    // in real time (direct + Relay, even while tab is hidden) — zero periodic HTTP polling needed!
    if (!enabled || streamLive) return;
    void pollRemote(false);
    const timer = window.setInterval(() => {
      void pollRemote(false);
    }, 10000);
    const onVisible = () => {
      if (document.visibilityState === 'visible') {
        void pollRemote(false);
      }
    };
    document.addEventListener('visibilitychange', onVisible);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisible);
    };
  }, [enabled, streamLive, targetKey, selectedHiveNodeId, pollRemote]);

  // Full session map keyed by gateway ID:
  // 1. Base cache from legacy polling (`remoteByNode`)
  // 2. Real-time SSE cluster stream (`streamSessionsByNode`) when connected
  // 3. Authoritative live WS `currentSessions` for the active node once loaded
  const sessionsByNode = useMemo(() => {
    const merged: Record<string, SessionListItem[]> = { ...remoteByNode };
    if (streamSessionsByNode) {
      for (const [nid, list] of Object.entries(streamSessionsByNode)) {
        merged[nid] = list;
      }
    }
    const liveHostId = activeNodeId ?? localGatewayId;
    if (liveHostId && currentSessionsLoaded) {
      merged[liveHostId] = currentSessions;
    }
    return merged;
  }, [
    remoteByNode,
    streamSessionsByNode,
    activeNodeId,
    localGatewayId,
    currentSessions,
    currentSessionsLoaded,
  ]);

  // Flat sorted list of all sessions across online workbench nodes.
  const allClusterSessions = useMemo<ClusterSessionEntry[]>(() => {
    const out: ClusterSessionEntry[] = [];
    const seenNodes = new Set<string>();
    const liveHostId = activeNodeId ?? localGatewayId;
    const liveIsLocal = activeNodeId === null;

    if (liveHostId) {
      seenNodes.add(liveHostId);
      const liveList = sessionsByNode[liveHostId] ?? [];
      for (const session of liveList) {
        out.push({
          hostNodeId: activeNodeId,
          nodeId: liveHostId,
          isLocal: liveIsLocal,
          session,
        });
      }
    }

    for (const gw of gateways) {
      if (!isOnlineWorkbenchGateway(gw)) continue;
      if (seenNodes.has(gw.id)) continue;
      seenNodes.add(gw.id);
      const list = sessionsByNode[gw.id] ?? [];
      for (const session of list) {
        out.push({
          hostNodeId: gw.is_local ? null : gw.id,
          nodeId: gw.id,
          isLocal: Boolean(gw.is_local),
          session,
        });
      }
    }

    out.sort(
      (a, b) =>
        parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at) ||
        a.nodeId.localeCompare(b.nodeId) ||
        a.session.id.localeCompare(b.session.id),
    );
    return out;
  }, [activeNodeId, localGatewayId, gateways, sessionsByNode]);

  // Active/orbiting agent subset per node for HiveCanvas.
  const activeAgentsByNode = useMemo(() => {
    const out: Record<string, SessionListItem[]> = {};
    for (const [nid, list] of Object.entries(sessionsByNode)) {
      out[nid] = filterAndSortActive(list, hiveActiveWindow, windowNowMs);
    }
    return out;
  }, [sessionsByNode, hiveActiveWindow, windowNowMs]);

  const totalActiveAgents = useMemo(() => {
    let count = 0;
    const onlineIds = new Set(gateways.filter((g) => g.online).map((g) => g.id));
    for (const [nid, list] of Object.entries(activeAgentsByNode)) {
      if (onlineIds.has(nid)) count += list.length;
    }
    return count;
  }, [activeAgentsByNode, gateways]);

  const refreshClusterSessions = useCallback(() => pollRemote(true), [pollRemote]);

  // On-demand lazy loader for full archived history (`?include_archived=1`), strictly gated to
  // Directory view and Cmd+K so Pure IM mode incurs 0 archive requests. Deduplicates concurrent
  // calls, caches across re-opens, leverages HTTP ETag `304 Not Modified`, and never pollutes
  // hot `sessionsByNode` / `allClusterSessions`.
  const loadArchivedClusterSessions = useCallback(
    async (opts?: { force?: boolean }) => {
      const force = Boolean(opts?.force);
      if (archivedInflightRef.current) {
        return archivedInflightRef.current;
      }

      const onlineWb = gatewaysRef.current.filter((g) => isOnlineWorkbenchGateway(g));
      const targets: Array<{ id: string; hostNodeId: string | null }> = [];
      const seenTarget = new Set<string>();

      const liveHostId = activeNodeIdRef.current ?? localGatewayIdRef.current;
      if (onlineWb.length === 0) {
        if (liveHostId) {
          targets.push({ id: liveHostId, hostNodeId: activeNodeIdRef.current });
          seenTarget.add(liveHostId);
        }
      } else {
        for (const gw of onlineWb) {
          if (seenTarget.has(gw.id)) continue;
          seenTarget.add(gw.id);
          targets.push({ id: gw.id, hostNodeId: gw.is_local ? null : gw.id });
        }
        if (liveHostId && !seenTarget.has(liveHostId)) {
          targets.unshift({ id: liveHostId, hostNodeId: activeNodeIdRef.current });
          seenTarget.add(liveHostId);
        }
      }

      if (targets.length === 0) return;

      const curTargetsKey = targets
        .map((t) => `${t.id}:${t.hostNodeId ?? '__local__'}`)
        .sort()
        .join('|');
      const ARCHIVE_CACHE_TTL_MS = 30_000;
      if (
        !force &&
        archivedLoadedAtRef.current > 0 &&
        archivedLoadedTargetKeyRef.current === curTargetsKey &&
        Date.now() - archivedLoadedAtRef.current < ARCHIVE_CACHE_TTL_MS
      ) {
        return;
      }

      const run = (async () => {
        setArchivedLoading(true);
        setArchivedSyncProgress({ done: 0, total: targets.length });
        try {
          const next: Record<string, SessionListItem[]> = {};
          const CONCURRENCY = 4;
          let cursor = 0;
          let done = 0;

          const worker = async () => {
            while (cursor < targets.length) {
              const idx = cursor++;
              const target = targets[idx];
              try {
                const list = await fetchSessions(target.hostNodeId, { includeArchived: true });
                next[target.id] = list;
              } catch {
                // Keep previously cached archive entries for transient node timeouts.
              } finally {
                done += 1;
                setArchivedSyncProgress({ done, total: targets.length });
              }
            }
          };

          await Promise.all(
            Array.from({ length: Math.min(CONCURRENCY, targets.length) }, () => worker()),
          );

          if (Object.keys(next).length > 0) {
            setArchivedByNode((prev) => ({ ...prev, ...next }));
            archivedLoadedAtRef.current = Date.now();
            archivedLoadedTargetKeyRef.current = curTargetsKey;
          }
        } finally {
          setArchivedLoading(false);
          setArchivedSyncProgress(null);
          archivedInflightRef.current = null;
        }
      })();

      archivedInflightRef.current = run;
      return run;
    },
    [],
  );

  const evictArchivedSession = useCallback(
    (hostNodeId: string | null, sessionId: string) => {
      const targetNodeId = hostNodeId ?? localGatewayIdRef.current;
      setArchivedByNode((prev) => {
        const list = prev[targetNodeId];
        if (!list || !list.some((s) => s.id === sessionId)) return prev;
        return {
          ...prev,
          [targetNodeId]: list.filter((s) => s.id !== sessionId),
        };
      });
    },
    [],
  );

  // Merged hot + archived cluster sessions exclusively for Directory view and Cmd+K.
  const allClusterSessionsWithArchived = useMemo<ClusterSessionEntry[]>(() => {
    const archivedKeys = Object.keys(archivedByNode);
    if (archivedKeys.length === 0) return allClusterSessions;

    const out: ClusterSessionEntry[] = [];
    const seenNodes = new Set<string>();
    const liveHostId = activeNodeId ?? localGatewayId;
    const liveIsLocal = activeNodeId === null;

    if (liveHostId) {
      seenNodes.add(liveHostId);
      const list = mergeNodeSessionLists(
        sessionsByNode[liveHostId] ?? [],
        archivedByNode[liveHostId] ?? [],
      );
      for (const session of list) {
        out.push({
          hostNodeId: activeNodeId,
          nodeId: liveHostId,
          isLocal: liveIsLocal,
          session,
        });
      }
    }

    for (const gw of gateways) {
      if (!isOnlineWorkbenchGateway(gw)) continue;
      if (seenNodes.has(gw.id)) continue;
      seenNodes.add(gw.id);
      const list = mergeNodeSessionLists(
        sessionsByNode[gw.id] ?? [],
        archivedByNode[gw.id] ?? [],
      );
      for (const session of list) {
        out.push({
          hostNodeId: gw.is_local ? null : gw.id,
          nodeId: gw.id,
          isLocal: Boolean(gw.is_local),
          session,
        });
      }
    }

    out.sort(
      (a, b) =>
        parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at) ||
        a.nodeId.localeCompare(b.nodeId) ||
        a.session.id.localeCompare(b.session.id),
    );
    return out;
  }, [
    archivedByNode,
    allClusterSessions,
    activeNodeId,
    localGatewayId,
    gateways,
    sessionsByNode,
  ]);

  return {
    localGatewayId,
    sessionsByNode,
    allClusterSessions,
    allClusterSessionsWithArchived,
    archivedLoading,
    archivedSyncProgress,
    loadArchivedClusterSessions,
    evictArchivedSession,
    activeAgentsByNode,
    totalActiveAgents,
    syncProgress,
    refreshClusterSessions,
  };
}
