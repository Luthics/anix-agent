import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { fetchBots } from '../api';
import { canonicalBotOrderKey } from '../lib/botOrder';
import {
  resolveClusterBotsPollIntervalMs,
  shouldRefreshBotsOnVisibility,
} from '../lib/clusterPollingPolicy';
import { isOnlineWorkbenchGateway } from '../lib/lightNode';
import type { BotListItemDto, GlobalMeshNode } from '../types';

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

function createdAtOrderKey(createdAt?: string | null): number {
  if (!createdAt || !createdAt.trim()) return Number.MAX_SAFE_INTEGER;
  const ms = Date.parse(createdAt);
  return Number.isFinite(ms) ? ms : Number.MAX_SAFE_INTEGER;
}

/**
 * Deterministic, strictly static cluster-wide ordering (never jumps on runtime state,
 * unread messages, or pending requests):
 * 1. Explicit user-defined custom order (`<canonicalHostNodeId>:<botId>`) first
 * 2. Unlisted/newly created bots appended in deterministic static order:
 *    local host first -> alphabetical nodeId -> creation timestamp ascending -> name -> id
 */
export function sortClusterBots(
  entries: readonly ClusterBotEntry[],
  customOrder?: readonly string[] | null,
): ClusterBotEntry[] {
  const rank = new Map<string, number>();
  if (customOrder && customOrder.length > 0) {
    for (let i = 0; i < customOrder.length; i += 1) {
      const k = customOrder[i];
      if (k && !rank.has(k)) {
        rank.set(k, i);
      }
    }
  }
  return [...entries].sort((a, b) => {
    if (rank.size > 0) {
      const aRank = rank.get(canonicalBotOrderKey(a));
      const bRank = rank.get(canonicalBotOrderKey(b));
      if (aRank !== undefined && bRank !== undefined) {
        return aRank - bRank;
      }
      if (aRank !== undefined) return -1;
      if (bRank !== undefined) return 1;
    }
    if (a.isLocal !== b.isLocal) return a.isLocal ? -1 : 1;
    const nodeDiff = a.nodeId.localeCompare(b.nodeId);
    if (nodeDiff !== 0) return nodeDiff;
    const createdDiff =
      createdAtOrderKey(a.item.bot.created_at) - createdAtOrderKey(b.item.bot.created_at);
    if (createdDiff !== 0) return createdDiff;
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
  /** Optional user-defined canonical `<nodeId>:<botId>` order synced via PeerStore. */
  customOrder?: readonly string[] | null;
  /** True when `/api/cluster/events` SSE is live (disables 15s polling in favor of 3m safety sync). */
  streamLive?: boolean;
}

export interface UseClusterBotsResult {
  bots: ClusterBotEntry[];
  loading: boolean;
  syncing: boolean;
  refreshBots: (targetHostNodeId?: string | null | 'all') => Promise<void>;
  markBotReadOptimistic: (botId: string, hostNodeId: string | null) => void;
  adjustBotPendingRequestsOptimistic: (
    botId: string,
    hostNodeId: string | null,
    delta: number,
  ) => void;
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
  customOrder = null,
  streamLive = false,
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
  const lastFullFetchAtRef = useRef(0);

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
    lastFullFetchAtRef.current = Date.now();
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
    const intervalMs = resolveClusterBotsPollIntervalMs(streamLive);
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') {
        void refreshBots('all');
      }
    }, intervalMs);
    const onVisible = () => {
      if (
        document.visibilityState === 'visible' &&
        shouldRefreshBotsOnVisibility(lastFullFetchAtRef.current, Date.now(), streamLive)
      ) {
        void refreshBots('all');
      }
    };
    document.addEventListener('visibilitychange', onVisible);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisible);
    };
  }, [enabled, streamLive, refreshBots]);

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
    return sortClusterBots(out, customOrder);
  }, [byNode, onlineTargets, customOrder]);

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

  const adjustBotPendingRequestsOptimistic = useCallback(
    (botId: string, hostNodeId: string | null, delta: number) => {
      if (delta === 0) return;
      const localId = effectiveLocalIdRef.current;
      const key = hostNodeId === null || hostNodeId === localId ? localId : hostNodeId;
      setByNode((prev) => {
        const list = prev[key];
        if (!list) return prev;
        let changed = false;
        const nextList = list.map((b) => {
          if (b.bot.id !== botId) return b;
          const cur = b.pending_requests ?? 0;
          const next = Math.max(0, cur + delta);
          if (next === cur) return b;
          changed = true;
          return { ...b, pending_requests: next };
        });
        return changed ? { ...prev, [key]: nextList } : prev;
      });
    },
    [],
  );

  return {
    bots,
    loading: !hasLoadedLocal && bots.length === 0,
    syncing,
    refreshBots,
    markBotReadOptimistic,
    adjustBotPendingRequestsOptimistic,
  };
}
