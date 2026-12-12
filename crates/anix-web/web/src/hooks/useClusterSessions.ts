import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchSessions } from '../api';
import { type HiveActiveWindow, hiveWindowToMs } from './useDisplayPrefs';
import { isLightNode } from '../lib/lightNode';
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
) {
  const [remoteByNode, setRemoteByNode] = useState<Record<string, SessionListItem[]>>({});
  const [syncProgress, setSyncProgress] = useState<{ done: number; total: number } | null>(null);
  const [windowNowMs, setWindowNowMs] = useState<number>(() => Date.now());
  useEffect(() => {
    const id = window.setInterval(() => setWindowNowMs(Date.now()), 60_000);
    return () => window.clearInterval(id);
  }, []);
  const inflightRef = useRef(false);
  const pendingForceRef = useRef(false);
  const pageOffsetRef = useRef(0);
  const activeNodeIdRef = useRef<string | null>(activeNodeId);
  activeNodeIdRef.current = activeNodeId;
  const gatewaysRef = useRef<GlobalMeshNode[]>(gateways);
  gatewaysRef.current = gateways;
  const enabledRef = useRef(enabled);
  enabledRef.current = enabled;
  const selectedHiveNodeIdRef = useRef<string | null>(selectedHiveNodeId);
  selectedHiveNodeIdRef.current = selectedHiveNodeId;

  const localGatewayId = useMemo(
    () => gateways.find((g) => g.is_local)?.id ?? localNodeIdFallback ?? 'local',
    [gateways, localNodeIdFallback],
  );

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
      .filter((g) => g.online && g.workbench_available !== false && !isLightNode(g))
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
    const onlineWb = gatewaysRef.current.filter(
      (g) => g.online && g.workbench_available !== false && !isLightNode(g),
    );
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
    if (!enabled) return;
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
  }, [enabled, targetKey, selectedHiveNodeId, pollRemote]);

  // Full session map keyed by gateway ID, hydrated with live WS `currentSessions` ONLY once
  // `currentSessionsLoaded` is true for the active node (avoiding empty-list flashes on node switch).
  const sessionsByNode = useMemo(() => {
    const merged: Record<string, SessionListItem[]> = { ...remoteByNode };
    const liveHostId = activeNodeId ?? localGatewayId;
    if (liveHostId && currentSessionsLoaded) {
      merged[liveHostId] = currentSessions;
    }
    return merged;
  }, [remoteByNode, activeNodeId, localGatewayId, currentSessions, currentSessionsLoaded]);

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
      if (!gw.online || gw.workbench_available === false || isLightNode(gw)) continue;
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

  return {
    localGatewayId,
    sessionsByNode,
    allClusterSessions,
    activeAgentsByNode,
    totalActiveAgents,
    syncProgress,
    refreshClusterSessions,
  };
}
