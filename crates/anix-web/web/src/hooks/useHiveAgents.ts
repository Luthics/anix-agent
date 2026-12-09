import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchSessions } from '../api';
import type { GlobalMeshNode, SessionListItem } from '../types';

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
      const aAttn = a.has_pending_approval || a.has_pending_elicitation ? 1 : 0;
      const bAttn = b.has_pending_approval || b.has_pending_elicitation ? 1 : 0;
      if (aAttn !== bAttn) return bAttn - aAttn;
      const aBusy = a.is_busy ? 1 : 0;
      const bBusy = b.is_busy ? 1 : 0;
      if (aBusy !== bBusy) return bBusy - aBusy;
      const aUnread = a.has_unread ? 1 : 0;
      const bUnread = b.has_unread ? 1 : 0;
      if (aUnread !== bUnread) return bUnread - aUnread;
      return b.updated_at.localeCompare(a.updated_at);
    });
}

/**
 * Polls active (busy / open / awaiting-approval) agent sessions across online Hive gateways
 * so each gateway hexagon can display its live orbiting agent mini-hexagons.
 * Bounded concurrency keeps this safe even at 100+ nodes.
 */
export function useHiveAgents(
  gateways: GlobalMeshNode[],
  enabled: boolean,
  selectedNodeId: string | null,
  currentSessions: SessionListItem[],
  activeNodeId: string | null,
) {
  const [remoteByNode, setRemoteByNode] = useState<Record<string, SessionListItem[]>>({});
  const inflightRef = useRef(false);

  const localGatewayId = useMemo(
    () => gateways.find((g) => g.is_local)?.id ?? null,
    [gateways],
  );

  // Stable fingerprint of online workbench-capable gateways so we don't thrash effects on every SSE tick
  const targetKey = useMemo(() => {
    const targets = gateways
      .filter((g) => g.online && g.workbench_available)
      .map((g) => `${g.id}:${g.is_local ? '1' : '0'}`)
      .sort();
    return targets.join('|');
  }, [gateways]);

  const pollRemote = useCallback(async () => {
    if (!enabled || inflightRef.current) return;
    const onlineWb = gateways.filter((g) => g.online && g.workbench_available);
    if (onlineWb.length === 0) return;

    // Prioritize selected node, then local node (if viewing a remote node), then up to 24 nodes
    const prioritized = [...onlineWb].sort((a, b) => {
      if (a.id === selectedNodeId) return -1;
      if (b.id === selectedNodeId) return 1;
      if (a.is_local) return -1;
      if (b.is_local) return 1;
      return a.id.localeCompare(b.id);
    });
    const batch = prioritized.slice(0, 24);

    inflightRef.current = true;
    try {
      const next: Record<string, SessionListItem[]> = {};
      const CONCURRENCY = 4;
      let cursor = 0;

      const worker = async () => {
        while (cursor < batch.length) {
          const idx = cursor++;
          const gw = batch[idx];
          // If the workbench hook is already streaming this exact node's sessions, skip duplicate HTTP
          if ((gw.is_local && activeNodeId === null) || (!gw.is_local && activeNodeId === gw.id)) {
            continue;
          }
          try {
            const list = await fetchSessions(gw.is_local ? null : gw.id);
            next[gw.id] = filterAndSortActive(list);
          } catch {
            // Keep prior cached sessions if a remote node transiently times out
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
    }
  }, [enabled, gateways, selectedNodeId, activeNodeId]);

  useEffect(() => {
    if (!enabled) return;
    void pollRemote();
    const timer = window.setInterval(() => {
      void pollRemote();
    }, 8000);
    return () => window.clearInterval(timer);
  }, [enabled, targetKey, selectedNodeId, pollRemote]);

  const agentsByNode = useMemo(() => {
    const merged: Record<string, SessionListItem[]> = { ...remoteByNode };
    // Always hydrate the currently attached workbench node directly from live WS sessions
    const liveHostId = activeNodeId ?? localGatewayId;
    if (liveHostId) {
      merged[liveHostId] = filterAndSortActive(currentSessions);
    }
    return merged;
  }, [remoteByNode, activeNodeId, localGatewayId, currentSessions]);

  const totalActiveAgents = useMemo(() => {
    let count = 0;
    const onlineIds = new Set(gateways.filter((g) => g.online).map((g) => g.id));
    for (const [nid, list] of Object.entries(agentsByNode)) {
      if (onlineIds.has(nid)) count += list.length;
    }
    return count;
  }, [agentsByNode, gateways]);

  return {
    agentsByNode,
    totalActiveAgents,
    refreshAgents: pollRemote,
  };
}
