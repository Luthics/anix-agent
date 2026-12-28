import { type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  BarChart3,
  Bell,
  Bot,
  CalendarClock,
  Cpu,
  FileDiff,
  GitBranch,
  Laptop,
  ListCollapse,
  Loader2,
  MessageSquare,
  Moon,
  Network,
  PanelLeft,
  RefreshCw,
  Server,
  Settings,
  ShieldCheck,
  Sparkles,
  SquarePen,
  Sun,
  Workflow,
  X,
} from 'lucide-react';
import { botEntryKey, type ClusterBotEntry } from '../hooks/useClusterBots';
import {
  type ClusterSessionEntry,
  isSessionPriority,
  parseIsoMs,
  sessionPriorityRank,
} from '../hooks/useClusterSessions';
import type { TranscriptMode } from '../hooks/useDisplayPrefs';
import type { ThemePref } from '../hooks/useTheme';
import {
  cleanPreviewText,
  cleanSessionTitle,
  fmtRelativeTime,
  folderBaseName,
} from '../lib/format';
import { filterUserCapabilities, isLightNode } from '../lib/lightNode';
import { useI18n } from '../lib/i18n';
import { renderPluginIcon } from '../lib/pluginIcon';
import {
  buildSidebarNavRegistry,
  formatCtrlDigitShortcut,
  getCtrlDigitForNavId,
} from '../lib/sidebarNav';
import type { GlobalMeshNode, InstalledPluginDto } from '../types';
import type { InspectorTab } from './Header';
import type { SettingsTab } from './SettingsModal';

export type PaletteScope = 'all' | 'attention' | 'sessions' | 'nodes' | 'actions';

interface CommandPaletteModalProps {
  open: boolean;
  onClose: () => void;
  activeView: 'chat' | 'bots' | 'schedules' | 'hive' | 'plugin' | 'workflows' | 'tasks' | 'usage';
  installedPlugins?: InstalledPluginDto[];
  bots?: ClusterBotEntry[];
  onSelectBot?: (botId: string, hostNodeId?: string | null) => void;
  canPromoteToBot?: boolean;
  onPromoteToBot?: () => void;
  sidebarPinnedNavIds?: string[] | null;
  hostDefaultPinnedNav?: string[] | null;
  onSelectPlugin?: (pluginId: string, menuId?: string | null) => void;
  activeNodeId: string | null;
  activeSessionId: string | null;
  gateways: GlobalMeshNode[];
  clusterSessions: ClusterSessionEntry[];
  syncProgress: { done: number; total: number } | null;
  archivedLoading?: boolean;
  onRefreshSessions: () => Promise<void>;
  unreadNotifications: number;
  themePref: ThemePref;
  isCompactMode: boolean;
  transcriptMode: TranscriptMode;
  supportsWalTree: boolean;
  onOpenSession: (hostNodeId: string | null, sessionId: string) => void;
  onSwitchNode: (nodeId: string | null) => void;
  onFocusNodeInHive: (nodeId: string) => void;
  onChangeView: (view: 'chat' | 'bots' | 'schedules' | 'hive' | 'workflows' | 'tasks' | 'usage') => void;
  onOpenNewSession: () => void;
  onOpenExternalImport: () => void;
  onOpenSpawnModal: () => void;
  onOpenSettings: (nodeId: string | null, tab?: SettingsTab) => void;
  onOpenSecurity: () => void;
  onOpenNotifications: () => void;
  onToggleSidebar: () => void;
  onToggleInspector: (tab: InspectorTab) => void;
  onChangeTheme: (pref: ThemePref) => void;
  onToggleCompactMode: () => void;
  onChangeTranscriptMode: (mode: TranscriptMode) => void;
}

interface PaletteItem {
  id: string;
  group: 'Attention' | 'Sessions' | 'Nodes' | 'Actions';
  title: string;
  subtitle: string;
  nodeTag?: string;
  badges?: Array<{ label: string; tone: 'error' | 'warn' | 'success' | 'neutral' | 'accent' }>;
  meta?: string;
  shortcut?: string;
  icon: ReactNode;
  scoreBoost: number;
  searchText: string;
  onSelect: () => void;
}

/**
 * Multi-token match: every whitespace-separated token must match somewhere in `haystack`
 * (substring preferred, ordered character subsequence accepted as fallback).
 * Returns score >= 0 on match, or -1 if any token misses.
 */
export function scoreMatch(queryTokens: string[], titleLower: string, searchLower: string): number {
  if (queryTokens.length === 0) return 100;
  let score = 0;
  for (const tok of queryTokens) {
    if (titleLower === tok) {
      score += 120;
    } else if (titleLower.startsWith(tok)) {
      score += 85;
    } else if (titleLower.includes(tok)) {
      score += 60;
    } else if (searchLower.includes(tok)) {
      score += 38;
    } else {
      // Ordered subsequence fallback (e.g. "flup" -> "fleet push upgrade")
      let qi = 0;
      let consecutive = 0;
      let maxConsecutive = 0;
      for (let i = 0; i < searchLower.length && qi < tok.length; i++) {
        if (searchLower[i] === tok[qi]) {
          qi++;
          consecutive++;
          if (consecutive > maxConsecutive) maxConsecutive = consecutive;
        } else {
          consecutive = 0;
        }
      }
      if (qi < tok.length) return -1;
      score += 12 + maxConsecutive * 4;
    }
  }
  return score;
}

