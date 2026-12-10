import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchSessions } from '../api';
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
  if (s.has_unread) return 250;
  if (s.is_busy) return 180;
  return 0;
}

function filterAndSortActive(list: SessionListItem[]): SessionListItem[] {
  return list
    .filter(
      (s) =>
        s.is_busy ||
        s.is_open ||
        s.has_pending_approval ||
        Boolean(s.has_pending_elicitation) ||
        Boolean(s.has_unread),
    )
    .sort((a, b) => {
      const ar = sessionPriorityRank(a);
      const br = sessionPriorityRank(b);
      if (ar !== br) return br - ar;
      return b.updated_at.localeCompare(a.updated_at);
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
  activeNodeId: string | null,
  localNodeIdFallback: string | null,
) {
  const [remoteByNode, setRemoteByNode] = useState<Record<string, SessionListItem[]>>({});
  const [syncProgress, setSyncProgress] = useState<{ done: number; total: number } | null>(null);
  const inflightRef = useRef(false);

  const localGatewayId = useMemo(
    () => gateways.find((g) => g.is_local)?.id ?? localNodeIdFallback ?? 'local',
    [gateways, localNodeIdFallback],
  );

  // Stable fingerprint of online workbench-capable gateways so effects don't thrash on every SSE tick.
  const targetKey = useMemo(() => {
    const targets = gateways
      .filter((g) => g.online && g.workbench_available !== false && !isLightNode(g))
      .map((g) => `${g.id}:${g.is_local ? '1' : '0'}`)
      .sort();
    return targets.join('|');
  }, [gateways]);

  const pollRemote = useCallback(
    async (force = false) => {
      if ((!enabled && !force) || inflightRef.current) return;
      if (!force && typeof document !== 'undefined' && document.visibilityState !== 'visible') {
        return;
      }
      const onlineWb = gateways.filter(
        (g) => g.online && g.workbench_available !== false && !isLightNode(g),
      );
      if (onlineWb.length === 0) return;

      const prioritized = [...onlineWb]
        .filter(
          (gw) =>
            !((gw.is_local && activeNodeId === null) || (!gw.is_local && activeNodeId === gw.id)),
        )
        .sort((a, b) => {
          if (a.id === selectedHiveNodeId) return -1;
          if (b.id === selectedHiveNodeId) return 1;
          if (a.is_local) return -1;
          if (b.is_local) return 1;
          return a.id.localeCompare(b.id);
        });
      const batch = prioritized.slice(0, 24);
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
      }
    },
    [enabled, gateways, selectedHiveNodeId, activeNodeId],
  );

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

  // Full session map keyed by gateway ID, always hydrated with live WS `currentSessions`.
  const sessionsByNode = useMemo(() => {
    const merged: Record<string, SessionListItem[]> = { ...remoteByNode };
    const liveHostId = activeNodeId ?? localGatewayId;
    if (liveHostId) {
      merged[liveHostId] = currentSessions;
    }
    return merged;
  }, [remoteByNode, activeNodeId, localGatewayId, currentSessions]);

  // Flat sorted list of all sessions across online workbench nodes.
  const allClusterSessions = useMemo<ClusterSessionEntry[]>(() => {
    const out: ClusterSessionEntry[] = [];
    const seenNodes = new Set<string>();
    const liveHostId = activeNodeId ?? localGatewayId;
    const liveIsLocal = activeNodeId === null;

    if (liveHostId) {
      seenNodes.add(liveHostId);
      for (const session of currentSessions) {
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

    out.sort((a, b) => b.session.updated_at.localeCompare(a.session.updated_at));
    return out;
  }, [activeNodeId, localGatewayId, currentSessions, gateways, sessionsByNode]);

  // Active/orbiting agent subset per node for HiveCanvas.
  const activeAgentsByNode = useMemo(() => {
    const out: Record<string, SessionListItem[]> = {};
    for (const [nid, list] of Object.entries(sessionsByNode)) {
      out[nid] = filterAndSortActive(list);
    }
    return out;
  }, [sessionsByNode]);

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
