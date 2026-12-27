import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowLeft,
  ArrowUpRight,
  Check,
  ChevronRight,
  Copy,
  RefreshCw,
} from 'lucide-react';
import { fetchNodeAttentionReport, fetchNodeUsageStats } from '../api';
import { AttentionPanel } from './AttentionPanel';
import { BACKEND_DISPLAY_LABELS } from '../lib/acpProfiles';
import { deduplicateAttentionSpans, fmtDurationSecs } from '../lib/attentionMath';
import { copyTextToClipboard } from '../lib/clipboard';
import { cleanSessionTitle, fmtRelativeTime } from '../lib/format';
import { useI18n } from '../lib/i18n';
import { isOnlineWorkbenchGateway } from '../lib/lightNode';
import type {
  AttentionReportDto,
  DailyUsagePointDto,
  GlobalMeshNode,
  InstalledPluginDto,
  ModelUsageBucketDto,
  NamedUsageBucketDto,
  NodeUsageStatsDto,
  SessionUsageRankDto,
  UsageBucketDto,
} from '../types';

interface UsageDashboardProps {
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  gateways: GlobalMeshNode[];
  localGatewayId: string;
  selectedNodeId: string | null; // null => All Hive
  onSelectNodeId: (nodeId: string | null) => void;
  onOpenSession: (hostNodeId: string | null, sessionId: string) => void;
  onOpenBot?: (botId: string, hostNodeId?: string | null) => void;
  onOpenPlugin?: (pluginId: string, menuId?: string | null, subpath?: string | null) => void;
  installedPlugins?: InstalledPluginDto[];
  trackAttention: boolean;
  onToggleTrackAttention: (enabled: boolean) => void;
  onToast?: (msg: string, tone?: 'info' | 'success' | 'error') => void;
}

type UsageSectionKey = 'tokens' | 'attention';
type RangeKey = '1d' | '7d' | '30d' | '90d' | 'all';
type CurrencyKey = 'USD' | 'CNY';
type GroupByKey = 'backend' | 'model' | 'node';
type ChartMetricKey = 'tokens' | 'spend';

interface NodeFetchState {
  nodeId: string;
  isLocal: boolean;
  online: boolean;
  os?: string;
  arch?: string;
  loading: boolean;
  stats: NodeUsageStatsDto | null;
  error: string | null;
}

interface MergedSessionRank extends SessionUsageRankDto {
  nodeId: string;
  isLocal: boolean;
}

interface MergedDailyPoint extends DailyUsagePointDto {
  by_node: Record<string, number>;
}

// Harmonious, restrained palette inspired by Vercel / Linear / Stripe
const BACKEND_COLORS: Record<string, string> = {
  agy: '#4f7df3',
  codex: '#10b981',
  claude: '#e89038',
  dsh: '#8b6cf6',
  anix: '#14b8a6',
  gemini: '#e05a8f',
  other: '#94a3b8',
};

const SERIES_PALETTE = [
  '#4f7df3',
  '#10b981',
  '#8b6cf6',
  '#e89038',
  '#14b8a6',
  '#e05a8f',
  '#64748b',
];

const BACKEND_LABELS: Record<string, string> = BACKEND_DISPLAY_LABELS;

function emptyBucket(): UsageBucketDto {
  return {
    input_tokens: 0,
    output_tokens: 0,
    cached_tokens: 0,
    cache_write_tokens: 0,
    reasoning_tokens: 0,
    cost_usd: 0,
    turns: 0,
    sessions: 0,
  };
}

function addBucket(dst: UsageBucketDto, src: UsageBucketDto): void {
  dst.input_tokens += src.input_tokens;
  dst.output_tokens += src.output_tokens;
  dst.cached_tokens += src.cached_tokens;
  dst.cache_write_tokens += src.cache_write_tokens;
  dst.reasoning_tokens += src.reasoning_tokens;
  dst.cost_usd += src.cost_usd;
  dst.turns += src.turns;
  dst.sessions += src.sessions;
}

function totalTokens(b: UsageBucketDto): number {
  return b.input_tokens + b.output_tokens;
}

