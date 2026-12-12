import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ApiError, buildHiveStreamUrl, fetchHiveInvite, fetchHiveMesh } from '../api';
import type { GlobalMeshNode, GlobalMeshView, HiveInviteResponse } from '../types';

export interface EdgePulse {
  id: string;
  from: string;
  to: string;
  kind: string;
  createdAt: number;
}

export type HiveSseStatus = 'connecting' | 'live' | 'reconnecting' | 'offline';

export function useHiveMesh(enabled = true) {
  const [mesh, setMesh] = useState<GlobalMeshView | null>(null);
  const [entry, setEntry] = useState<string>('');
  const [sseStatus, setSseStatus] = useState<HiveSseStatus>('connecting');
  const [invite, setInvite] = useState<HiveInviteResponse | null>(null);
  const [pulses, setPulses] = useState<EdgePulse[]>([]);
  const [refreshing, setRefreshing] = useState(false);

  const seenEventKeysRef = useRef<Set<string>>(new Set());
  const pulseCounterRef = useRef(1);
  const lastCrawledAtRef = useRef<number>(0);

  const triggerPulse = useCallback((from: string, to: string, kind = 'forward') => {
    const id = `p-${pulseCounterRef.current++}`;
    const pulse: EdgePulse = { id, from, to, kind, createdAt: Date.now() };
    setPulses((prev) => [...prev.slice(-18), pulse]);
    window.setTimeout(() => {
      setPulses((prev) => prev.filter((p) => p.id !== id));
    }, 1500);
  }, []);

  const ingestMesh = useCallback(
    (next: GlobalMeshView, fromStream = false) => {
      // Guard against stale REST fetches overwriting a newer SSE mesh snapshot, while allowing
      // live SSE updates to recover cleanly after a host clock step backwards (> 60s).
      const ts = typeof next.crawled_at_ms === 'number' ? next.crawled_at_ms : 0;
      const clockRolledBack = fromStream && ts > 0 && lastCrawledAtRef.current - ts > 60_000;
      if (!clockRolledBack && ts > 0 && ts < lastCrawledAtRef.current) {
        return;
      }
      if (ts > 0) {
        lastCrawledAtRef.current = ts;
      }
      const seen = seenEventKeysRef.current;
      const isInitial = seen.size === 0;
      const newPulses: Array<{ from: string; to: string; kind: string }> = [];

      for (const ev of next.events) {
        const key = `${ev.node_id}:${ev.seq}:${ev.ts_ms}:${ev.kind}`;
        if (!seen.has(key)) {
          seen.add(key);
          if (!isInitial && ev.node_id && ev.peer_id) {
            newPulses.push({ from: ev.node_id, to: ev.peer_id, kind: ev.kind });
          }
        }
      }
      // Keep bounded seen-set
      if (seen.size > 400) {
        const arr = Array.from(seen).slice(-200);
        seenEventKeysRef.current = new Set(arr);
      }

      setMesh(next);
      for (const p of newPulses.slice(0, 6)) {
        triggerPulse(p.from, p.to, p.kind);
      }
    },
    [triggerPulse],
  );

  const refresh = useCallback(
    async (entryOverride?: string) => {
      setRefreshing(true);
      try {
        const view = await fetchHiveMesh(entryOverride ?? entry);
        ingestMesh(view);
      } catch {
        // Ignore transient mesh crawl error
      } finally {
        setRefreshing(false);
      }
    },
    [entry, ingestMesh],
  );

  const loadInvite = useCallback(async () => {
    try {
      const res = await fetchHiveInvite();
      setInvite(res);
      return res;
    } catch {
      return null;
    }
  }, []);

  // Persistent SSE stream to /api/hive/stream
  useEffect(() => {
    if (!enabled) return;
    lastCrawledAtRef.current = 0;
    let closed = false;
    let disabledByHost = false;
    let es: EventSource | null = null;
    let retryTimer: number | null = null;
    let attempt = 0;

    // Immediate initial REST fetch for fast first paint (also detects standalone non-Hive mode).
    void fetchHiveMesh(entry)
      .then((view) => {
        if (!closed) ingestMesh(view);
      })
      .catch((err: unknown) => {
        if (err instanceof ApiError && err.status === 400) {
          disabledByHost = true;
          if (!closed) {
            setSseStatus('offline');
            if (retryTimer !== null) {
              window.clearTimeout(retryTimer);
              retryTimer = null;
            }
            es?.close();
            es = null;
          }
        }
      });

    const connect = () => {
      if (closed || disabledByHost) return;
      setSseStatus(attempt === 0 ? 'connecting' : 'reconnecting');
      const url = buildHiveStreamUrl(entry);
      es = new EventSource(url);

      es.onopen = () => {
        attempt = 0;
        lastCrawledAtRef.current = 0;
        setSseStatus('live');
      };

      es.onmessage = (ev) => {
        try {
          const parsed = JSON.parse(ev.data as string) as GlobalMeshView;
          ingestMesh(parsed, true);
          setSseStatus('live');
        } catch {
          // Ignore malformed event
        }
      };

      es.onerror = () => {
        if (es) {
          es.close();
          es = null;
        }
        if (closed) return;
        attempt += 1;
        setSseStatus(attempt > 3 ? 'offline' : 'reconnecting');
        const delay = Math.min(10000, 1200 * Math.pow(1.5, Math.min(attempt, 6)));
        retryTimer = window.setTimeout(connect, delay);
      };
    };

    connect();
    return () => {
      closed = true;
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      es?.close();
    };
  }, [enabled, entry, ingestMesh]);

  const gateways: GlobalMeshNode[] = useMemo(() => {
    if (!mesh) return [];
    return mesh.nodes
      .filter((n) => n.kind === 'gateway')
      .slice()
      .sort((a, b) => {
        if (Boolean(a.is_local) !== Boolean(b.is_local)) return a.is_local ? -1 : 1;
        if (a.online !== b.online) return a.online ? -1 : 1;
        return a.id.localeCompare(b.id);
      });
  }, [mesh]);

  const spawnerHosts = useMemo(() => {
    if (!mesh) return [];
    const seen = new Set<string>();
    const out: Array<{ host: string; cap: string; online: boolean }> = [];
    for (const n of mesh.nodes) {
      for (const c of n.capabilities) {
        if (c.startsWith('spawn.') && c !== 'spawn.agent') {
          const host = c.slice('spawn.'.length);
          if (!seen.has(host)) {
            seen.add(host);
            out.push({ host, cap: c, online: n.online });
          }
        }
      }
    }
    return out;
  }, [mesh]);

  return {
    mesh,
    gateways,
    spawnerHosts,
    entry,
    setEntry,
    sseStatus,
    invite,
    loadInvite,
    pulses,
    triggerPulse,
    refresh,
    refreshing,
  };
}