const SCOPES: Array<{ id: PaletteScope; label: string; prefix?: string }> = [
  { id: 'all', label: 'All' },
  { id: 'sessions', label: 'Chats' },
  { id: 'actions', label: 'Actions', prefix: '>' },
  { id: 'attention', label: 'Attention', prefix: '!' },
  { id: 'nodes', label: 'Nodes', prefix: '@' },
];

export function CommandPaletteModal({
  open,
  onClose,
  activeView,
  installedPlugins = [],
  bots = [],
  onSelectBot,
  canPromoteToBot = false,
  onPromoteToBot,
  sidebarPinnedNavIds = null,
  hostDefaultPinnedNav = null,
  onSelectPlugin,
  activeNodeId,
  activeSessionId,
  gateways,
  clusterSessions,
  syncProgress,
  archivedLoading = false,
  onRefreshSessions,
  unreadNotifications,
  themePref,
  isCompactMode,
  transcriptMode,
  supportsWalTree,
  onOpenSession,
  onSwitchNode,
  onFocusNodeInHive,
  onChangeView,
  onOpenNewSession,
  onOpenExternalImport,
  onOpenSpawnModal,
  onOpenSettings,
  onOpenSecurity,
  onOpenNotifications,
  onToggleSidebar,
  onToggleInspector,
  onChangeTheme,
  onToggleCompactMode,
  onChangeTranscriptMode,
}: CommandPaletteModalProps) {
  const { t } = useI18n();
  const [rawQuery, setRawQuery] = useState('');
  const [manualScope, setManualScope] = useState<PaletteScope>('all');
  const [selectedIndex, setSelectedIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);
  const refreshSessionsRef = useRef(onRefreshSessions);
  refreshSessionsRef.current = onRefreshSessions;
  const selectionFromKeyboardRef = useRef(false);

  // Only reset query/scope when `open` transitions false -> true (never on Hive SSE ticks!).
  useEffect(() => {
    if (!open) return;
    setRawQuery('');
    setManualScope('all');
    setSelectedIndex(0);
    selectionFromKeyboardRef.current = false;
    void refreshSessionsRef.current();
    const raf = window.requestAnimationFrame(() => {
      inputRef.current?.focus();
    });
    return () => {
      window.cancelAnimationFrame(raf);
    };
  }, [open]);

  // Parse optional keyboard scope prefix (`>`, `@`, `!`) cleanly.
  const { effectiveScope, queryText } = useMemo(() => {
    const trimmed = rawQuery.trimStart();
    if (trimmed.startsWith('>')) {
      return { effectiveScope: 'actions' as PaletteScope, queryText: trimmed.slice(1).trim() };
    }
    if (trimmed.startsWith('@')) {
      return { effectiveScope: 'nodes' as PaletteScope, queryText: trimmed.slice(1).trim() };
    }
    if (trimmed.startsWith('!')) {
      return { effectiveScope: 'attention' as PaletteScope, queryText: trimmed.slice(1).trim() };
    }
    return { effectiveScope: manualScope, queryText: trimmed.trim() };
  }, [rawQuery, manualScope]);

  const queryTokens = useMemo(
    () =>
      queryText
        .toLowerCase()
        .split(/\s+/)
        .filter(Boolean),
    [queryText],
  );

  const allIndexedSessions = useMemo(() => {
    return [...clusterSessions].sort((a, b) => {
      const ar = sessionPriorityRank(a.session);
      const br = sessionPriorityRank(b.session);
      if (ar !== br) return br - ar;
      return (
        parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at) ||
        a.nodeId.localeCompare(b.nodeId) ||
        a.session.id.localeCompare(b.session.id)
      );
    });
  }, [clusterSessions]);

  const attentionCount = useMemo(
    () => allIndexedSessions.filter((x) => isSessionPriority(x.session)).length,
    [allIndexedSessions],
  );

  const sessionCountByNode = useMemo(() => {
    const counts: Record<string, { total: number; active: number }> = {};
    for (const item of allIndexedSessions) {
      const key = item.nodeId;
      if (!counts[key]) counts[key] = { total: 0, active: 0 };
      counts[key].total++;
      if (isSessionPriority(item.session)) counts[key].active++;
    }
    return counts;
  }, [allIndexedSessions]);

  const runAndClose = useCallback(
    (fn: () => void) => {
      onClose();
      fn();
    },
    [onClose],
  );

  const items = useMemo<PaletteItem[]>(() => {
    const result: PaletteItem[] = [];
    const hasQuery = queryTokens.length > 0;

    // 1. Attention & Sessions
    const wantAttention = effectiveScope === 'all' || effectiveScope === 'attention';
    const wantSessions = effectiveScope === 'all' || effectiveScope === 'sessions';

    if (wantAttention || wantSessions) {
      const attentionList: PaletteItem[] = [];
      const regularList: PaletteItem[] = [];

      for (const idx of allIndexedSessions) {
        const s = idx.session;
        const title = cleanSessionTitle(s.title);
        const dir = folderBaseName(s.cwd, '');
        const isCurrent =
          idx.hostNodeId === activeNodeId && activeSessionId !== null && s.id === activeSessionId;
        const attn = isSessionPriority(s);

        const badges: PaletteItem['badges'] = [];
        if (s.has_pending_approval) {
          badges.push({ label: 'APPROVAL', tone: 'error' });
        }
        if (s.has_pending_elicitation) {
          badges.push({ label: 'INPUT', tone: 'warn' });
        }
        if (s.has_unread && !s.is_busy) {
          badges.push({ label: 'NEW', tone: 'accent' });
        }
        if (s.is_busy) {
          badges.push({ label: 'BUSY', tone: 'success' });
        }
        if (s.acp_profile) {
          badges.push({ label: `acp:${s.acp_profile}`, tone: 'neutral' });
        }
        if (s.parent_session_id) {
          badges.push({ label: s.worktree_branch ? `wt:${s.worktree_branch}` : 'sub', tone: 'neutral' });
        }
        if (isCurrent) {
          badges.push({ label: 'OPEN', tone: 'neutral' });
        }

        const searchParts = [
          title,
          s.active_activity ?? '',
          s.last_preview ?? '',
          idx.nodeId,
          idx.isLocal ? 'local this computer' : 'remote',
          s.id,
          s.cwd,
          dir,
          s.acp_profile ?? '',
          s.model ?? '',
          s.worktree_branch ?? '',
          s.delegated_by ?? '',
          s.has_pending_approval ? 'approval pending' : '',
          s.has_pending_elicitation ? 'question input pending' : '',
          s.has_unread ? 'unread new' : '',
          s.is_busy ? 'busy running active' : '',
        ];
        const searchLower = searchParts.join(' ').toLowerCase();
        const titleLower = title.toLowerCase();
        const matchScore = scoreMatch(queryTokens, titleLower, searchLower);
        if (matchScore < 0) continue;

        const liveSummary =
          s.is_busy || s.has_pending_approval || s.has_pending_elicitation
            ? s.active_activity || null
            : null;
        const cleanReply = cleanPreviewText(s.last_preview);
        const primarySnippet = liveSummary || cleanReply || null;
        const subtitlePieces = [primarySnippet || dir || s.cwd];
        if (primarySnippet && dir) subtitlePieces.unshift(dir);
        else if (s.model) subtitlePieces.push(s.model);
        if (s.delegated_by) subtitlePieces.push(`by ${s.delegated_by}`);

        const rightLoc = [dir || folderBaseName(s.cwd, ''), idx.isLocal ? null : idx.nodeId]
          .filter(Boolean)
          .join(' · ');
        const statusClass = s.has_pending_approval || s.has_pending_elicitation
          ? 'warn'
          : s.is_busy
            ? 'busy'
            : s.has_unread
              ? 'unread'
              : 'idle';

        const attnBadges: PaletteItem['badges'] = [];
        if (s.has_pending_approval) {
          attnBadges.push({ label: 'APPROVAL', tone: 'error' });
        } else if (s.has_pending_elicitation) {
          attnBadges.push({ label: 'INPUT', tone: 'warn' });
        }

        const paletteItem: PaletteItem = {
          id: `sess:${idx.nodeId}:${s.id}`,
          group: attn && wantAttention ? 'Attention' : 'Sessions',
          title,
          subtitle: hasQuery ? subtitlePieces.filter(Boolean).join(' · ') : '',
          meta: rightLoc || fmtRelativeTime(s.updated_at),
          badges: attnBadges.length > 0 ? attnBadges : undefined,
          icon: <span className={`anix-cmdk-status-dot ${statusClass}`} aria-hidden="true" />,
          scoreBoost: matchScore + (attn ? sessionPriorityRank(s) * 0.2 : 0) + (idx.isLocal ? 4 : 0),
          searchText: searchLower,
          onSelect: () => runAndClose(() => onOpenSession(idx.hostNodeId, s.id)),
        };

        if (attn && wantAttention) {
          attentionList.push(paletteItem);
        } else if (wantSessions) {
          regularList.push(paletteItem);
        }
      }

      if (hasQuery) {
        attentionList.sort((a, b) => b.scoreBoost - a.scoreBoost);
        regularList.sort((a, b) => b.scoreBoost - a.scoreBoost);
      }

      const attnLimit = effectiveScope === 'attention' ? 40 : hasQuery ? 12 : 6;
      const sessLimit = effectiveScope === 'sessions' ? 50 : hasQuery ? 16 : 8;
      result.push(...attentionList.slice(0, attnLimit));
      if (wantSessions) {
        result.push(...regularList.slice(0, sessLimit));
      }
    }

    // 2. Hive Nodes (Workbenches + Light/IoT nodes)
    if (effectiveScope === 'all' || effectiveScope === 'nodes') {
      const nodeItems: PaletteItem[] = [];
      const sortedGws = [...gateways].sort((a, b) => {
        if (a.is_local !== b.is_local) return a.is_local ? -1 : 1;
        if (a.online !== b.online) return a.online ? -1 : 1;
        return a.id.localeCompare(b.id);
      });

      for (const gw of sortedGws) {
        const light = isLightNode(gw);
        const counts = sessionCountByNode[gw.id];
        const userCaps = filterUserCapabilities(gw.capabilities, { hideNotify: true });
        const searchLower = [
          gw.id,
          gw.is_local ? 'local this computer' : 'remote',
          gw.os ?? '',
          gw.arch ?? '',
          gw.endpoint ?? '',
          light ? 'iot light hardware esp32 sensor' : 'workbench host node',
          userCaps.join(' '),
          Object.entries(gw.labels ?? {})
            .map(([k, v]) => `${k}=${v}`)
            .join(' '),
        ]
          .join(' ')
          .toLowerCase();

        const matchScore = scoreMatch(queryTokens, gw.id.toLowerCase(), searchLower);
        if (matchScore < 0) continue;

        const badges: PaletteItem['badges'] = [];
        if (gw.is_local) badges.push({ label: 'LOCAL', tone: 'neutral' });
        if (light) badges.push({ label: 'IoT', tone: 'accent' });
        if (!gw.online) {
          badges.push({ label: 'OFFLINE', tone: 'error' });
        } else if (counts && counts.active > 0) {
          badges.push({ label: `${counts.active} active`, tone: 'success' });
        }

        const subParts: string[] = [];
        if (gw.os || gw.arch) subParts.push(`${gw.os || '?'}/${gw.arch || '?'}`);
        if (counts && counts.total > 0) subParts.push(`${counts.total} sessions`);
        if (userCaps.length > 0) subParts.push(userCaps.slice(0, 4).join(', '));
        else if (gw.endpoint) subParts.push(gw.endpoint);

        nodeItems.push({
          id: `node:${gw.id}`,
          group: 'Nodes',
          title: gw.id,
          subtitle: hasQuery ? subParts.join(' · ') : '',
          meta: !gw.online
            ? 'offline'
            : light
              ? 'IoT'
              : gw.is_local
                ? 'local'
                : gw.os || 'online',
          icon: light ? (
            <Cpu size={15} className="anix-cmdk-ico-accent" />
          ) : gw.is_local ? (
            <Laptop size={15} />
          ) : (
            <Server size={15} />
          ),
          scoreBoost: matchScore + (gw.online ? 18 : -10),
          searchText: searchLower,
          onSelect: () =>
            runAndClose(() => {
              if (gw.online || light || gw.is_local) {
                onSwitchNode(gw.is_local ? null : gw.id);
              } else {
                onFocusNodeInHive(gw.id);
              }
            }),
        });
      }

      if (hasQuery) {
        nodeItems.sort((a, b) => b.scoreBoost - a.scoreBoost);
      }
      result.push(...nodeItems.slice(0, effectiveScope === 'nodes' ? 40 : hasQuery ? 10 : 8));
    }

    // 3. Quick Actions
    if (effectiveScope === 'all' || effectiveScope === 'actions') {
      const nextTheme: ThemePref = themePref === 'dark' ? 'light' : 'dark';
      const rawActions: Array<Omit<PaletteItem, 'scoreBoost' | 'group'>> = [
        {
          id: 'act:new-session',
          title: t('sidebar.new_session'),
          subtitle: '',
          icon: <SquarePen size={15} />,
          searchText: 'new session create chat agent acp claude codex agy',
          onSelect: () => runAndClose(onOpenNewSession),
        },
        {
          id: 'act:import-external',
          title: t('cmdk.act_import'),
          subtitle: t('cmdk.act_import_sub'),
          icon: <Sparkles size={15} />,
          searchText: 'import external session antigravity desktop claude codex resume',
          onSelect: () => runAndClose(onOpenExternalImport),
        },
        {
          id: 'act:bots',
          title: activeView === 'bots' ? t('cmdk.act_chat') : t('cmdk.act_bots'),
          subtitle: activeView === 'bots' ? t('cmdk.act_chat_sub') : t('cmdk.act_bots_sub'),
          shortcut: 'Ctrl+1',
          icon: activeView === 'bots' ? <MessageSquare size={15} /> : <Bot size={15} />,
          searchText: 'bots chats conversations always on autonomous daemon schedule cron webhook a2a agent card memory',
          onSelect: () => runAndClose(() => onChangeView(activeView === 'bots' ? 'chat' : 'bots')),
        },
        ...(canPromoteToBot && onPromoteToBot
          ? [
              {
                id: 'act:promote-to-bot',
                title: t('header.promote_to_bot'),
                subtitle: t('header.promote_to_bot_tip'),
                icon: <Bot size={15} />,
                searchText: 'promote convert session bot always on goals memory rollover',
                onSelect: () => runAndClose(onPromoteToBot),
              },
            ]
          : []),
        ...(onSelectBot
          ? bots.map((entry) => {
              const b = entry.item;
              const hostSuffix = !entry.isLocal ? ` · ${entry.nodeId}` : '';
              return {
                id: `act:bot:${botEntryKey(entry.hostNodeId, b.bot.id)}`,
                title: b.bot.name,
                subtitle:
                  (b.bot.description
                    ? `${entry.isLocal ? '' : `[${entry.nodeId}] `}${b.bot.description}`
                    : `@${b.bot.id}${hostSuffix}`) +
                  ((b.open_goals_count ?? 0) > 0
                    ? ` · ${t('bots.roster_goals', { count: b.open_goals_count ?? 0 })}`
                    : ''),
                icon: <Bot size={15} />,
                searchText: `bot ${b.bot.id} ${b.bot.name} ${entry.nodeId} ${b.bot.description} ${(b.bot.tags ?? []).join(' ')}`.toLowerCase(),
                onSelect: () => runAndClose(() => onSelectBot(b.bot.id, entry.hostNodeId)),
              };
            })
          : []),
        {
          id: 'act:schedules',
          title: activeView === 'schedules' ? t('cmdk.act_chat') : t('cmdk.act_schedules'),
          subtitle: activeView === 'schedules' ? t('cmdk.act_chat_sub') : t('cmdk.act_schedules_sub'),
          shortcut:
            activeView === 'schedules'
              ? 'Ctrl+1'
              : formatCtrlDigitShortcut(
                  getCtrlDigitForNavId(installedPlugins, sidebarPinnedNavIds, 'core:schedules', hostDefaultPinnedNav),
                ),
          icon: activeView === 'schedules' ? <MessageSquare size={15} /> : <CalendarClock size={15} />,
          searchText: 'schedules triggers cron timer once webhook store automation scheduler',
          onSelect: () =>
            runAndClose(() => onChangeView(activeView === 'schedules' ? 'chat' : 'schedules')),
        },
        {
          id: 'act:toggle-view',
          title: activeView === 'hive' ? t('cmdk.act_chat') : t('cmdk.act_hive'),
          subtitle: activeView === 'hive' ? t('cmdk.act_chat_sub') : t('cmdk.act_hive_sub'),
          shortcut:
            activeView === 'hive'
              ? 'Ctrl+1'
              : formatCtrlDigitShortcut(
                  getCtrlDigitForNavId(installedPlugins, sidebarPinnedNavIds, 'core:hive', hostDefaultPinnedNav),
                ),
          icon: activeView === 'hive' ? <MessageSquare size={15} /> : <Network size={15} />,
          searchText: 'hive topology canvas mesh map chat view switch',
          onSelect: () => runAndClose(() => onChangeView(activeView === 'hive' ? 'chat' : 'hive')),
        },
        {
          id: 'act:workflows',
          title: activeView === 'workflows' ? t('cmdk.act_chat') : t('cmdk.act_workflows'),
          subtitle:
            activeView === 'workflows' ? t('cmdk.act_chat_sub') : t('cmdk.act_workflows_sub'),
          shortcut:
            activeView === 'workflows'
              ? 'Ctrl+1'
              : formatCtrlDigitShortcut(
                  getCtrlDigitForNavId(installedPlugins, sidebarPinnedNavIds, 'core:workflows', hostDefaultPinnedNav),
                ),
          icon: activeView === 'workflows' ? <MessageSquare size={15} /> : <Workflow size={15} />,
          searchText: 'workflow pipeline cron webhook trigger durable approval gate step',
          onSelect: () =>
            runAndClose(() => onChangeView(activeView === 'workflows' ? 'chat' : 'workflows')),
        },
        {
          id: 'act:tasks',
          title: activeView === 'tasks' ? t('cmdk.act_chat') : t('cmdk.act_tasks'),
          subtitle: activeView === 'tasks' ? t('cmdk.act_chat_sub') : t('cmdk.act_tasks_sub'),
          shortcut:
            activeView === 'tasks'
              ? 'Ctrl+1'
              : formatCtrlDigitShortcut(
                  getCtrlDigitForNavId(installedPlugins, sidebarPinnedNavIds, 'core:tasks', hostDefaultPinnedNav),
                ),
          icon: activeView === 'tasks' ? <MessageSquare size={15} /> : <Activity size={15} />,
          searchText: 'tasks background process pid kill stalled subprocess subagent runtime cluster',
          onSelect: () =>
            runAndClose(() => onChangeView(activeView === 'tasks' ? 'chat' : 'tasks')),
        },
        ...buildSidebarNavRegistry(installedPlugins)
          .filter((item): item is Extract<typeof item, { kind: 'plugin' }> => item.kind === 'plugin')
          .map((item) => ({
            id: `act:${item.id}`,
            title: t('cmdk.act_plugin', { name: item.label }),
            subtitle:
              item.description ||
              (item.menu ? item.plugin.name : t('cmdk.act_plugin_sub', { id: item.pluginId })),
            shortcut: formatCtrlDigitShortcut(
              getCtrlDigitForNavId(installedPlugins, sidebarPinnedNavIds, item.id, hostDefaultPinnedNav),
            ),
            icon: renderPluginIcon(item.icon, 15),
            searchText: `plugin ${item.pluginId} ${item.menuId ?? ''} ${item.label} ${item.plugin.name} ${item.description} ${item.plugin.namespaces.join(' ')}`,
            onSelect: () => runAndClose(() => onSelectPlugin?.(item.pluginId, item.menuId)),
          })),
        {
          id: 'act:usage-analytics',
          title: activeView === 'usage' ? t('cmdk.act_chat') : t('cmdk.act_usage'),
          subtitle: activeView === 'usage' ? t('cmdk.act_chat_sub') : t('cmdk.act_usage_sub'),
          shortcut:
            activeView === 'usage'
              ? 'Ctrl+1'
              : formatCtrlDigitShortcut(
                  getCtrlDigitForNavId(installedPlugins, sidebarPinnedNavIds, 'core:usage', hostDefaultPinnedNav),
                ),
          icon: activeView === 'usage' ? <MessageSquare size={15} /> : <BarChart3 size={15} />,
          searchText: 'token usage analytics cost stats heatmap dashboard spend cluster hive',
          onSelect: () => runAndClose(() => onChangeView(activeView === 'usage' ? 'chat' : 'usage')),
        },
        {
          id: 'act:spawn-agent',
          title: t('cmdk.act_spawn'),
          subtitle: t('cmdk.act_spawn_sub'),
          icon: <Bot size={15} />,
          searchText: 'spawn remote hive agent deploy launch',
          onSelect: () => runAndClose(onOpenSpawnModal),
        },
        {
          id: 'act:settings',
          title: t('cmdk.act_settings'),
          subtitle: t('cmdk.act_settings_sub'),
          icon: <Settings size={15} />,
          searchText: 'settings config providers models anix agent hive toml',
          onSelect: () => runAndClose(() => onOpenSettings(activeNodeId, 'providers')),
        },
        {
          id: 'act:security',
          title: t('cmdk.act_security'),
          subtitle: t('cmdk.act_security_sub'),
          icon: <ShieldCheck size={15} />,
          searchText: 'security certs invite acl revoke pairing token browser sessions',
          onSelect: () => runAndClose(onOpenSecurity),
        },
        {
          id: 'act:notifications',
          title: t('cmdk.act_notifications'),
          subtitle:
            unreadNotifications > 0
              ? t('cmdk.act_notifications_unread', { count: unreadNotifications })
              : t('cmdk.act_notifications_sub'),
          badges:
            unreadNotifications > 0
              ? [{ label: t('cmdk.act_notifications_badge', { count: unreadNotifications }), tone: 'error' }]
              : undefined,
          icon: <Bell size={15} />,
          searchText: 'notifications inbox reports alerts bell unread',
          onSelect: () => runAndClose(onOpenNotifications),
        },
        {
          id: 'act:inspector-diff',
          title: t('cmdk.act_diff'),
          subtitle: t('cmdk.act_diff_sub'),
          shortcut: '⌘J',
          icon: <FileDiff size={15} />,
          searchText: 'git diff inspector changes panel',
          onSelect: () =>
            runAndClose(() => {
              onChangeView('chat');
              onToggleInspector('diff');
            }),
        },
        ...(supportsWalTree
          ? [
              {
                id: 'act:inspector-tree',
                title: t('cmdk.act_tree'),
                subtitle: t('cmdk.act_tree_sub'),
                icon: <GitBranch size={15} />,
                searchText: 'wal dag tree branch fork rewind history',
                onSelect: () =>
                  runAndClose(() => {
                    onChangeView('chat');
                    onToggleInspector('tree');
                  }),
              },
            ]
          : []),
        {
          id: 'act:sidebar',
          title: t('cmdk.act_sidebar'),
          subtitle: t('cmdk.act_sidebar_sub'),
          shortcut: '⌘B',
          icon: <PanelLeft size={15} />,
          searchText: 'sidebar toggle collapse expand layout',
          onSelect: () => runAndClose(onToggleSidebar),
        },
        {
          id: 'act:compact-mode',
          title: isCompactMode ? t('cmdk.act_compact_off') : t('cmdk.act_compact_on'),
          subtitle: isCompactMode ? t('cmdk.act_compact_off_sub') : t('cmdk.act_compact_on_sub'),
          icon: <ListCollapse size={15} />,
          searchText: 'compact mode minimal focus results clean fold hide steps',
          onSelect: () => runAndClose(onToggleCompactMode),
        },
        ...(transcriptMode !== 'detailed'
          ? [
              {
                id: 'act:transcript-detailed',
                title: t('cmdk.act_steps_detailed'),
                subtitle: t('cmdk.act_steps_detailed_sub', { mode: transcriptMode }),
                icon: <ListCollapse size={15} />,
                searchText: 'transcript detailed verbose steps tools thinking inline debug',
                onSelect: () => runAndClose(() => onChangeTranscriptMode('detailed')),
              },
            ]
          : [
              {
                id: 'act:transcript-standard',
                title: t('cmdk.act_steps_standard'),
                subtitle: t('cmdk.act_steps_standard_sub'),
                icon: <ListCollapse size={15} />,
                searchText: 'transcript standard grouped fold steps',
                onSelect: () => runAndClose(() => onChangeTranscriptMode('standard')),
              },
            ]),
        {
          id: 'act:theme',
          title: nextTheme === 'dark' ? t('cmdk.act_theme_dark') : t('cmdk.act_theme_light'),
          subtitle: t('cmdk.act_theme_sub', { theme: themePref }),
          icon: nextTheme === 'dark' ? <Moon size={15} /> : <Sun size={15} />,
          searchText: 'theme dark light appearance mode color',
          onSelect: () => runAndClose(() => onChangeTheme(nextTheme)),
        },
      ];

      const actionItems: PaletteItem[] = [];
      for (const act of rawActions) {
        const matchScore = scoreMatch(queryTokens, act.title.toLowerCase(), act.searchText);
        if (matchScore < 0) continue;
        actionItems.push({
          ...act,
          group: 'Actions',
          scoreBoost: matchScore,
        });
      }
      if (hasQuery) {
        actionItems.sort((a, b) => b.scoreBoost - a.scoreBoost);
        result.push(...actionItems.slice(0, effectiveScope === 'actions' ? 20 : 8));
      } else if (effectiveScope === 'actions') {
        result.push(...actionItems.slice(0, 20));
      } else {
        // ChatGPT Desktop order when empty: Quick Actions on top (top 3), then Chats & Nodes!
        result.unshift(...actionItems.slice(0, 3));
      }
    }

    return result;
  }, [
    queryTokens,
    effectiveScope,
    allIndexedSessions,
    activeNodeId,
    activeSessionId,
    gateways,
    sessionCountByNode,
    themePref,
    isCompactMode,
    transcriptMode,
    activeView,
    installedPlugins,
    bots,
    onSelectBot,
    canPromoteToBot,
    onPromoteToBot,
    sidebarPinnedNavIds,
    onSelectPlugin,
    unreadNotifications,
    supportsWalTree,
    t,
    runAndClose,
    onOpenSession,
    onSwitchNode,
    onFocusNodeInHive,
    onOpenNewSession,
    onOpenExternalImport,
    onOpenSettings,
    onChangeView,
    onOpenSpawnModal,
    onOpenSecurity,
    onOpenNotifications,
    onToggleInspector,
    onToggleSidebar,
    onChangeTheme,
    onToggleCompactMode,
    onChangeTranscriptMode,
  ]);

  // Keep selected index clamped whenever filtered results change.
  useEffect(() => {
    setSelectedIndex((prev) => {
      if (items.length === 0) return 0;
      return Math.min(prev, items.length - 1);
    });
  }, [items.length]);

  useEffect(() => {
    setSelectedIndex(0);
  }, [rawQuery, manualScope]);

  // Smoothly scroll highlighted item into view ONLY when navigating with keyboard (never fight mouse wheel).
  useEffect(() => {
    if (!open || !listRef.current || !selectionFromKeyboardRef.current) return;
    selectionFromKeyboardRef.current = false;
    const activeEl = listRef.current.querySelector<HTMLElement>(
      `[data-cmdk-idx="${selectedIndex}"]`,
    );
    activeEl?.scrollIntoView({ block: 'nearest' });
  }, [open, selectedIndex]);

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      onClose();
      return;
    }
    if (e.key === 'ArrowDown' || (e.ctrlKey && e.key.toLowerCase() === 'n')) {
      e.preventDefault();
      selectionFromKeyboardRef.current = true;
      if (items.length > 0) setSelectedIndex((i) => (i + 1) % items.length);
      return;
    }
    if (e.key === 'ArrowUp' || (e.ctrlKey && e.key.toLowerCase() === 'p')) {
      e.preventDefault();
      selectionFromKeyboardRef.current = true;
      if (items.length > 0) setSelectedIndex((i) => (i - 1 + items.length) % items.length);
      return;
    }
    if (e.key === 'Tab') {
      e.preventDefault();
      const idx = SCOPES.findIndex((s) => s.id === effectiveScope);
      const nextIdx = (idx + (e.shiftKey ? -1 : 1) + SCOPES.length) % SCOPES.length;
      setManualScope(SCOPES[nextIdx].id);
      // Clear leading prefix char if user manually tabbed to another scope.
      if (/^[>@!]/.test(rawQuery.trimStart())) {
        setRawQuery(rawQuery.trimStart().slice(1).trimStart());
      }
      return;
    }
    if (e.key === 'Enter' && items[selectedIndex]) {
      e.preventDefault();
      items[selectedIndex].onSelect();
    }
  };

  if (!open) return null;

  const groupLabel = (g: PaletteItem['group']) => {
    if (g === 'Actions') return t('cmdk.group_actions');
    if (g === 'Attention') return t('cmdk.group_attention');
    if (g === 'Sessions') return t('cmdk.group_sessions');
    return t('cmdk.group_nodes');
  };

  // Group flat list sequentially for section headers while preserving flat keyboard index.
  const renderedRows: Array<
    | { kind: 'header'; label: string }
    | { kind: 'item'; item: PaletteItem; flatIndex: number }
  > = [];
  let lastGroup: string | null = null;
  items.forEach((item, flatIndex) => {
    if (item.group !== lastGroup) {
      renderedRows.push({ kind: 'header', label: groupLabel(item.group) });
      lastGroup = item.group;
    }
    renderedRows.push({ kind: 'item', item, flatIndex });
  });

  return (
    <div
      className="anix-modal-backdrop anix-cmdk-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Global Command Palette"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
      onKeyDown={handleKeyDown}
    >
      <div className="anix-cmdk-card">
        {/* Clean Borderless Search Input — ChatGPT Desktop style */}
        <div className="anix-cmdk-input-row">
          <input
            ref={inputRef}
            className="anix-cmdk-input"
            type="text"
            value={rawQuery}
            onChange={(e) => setRawQuery(e.target.value)}
            placeholder={t('cmdk.placeholder')}
            autoComplete="off"
            spellCheck={false}
          />
          {(syncProgress || archivedLoading) && (
            <span
              className="anix-cmdk-sync-pill"
              data-testid="cmdk-archived-loading"
              title={archivedLoading ? t('conv.loading_archived') : t('cmdk.syncing_tip')}
            >
              <Loader2 size={12} className="anix-spin" />
              {syncProgress ? `${syncProgress.done}/${syncProgress.total}` : t('conv.loading_archived')}
            </span>
          )}
          {rawQuery && (
            <button
              type="button"
              className="anix-icon-btn quiet"
              title={t('settings.clear_search')}
              onClick={() => {
                setRawQuery('');
                inputRef.current?.focus();
              }}
            >
              <X size={14} />
            </button>
          )}
        </div>

        {/* Clean Single-Line Results List */}
        <div className="anix-cmdk-list" ref={listRef} role="listbox">
          {renderedRows.length === 0 ? (
            <div className="anix-cmdk-empty">
              {effectiveScope === 'attention' && !queryText
                ? t('cmdk.empty_attention')
                : t('cmdk.empty_matches', { query: queryText || rawQuery })}
            </div>
          ) : (
            renderedRows.map((row) => {
              if (row.kind === 'header') {
                return (
                  <div key={`hdr:${row.label}`} className="anix-cmdk-group-hdr">
                    {row.label}
                  </div>
                );
              }
              const { item, flatIndex } = row;
              const isSelected = flatIndex === selectedIndex;
              return (
                <button
                  key={item.id}
                  type="button"
                  role="option"
                  aria-selected={isSelected}
                  data-cmdk-idx={flatIndex}
                  className={`anix-cmdk-item${isSelected ? ' selected' : ''}`}
                  onMouseEnter={() => {
                    selectionFromKeyboardRef.current = false;
                    setSelectedIndex(flatIndex);
                  }}
                  onClick={item.onSelect}
                >
                  <span className="anix-cmdk-item-ico">{item.icon}</span>
                  <span className="anix-cmdk-item-title">{item.title}</span>
                  {item.subtitle && queryTokens.length > 0 && (
                    <span className="anix-cmdk-item-sub-inline">{item.subtitle}</span>
                  )}
                  <span className="anix-cmdk-item-right">
                    {item.badges?.map((b) => (
                      <span key={b.label} className={`anix-cmdk-pill ${b.tone}`}>
                        {b.label}
                      </span>
                    ))}
                    {item.meta && <span className="anix-cmdk-item-meta">{item.meta}</span>}
                    {item.shortcut && <kbd className="anix-cmdk-kbd">{item.shortcut}</kbd>}
                  </span>
                </button>
              );
            })
          )}
        </div>

        {/* Bottom Category Filter Bar — exact match to ChatGPT Desktop */}
        <div className="anix-cmdk-bottom-bar">
          <div className="anix-cmdk-scopes">
            {SCOPES.map((sc) => {
              const active = effectiveScope === sc.id;
              return (
                <button
                  key={sc.id}
                  type="button"
                  className={`anix-cmdk-scope-pill${active ? ' active' : ''}`}
                  onClick={() => {
                    setManualScope(sc.id);
                    if (/^[>@!]/.test(rawQuery.trimStart())) {
                      setRawQuery(rawQuery.trimStart().slice(1).trimStart());
                    }
                    inputRef.current?.focus();
                  }}
                >
                  <span>
                    {sc.id === 'all'
                      ? t('cmdk.scope_all')
                      : sc.id === 'attention'
                        ? t('cmdk.scope_attention')
                        : sc.id === 'sessions'
                          ? t('cmdk.scope_sessions')
                          : sc.id === 'nodes'
                            ? t('cmdk.scope_nodes')
                            : t('cmdk.scope_actions')}
                  </span>
                  {sc.id === 'attention' && attentionCount > 0 && (
                    <span className="anix-cmdk-scope-count">{attentionCount}</span>
                  )}
                </button>
              );
            })}
          </div>
          <button
            type="button"
            className="anix-icon-btn quiet"
            title="Refresh sessions"
            onClick={() => void onRefreshSessions()}
          >
            <RefreshCw size={13} className={syncProgress ? 'anix-spin' : undefined} />
          </button>
        </div>
      </div>
    </div>
  );
}
