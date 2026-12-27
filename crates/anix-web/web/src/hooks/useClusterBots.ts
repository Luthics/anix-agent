import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchBots } from '../api';
import { isOnlineWorkbenchGateway } from '../lib/lightNode';
import type { BotListItemDto, BotRuntimeState, GlobalMeshNode } from '../types';

export interface ClusterBotEntry {
  /** `null` means the local daemon (`activeNodeId === null`); otherwise the remote Hive gateway ID. */
  hostNodeId: string | null;
  /** Canonical display/host gateway ID (e.g. `luthicszhao-mb3`, `cdn-01`). */
  nodeId: string;
  isLocal: boolean;
  item: BotListItemDto;
}

export function botEntryKey(hostNodeId: string | null | undefined, botId: string): string {
  return `${hostNodeId ?? 'local'}:${botId}`;
}

export function botEntryMatches(
  entry: Pick<ClusterBotEntry, 'hostNodeId' | 'item'>,
  botId: string | null,
  hostNodeId: string | null | undefined,
): boolean {
  if (!botId) return false;
  return entry.item.bot.id === botId && (entry.hostNodeId ?? null) === (hostNodeId ?? null);
}

function statePriority(state: BotRuntimeState): number {
  switch (state) {
    case 'running':
      return 3;
    case 'awake':
      return 2;
    case 'sleeping':
      return 1;
    case 'disabled':
      return 0;
  }
}

/**
 * Deterministic cluster-wide ordering:
 * 1. Bots with pending requests first (highest pending count first)
 * 2. Active/awake bots before sleeping/disabled
 * 3. Local host first, then alphabetical by nodeId, then name/id
 */
export function sortClusterBots(entries: readonly ClusterBotEntry[]): ClusterBotEntry[] {
  return [...entries].sort((a, b) => {
    const reqDiff = (b.item.pending_requests ?? 0) - (a.item.pending_requests ?? 0);
    if (reqDiff !== 0) return reqDiff;
    const stateDiff = statePriority(b.item.state) - statePriority(a.item.state);
    if (stateDiff !== 0) return stateDiff;
    if (a.isLocal !== b.isLocal) return a.isLocal ? -1 : 1;
    const nodeDiff = a.nodeId.localeCompare(b.nodeId);
    if (nodeDiff !== 0) return nodeDiff;
    const nameDiff = (a.item.bot.name || a.item.bot.id).localeCompare(
      b.item.bot.name || b.item.bot.id,
    );
    if (nameDiff !== 0) return nameDiff;
    return a.item.bot.id.localeCompare(b.item.bot.id);
  });
}

/**
 * Filter cluster-aggregated bots by an optional node filter (`null` = All Nodes).
 */
export function filterClusterBots(
  entries: readonly ClusterBotEntry[],
  nodeFilter: string | null,
): ClusterBotEntry[] {
  if (!nodeFilter) return [...entries];
  return entries.filter((e) => e.nodeId === nodeFilter);
}

/**
 * Normalize an incoming `BotListItemDto | ClusterBotEntry` into a `ClusterBotEntry`.
 */
export function toClusterBotEntry(
  raw: BotListItemDto | ClusterBotEntry,
  fallbackLocalNodeId = 'local',
): ClusterBotEntry {
  if ('item' in raw && 'nodeId' in raw) {
    return raw;
  }
  return {
    hostNodeId: null,
    nodeId: fallbackLocalNodeId,
    isLocal: true,
    item: raw,
  };
}

export interface UseClusterBotsOptions {
  enabled: boolean;
  gateways: GlobalMeshNode[];
  localGatewayId: string | null;
  localNodeIdFallback?: string | null;
  refreshTick?: number;
}

export interface UseClusterBotsResult {
  bots: ClusterBotEntry[];
  loading: boolean;
  syncing: boolean;
  refreshBots: (targetHostNodeId?: string | null | 'all') => Promise<void>;
  markBotReadOptimistic: (botId: string, hostNodeId: string | null) => void;
}

/**
 * Aggregates Always-On Bots across the local daemon + every online workbench-capable Hive
 * gateway using bounded concurrency (`CONCURRENCY = 4`), preserving last-known per-node entries
 * across transient relay timeouts while dropping nodes that leave the online mesh.
 */