function fmtCompact(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return '0';
  if (n >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(2)}B`;
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n >= 100_000_000 ? 1 : 2)}M`;
  if (n >= 10_000) return `${(n / 1_000).toFixed(1)}K`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(2)}K`;
  return Math.round(n).toLocaleString();
}

function fmtExact(n: number): string {
  return Math.round(n).toLocaleString();
}

function fmtMoney(usd: number, currency: CurrencyKey, usdToCny: number): string {
  const val = currency === 'CNY' ? usd * usdToCny : usd;
  const sym = currency === 'CNY' ? '¥' : '$';
  if (!Number.isFinite(val) || val <= 0) return `${sym}0.00`;
  if (val >= 1000) return `${sym}${val.toLocaleString(undefined, { maximumFractionDigits: 0 })}`;
  if (val >= 10) return `${sym}${val.toFixed(2)}`;
  if (val >= 0.01) return `${sym}${val.toFixed(2)}`;
  return `${sym}${val.toFixed(4)}`;
}

function rangeToDays(range: RangeKey): number | undefined {
  if (range === '1d') return 1;
  if (range === '7d') return 7;
  if (range === '30d') return 30;
  if (range === '90d') return 90;
  return undefined;
}

function colorForBackend(name: string): string {
  return BACKEND_COLORS[name.toLowerCase()] || '#64748b';
}

function colorForSeries(key: string, idx: number, groupBy: GroupByKey): string {
  if (groupBy === 'backend') return colorForBackend(key);
  return SERIES_PALETTE[idx % SERIES_PALETTE.length];
}

export function computeStreaks(dates: Set<string>): { current: number; longest: number } {
  if (dates.size === 0) return { current: 0, longest: 0 };
  const days = Array.from(dates)
    .map((d) => Math.floor(Date.parse(`${d}T00:00:00Z`) / 86_400_000))
    .filter((n) => Number.isFinite(n))
    .sort((a, b) => a - b);
  if (days.length === 0) return { current: 0, longest: 0 };

  let longest = 0;
  let run = 0;
  let prev: number | null = null;
  const set = new Set<number>();
  for (const d of days) {
    set.add(d);
    if (prev !== null && d === prev + 1) {
      run += 1;
    } else if (prev !== d) {
      run = 1;
    }
    if (run > longest) longest = run;
    prev = d;
  }
  const today = Math.floor(Date.now() / 86_400_000);
  let probe = set.has(today) ? today : set.has(today - 1) ? today - 1 : -1;
  let current = 0;
  while (probe >= 0 && set.has(probe)) {
    current += 1;
    probe -= 1;
  }
  return { current, longest };
}

function buildUtcDateList(days: number): string[] {
  const out: string[] = [];
  const todayMs = Math.floor(Date.now() / 86_400_000) * 86_400_000;
  for (let i = days - 1; i >= 0; i--) {
    const dt = new Date(todayMs - i * 86_400_000);
    out.push(dt.toISOString().slice(0, 10));
  }
  return out;
}

export function niceAxisCeiling(rawMax: number): number {
  if (!Number.isFinite(rawMax) || rawMax <= 0) return 0;
  const exp = Math.pow(10, Math.floor(Math.log10(rawMax)));
  const frac = rawMax / exp;
  const nice = frac <= 1 ? 1 : frac <= 1.5 ? 1.5 : frac <= 2 ? 2 : frac <= 3 ? 3 : frac <= 5 ? 5 : frac <= 8 ? 8 : 10;
  return nice * exp;
}

export function UsageDashboard({
  isMobile,
  onOpenMobileMenu,
  gateways,
  localGatewayId,
  selectedNodeId,
  onSelectNodeId,
  onOpenSession,
  onOpenBot,
  onOpenPlugin,
  installedPlugins = [],
  trackAttention,
  onToggleTrackAttention,
  onToast,
}: UsageDashboardProps) {
  const { t } = useI18n();
  const [section, setSection] = useState<UsageSectionKey>('tokens');
  const [range, setRange] = useState<RangeKey>('30d');
  const [includeExternal, setIncludeExternal] = useState<boolean>(true);
  const [currency, setCurrency] = useState<CurrencyKey>('USD');
  const [groupBy, setGroupBy] = useState<GroupByKey>('backend');
  const [chartMetric, setChartMetric] = useState<ChartMetricKey>('tokens');
  const [nodeStates, setNodeStates] = useState<Record<string, NodeFetchState>>({});
  const [attentionStates, setAttentionStates] = useState<
    Record<string, { loading: boolean; report: AttentionReportDto | null; error: boolean }>
  >({});
  const [refreshTick, setRefreshTick] = useState(0);
  const [hoveredBarIdx, setHoveredBarIdx] = useState<number | null>(null);
  const [hoveredHeatDay, setHoveredHeatDay] = useState<{
    date: string;
    tokens: number;
    costUsd: number;
    turns: number;
    x: number;
    y: number;
  } | null>(null);
  const [copiedRestart, setCopiedRestart] = useState(false);
  const fetchSeqRef = useRef(0);
  const attnSeqRef = useRef(0);

  // Deduplicated gateway targets (local host + all online full Hive gateways, excluding IoT light nodes).
  const targetNodes = useMemo(() => {
    const list: Array<{
      nodeId: string;
      isLocal: boolean;
      online: boolean;
      os?: string;
      arch?: string;
    }> = [];
    const seen = new Set<string>();
    const localNode = gateways.find((g) => g.is_local || g.id === localGatewayId);
    const localId = localNode?.id || localGatewayId || 'local';
    seen.add(localId);
    list.push({
      nodeId: localId,
      isLocal: true,
      online: true,
      os: localNode?.os ?? undefined,
      arch: localNode?.arch ?? undefined,
    });
    for (const g of gateways) {
      if (seen.has(g.id)) continue;
      if (!isOnlineWorkbenchGateway(g)) continue;
      seen.add(g.id);
      list.push({
        nodeId: g.id,
        isLocal: false,
        online: g.online,
        os: g.os ?? undefined,
        arch: g.arch ?? undefined,
      });
    }
    return list;
  }, [gateways, localGatewayId]);

  const targetNodesKey = useMemo(
    () => targetNodes.map((n) => `${n.nodeId}:${n.isLocal ? 1 : 0}`).join('|'),
    [targetNodes],
  );

  // Fan-out parallel fetch for the active range.
  useEffect(() => {
    const seq = ++fetchSeqRef.current;
    const days = rangeToDays(range);

    setNodeStates((prev) => {
      const next: Record<string, NodeFetchState> = {};
      for (const n of targetNodes) {
        const existing = prev[n.nodeId];
        next[n.nodeId] = {
          nodeId: n.nodeId,
          isLocal: n.isLocal,
          online: n.online,
          os: n.os,
          arch: n.arch,
          loading: true,
          stats: existing?.stats ?? null,
          error: null,
        };
      }
      return next;
    });

    for (const n of targetNodes) {
      fetchNodeUsageStats(n.isLocal ? null : n.nodeId, {
        rangeDays: days,
        includeExternal,
      })
        .then((stats) => {
          if (fetchSeqRef.current !== seq) return;
          setNodeStates((prev) => ({
            ...prev,
            [n.nodeId]: {
              ...(prev[n.nodeId] || {
                nodeId: n.nodeId,
                isLocal: n.isLocal,
                online: n.online,
                os: n.os,
                arch: n.arch,
              }),
              loading: false,
              stats,
              error: null,
            },
          }));
        })
        .catch((err: unknown) => {
          if (fetchSeqRef.current !== seq) return;
          const msg = err instanceof Error ? err.message : String(err);
          setNodeStates((prev) => ({
            ...prev,
            [n.nodeId]: {
              ...(prev[n.nodeId] || {
                nodeId: n.nodeId,
                isLocal: n.isLocal,
                online: n.online,
                os: n.os,
                arch: n.arch,
              }),
              loading: false,
              stats: null,
              error: msg,
            },
          }));
        });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [targetNodesKey, range, includeExternal, refreshTick]);

  // Fan-out parallel fetch for attention spans so switching Tokens <-> Attention is instant with no UI shift.
  useEffect(() => {
    const seq = ++attnSeqRef.current;
    const days = rangeToDays(range);

    setAttentionStates((prev) => {
      const next: Record<
        string,
        { loading: boolean; report: AttentionReportDto | null; error: boolean }
      > = {};
      for (const n of targetNodes) {
        next[n.nodeId] = {
          loading: true,
          report: prev[n.nodeId]?.report ?? null,
          error: false,
        };
      }
      return next;
    });

    for (const n of targetNodes) {
      fetchNodeAttentionReport(n.isLocal ? null : n.nodeId, { rangeDays: days })
        .then((report) => {
          if (attnSeqRef.current !== seq) return;
          setAttentionStates((prev) => ({
            ...prev,
            [n.nodeId]: { loading: false, report, error: false },
          }));
        })
        .catch(() => {
          if (attnSeqRef.current !== seq) return;
          setAttentionStates((prev) => ({
            ...prev,
            [n.nodeId]: { loading: false, report: null, error: true },
          }));
        });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [targetNodesKey, range, refreshTick]);

  // Clear machine grouping when drilling down into a single machine.
  useEffect(() => {
    if (selectedNodeId && groupBy === 'node') {
      setGroupBy('backend');
    }
  }, [selectedNodeId, groupBy]);

  const handleRefresh = useCallback(() => {
    setRefreshTick((t) => t + 1);
  }, []);

  const nodeList = useMemo(
    () =>
      targetNodes.map(
        (n) =>
          nodeStates[n.nodeId] || {
            nodeId: n.nodeId,
            isLocal: n.isLocal,
            online: n.online,
            os: n.os,
            arch: n.arch,
            loading: true,
            stats: null,
            error: null,
          },
      ),
    [targetNodes, nodeStates],
  );

  const anyLoading =
    section === 'attention'
      ? targetNodes.some((n) => attentionStates[n.nodeId]?.loading)
      : nodeList.some((n) => n.loading);
  const syncedCount =
    section === 'attention'
      ? targetNodes.filter((n) => attentionStates[n.nodeId]?.report != null).length
      : nodeList.filter((n) => n.stats !== null).length;

  const attentionTabDurations = useMemo(() => {
    const allSpans: Array<AttentionReportDto['spans'][number] & { _host: string }> = [];
    for (const n of targetNodes) {
      const report = attentionStates[n.nodeId]?.report;
      if (!report) continue;
      for (const s of report.spans || []) {
        const host = s.node_id && s.node_id.trim() ? s.node_id.trim() : n.nodeId;
        allSpans.push({ ...s, _host: host });
      }
    }
    const allSecs = deduplicateAttentionSpans(allSpans).reduce(
      (acc, s) => acc + Math.max(0, s.end - s.start),
      0,
    );
    const byNode = new Map<string, number>();
    for (const n of targetNodes) {
      const nodeSpans = allSpans.filter((s) => s._host === n.nodeId);
      const secs = deduplicateAttentionSpans(nodeSpans).reduce(
        (acc, s) => acc + Math.max(0, s.end - s.start),
        0,
      );
      byNode.set(n.nodeId, secs);
    }
    return { allSecs, byNode };
  }, [targetNodes, attentionStates]);

  const filteredAttentionReports = useMemo(() => {
    const out: Array<{ nodeId: string; isLocal: boolean; report: AttentionReportDto }> = [];
    for (const n of targetNodes) {
      const report = attentionStates[n.nodeId]?.report;
      if (!report) continue;
      if (!selectedNodeId) {
        out.push({ nodeId: n.nodeId, isLocal: n.isLocal, report });
        continue;
      }
      // Include spans recorded directly on the selected node AND spans recorded on other gateways
      // while viewing sessions hosted on `selectedNodeId`.
      const matchingSpans = (report.spans || []).filter((s) => {
        const spanHost = s.node_id && s.node_id.trim() ? s.node_id.trim() : n.nodeId;
        return spanHost === selectedNodeId;
      });
      if (n.nodeId === selectedNodeId || matchingSpans.length > 0) {
        out.push({
          nodeId: n.nodeId,
          isLocal: n.isLocal,
          report: { ...report, spans: matchingSpans },
        });
      }
    }
    return out;
  }, [targetNodes, attentionStates, selectedNodeId]);

  // Aggregate either all synced Hive nodes or the selected single machine.
  const viewData = useMemo(() => {
    const activeNodes = selectedNodeId
      ? nodeList.filter((n) => n.nodeId === selectedNodeId)
      : nodeList;

    const totals = emptyBucket();
    let usdToCny = 7.25;
    const dailyMap = new Map<string, MergedDailyPoint>();
    const backendMap = new Map<string, UsageBucketDto>();
    const modelMap = new Map<string, ModelUsageBucketDto>();
    const sessions: MergedSessionRank[] = [];
    const perNodeTotals: Array<{
      nodeId: string;
      isLocal: boolean;
      os?: string;
      arch?: string;
      usage: UsageBucketDto;
    }> = [];

    for (const node of activeNodes) {
      const st = node.stats;
      if (!st) continue;
      if (st.usd_to_cny > 0) usdToCny = st.usd_to_cny;
      addBucket(totals, st.totals);
      perNodeTotals.push({
        nodeId: node.nodeId,
        isLocal: node.isLocal,
        os: node.os,
        arch: node.arch,
        usage: st.totals,
      });

      for (const d of st.daily) {
        let cur = dailyMap.get(d.date);
        if (!cur) {
          cur = {
            date: d.date,
            totals: emptyBucket(),
            by_backend: {},
            by_model: {},
            by_node: {},
          };
          dailyMap.set(d.date, cur);
        }
        addBucket(cur.totals, d.totals);
        for (const [k, v] of Object.entries(d.by_backend)) {
          cur.by_backend[k] = (cur.by_backend[k] || 0) + v;
        }
        for (const [k, v] of Object.entries(d.by_model)) {
          cur.by_model[k] = (cur.by_model[k] || 0) + v;
        }
        const dayTok = totalTokens(d.totals);
        if (dayTok > 0) {
          cur.by_node[node.nodeId] = (cur.by_node[node.nodeId] || 0) + dayTok;
        }
      }

      for (const b of st.by_backend) {
        let cur = backendMap.get(b.name);
        if (!cur) {
          cur = emptyBucket();
          backendMap.set(b.name, cur);
        }
        addBucket(cur, b.usage);
      }

      for (const m of st.by_model) {
        const key = `${m.backend}::${m.model}`;
        let cur = modelMap.get(key);
        if (!cur) {
          cur = { model: m.model, backend: m.backend, usage: emptyBucket() };
          modelMap.set(key, cur);
        }
        addBucket(cur.usage, m.usage);
      }

      for (const s of st.top_sessions) {
        sessions.push({ ...s, nodeId: node.nodeId, isLocal: node.isLocal });
      }
    }

    const byBackend: NamedUsageBucketDto[] = Array.from(backendMap.entries())
      .map(([name, usage]) => ({ name, usage }))
      .sort((a, b) => totalTokens(b.usage) - totalTokens(a.usage));

    const byModel: ModelUsageBucketDto[] = Array.from(modelMap.values()).sort(
      (a, b) => totalTokens(b.usage) - totalTokens(a.usage),
    );

    sessions.sort((a, b) => totalTokens(b.usage) - totalTokens(a.usage));
    perNodeTotals.sort((a, b) => totalTokens(b.usage) - totalTokens(a.usage));

    const activeDates = new Set<string>();
    for (const [dt, pt] of dailyMap.entries()) {
      if (totalTokens(pt.totals) > 0) activeDates.add(dt);
    }
    const streaks = computeStreaks(activeDates);

    return {
      totals,
      usdToCny,
      dailyMap,
      byBackend,
      byModel,
      topSessions: sessions.slice(0, 12),
      perNodeTotals,
      activeDays: activeDates.size,
      currentStreak: streaks.current,
      longestStreak: streaks.longest,
    };
  }, [nodeList, selectedNodeId]);

  // 53-week annual calendar map sourced directly from each node's single `/api/usage/stats` payload.
  const annualCalendarData = useMemo(() => {
    const activeNodes = selectedNodeId
      ? nodeList.filter((n) => n.nodeId === selectedNodeId)
      : nodeList;
    const map = new Map<string, { tokens: number; costUsd: number; turns: number }>();

    for (const n of activeNodes) {
      const st = n.stats;
      if (!st) continue;
      if (st.calendar_daily && st.calendar_daily.length > 0) {
        for (const c of st.calendar_daily) {
          const cur = map.get(c.date) || { tokens: 0, costUsd: 0, turns: 0 };
          cur.tokens += c.tokens;
          cur.costUsd += c.cost_usd;
          cur.turns += c.turns;
          map.set(c.date, cur);
        }
      } else {
        for (const d of st.daily) {
          const cur = map.get(d.date) || { tokens: 0, costUsd: 0, turns: 0 };
          cur.tokens += totalTokens(d.totals);
          cur.costUsd += d.totals.cost_usd;
          cur.turns += d.totals.turns;
          map.set(d.date, cur);
        }
      }
    }
    const activeDates = new Set<string>();
    let peakDay: { date: string; tokens: number } | null = null;
    let totalTokens52w = 0;
    let totalTurns52w = 0;
    for (const [dt, pt] of map.entries()) {
      if (pt.tokens > 0) {
        activeDates.add(dt);
        totalTokens52w += pt.tokens;
        totalTurns52w += pt.turns;
        if (!peakDay || pt.tokens > peakDay.tokens) {
          peakDay = { date: dt, tokens: pt.tokens };
        }
      }
    }
    const streaks = computeStreaks(activeDates);
    return {
      dailyMap: map,
      activeDays: activeDates.size,
      currentStreak: streaks.current,
      longestStreak: streaks.longest,
      peakDay,
      avgDailyTokens: activeDates.size > 0 ? totalTokens52w / activeDates.size : 0,
      tokensPerTurn: totalTurns52w > 0 ? totalTokens52w / totalTurns52w : 0,
    };
  }, [selectedNodeId, nodeList]);

  const grandTotal = totalTokens(viewData.totals);
  const cacheHitRate =
    viewData.totals.input_tokens > 0
      ? (viewData.totals.cached_tokens / viewData.totals.input_tokens) * 100
      : 0;
  const uncachedInput = Math.max(
    0,
    viewData.totals.input_tokens -
      viewData.totals.cached_tokens -
      viewData.totals.cache_write_tokens,
  );
  const estCacheSavedUsd =
    viewData.totals.input_tokens > 0 && viewData.totals.cost_usd > 0
      ? (viewData.totals.cached_tokens / Math.max(1, grandTotal)) * viewData.totals.cost_usd * 2.2
      : 0;

  // Daily bar chart series (supports both Token breakdown and Spend mode).
  const trendChart = useMemo(() => {
    const daysCount =
      range === '1d'
        ? 1
        : range === '7d'
          ? 7
          : range === '30d'
            ? 30
            : range === '90d'
              ? 90
              : Math.min(90, Math.max(14, viewData.dailyMap.size));
    const dateList =
      range === 'all' && viewData.dailyMap.size > 0
        ? Array.from(viewData.dailyMap.keys()).sort().slice(-90)
        : buildUtcDateList(daysCount);

    const totalsByKey = new Map<string, number>();
    for (const dt of dateList) {
      const pt = viewData.dailyMap.get(dt);
      if (!pt) continue;
      const src =
        groupBy === 'backend'
          ? pt.by_backend
          : groupBy === 'model'
            ? pt.by_model
            : pt.by_node;
      for (const [k, v] of Object.entries(src)) {
        totalsByKey.set(k, (totalsByKey.get(k) || 0) + v);
      }
    }
    const sortedKeys = Array.from(totalsByKey.entries())
      .sort((a, b) => b[1] - a[1])
      .map(([k]) => k);
    const primaryKeys = sortedKeys.slice(0, 6);
    const hasOther = sortedKeys.length > 6;
    const keys = hasOther ? [...primaryKeys, 'Other'] : primaryKeys;

    let rawMaxTokens = 0;
    let rawMaxSpend = 0;
    let sumTokens = 0;
    const bars = dateList.map((date) => {
      const pt = viewData.dailyMap.get(date);
      const src = pt
        ? groupBy === 'backend'
          ? pt.by_backend
          : groupBy === 'model'
            ? pt.by_model
            : pt.by_node
        : {};
      const segs: Array<{ key: string; value: number; color: string }> = [];
      let otherSum = 0;
      for (const [k, v] of Object.entries(src)) {
        if (v <= 0) continue;
        if (!primaryKeys.includes(k)) otherSum += v;
      }
      primaryKeys.forEach((k, idx) => {
        const v = src[k] || 0;
        if (v > 0) {
          segs.push({ key: k, value: v, color: colorForSeries(k, idx, groupBy) });
        }
      });
      if (otherSum > 0) {
        segs.push({ key: 'Other', value: otherSum, color: '#64748b' });
      }
      const total = segs.reduce((acc, s) => acc + s.value, 0);
      const costUsd = pt?.totals.cost_usd ?? 0;
      sumTokens += total;
      if (total > rawMaxTokens) rawMaxTokens = total;
      if (costUsd > rawMaxSpend) rawMaxSpend = costUsd;
      return {
        date,
        total,
        costUsd,
        turns: pt?.totals.turns ?? 0,
        segs,
      };
    });

    const keyShares = keys.map((k, idx) => {
      const val =
        k === 'Other'
          ? sortedKeys.slice(6).reduce((a, ok) => a + (totalsByKey.get(ok) || 0), 0)
          : totalsByKey.get(k) || 0;
      return {
        key: k,
        value: val,
        pct: sumTokens > 0 ? (val / sumTokens) * 100 : 0,
        color: k === 'Other' ? '#64748b' : colorForSeries(k, idx, groupBy),
      };
    });

    return {
      keys,
      keyShares,
      bars,
      hasData: rawMaxTokens > 0 || rawMaxSpend > 0,
      maxTokens: niceAxisCeiling(rawMaxTokens),
      maxSpend: niceAxisCeiling(rawMaxSpend),
    };
  }, [range, groupBy, viewData.dailyMap]);

  // 53-week GitHub-grade activity calendar sized to fill the left calendar bento naturally.
  const heatmap = useMemo(() => {
    const WEEKS = 53;
    const CELL = 12;
    const STEP = 15;
    const LEFT = 30;
    const TOP = 18;

    const today = new Date();
    const todayUtc = Date.UTC(today.getUTCFullYear(), today.getUTCMonth(), today.getUTCDate());
    const dow = new Date(todayUtc).getUTCDay();
    const totalDays = WEEKS * 7 - (6 - dow);
    const startUtc = todayUtc - (totalDays - 1) * 86_400_000;

    const cells: Array<{
      date: string;
      week: number;
      day: number;
      tokens: number;
      costUsd: number;
      turns: number;
    }> = [];
    const nonZero: number[] = [];
    for (let i = 0; i < totalDays; i++) {
      const ms = startUtc + i * 86_400_000;
      const d = new Date(ms);
      const date = d.toISOString().slice(0, 10);
      const pt = annualCalendarData.dailyMap.get(date);
      const tokens = pt ? pt.tokens : 0;
      if (tokens > 0) nonZero.push(tokens);
      cells.push({
        date,
        week: Math.floor(i / 7),
        day: i % 7,
        tokens,
        costUsd: pt?.costUsd ?? 0,
        turns: pt?.turns ?? 0,
      });
    }
    nonZero.sort((a, b) => a - b);
    const q = (p: number) =>
      nonZero.length > 0 ? nonZero[Math.min(nonZero.length - 1, Math.floor(nonZero.length * p))] : 0;
    const t1 = q(0.25);
    const t2 = q(0.5);
    const t3 = q(0.8);

    const levelOf = (tokens: number): number => {
      if (tokens <= 0) return 0;
      if (tokens <= t1) return 1;
      if (tokens <= t2) return 2;
      if (tokens <= t3) return 3;
      return 4;
    };

    const monthLabels: Array<{ week: number; label: string }> = [];
    let lastMonth = '';
    let lastWeek = -99;
    for (let w = 0; w < WEEKS; w++) {
      const c = cells.find((x) => x.week === w);
      if (!c) continue;
      const m = c.date.slice(0, 7);
      if (m !== lastMonth) {
        lastMonth = m;
        if (w - lastWeek >= 3) {
          const dt = new Date(`${c.date}T00:00:00Z`);
          monthLabels.push({
            week: w,
            label: dt.toLocaleString('en-US', { month: 'short', timeZone: 'UTC' }),
          });
          lastWeek = w;
        }
      }
    }

    return {
      cells,
      levelOf,
      monthLabels,
      weeks: WEEKS,
      cell: CELL,
      step: STEP,
      left: LEFT,
      top: TOP,
      svgWidth: LEFT + WEEKS * STEP + 4,
      svgHeight: TOP + 7 * STEP + 2,
    };
  }, [annualCalendarData.dailyMap]);

  // Horizontal segmented composition breakdown (macOS Storage / GitHub Languages style).
  const composition = useMemo(() => {
    const raw = [
      { key: 'Cache Read', value: viewData.totals.cached_tokens, color: '#10b981' },
      { key: 'Uncached Input', value: uncachedInput, color: '#4f7df3' },
      { key: 'Cache Write', value: viewData.totals.cache_write_tokens, color: '#14b8a6' },
      { key: 'Output', value: viewData.totals.output_tokens, color: '#8b6cf6' },
    ];
    const sum = raw.reduce((a, b) => a + b.value, 0);
    return {
      sum,
      items: raw.map((it) => ({
        ...it,
        pct: sum > 0 ? (it.value / sum) * 100 : 0,
      })),
    };
  }, [viewData.totals, uncachedInput]);

  const hoveredBar =
    hoveredBarIdx !== null && hoveredBarIdx >= 0 && hoveredBarIdx < trendChart.bars.length
      ? trendChart.bars[hoveredBarIdx]
      : null;

  const selectedNodeState = selectedNodeId ? nodeStates[selectedNodeId] ?? null : null;
  const unavailableNodes = useMemo(
    () => nodeList.filter((n) => !n.loading && n.error !== null),
    [nodeList],
  );
  const localUnavailable = useMemo(
    () => unavailableNodes.find((n) => n.isLocal) ?? null,
    [unavailableNodes],
  );

  const handleCopyRestart = useCallback(() => {
    void copyTextToClipboard('anix-agent daemon restart').then((ok) => {
      if (!ok) return;
      setCopiedRestart(true);
      window.setTimeout(() => setCopiedRestart(false), 1800);
    });
  }, []);

  const yMax = chartMetric === 'spend' ? trendChart.maxSpend : trendChart.maxTokens;
  const fmtAxisVal = (v: number) => {
    if (v <= 0) return chartMetric === 'spend' ? (currency === 'CNY' ? '¥0' : '$0') : '0';
    return chartMetric === 'spend'
      ? fmtMoney(v, currency, viewData.usdToCny)
      : fmtCompact(v);
  };

  const avgDailyCostUsd =
    viewData.activeDays > 0 ? viewData.totals.cost_usd / viewData.activeDays : 0;

  return (
    <div className="anix-usage-root">
      <div className="anix-usage-scroll">
        <div className="anix-usage-container">
          {/* Editorial Top Header */}
          <header className="anix-usage-topbar">
            <div className="anix-usage-topbar-left">
              {isMobile && (
                <button
                  type="button"
                  className="anix-icon-btn anix-mobile-back-icon"
                  onClick={onOpenMobileMenu}
                  aria-label={t('mobile.back')}
                >
                  <ArrowLeft size={18} />
                </button>
              )}
              <div>
                <div className="anix-usage-breadcrumb">
                  {selectedNodeId ? (
                    <>
                      <button
                        type="button"
                        className="anix-usage-crumb-link"
                        onClick={() => onSelectNodeId(null)}
                      >
                        Usage
                      </button>
                      <ChevronRight size={13} className="anix-usage-crumb-sep" />
                      <span className="anix-usage-crumb-cur">{selectedNodeId}</span>
                    </>
                  ) : (
                    <h1 className="anix-usage-page-title">Usage</h1>
                  )}
                  <span className="anix-usage-live-meta">
                    <span className={`anix-usage-sync-dot${anyLoading ? ' pulsing' : ''}`} />
                    {anyLoading
                      ? `Syncing ${syncedCount}/${nodeList.length}`
                      : `${syncedCount}/${nodeList.length} nodes`}
                  </span>
                </div>
              </div>
            </div>

            <div className="anix-usage-controls">
              <div className="anix-usage-seg" role="group" aria-label="Analytics section">
                <button
                  type="button"
                  className={`anix-usage-seg-btn${section === 'tokens' ? ' active' : ''}`}
                  onClick={() => setSection('tokens')}
                >
                  {t('usage.tab_tokens')}
                </button>
                <button
                  type="button"
                  className={`anix-usage-seg-btn${section === 'attention' ? ' active' : ''}`}
                  onClick={() => setSection('attention')}
                >
                  {t('usage.tab_attention')}
                </button>
              </div>

              <div className="anix-usage-seg" role="group" aria-label="Time range">
                {(['1d', '7d', '30d', '90d', 'all'] as const).map((rk) => (
                  <button
                    key={rk}
                    type="button"
                    className={`anix-usage-seg-btn${range === rk ? ' active' : ''}`}
                    onClick={() => setRange(rk)}
                  >
                    {rk === 'all' ? t('usage.range_all') : rk.toUpperCase()}
                  </button>
                ))}
              </div>

              <button
                type="button"
                className="anix-usage-refresh-btn"
                onClick={handleRefresh}
                disabled={anyLoading}
                title={
                  section === 'attention'
                    ? t('usage.refresh_attention_tip')
                    : t('usage.refresh_tokens_tip')
                }
              >
                <RefreshCw size={13} className={anyLoading ? 'anix-spin' : undefined} />
              </button>
            </div>
          </header>

          {/* Underline Machine Scope Tabs (Vercel / GitHub style) */}
          <nav className="anix-usage-tabs" role="tablist" aria-label="Hive Machine Scope">
            <button
              type="button"
              role="tab"
              aria-selected={selectedNodeId === null}
              className={`anix-usage-tab${selectedNodeId === null ? ' active' : ''}`}
              onClick={() => onSelectNodeId(null)}
            >
              <span>{t('usage.all_hive')}</span>
              <span className="anix-usage-tab-num">
                {section === 'attention'
                  ? fmtDurationSecs(attentionTabDurations.allSecs)
                  : fmtCompact(
                      nodeList.reduce(
                        (acc, n) => acc + (n.stats ? totalTokens(n.stats.totals) : 0),
                        0,
                      ),
                    )}
              </span>
            </button>
            {nodeList.map((n) => {
              const active = selectedNodeId === n.nodeId;
              const attnSt = attentionStates[n.nodeId];
              const isAttn = section === 'attention';
              const nodeLoading = isAttn ? Boolean(attnSt?.loading) : n.loading;
              const nodeTok = n.stats ? totalTokens(n.stats.totals) : null;
              const nodeAttnSecs = attentionTabDurations.byNode.get(n.nodeId) ?? null;
              const unavailable = isAttn
                ? !nodeLoading && Boolean(attnSt?.error) && (nodeAttnSecs ?? 0) === 0
                : !n.loading && n.error !== null;
              return (
                <button
                  key={n.nodeId}
                  type="button"
                  role="tab"
                  aria-selected={active}
                  className={`anix-usage-tab${active ? ' active' : ''}${unavailable ? ' is-muted' : ''}`}
                  onClick={() => onSelectNodeId(n.nodeId)}
                  title={
                    unavailable
                      ? isAttn
                        ? `${n.nodeId}: attention telemetry unavailable`
                        : `${n.nodeId}: ${n.error}`
                      : `${n.nodeId}${n.os ? ` (${n.os}/${n.arch || ''})` : ''}`
                  }
                >
                  <span
                    className={`anix-usage-tab-dot${
                      nodeLoading ? ' loading' : unavailable ? ' warn' : ' ok'
                    }`}
                  />
                  <span>{n.nodeId}</span>
                  {isAttn ? (
                    unavailable ? (
                      <span className="anix-usage-tab-num">—</span>
                    ) : !nodeLoading || attnSt?.report != null || (nodeAttnSecs ?? 0) > 0 ? (
                      <span className="anix-usage-tab-num">
                        {fmtDurationSecs(nodeAttnSecs ?? 0)}
                      </span>
                    ) : null
                  ) : nodeTok !== null ? (
                    <span className="anix-usage-tab-num">{fmtCompact(nodeTok)}</span>
                  ) : unavailable ? (
                    <span className="anix-usage-tab-num">—</span>
                  ) : null}
                </button>
              );
            })}
          </nav>

          {/* Compact inline banner when local or remote daemons are on older builds */}
          {section === 'tokens' &&
          selectedNodeState &&
          !selectedNodeState.loading &&
          selectedNodeState.error ? (
            <div className="anix-usage-banner">
              <span className="anix-usage-banner-text">
                <strong>{selectedNodeState.nodeId}</strong> hasn&apos;t exposed{' '}
                <code>/api/usage/stats</code> yet.{' '}
                {selectedNodeState.isLocal
                  ? 'Restart the local daemon to include this machine.'
                  : 'Upgrade anix-agent on this node to enable telemetry.'}
              </span>
              {selectedNodeState.isLocal && (
                <button
                  type="button"
                  className="anix-usage-copy-cmd"
                  onClick={handleCopyRestart}
                >
                  <code>anix-agent daemon restart</code>
                  {copiedRestart ? <Check size={12} /> : <Copy size={12} />}
                </button>
              )}
            </div>
          ) : section === 'tokens' && !selectedNodeId && unavailableNodes.length > 0 ? (
            <div className="anix-usage-banner">
              <span className="anix-usage-banner-text">
                {localUnavailable && (
                  <>
                    Local node <strong>{localUnavailable.nodeId}</strong> needs a daemon restart to
                    report local token history.{' '}
                  </>
                )}
                {unavailableNodes.filter((n) => !n.isLocal).length > 0 && (
                  <>
                    Pending upgrade:{' '}
                    {unavailableNodes
                      .filter((n) => !n.isLocal)
                      .map((n) => n.nodeId)
                      .join(', ')}
                    .
                  </>
                )}
              </span>
              {localUnavailable && (
                <button
                  type="button"
                  className="anix-usage-copy-cmd"
                  onClick={handleCopyRestart}
                >
                  <code>anix-agent daemon restart</code>
                  {copiedRestart ? <Check size={12} /> : <Copy size={12} />}
                </button>
              )}
            </div>
          ) : null}

          {section === 'attention' ? (
            <AttentionPanel
              reports={filteredAttentionReports}
              selectedNodeId={selectedNodeId}
              loading={anyLoading}
              trackAttention={trackAttention}
              onToggleTrackAttention={onToggleTrackAttention}
              onOpenSession={onOpenSession}
              onOpenBot={onOpenBot}
              onOpenPlugin={onOpenPlugin}
              installedPlugins={installedPlugins}
              onRefresh={handleRefresh}
              onToast={onToast}
            />
          ) : (
            <>
              {/* Matching section toolbar so switching Tokens <-> Attention keeps zero layout shift */}
              <div className="anix-attn-toolbar">
                <div className="anix-attn-toolbar-left">
                  <div className="anix-usage-seg" role="group" aria-label="Source scope">
                    <button
                      type="button"
                      className={`anix-usage-seg-btn${includeExternal ? ' active' : ''}`}
                      onClick={() => setIncludeExternal(true)}
                      title="Include standalone Codex, Claude Code, Antigravity & DeepSeek Harness histories (deduplicated)"
                    >
                      All Agents
                    </button>
                    <button
                      type="button"
                      className={`anix-usage-seg-btn${!includeExternal ? ' active' : ''}`}
                      onClick={() => setIncludeExternal(false)}
                      title="Only sessions managed directly by Anix"
                    >
                      Anix
                    </button>
                  </div>
                  <span className="anix-attn-toolbar-hint">
                    {includeExternal
                      ? 'Deduplicated across Anix + standalone Codex, Claude Code, Antigravity & DSH'
                      : 'Only sessions managed directly by Anix'}
                  </span>
                </div>
                <div className="anix-attn-toolbar-right">
                  <div className="anix-usage-seg" role="group" aria-label="Currency">
                    {(['USD', 'CNY'] as const).map((c) => (
                      <button
                        key={c}
                        type="button"
                        className={`anix-usage-seg-btn${currency === c ? ' active' : ''}`}
                        onClick={() => setCurrency(c)}
                      >
                        {c === 'USD' ? '$' : '¥'}
                      </button>
                    ))}
                  </div>
                </div>
              </div>

              {/* ROW 1: Asymmetric 2-Col Bento — Hero (Metrics + Burn Chart) | Right Rail (Composition + Machines) */}
              <div className="anix-usage-bento-top">
            <section className="anix-usage-surface anix-usage-hero">
              <div className="anix-usage-metric-strip">
                <button
                  type="button"
                  className={`anix-usage-metric-cell is-clickable${chartMetric === 'tokens' ? ' active' : ''}`}
                  onClick={() => setChartMetric('tokens')}
                >
                  <span className="anix-usage-metric-lbl">{t('usage.total_tokens')}</span>
                  <span className="anix-usage-metric-val">{fmtCompact(grandTotal)}</span>
                  <span className="anix-usage-metric-sub">
                    {fmtCompact(viewData.totals.input_tokens)} in ·{' '}
                    {fmtCompact(viewData.totals.output_tokens)} out
                  </span>
                </button>

                <button
                  type="button"
                  className={`anix-usage-metric-cell is-clickable${chartMetric === 'spend' ? ' active' : ''}`}
                  onClick={() => setChartMetric('spend')}
                >
                  <span className="anix-usage-metric-lbl">{t('usage.estimated_spend')}</span>
                  <span className="anix-usage-metric-val">
                    {fmtMoney(viewData.totals.cost_usd, currency, viewData.usdToCny)}
                  </span>
                  <span className="anix-usage-metric-sub">
                    {viewData.activeDays > 0
                      ? `${fmtMoney(avgDailyCostUsd, currency, viewData.usdToCny)} / day`
                      : 'No spend'}
                  </span>
                </button>

                <div className="anix-usage-metric-cell">
                  <span className="anix-usage-metric-lbl">{t('usage.cache_efficiency')}</span>
                  <span className="anix-usage-metric-val">{cacheHitRate.toFixed(1)}%</span>
                  <span className="anix-usage-metric-sub">
                    {estCacheSavedUsd > 0.01
                      ? `~${fmtMoney(estCacheSavedUsd, currency, viewData.usdToCny)} saved`
                      : `${fmtCompact(viewData.totals.cached_tokens)} cached`}
                  </span>
                </div>

                <div className="anix-usage-metric-cell">
                  <span className="anix-usage-metric-lbl">Sessions</span>
                  <span className="anix-usage-metric-val">
                    {viewData.totals.sessions.toLocaleString()}
                  </span>
                  <span className="anix-usage-metric-sub">
                    {viewData.totals.turns.toLocaleString()} turns
                  </span>
                </div>
              </div>

              <div className="anix-usage-chart-panel">
                <div className="anix-usage-panel-head">
                  <div className="anix-usage-panel-title-wrap">
                    <span className="anix-usage-panel-title">
                      {chartMetric === 'spend' ? 'Daily Spend' : 'Daily Token Volume'}
                    </span>
                    {hoveredBar && (
                      <span className="anix-usage-panel-hover-inline">
                        {hoveredBar.date} · {fmtExact(hoveredBar.total)} tok ·{' '}
                        {fmtMoney(hoveredBar.costUsd, currency, viewData.usdToCny)}
                      </span>
                    )}
                  </div>
                  {chartMetric === 'tokens' && (
                    <div className="anix-usage-seg is-subtle">
                      <button
                        type="button"
                        className={`anix-usage-seg-btn${groupBy === 'backend' ? ' active' : ''}`}
                        onClick={() => setGroupBy('backend')}
                      >
                        Backend
                      </button>
                      <button
                        type="button"
                        className={`anix-usage-seg-btn${groupBy === 'model' ? ' active' : ''}`}
                        onClick={() => setGroupBy('model')}
                      >
                        Model
                      </button>
                      {!selectedNodeId && (
                        <button
                          type="button"
                          className={`anix-usage-seg-btn${groupBy === 'node' ? ' active' : ''}`}
                          onClick={() => setGroupBy('node')}
                        >
                          Machine
                        </button>
                      )}
                    </div>
                  )}
                </div>

                <div className="anix-usage-barchart">
                  <div className="anix-usage-yaxis" aria-hidden="true">
                    {trendChart.hasData
                      ? [1, 0.75, 0.5, 0.25, 0].map((frac) => (
                          <span key={frac}>{fmtAxisVal(yMax * frac)}</span>
                        ))
                      : ['', '', '', '', '0'].map((lbl, i) => <span key={i}>{lbl}</span>)}
                  </div>

                  <div className="anix-usage-plot" onMouseLeave={() => setHoveredBarIdx(null)}>
                    <div className="anix-usage-gridlines" aria-hidden="true">
                      {[0, 1, 2, 3, 4].map((i) => (
                        <div key={i} className="anix-usage-gridline" />
                      ))}
                    </div>

                    {!trendChart.hasData && !anyLoading && (
                      <div className="anix-usage-plot-empty">
                        No token activity recorded in this window
                      </div>
                    )}

                    {hoveredBar && hoveredBarIdx !== null && trendChart.hasData && (
                      <div
                        className="anix-usage-tooltip"
                        style={{
                          left: `${Math.min(
                            82,
                            Math.max(
                              18,
                              ((hoveredBarIdx + 0.5) / Math.max(1, trendChart.bars.length)) * 100,
                            ),
                          )}%`,
                        }}
                      >
                        <div className="anix-usage-tooltip-head">
                          <span>{hoveredBar.date}</span>
                          <span>{hoveredBar.turns} turns</span>
                        </div>
                        <div className="anix-usage-tooltip-primary">
                          <strong>
                            {chartMetric === 'spend'
                              ? fmtMoney(hoveredBar.costUsd, currency, viewData.usdToCny)
                              : fmtCompact(hoveredBar.total)}
                          </strong>
                          <span>
                            {chartMetric === 'spend'
                              ? `${fmtCompact(hoveredBar.total)} tok`
                              : fmtMoney(hoveredBar.costUsd, currency, viewData.usdToCny)}
                          </span>
                        </div>
                        {chartMetric === 'tokens' && hoveredBar.segs.length > 0 && (
                          <div className="anix-usage-tooltip-list">
                            {hoveredBar.segs.slice(0, 4).map((seg) => (
                              <div key={seg.key} className="anix-usage-tooltip-row">
                                <span className="anix-usage-tooltip-key">
                                  <span
                                    className="anix-usage-dot"
                                    style={{ background: seg.color }}
                                  />
                                  <span>
                                    {groupBy === 'backend'
                                      ? BACKEND_LABELS[seg.key] || seg.key
                                      : seg.key}
                                  </span>
                                </span>
                                <span>{fmtCompact(seg.value)}</span>
                              </div>
                            ))}
                          </div>
                        )}
                      </div>
                    )}

                    <div className="anix-usage-bars" role="img" aria-label="Daily usage chart">
                      {trendChart.bars.map((bar, idx) => {
                        const isHovered = hoveredBarIdx === idx;
                        const dimmed = hoveredBarIdx !== null && !isHovered;
                        const rawVal = chartMetric === 'spend' ? bar.costUsd : bar.total;
                        const totalPct =
                          yMax > 0 && rawVal > 0 ? Math.max(1.5, (rawVal / yMax) * 100) : 0;
                        return (
                          <div
                            key={bar.date}
                            className={`anix-usage-bar-col${isHovered ? ' is-hovered' : ''}${dimmed ? ' is-dimmed' : ''}`}
                            onMouseEnter={() => setHoveredBarIdx(idx)}
                          >
                            {totalPct > 0 &&
                              (chartMetric === 'spend' ? (
                                <div
                                  className="anix-usage-bar-stack is-spend"
                                  style={{ height: `${totalPct}%` }}
                                />
                              ) : (
                                <div
                                  className="anix-usage-bar-stack"
                                  style={{ height: `${totalPct}%` }}
                                >
                                  {[...bar.segs].reverse().map((seg) => {
                                    const segPct =
                                      bar.total > 0 ? (seg.value / bar.total) * 100 : 0;
                                    return (
                                      <div
                                        key={seg.key}
                                        className="anix-usage-bar-seg"
                                        style={{
                                          height: `${segPct}%`,
                                          background: seg.color,
                                        }}
                                      />
                                    );
                                  })}
                                </div>
                              ))}
                          </div>
                        );
                      })}
                    </div>

                    <div className="anix-usage-xaxis">
                      {trendChart.bars.map((bar, idx) => {
                        const count = trendChart.bars.length;
                        const step = Math.max(1, Math.ceil(count / 6));
                        const show = idx === 0 || idx === count - 1 || idx % step === 0;
                        return (
                          <span key={bar.date} className="anix-usage-xlabel">
                            {show ? bar.date.slice(5) : ''}
                          </span>
                        );
                      })}
                    </div>
                  </div>
                </div>

                {chartMetric === 'tokens' && trendChart.keyShares.length > 0 && (
                  <div className="anix-usage-legend">
                    {trendChart.keyShares.map((item) => (
                      <span key={item.key} className="anix-usage-legend-item">
                        <span className="anix-usage-dot" style={{ background: item.color }} />
                        <span className="anix-usage-legend-name">
                          {groupBy === 'backend' ? BACKEND_LABELS[item.key] || item.key : item.key}
                        </span>
                        <span className="anix-usage-legend-pct">{item.pct.toFixed(0)}%</span>
                      </span>
                    ))}
                  </div>
                )}
              </div>
            </section>

            {/* Right Rail: Token Composition + Machines / Engines */}
            <div className="anix-usage-side-rail">
              <section className="anix-usage-surface anix-usage-comp-card">
                <div className="anix-usage-panel-head">
                  <span className="anix-usage-panel-title">Composition</span>
                  <span className="anix-usage-meta-mono">
                    {viewData.totals.reasoning_tokens > 0
                      ? `${fmtCompact(viewData.totals.reasoning_tokens)} think`
                      : fmtCompact(grandTotal)}
                  </span>
                </div>

                <div className="anix-usage-comp-bar" aria-label="Token composition distribution">
                  {composition.sum > 0 ? (
                    composition.items
                      .filter((it) => it.value > 0)
                      .map((it) => (
                        <div
                          key={it.key}
                          className="anix-usage-comp-seg"
                          style={{
                            width: `${Math.max(1.5, it.pct)}%`,
                            background: it.color,
                          }}
                          title={`${it.key}: ${fmtExact(it.value)} (${it.pct.toFixed(1)}%)`}
                        />
                      ))
                  ) : (
                    <div className="anix-usage-comp-empty-bar" />
                  )}
                </div>

                <div className="anix-usage-comp-grid-2x2">
                  {composition.items.map((it) => (
                    <div key={it.key} className="anix-usage-comp-stat">
                      <span className="anix-usage-comp-stat-lbl">
                        <span className="anix-usage-dot" style={{ background: it.color }} />
                        <span>{it.key}</span>
                      </span>
                      <span className="anix-usage-comp-stat-val">
                        <strong>{fmtCompact(it.value)}</strong>
                        <span>{it.pct.toFixed(0)}%</span>
                      </span>
                    </div>
                  ))}
                </div>
              </section>

              <section className="anix-usage-surface anix-usage-table-card anix-usage-rail-grow">
                <div className="anix-usage-panel-head">
                  <span className="anix-usage-panel-title">
                    {selectedNodeId ? 'Engines' : 'Machines'}
                  </span>
                  <span className="anix-usage-meta-mono">
                    {selectedNodeId
                      ? `${viewData.byBackend.length} active`
                      : `${viewData.perNodeTotals.length} synced`}
                  </span>
                </div>

                <div className="anix-usage-bar-rows">
                  {selectedNodeId
                    ? viewData.byBackend.map((b) => {
                        const tok = totalTokens(b.usage);
                        const pct = grandTotal > 0 ? (tok / grandTotal) * 100 : 0;
                        const hit =
                          b.usage.input_tokens > 0
                            ? (b.usage.cached_tokens / b.usage.input_tokens) * 100
                            : 0;
                        return (
                          <div key={b.name} className="anix-usage-bar-row">
                            <div
                              className="anix-usage-bar-row-fill"
                              style={{
                                width: `${Math.max(0, Math.min(100, pct))}%`,
                                background: colorForBackend(b.name),
                              }}
                            />
                            <div className="anix-usage-bar-row-content">
                              <span className="anix-usage-bar-row-left">
                                <span
                                  className="anix-usage-dot"
                                  style={{ background: colorForBackend(b.name) }}
                                />
                                <span className="anix-usage-bar-row-name">
                                  {BACKEND_LABELS[b.name] || b.name}
                                </span>
                                <span className="anix-usage-bar-row-sub">{hit.toFixed(0)}%</span>
                              </span>
                              <span className="anix-usage-bar-row-right">
                                <strong>{fmtCompact(tok)}</strong>
                                <span>
                                  {fmtMoney(b.usage.cost_usd, currency, viewData.usdToCny)}
                                </span>
                              </span>
                            </div>
                          </div>
                        );
                      })
                    : viewData.perNodeTotals.map((m, idx) => {
                        const tok = totalTokens(m.usage);
                        const pct = grandTotal > 0 ? (tok / grandTotal) * 100 : 0;
                        const col = SERIES_PALETTE[idx % SERIES_PALETTE.length];
                        return (
                          <button
                            key={m.nodeId}
                            type="button"
                            className="anix-usage-bar-row is-clickable"
                            onClick={() => onSelectNodeId(m.nodeId)}
                          >
                            <div
                              className="anix-usage-bar-row-fill"
                              style={{
                                width: `${Math.max(0, Math.min(100, pct))}%`,
                                background: col,
                              }}
                            />
                            <div className="anix-usage-bar-row-content">
                              <span className="anix-usage-bar-row-left">
                                <span className="anix-usage-dot" style={{ background: col }} />
                                <span className="anix-usage-bar-row-name">{m.nodeId}</span>
                              </span>
                              <span className="anix-usage-bar-row-right">
                                <strong>{fmtCompact(tok)}</strong>
                                <span>
                                  {fmtMoney(m.usage.cost_usd, currency, viewData.usdToCny)}
                                </span>
                                <ChevronRight size={13} className="anix-usage-row-arrow" />
                              </span>
                            </div>
                          </button>
                        );
                      })}
                  {((selectedNodeId && viewData.byBackend.length === 0) ||
                    (!selectedNodeId && viewData.perNodeTotals.length === 0)) && (
                    <div className="anix-usage-empty">No records yet</div>
                  )}
                </div>
              </section>
            </div>
          </div>

          {/* ROW 2: Activity Calendar + Cadence Summary (fits 53-week grid snugly with zero side voids) */}
          <div className="anix-usage-bento-mid">
            <section className="anix-usage-surface anix-usage-heat-card">
              <div className="anix-usage-panel-head">
                <div className="anix-usage-panel-title-wrap">
                  <span className="anix-usage-panel-title">Activity Calendar</span>
                  <span className="anix-usage-meta-mono">Past 52 weeks</span>
                </div>
                <div className="anix-usage-heat-scale">
                  <span>Less</span>
                  {[0, 1, 2, 3, 4].map((lv) => (
                    <span key={lv} className={`anix-heat-cell lv-${lv}`} />
                  ))}
                  <span>More</span>
                </div>
              </div>

              <div className="anix-usage-heat-scroll">
                <div
                  className="anix-usage-heat-stage"
                  style={{ width: heatmap.svgWidth, height: heatmap.svgHeight }}
                >
                  <svg
                    className="anix-usage-heat-svg"
                    width={heatmap.svgWidth}
                    height={heatmap.svgHeight}
                    viewBox={`0 0 ${heatmap.svgWidth} ${heatmap.svgHeight}`}
                    role="img"
                    aria-label="52-week token activity calendar"
                  >
                    {heatmap.monthLabels.map((m) => (
                      <text
                        key={`${m.week}-${m.label}`}
                        x={heatmap.left + m.week * heatmap.step}
                        y="11"
                        fontSize="10"
                        fill="var(--anix-alias-label-tertiary)"
                      >
                        {m.label}
                      </text>
                    ))}
                    {[
                      [1, 'Mon'],
                      [3, 'Wed'],
                      [5, 'Fri'],
                    ].map(([d, lbl]) => (
                      <text
                        key={String(d)}
                        x="0"
                        y={heatmap.top + Number(d) * heatmap.step + 9.5}
                        fontSize="9.5"
                        fill="var(--anix-alias-label-tertiary)"
                      >
                        {lbl}
                      </text>
                    ))}
                    {heatmap.cells.map((c) => {
                      const lv = heatmap.levelOf(c.tokens);
                      const cx = heatmap.left + c.week * heatmap.step;
                      const cy = heatmap.top + c.day * heatmap.step;
                      return (
                        <rect
                          key={c.date}
                          x={cx}
                          y={cy}
                          width={heatmap.cell}
                          height={heatmap.cell}
                          rx="2.6"
                          className={`anix-heat-rect lv-${lv}`}
                          onMouseEnter={() =>
                            setHoveredHeatDay({
                              date: c.date,
                              tokens: c.tokens,
                              costUsd: c.costUsd,
                              turns: c.turns,
                              x: cx + heatmap.cell / 2,
                              y: cy,
                            })
                          }
                          onMouseLeave={() => setHoveredHeatDay(null)}
                        />
                      );
                    })}
                  </svg>
                  {hoveredHeatDay && (
                    <div
                      className="anix-usage-heat-tip"
                      style={{
                        left: Math.min(heatmap.svgWidth - 96, Math.max(96, hoveredHeatDay.x)),
                        top: Math.max(0, hoveredHeatDay.y - 6),
                      }}
                    >
                      <strong>{hoveredHeatDay.date}</strong>
                      <span>
                        {hoveredHeatDay.tokens > 0
                          ? `${fmtCompact(hoveredHeatDay.tokens)} · ${fmtMoney(hoveredHeatDay.costUsd, currency, viewData.usdToCny)}`
                          : 'No activity'}
                      </span>
                    </div>
                  )}
                </div>
              </div>
            </section>

            {/* Cadence & Rhythm 2x2 Summary Tile */}
            <section className="anix-usage-surface anix-usage-cadence">
              <div className="anix-usage-cadence-cell">
                <span className="anix-usage-cadence-lbl">Active Days</span>
                <span className="anix-usage-cadence-val">
                  {annualCalendarData.activeDays}
                  <span className="unit">/365</span>
                </span>
                <span className="anix-usage-cadence-sub">
                  {Math.round((annualCalendarData.activeDays / 365) * 100)}% of past year
                </span>
              </div>
              <div className="anix-usage-cadence-cell">
                <span className="anix-usage-cadence-lbl">Streak</span>
                <span className="anix-usage-cadence-val">
                  {annualCalendarData.currentStreak}
                  <span className="unit">d</span>
                </span>
                <span className="anix-usage-cadence-sub">
                  Best {annualCalendarData.longestStreak}d
                </span>
              </div>
              <div className="anix-usage-cadence-cell">
                <span className="anix-usage-cadence-lbl">Peak Day</span>
                <span className="anix-usage-cadence-val">
                  {annualCalendarData.peakDay ? fmtCompact(annualCalendarData.peakDay.tokens) : '—'}
                </span>
                <span className="anix-usage-cadence-sub">
                  {annualCalendarData.peakDay ? annualCalendarData.peakDay.date : 'No peak yet'}
                </span>
              </div>
              <div className="anix-usage-cadence-cell">
                <span className="anix-usage-cadence-lbl">Burn Rate</span>
                <span className="anix-usage-cadence-val">
                  {annualCalendarData.avgDailyTokens > 0
                    ? fmtCompact(annualCalendarData.avgDailyTokens)
                    : '—'}
                </span>
                <span className="anix-usage-cadence-sub">
                  {annualCalendarData.tokensPerTurn > 0
                    ? `${fmtCompact(annualCalendarData.tokensPerTurn)} / turn`
                    : 'Per active day'}
                </span>
              </div>
            </section>
          </div>

          {/* ROW 3: Balanced Two-Column Detail Tables — Models | Top Sessions */}
          <div className="anix-usage-grid-2">
            <section className="anix-usage-surface anix-usage-table-card">
              <div className="anix-usage-panel-head">
                <span className="anix-usage-panel-title">Models</span>
                <span className="anix-usage-meta-mono">{viewData.byModel.length} models</span>
              </div>

              <div className="anix-usage-table-scroll">
                <table className="anix-usage-table">
                  <thead>
                    <tr>
                      <th>Model</th>
                      <th className="num">Tokens</th>
                      <th className="num">Cache</th>
                      <th className="num">Spend</th>
                    </tr>
                  </thead>
                  <tbody>
                    {viewData.byModel.slice(0, 10).map((m) => {
                      const tok = totalTokens(m.usage);
                      const hit =
                        m.usage.input_tokens > 0
                          ? (m.usage.cached_tokens / m.usage.input_tokens) * 100
                          : 0;
                      return (
                        <tr key={`${m.backend}:${m.model}`}>
                          <td>
                            <div className="anix-usage-model-cell">
                              <span
                                className="anix-usage-dot"
                                style={{ background: colorForBackend(m.backend) }}
                              />
                              <span className="anix-usage-model-name" title={m.model}>
                                {m.model}
                              </span>
                              <span className="anix-usage-tag">{m.backend}</span>
                            </div>
                          </td>
                          <td className="num strong">{fmtCompact(tok)}</td>
                          <td className="num muted">{hit.toFixed(0)}%</td>
                          <td className="num muted">
                            {fmtMoney(m.usage.cost_usd, currency, viewData.usdToCny)}
                          </td>
                        </tr>
                      );
                    })}
                    {viewData.byModel.length === 0 && (
                      <tr>
                        <td colSpan={4} className="anix-usage-empty">
                          {t('usage.no_models')}
                        </td>
                      </tr>
                    )}
                  </tbody>
                </table>
              </div>
            </section>

            <section className="anix-usage-surface anix-usage-table-card">
              <div className="anix-usage-panel-head">
                <span className="anix-usage-panel-title">{t('usage.top_sessions')}</span>
                <span className="anix-usage-meta-mono">{t('usage.by_total_tokens')}</span>
              </div>

              <div className="anix-usage-sessions">
                {viewData.topSessions.slice(0, 10).map((s) => {
                  const tok = totalTokens(s.usage);
                  const openable = Boolean(s.anix_session_id);
                  const displayTitle = cleanSessionTitle(s.title, s.id);
                  return (
                    <div
                      key={`${s.nodeId}:${s.backend}:${s.id}`}
                      className={`anix-usage-session-item${openable ? ' is-openable' : ''}`}
                      onClick={() => {
                        if (s.anix_session_id) {
                          onOpenSession(s.isLocal ? null : s.nodeId, s.anix_session_id);
                        }
                      }}
                      title={
                        openable
                          ? t('usage.open_session_tip', { node: s.nodeId })
                          : `${displayTitle} (${s.backend} on ${s.nodeId})`
                      }
                    >
                      <span
                        className="anix-usage-dot"
                        style={{ background: colorForBackend(s.backend) }}
                      />
                      <div className="anix-usage-session-body">
                        <span className="anix-usage-session-title">{displayTitle}</span>
                        <span className="anix-usage-session-meta">
                          <span>{BACKEND_LABELS[s.backend] || s.backend}</span>
                          {!selectedNodeId && (
                            <>
                              <span>·</span>
                              <span>{s.nodeId}</span>
                            </>
                          )}
                          {s.model && (
                            <>
                              <span>·</span>
                              <span className="mono">{s.model}</span>
                            </>
                          )}
                          {s.updated_at && (
                            <>
                              <span>·</span>
                              <span>{fmtRelativeTime(s.updated_at)}</span>
                            </>
                          )}
                        </span>
                      </div>
                      <div className="anix-usage-session-right">
                        <strong>{fmtCompact(tok)}</strong>
                        <span>{fmtMoney(s.usage.cost_usd, currency, viewData.usdToCny)}</span>
                        {openable && <ArrowUpRight size={13} className="anix-usage-row-arrow" />}
                      </div>
                    </div>
                  );
                })}
                {viewData.topSessions.length === 0 && (
                  <div className="anix-usage-empty">{t('usage.no_sessions')}</div>
                )}
              </div>
            </section>
          </div>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