export function useClusterBots({
  enabled,
  gateways,
  localGatewayId,
  localNodeIdFallback = null,
  refreshTick = 0,
}: UseClusterBotsOptions): UseClusterBotsResult {
  const [byNode, setByNode] = useState<Record<string, BotListItemDto[]>>({});
  const [hasLoadedLocal, setHasLoadedLocal] = useState(false);
  const [syncing, setSyncing] = useState(false);

  const gatewaysRef = useRef(gateways);
  gatewaysRef.current = gateways;
  const enabledRef = useRef(enabled);
  enabledRef.current = enabled;
  const inflightRef = useRef(false);
  const pendingForceRef = useRef(false);

  const effectiveLocalId = useMemo(
    () =>
      localGatewayId ??
      gateways.find((g) => g.is_local)?.id ??
      localNodeIdFallback ??
      'local',
    [gateways, localGatewayId, localNodeIdFallback],
  );
  const effectiveLocalIdRef = useRef(effectiveLocalId);
  effectiveLocalIdRef.current = effectiveLocalId;

  // Migrate temporary `'local'` cache bucket once real gateway ID resolves.
  useEffect(() => {
    if (effectiveLocalId === 'local') return;
    setByNode((prev) => {
      if (!('local' in prev)) return prev;
      const next = { ...prev };
      if (!(effectiveLocalId in next)) {
        next[effectiveLocalId] = next.local;
      }
      delete next.local;
      return next;
    });
  }, [effectiveLocalId]);

  const onlineTargets = useMemo(() => {
    const out: Array<{ nodeId: string; hostNodeId: string | null; isLocal: boolean }> = [
      { nodeId: effectiveLocalId, hostNodeId: null, isLocal: true },
    ];
    const seen = new Set<string>([effectiveLocalId]);
    for (const gw of gateways) {
      if (!isOnlineWorkbenchGateway(gw) || gw.is_local) continue;
      if (seen.has(gw.id)) continue;
      seen.add(gw.id);
      out.push({ nodeId: gw.id, hostNodeId: gw.id, isLocal: false });
    }
    return out;
  }, [gateways, effectiveLocalId]);

  const onlineTargetsRef = useRef(onlineTargets);
  onlineTargetsRef.current = onlineTargets;

  const targetKey = useMemo(
    () =>
      onlineTargets
        .map((t) => `${t.nodeId}:${t.isLocal ? '1' : '0'}`)
        .sort()
        .join('|'),
    [onlineTargets],
  );

  const refreshBots = useCallback(async (targetHostNodeId: string | null | 'all' = 'all') => {
    if (!enabledRef.current) return;

    // Fast targeted single-node refresh (e.g. after creating/editing/responding to a bot on one host)
    if (targetHostNodeId !== 'all') {
      const localId = effectiveLocalIdRef.current;
      const key = targetHostNodeId === null || targetHostNodeId === localId ? localId : targetHostNodeId;
      const apiNode = key === localId ? null : key;
      try {
        const res = await fetchBots(apiNode);
        setByNode((prev) => ({ ...prev, [key]: res.bots ?? [] }));
        if (apiNode === null) setHasLoadedLocal(true);
      } catch {
        if (apiNode === null) setHasLoadedLocal(true);
      }
      return;
    }

    if (inflightRef.current) {
      pendingForceRef.current = true;
      return;
    }

    const targets = onlineTargetsRef.current;
    if (targets.length === 0) return;

    inflightRef.current = true;
    setSyncing(true);
    try {
      const next: Record<string, BotListItemDto[]> = {};
      const CONCURRENCY = 4;
      let cursor = 0;

      const worker = async () => {
        while (cursor < targets.length) {
          const idx = cursor++;
          const target = targets[idx];
          try {
            const res = await fetchBots(target.hostNodeId);
            next[target.nodeId] = res.bots ?? [];
          } catch {
            // Preserve last-known entries on transient relay timeout.
          } finally {
            if (target.isLocal) setHasLoadedLocal(true);
          }
        }
      };

      await Promise.all(
        Array.from({ length: Math.min(CONCURRENCY, targets.length) }, () => worker()),
      );

      if (Object.keys(next).length > 0) {
        setByNode((prev) => ({ ...prev, ...next }));
      }
    } finally {
      inflightRef.current = false;
      setSyncing(false);
      if (pendingForceRef.current) {
        pendingForceRef.current = false;
        void refreshBots('all');
      }
    }
  }, []);

  useEffect(() => {
    if (!enabled) return;
    void refreshBots('all');
  }, [enabled, targetKey, refreshTick, refreshBots]);

  useEffect(() => {
    if (!enabled) return;
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') {
        void refreshBots('all');
      }
    }, 15_000);
    const onVisible = () => {
      if (document.visibilityState === 'visible') {
        void refreshBots('all');
      }
    };
    document.addEventListener('visibilitychange', onVisible);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisible);
    };
  }, [enabled, refreshBots]);

  const bots = useMemo(() => {
    const out: ClusterBotEntry[] = [];
    for (const target of onlineTargets) {
      const list = byNode[target.nodeId];
      if (!list || list.length === 0) continue;
      for (const item of list) {
        out.push({
          hostNodeId: target.hostNodeId,
          nodeId: target.nodeId,
          isLocal: target.isLocal,
          item,
        });
      }
    }
    return sortClusterBots(out);
  }, [byNode, onlineTargets]);

  const markBotReadOptimistic = useCallback((botId: string, hostNodeId: string | null) => {
    const localId = effectiveLocalIdRef.current;
    const key = hostNodeId === null || hostNodeId === localId ? localId : hostNodeId;
    setByNode((prev) => {
      const list = prev[key];
      if (!list) return prev;
      let changed = false;
      const nextList = list.map((b) => {
        if (b.bot.id === botId && (b.unread_count ?? 0) > 0) {
          changed = true;
          return { ...b, unread_count: 0 };
        }
        return b;
      });
      return changed ? { ...prev, [key]: nextList } : prev;
    });
  }, []);

  return {
    bots,
    loading: !hasLoadedLocal && bots.length === 0,
    syncing,
    refreshBots,
    markBotReadOptimistic,
  };
}
