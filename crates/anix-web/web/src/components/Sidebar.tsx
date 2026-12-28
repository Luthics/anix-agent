import { type ReactNode, useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  BarChart3,
  Bot,
  CalendarClock,
  Check,
  CheckCheck,
  ChevronDown,
  ChevronRight,
  Copy,
  Cpu,
  Folder,
  KeyRound,
  Laptop,
  Layers,
  LayoutGrid,
  ListFilter,
  Loader2,
  Mail,
  MessageSquare,
  Monitor,
  Moon,
  MoreHorizontal,
  Network,
  Palette,
  PanelLeft,
  Pin,
  PinOff,
  Plus,
  Puzzle,
  RotateCcw,
  Search,
  Server,
  Settings,
  ShieldCheck,
  SlidersHorizontal,
  SquarePen,
  Sun,
  Trash2,
  Unlink,
  Workflow,
  X,
} from 'lucide-react';
import {
  type ClusterSessionEntry,
  isAutomatedSubsession,
  isSessionNeedsAttention,
  parseIsoMs,
  partitionPriorityFeed,
  sessionPriorityRank,
} from '../hooks/useClusterSessions';
import type { DisplayPrefs } from '../hooks/useDisplayPrefs';
import type { ThemePref } from '../hooks/useTheme';
import { copyTextToClipboard } from '../lib/clipboard';
import {
  cleanPreviewText,
  cleanSessionTitle,
  fmtRelativeTime,
  folderBaseName,
} from '../lib/format';
import { isLightNode, isOnlineWorkbenchGateway } from '../lib/lightNode';
import { useI18n } from '../lib/i18n';
import { renderPluginIcon } from '../lib/pluginIcon';
import {
  formatCtrlDigitShortcut,
  reorderPinnedSidebarNav,
  resolveSidebarNav,
  type SettingsNavView,
  type SidebarNavItem,
  togglePinSidebarNav,
} from '../lib/sidebarNav';
import type { SettingsTab } from './SettingsModal';
import {
  buildSidebarTree,
  EMPTY_PROJECT_ORDER,
  partitionSubagents,
  type ProjectOrderState,
  reorderProjects,
  sessionCompositeId,
} from '../lib/sidebarTree';
import type { GlobalMeshNode, HostInfo, InstalledPluginDto, PluginBadgeDto } from '../types';

export type SidebarViewMode = 'projects' | 'priority';

interface SidebarProps {
  width: number;
  dragging: boolean;
  collapsed: boolean;
  isMobile: boolean;
  mobileOpen: boolean;
  /** On mobile Tier-1 Sessions tab, render inline full-screen list instead of a slide-over drawer. */
  mobileFullPage?: boolean;
  onCloseMobile: () => void;
  onToggleCollapse: () => void;
  activeView: 'chat' | 'bots' | 'schedules' | 'hive' | 'plugin' | 'workflows' | 'tasks' | 'usage';
  onChangeView: (view: 'chat' | 'bots' | 'schedules' | 'hive' | 'workflows' | 'tasks' | 'usage') => void;
  installedPlugins?: InstalledPluginDto[];
  activePluginId?: string | null;
  activePluginMenuId?: string | null;
  pluginBadges?: Record<string, PluginBadgeDto>;
  onSelectPlugin?: (pluginId: string, menuId?: string | null) => void;
  hiveOnlineCount: number;
  activeNodeId: string | null;
  localGatewayId: string;
  gateways: GlobalMeshNode[];
  sidebarNodeScope: string; // '__all__' | gateway ID
  onChangeSidebarNodeScope: (scope: string) => void;
  sidebarViewMode: SidebarViewMode;
  onChangeSidebarViewMode: (mode: SidebarViewMode) => void;
  clusterSessions: ClusterSessionEntry[];
  syncProgress: { done: number; total: number } | null;
  archivedLoading?: boolean;
  onOpenCommandPalette: () => void;
  onSwitchLocalNode: () => void;
  host: HostInfo | null;
  activeSessionId: string | null;
  switchingSessionId: string | null;
  onSelectClusterSession: (hostNodeId: string | null, sessionId: string) => void;
  onOpenNewModal: (cwd?: string, hostNodeId?: string | null) => void;
  onDeleteClusterSession: (hostNodeId: string | null, sessionId: string) => void;
  onDetachClusterSession?: (hostNodeId: string | null, sessionId: string) => void;
  onMarkReadClusterSession?: (hostNodeId: string | null, sessionId: string) => void;
  onMarkAllReadClusterSessions?: (
    targets: Array<{ hostNodeId: string | null; sessionId: string }>,
  ) => void;
  onMarkUnreadClusterSession?: (hostNodeId: string | null, sessionId: string) => void;
  onToast?: (text: string, kind?: 'info' | 'error' | 'success') => void;
  themePref: ThemePref;
  onChangeTheme: (pref: ThemePref) => void;
  onOpenSettings?: (tab?: SettingsTab) => void;
  onOpenSecurity?: () => void;
  activeSettingsSection?: SettingsNavView | null;
  /** Hide top workspace nav & utility footer when Desktop renders the Lark PrimaryRail. */
  hidePrimaryNav?: boolean;
  onSelectBot?: (botId: string, hostNodeId?: string | null) => void;
  displayPrefs: DisplayPrefs;
  onChangeSidebarPinnedNavIds?: (ids: string[] | null) => void;
  activeLightNodeId?: string | null;
  onSelectLightNode?: (nodeId: string) => void;
  /** Toggle back from Directory ("By Node / Project") view to default Pure IM view. */
  onSwitchToImView?: () => void;
  /** Directory view optional filter: include Bot underlying & delegated subagent sessions (default OFF). */
  includeBotInternals?: boolean;
  hiddenBotInternalsCount?: number;
  onToggleIncludeBotInternals?: () => void;
  /** Unified `+` menu option to create a new Always-On Bot directly from directory view. */
  onOpenCreateBot?: (defaultHostNodeId?: string | null) => void;
}

const PINNED_PROJECTS_KEY = 'anix.sidebar.pinnedProjects';
const PROJECT_ORDER_KEY = 'anix.sidebar.projectOrder';
const PINNED_SESSIONS_KEY = 'anix.sidebar.pinnedSessions';
const PRIORITY_SHOW_AUTOMATED_KEY = 'anix.sidebar.priorityShowAutomated';

function loadStringList(key: string): string[] {
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((x): x is string => typeof x === 'string') : [];
  } catch {
    return [];
  }
}

function loadProjectOrder(): ProjectOrderState {
  try {
    const raw = window.localStorage.getItem(PROJECT_ORDER_KEY);
    if (!raw) return EMPTY_PROJECT_ORDER;
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object') return EMPTY_PROJECT_ORDER;
    const order = Array.isArray(parsed.order)
      ? parsed.order.filter((x: unknown): x is string => typeof x === 'string')
      : [];
    const anchoredAt = typeof parsed.anchoredAt === 'string' ? parsed.anchoredAt : '';
    return { order, anchoredAt };
  } catch {
    return EMPTY_PROJECT_ORDER;
  }
}

function saveStorageJson(key: string, value: unknown): void {
  try {
    window.localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // ignore storage quota errors
  }
}

function AnixMark({ size = 20 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <rect width="24" height="24" rx="6.5" fill="currentColor" />
      <path
        d="M12 5.4L17.9 18.2H14.95L13.7 15.35H10.3L9.05 18.2H6.1L12 5.4ZM12 10.4L10.95 13.15H13.05L12 10.4Z"
        fill="var(--anix-alias-label-primary-inverted)"
      />
    </svg>
  );
}

function shortNodeTag(nodeId: string): string {
  return nodeId.length > 14 ? `${nodeId.slice(0, 13)}…` : nodeId;
}

function timeBucketLabel(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return 'Earlier';
  const now = new Date();
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const startOfDay = new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const diffDays = Math.round((startOfToday - startOfDay) / 86_400_000);
  if (diffDays <= 0) return 'Today';
  if (diffDays === 1) return 'Yesterday';
  if (diffDays < 7) {
    return d.toLocaleDateString(undefined, { weekday: 'long' });
  }
  return 'Earlier';
}

export function Sidebar({
  width,
  dragging,
  collapsed,
  isMobile,
  mobileOpen,
  mobileFullPage = false,
  onCloseMobile,
  onToggleCollapse,
  activeView,
  onChangeView,
  installedPlugins = [],
  activePluginId = null,
  activePluginMenuId = null,
  pluginBadges = {},
  onSelectPlugin,
  hiveOnlineCount,
  activeNodeId,
  localGatewayId,
  gateways,
  sidebarNodeScope,
  onChangeSidebarNodeScope,
  sidebarViewMode,
  onChangeSidebarViewMode,
  clusterSessions,
  syncProgress,
  archivedLoading = false,
  onOpenCommandPalette,
  onSwitchLocalNode: _onSwitchLocalNode,
  host,
  activeSessionId,
  switchingSessionId,
  onSelectClusterSession,
  onOpenNewModal,
  onDeleteClusterSession,
  onDetachClusterSession,
  onMarkReadClusterSession,
  onMarkAllReadClusterSessions,
  onMarkUnreadClusterSession,
  onToast,
  themePref,
  onChangeTheme,
  onOpenSettings,
  onOpenSecurity,
  activeSettingsSection = null,
  hidePrimaryNav = false,
  onSelectBot,
  displayPrefs,
  onChangeSidebarPinnedNavIds,
  activeLightNodeId = null,
  onSelectLightNode,
  onSwitchToImView,
  includeBotInternals = false,
  hiddenBotInternalsCount = 0,
  onToggleIncludeBotInternals,
  onOpenCreateBot,
}: SidebarProps) {
  const { t } = useI18n();
  const query = '';
  const [scopeMenuOpen, setScopeMenuOpen] = useState(false);
  const [moreMenuOpen, setMoreMenuOpen] = useState(false);
  const [newMenuOpen, setNewMenuOpen] = useState(false);
  const [draggingNavId, setDraggingNavId] = useState<string | null>(null);
  const [navDropTarget, setNavDropTarget] = useState<{
    id: string;
    position: 'before' | 'after';
  } | null>(null);
  const scopeMenuRef = useRef<HTMLDivElement | null>(null);
  const moreMenuRef = useRef<HTMLDivElement | null>(null);
  const newMenuRef = useRef<HTMLDivElement | null>(null);

  const hostDefaultPinnedNav = host?.default_pinned_nav ?? null;
  const resolvedNav = useMemo(
    () => resolveSidebarNav(installedPlugins, displayPrefs.sidebarPinnedNavIds, hostDefaultPinnedNav),
    [installedPlugins, displayPrefs.sidebarPinnedNavIds, hostDefaultPinnedNav],
  );

  const describeNavItem = (item: SidebarNavItem, iconSize: number) => {
    const pinnedIdx = resolvedNav.pinned.findIndex((p) => p.id === item.id);
    const shortcut = formatCtrlDigitShortcut(pinnedIdx >= 0 && pinnedIdx < 8 ? pinnedIdx + 2 : null);
    const withShortcut = (base: string) => (shortcut ? `${base} (${shortcut})` : base);
    if (item.kind === 'plugin') {
      const rawBadge = pluginBadges[item.id];
      const badgeText = rawBadge?.label
        ? rawBadge.label
        : typeof rawBadge?.count === 'number' && rawBadge.count > 0
          ? rawBadge.count > 99
            ? '99+'
            : String(rawBadge.count)
          : null;
      const badgeDot = Boolean(rawBadge?.dot && !badgeText);
      const badgeTone = rawBadge?.tone || 'danger';
      const defaultMenuId = item.plugin.menus?.[0]?.id ?? null;
      const menuMatches =
        item.menuId === null ||
        activePluginMenuId === item.menuId ||
        (!activePluginMenuId && item.menuId === defaultMenuId);
      return {
        label: item.label,
        title: withShortcut(item.description || t('plugins.open_tip', { name: item.label })),
        icon: renderPluginIcon(item.icon, iconSize),
        isActive: activeView === 'plugin' && activePluginId === item.pluginId && menuMatches,
        badge: badgeText,
        badgeDot,
        badgeTone: badgeText || badgeDot ? badgeTone : null,
        onActivate: () => {
          onSelectPlugin?.(item.pluginId, item.menuId);
          if (isMobile) onCloseMobile();
        },
      };
    }
    if (item.kind === 'bot') {
      const hostHint = !item.isLocal ? ` · ${item.nodeId}` : '';
      return {
        label: item.name,
        title: withShortcut(`${item.name} (@${item.botId}${hostHint})`),
        icon: <Bot size={iconSize} strokeWidth={1.75} />,
        isActive: activeView === 'bots',
        badge: item.pendingRequests > 0 ? String(item.pendingRequests) : null,
        badgeDot: false,
        badgeTone: item.pendingRequests > 0 ? 'warn' : null,
        onActivate: () => {
          onSelectBot?.(item.botId, item.hostNodeId);
          if (isMobile) onCloseMobile();
        },
      };
    }
    if (item.kind === 'settings') {
      const settingsMeta: Record<
        SettingsNavView,
        { label: string; tip: string; icon: ReactNode; open: () => void }
      > = {
        display: {
          label: t('settings.tab_display'),
          tip: t('settings.sub_display'),
          icon: <Palette size={iconSize} strokeWidth={1.75} />,
          open: () => onOpenSettings?.('display'),
        },
        plugins: {
          label: t('settings.tab_plugins'),
          tip: t('settings.sub_plugins'),
          icon: <Puzzle size={iconSize} strokeWidth={1.75} />,
          open: () => onOpenSettings?.('plugins'),
        },
        providers: {
          label: t('settings.tab_providers'),
          tip: t('settings.sub_providers'),
          icon: <KeyRound size={iconSize} strokeWidth={1.75} />,
          open: () => onOpenSettings?.('providers'),
        },
        anix: {
          label: t('settings.tab_anix'),
          tip: t('settings.sub_anix'),
          icon: <Cpu size={iconSize} strokeWidth={1.75} />,
          open: () => onOpenSettings?.('anix'),
        },
        agent: {
          label: t('settings.tab_agent'),
          tip: t('settings.sub_agent'),
          icon: <SlidersHorizontal size={iconSize} strokeWidth={1.75} />,
          open: () => onOpenSettings?.('agent'),
        },
        cluster: {
          label: t('settings.tab_hive'),
          tip: t('settings.sub_cluster'),
          icon: <Network size={iconSize} strokeWidth={1.75} />,
          open: () => onOpenSettings?.('cluster'),
        },
        security: {
          label: t('sidebar.security_label'),
          tip: t('header.security_tip'),
          icon: <ShieldCheck size={iconSize} strokeWidth={1.75} />,
          open: () => onOpenSecurity?.(),
        },
      };
      const sm = settingsMeta[item.section];
      return {
        label: sm.label,
        title: withShortcut(sm.tip),
        icon: sm.icon,
        isActive: activeSettingsSection === item.section,
        badge: null as string | null,
        badgeDot: false,
        badgeTone: null as string | null,
        onActivate: () => {
          sm.open();
          if (isMobile) onCloseMobile();
        },
      };
    }
    switch (item.view) {
      case 'schedules':
        return {
          label: t('nav.schedules'),
          title: withShortcut(t('sidebar.schedules_tip')),
          icon: <CalendarClock size={iconSize} strokeWidth={1.75} />,
          isActive: activeView === 'schedules',
          badge: null as string | null,
          badgeDot: false,
          badgeTone: null as string | null,
          onActivate: () => {
            onChangeView(activeView === 'schedules' ? 'chat' : 'schedules');
            if (isMobile) onCloseMobile();
          },
        };
      case 'hive':
        return {
          label: t('nav.hive'),
          title: withShortcut(t('sidebar.hive_topology_tip', { count: hiveOnlineCount })),
          icon: <Network size={iconSize} strokeWidth={1.75} />,
          isActive: activeView === 'hive',
          badge: hiveOnlineCount > 0 ? String(hiveOnlineCount) : null,
          badgeDot: false,
          badgeTone: null as string | null,
          onActivate: () => {
            onChangeView(activeView === 'hive' ? 'chat' : 'hive');
            if (isMobile) onCloseMobile();
          },
        };
      case 'tasks':
        return {
          label: t('nav.tasks'),
          title: withShortcut(t('sidebar.tasks_tip')),
          icon: <Activity size={iconSize} strokeWidth={1.75} />,
          isActive: activeView === 'tasks',
          badge: null as string | null,
          badgeDot: false,
          badgeTone: null as string | null,
          onActivate: () => {
            onChangeView(activeView === 'tasks' ? 'chat' : 'tasks');
            if (isMobile) onCloseMobile();
          },
        };
      case 'workflows':
        return {
          label: t('nav.workflows'),
          title: withShortcut(t('sidebar.workflows_tip')),
          icon: <Workflow size={iconSize} strokeWidth={1.75} />,
          isActive: activeView === 'workflows',
          badge: null as string | null,
          badgeDot: false,
          badgeTone: null as string | null,
          onActivate: () => {
            onChangeView(activeView === 'workflows' ? 'chat' : 'workflows');
            if (isMobile) onCloseMobile();
          },
        };
      case 'usage':
        return {
          label: t('nav.usage'),
          title: withShortcut(t('sidebar.usage_analytics_tip')),
          icon: <BarChart3 size={iconSize} strokeWidth={1.75} />,
          isActive: activeView === 'usage',
          badge: null as string | null,
          badgeDot: false,
          badgeTone: null as string | null,
          onActivate: () => {
            onChangeView(activeView === 'usage' ? 'chat' : 'usage');
            if (isMobile) onCloseMobile();
          },
        };
    }
  };

  const handleTogglePinNav = (id: string) => {
    if (!onChangeSidebarPinnedNavIds) return;
    onChangeSidebarPinnedNavIds(
      togglePinSidebarNav(installedPlugins, displayPrefs.sidebarPinnedNavIds, id, hostDefaultPinnedNav),
    );
  };

  const handleNavDrop = (targetId: string, position: 'before' | 'after') => {
    if (!draggingNavId || !onChangeSidebarPinnedNavIds) return;
    onChangeSidebarPinnedNavIds(
      reorderPinnedSidebarNav(
        installedPlugins,
        displayPrefs.sidebarPinnedNavIds,
        draggingNavId,
        targetId,
        position,
        hostDefaultPinnedNav,
      ),
    );
    setDraggingNavId(null);
    setNavDropTarget(null);
  };

  useEffect(() => {
    if (!scopeMenuOpen && !moreMenuOpen && !newMenuOpen) return;
    const onDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (scopeMenuOpen && scopeMenuRef.current && !scopeMenuRef.current.contains(target)) {
        setScopeMenuOpen(false);
      }
      if (moreMenuOpen && moreMenuRef.current && !moreMenuRef.current.contains(target)) {
        setMoreMenuOpen(false);
      }
      if (newMenuOpen && newMenuRef.current && !newMenuRef.current.contains(target)) {
        setNewMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        setScopeMenuOpen(false);
        setMoreMenuOpen(false);
        setNewMenuOpen(false);
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [scopeMenuOpen, moreMenuOpen, newMenuOpen]);
  const [, setTimeTick] = useState(0);
  useEffect(() => {
    const id = window.setInterval(() => setTimeTick((n) => (n + 1) % 10000), 30_000);
    return () => window.clearInterval(id);
  }, []);
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});
  const [automatedExpanded, setAutomatedExpanded] = useState(false);
  const [parentExpandOverrides, setParentExpandOverrides] = useState<Record<string, boolean>>({});
  const [expandedIdleParents, setExpandedIdleParents] = useState<Record<string, boolean>>({});
  const [expandedProjects, setExpandedProjects] = useState<Record<string, boolean>>({});
  const [pinnedProjects, setPinnedProjects] = useState<string[]>(() =>
    loadStringList(PINNED_PROJECTS_KEY),
  );
  const [projectOrder, setProjectOrder] = useState<ProjectOrderState>(() => loadProjectOrder());
  const [pinnedSessions, setPinnedSessions] = useState<string[]>(() =>
    loadStringList(PINNED_SESSIONS_KEY),
  );
  const [priorityShowAutomated, setPriorityShowAutomated] = useState<boolean>(() => {
    try {
      return window.localStorage.getItem(PRIORITY_SHOW_AUTOMATED_KEY) === '1';
    } catch {
      return false;
    }
  });
  const [stickyAttentionKey, setStickyAttentionKey] = useState<string | null>(null);
  const [draggingProjectKey, setDraggingProjectKey] = useState<string | null>(null);
  const [dropTarget, setDropTarget] = useState<{
    pinKey: string;
    position: 'before' | 'after';
  } | null>(null);
  const [openMenuKey, setOpenMenuKey] = useState<string | null>(null);
  const menuContainerRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!openMenuKey) return;
    const onDown = (e: MouseEvent) => {
      if (menuContainerRef.current && !menuContainerRef.current.contains(e.target as Node)) {
        setOpenMenuKey(null);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpenMenuKey(null);
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [openMenuKey]);

  const togglePinProject = (pinKey: string, legacyCwd?: string) => {
    setPinnedProjects((prev) => {
      const hasAny = prev.includes(pinKey) || Boolean(legacyCwd && prev.includes(legacyCwd));
      const next = hasAny
        ? prev.filter((x) => x !== pinKey && x !== legacyCwd)
        : [pinKey, ...prev];
      saveStorageJson(PINNED_PROJECTS_KEY, next);
      return next;
    });
  };

  const resetProjectOrder = () => {
    setProjectOrder(EMPTY_PROJECT_ORDER);
    saveStorageJson(PROJECT_ORDER_KEY, EMPTY_PROJECT_ORDER);
  };

  const togglePinSession = (compositeId: string) => {
    setPinnedSessions((prev) => {
      const next = prev.includes(compositeId)
        ? prev.filter((x) => x !== compositeId)
        : [compositeId, ...prev];
      saveStorageJson(PINNED_SESSIONS_KEY, next);
      return next;
    });
  };

  const pinnedSessionSet = useMemo(() => new Set(pinnedSessions), [pinnedSessions]);

  // Online workbench-capable gateways available for the top node scope switcher.
  const workbenchGateways = useMemo(() => {
    return gateways
      .filter((g) => isOnlineWorkbenchGateway(g))
      .sort((a, b) => {
        if (a.is_local !== b.is_local) return a.is_local ? -1 : 1;
        return a.id.localeCompare(b.id);
      });
  }, [gateways]);

  const showNodeScopeBar = workbenchGateways.length > 1 || activeNodeId !== null;
  const effectiveNodeScope = useMemo(() => {
    if (sidebarNodeScope === '__all__' && workbenchGateways.length > 1) return '__all__';
    if (
      sidebarNodeScope !== '__all__' &&
      workbenchGateways.some((g) => g.id === sidebarNodeScope)
    ) {
      return sidebarNodeScope;
    }
    return activeNodeId ?? localGatewayId;
  }, [sidebarNodeScope, workbenchGateways, activeNodeId, localGatewayId]);
  const isAllNodesScope = effectiveNodeScope === '__all__';

  // IoT / Light devices shown as fixed 1-folder + 1-conversation entries in the sidebar.
  const visibleIotNodes = useMemo(() => {
    if (showNodeScopeBar && !isAllNodesScope) return [];
    const tokens = query
      .trim()
      .toLowerCase()
      .split(/\s+/)
      .filter(Boolean);
    return gateways
      .filter((g) => isLightNode(g))
      .filter((g) => {
        if (tokens.length === 0) return true;
        const hay = [
          g.id,
          g.os ?? '',
          g.arch ?? '',
          g.labels?.chip ?? '',
          g.labels?.runtime ?? '',
          ...(g.capabilities ?? []),
          'iot',
          'esp',
          'device',
        ]
          .join(' ')
          .toLowerCase();
        return tokens.every((t) => hay.includes(t));
      })
      .sort((a, b) => {
        if (a.online !== b.online) return a.online ? -1 : 1;
        return a.id.localeCompare(b.id);
      });
  }, [gateways, showNodeScopeBar, isAllNodesScope, query]);

  // Scope-filtered sessions (All online workbench nodes OR one specific machine).
  const scopedEntries = useMemo(() => {
    if (isAllNodesScope) return clusterSessions;
    return clusterSessions.filter((e) => e.nodeId === effectiveNodeScope);
  }, [clusterSessions, isAllNodesScope, effectiveNodeScope]);

  // Search-filtered entries (matches title, preview, node, cwd, profile, worktree branch).
  const filteredEntries = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return scopedEntries;
    const tokens = q.split(/\s+/).filter(Boolean);
    return scopedEntries.filter((e) => {
      const s = e.session;
      const hay = [
        s.title,
        s.last_preview ?? '',
        s.active_activity ?? '',
        s.id,
        s.cwd,
        e.nodeId,
        s.acp_profile ?? '',
        s.model ?? '',
        s.worktree_branch ?? '',
        s.source ?? '',
      ]
        .join(' ')
        .toLowerCase();
      return tokens.every((t) => hay.includes(t));
    });
  }, [scopedEntries, query]);

  // Live priority count across the active node scope (shown on the Priority toggle icon).
  // Excludes routine automated subagent/workflow completions unless blocked on approval/elicitation.
  const priorityCount = useMemo(
    () =>
      scopedEntries.filter((e) => {
        const s = e.session;
        if (isSessionNeedsAttention(s, priorityShowAutomated)) return true;
        return Boolean(s.is_busy && (priorityShowAutomated || !isAutomatedSubsession(s)));
      }).length,
    [scopedEntries, priorityShowAutomated],
  );

  // Project Tree grouping (projects by max(created_at) + manual drag order; sessions by updated_at + pin).
  const { workspaceGroups, childrenByRoot, automatedEntries } = useMemo(
    () =>
      buildSidebarTree({
        entries: filteredEntries,
        pinnedProjects,
        projectOrder,
        pinnedSessions,
        isAllNodesScope,
        activeNodeId,
        localFallbackCwd: host?.cwd,
      }),
    [
      filteredEntries,
      host?.cwd,
      pinnedProjects,
      projectOrder,
      pinnedSessions,
      isAllNodesScope,
      activeNodeId,
    ],
  );

  // Freeze each Priority session's intra-tier sort timestamp while it remains in the same
  // priority tier (`approval` / `elicitation` / `unread` / `running`). Without this, `updated_at`
  // ticks every ~15s on concurrent running sessions and causes top cards to constantly swap order.
  const priorityStableKeyRef = useRef<Map<string, { rank: number; sortMs: number }>>(new Map());
  const priorityStableOrder = useMemo(() => {
    const prev = priorityStableKeyRef.current;
    const next = new Map<string, { rank: number; sortMs: number }>();
    for (const entry of clusterSessions) {
      const rank = sessionPriorityRank(entry.session);
      if (rank <= 0) continue;
      const compositeId = `${entry.nodeId}:${entry.session.id}`;
      const existing = prev.get(compositeId);
      if (existing && existing.rank === rank) {
        next.set(compositeId, existing);
      } else {
        next.set(compositeId, { rank, sortMs: parseIsoMs(entry.session.updated_at) });
      }
    }
    priorityStableKeyRef.current = next;
    return next;
  }, [clusterSessions]);

  const activeCompositeId = useMemo(() => {
    const targetId = switchingSessionId ?? activeSessionId;
    if (!targetId) return null;
    const node = activeNodeId ?? localGatewayId;
    return `${node}:${targetId}`;
  }, [activeNodeId, activeSessionId, localGatewayId, switchingSessionId]);

  useEffect(() => {
    if (sidebarViewMode !== 'priority') {
      setStickyAttentionKey(null);
    }
  }, [sidebarViewMode]);

  const togglePriorityShowAutomated = () => {
    setPriorityShowAutomated((prev) => {
      const next = !prev;
      try {
        window.localStorage.setItem(PRIORITY_SHOW_AUTOMATED_KEY, next ? '1' : '0');
      } catch {
        // ignore storage failures
      }
      return next;
    });
  };

  // Priority / Triage feed data (Needs Attention, Pinned, Running, chronological time buckets).
  const priorityFeed = useMemo(
    () =>
      partitionPriorityFeed({
        entries: filteredEntries,
        pinnedSessionSet,
        showAutomated: priorityShowAutomated,
        activeCompositeId,
        stickyAttentionKey,
        stableOrder: priorityStableOrder,
        timeBucketLabel,
      }),
    [
      filteredEntries,
      pinnedSessionSet,
      priorityShowAutomated,
      activeCompositeId,
      stickyAttentionKey,
      priorityStableOrder,
    ],
  );

  const isEntryActive = (entry: ClusterSessionEntry) => {
    const sameHost = entry.hostNodeId === activeNodeId;
    if (!sameHost) return false;
    return entry.session.id === activeSessionId || entry.session.id === switchingSessionId;
  };

  const renderSessionNode = (
    entry: ClusterSessionEntry,
    isChild = false,
  ): ReactNode => {
    const s = entry.session;
    const compositeId = `${entry.nodeId}:${s.id}`;
    const children = isChild ? [] : (childrenByRoot.get(compositeId) ?? []);
    const hasChildren = children.length > 0;
    const hasSearchQuery = query.trim().length > 0;
    const subState = hasChildren
      ? partitionSubagents({
          children,
          manualExpanded: parentExpandOverrides[compositeId],
          showAllIdle: Boolean(expandedIdleParents[compositeId]),
          hasSearchQuery,
          activeNodeId,
          activeSessionId,
          switchingSessionId,
        })
      : null;

    const isSelected = isEntryActive(entry);
    const isUnread = Boolean(s.has_unread) && !s.is_busy;
    const isPinnedSession = !isChild && pinnedSessionSet.has(compositeId);
    const hasParentBinding = Boolean(s.parent_session_id || s.delegated_by);
    const isDelegated = isChild || hasParentBinding;
    const showSubBadge =
      s.workspace_mode === 'worktree' || (!isChild && isDelegated);
    const cleanTitle = cleanSessionTitle(s.title);
    const tooltipLines = [
      s.title,
      `Node: ${entry.nodeId}${entry.isLocal ? ' (local)' : ''}`,
      isUnread ? 'Unread reply' : null,
      s.draft_preview ? `Draft: ${s.draft_preview}` : null,
      s.last_preview ? `Latest: ${s.last_preview}` : null,
      s.parent_session_id ? `Parent: ${s.parent_session_id}` : null,
      s.workspace_mode || s.policy
        ? [
            s.workspace_mode ? `Workspace: ${s.workspace_mode}` : null,
            s.policy ? `Policy: ${s.policy}` : null,
          ]
            .filter(Boolean)
            .join(' · ')
        : null,
      s.worktree_branch ? `Branch: ${s.worktree_branch}` : null,
      s.source ? `Source: ${s.source}` : null,
      s.model ? `Model: ${s.model}` : null,
      s.import_source ? `Imported static WAL (${s.import_source})` : null,
      s.cwd,
    ].filter(Boolean);

    const toggleParentExpand = (e: React.MouseEvent) => {
      e.stopPropagation();
      const nextExpanded = !(subState?.isExpanded ?? false);
      setParentExpandOverrides((prev) => ({ ...prev, [compositeId]: nextExpanded }));
      if (!nextExpanded) {
        setExpandedIdleParents((prev) => {
          if (!prev[compositeId]) return prev;
          const next = { ...prev };
          delete next[compositeId];
          return next;
        });
      }
    };

    return (
      <div
        key={compositeId}
        className={isChild ? 'anix-session-tree-node child' : 'anix-session-tree-node'}
      >
        <div
          className={`anix-session-row${isSelected ? ' selected' : ''}${isUnread ? ' unread' : ''}${isPinnedSession ? ' pinned' : ''}${isChild ? ' child' : ''}${hasChildren ? ' has-children' : ''}`}
          onClick={() => {
            onSelectClusterSession(entry.hostNodeId, s.id);
            if (isMobile) onCloseMobile();
          }}
          title={tooltipLines.join('\n')}
        >
          {hasChildren && subState && (
            <button
              type="button"
              className="anix-tree-caret-btn"
              title={
                subState.isExpanded
                  ? 'Collapse subagents'
                  : `Expand ${children.length} subagent${children.length === 1 ? '' : 's'}`
              }
              onClick={toggleParentExpand}
            >
              <ChevronRight
                size={12}
                style={{
                  transform: subState.isExpanded ? 'rotate(90deg)' : 'rotate(0deg)',
                  transition: 'transform 120ms ease',
                }}
              />
            </button>
          )}

          <span className="anix-session-title">{cleanTitle}</span>

          {s.draft_preview && (
            <span
              className="anix-draft-chip"
              title={`${t('sidebar.draft_prefix')} ${s.draft_preview}`}
            >
              {t('sidebar.draft_badge')}
            </span>
          )}

          {hasChildren && subState && !subState.isExpanded && (
            <button
              type="button"
              className={`anix-sub-count-chip${subState.liveCount > 0 ? ' live' : ''}`}
              title={
                subState.liveCount > 0
                  ? `${subState.liveCount} active of ${children.length} subagents — click to expand`
                  : `${children.length} subagent${children.length === 1 ? '' : 's'} — click to expand`
              }
              onClick={toggleParentExpand}
            >
              {subState.liveCount > 0 ? `${subState.liveCount}/${children.length}` : children.length}
            </button>
          )}

          {showSubBadge && (
            <span
              className={`anix-sub-chip${s.workspace_mode === 'worktree' ? ' wt' : ''}`}
              title={
                s.worktree_branch
                  ? `Isolated worktree (${s.worktree_branch})`
                  : 'Delegated subagent session'
              }
            >
              {s.workspace_mode === 'worktree' ? 'wt' : 'sub'}
            </span>
          )}

          {!showSubBadge && s.source && (
            <span className="anix-sub-chip" title={`Source: ${s.source}`}>
              {s.source.length > 14 ? `${s.source.slice(0, 13)}…` : s.source}
            </span>
          )}

          {displayPrefs.sidebarShowAcpChip &&
            (s.acp_profile ? (
              <span className="anix-acp-chip" title={`Live ACP (${s.acp_profile})`}>
                {s.acp_profile}
              </span>
            ) : s.import_source ? (
              <span
                className="anix-import-chip"
                title={`Static WAL snapshot imported from ${s.import_source}`}
              >
                import
              </span>
            ) : null)}

          {isPinnedSession && (
            <Pin
              size={10.5}
              className="anix-session-pin-icon"
              aria-label="Pinned session"
            />
          )}

          {displayPrefs.sidebarShowTimestamps && (
            <span className="anix-session-time">{fmtRelativeTime(s.updated_at)}</span>
          )}

          {(s.has_pending_approval || s.has_pending_elicitation || s.is_busy || isUnread) && (
            <span className="anix-session-status-end">
              <span
                className={`anix-state-dot ${
                  s.has_pending_approval
                    ? 'approval'
                    : s.has_pending_elicitation
                      ? 'elicitation'
                      : s.is_busy
                        ? 'busy'
                        : 'unread'
                }`}
                title={
                  s.has_pending_approval
                    ? 'Pending approval'
                    : s.has_pending_elicitation
                      ? 'Waiting for input'
                      : s.is_busy
                        ? 'Running'
                        : 'Unread reply'
                }
              />
            </span>
          )}

          {(!isChild ||
            !isSelected ||
            (hasParentBinding && Boolean(onDetachClusterSession)) ||
            (!isUnread && Boolean(onMarkUnreadClusterSession))) && (
            <span className="anix-session-actions">
              {!isUnread && onMarkUnreadClusterSession && (
                <button
                  type="button"
                  className="anix-row-action-btn"
                  title={t('sidebar.mark_unread')}
                  onClick={(e) => {
                    e.stopPropagation();
                    onMarkUnreadClusterSession(entry.hostNodeId, s.id);
                  }}
                >
                  <Mail size={12.5} />
                </button>
              )}
              {hasParentBinding && onDetachClusterSession && (
                <button
                  type="button"
                  className="anix-row-action-btn"
                  title="Detach from parent (make standalone session & stop parent wakeups)"
                  onClick={(e) => {
                    e.stopPropagation();
                    onDetachClusterSession(entry.hostNodeId, s.id);
                  }}
                >
                  <Unlink size={12.5} />
                </button>
              )}
              {!isChild && (
                <button
                  type="button"
                  className={`anix-row-action-btn${isPinnedSession ? ' active-pin' : ''}`}
                  title={isPinnedSession ? 'Unpin session' : 'Pin session to top of folder'}
                  onClick={(e) => {
                    e.stopPropagation();
                    togglePinSession(compositeId);
                  }}
                >
                  {isPinnedSession ? <PinOff size={12.5} /> : <Pin size={12.5} />}
                </button>
              )}
              {!isSelected && (
                <button
                  type="button"
                  className="anix-row-action-btn danger"
                  title={t('sidebar.delete_session')}
                  onClick={(e) => {
                    e.stopPropagation();
                    if (
                      window.confirm(
                        t('sidebar.confirm_delete_session', {
                          title: cleanTitle,
                          node: entry.nodeId,
                        }),
                      )
                    ) {
                      onDeleteClusterSession(entry.hostNodeId, s.id);
                    }
                  }}
                >
                  <Trash2 size={13} />
                </button>
              )}
            </span>
          )}
        </div>

        {hasChildren && subState && subState.isExpanded && (
          <div className="anix-session-children">
            {subState.visibleChildren.map((child) => renderSessionNode(child, true))}
            {subState.hiddenIdleCount > 0 && (
              <button
                type="button"
                className="anix-sub-more-btn"
                onClick={(e) => {
                  e.stopPropagation();
                  setExpandedIdleParents((prev) => ({ ...prev, [compositeId]: true }));
                }}
              >
                {subState.visibleChildren.length > 0
                  ? `Show ${subState.hiddenIdleCount} older subagent${subState.hiddenIdleCount === 1 ? '' : 's'}`
                  : `Show ${subState.hiddenIdleCount} completed subagent${subState.hiddenIdleCount === 1 ? '' : 's'}`}
              </button>
            )}
            {Boolean(expandedIdleParents[compositeId]) && children.length > 4 && !hasSearchQuery && (
              <button
                type="button"
                className="anix-sub-more-btn"
                onClick={(e) => {
                  e.stopPropagation();
                  setExpandedIdleParents((prev) => ({ ...prev, [compositeId]: false }));
                }}
              >
                Show fewer
              </button>
            )}
          </div>
        )}
      </div>
    );
  };

  const renderTriageCard = (
    entry: ClusterSessionEntry,
    sectionKind: 'attention' | 'pinned' | 'running' | 'recent',
  ) => {
    const s = entry.session;
    const compositeId = `${entry.nodeId}:${s.id}`;
    const isSelected = isEntryActive(entry);
    const isPinnedSession = pinnedSessionSet.has(compositeId);
    const isAuto = isAutomatedSubsession(s);
    const hasParentBinding = Boolean(s.parent_session_id?.trim());
    const isUnread = Boolean(s.has_unread) && !s.is_busy;
    const showUnreadDot = isUnread && (priorityShowAutomated || !isAuto);
    const cleanTitle = cleanSessionTitle(s.title);
    const folder = folderBaseName(s.cwd);
    const statusKind = s.has_pending_approval
      ? 'approval'
      : s.has_pending_elicitation
        ? 'elicitation'
        : s.is_busy
          ? 'busy'
          : showUnreadDot
            ? 'unread'
            : null;
    const cleanedReply = cleanPreviewText(s.last_preview);
    const draftSnippet = s.draft_preview?.trim() || null;
    let previewTone: 'default' | 'running' | 'approval' | 'elicitation' | 'draft' | 'muted' =
      'default';
    let previewText: string;
    if (s.has_pending_approval) {
      previewTone = 'approval';
      previewText = s.active_activity || 'Waiting for tool approval…';
    } else if (s.has_pending_elicitation) {
      previewTone = 'elicitation';
      previewText = s.active_activity || 'Waiting for your input…';
    } else if (s.is_busy) {
      previewTone = 'running';
      previewText = s.active_activity || 'Running…';
    } else if (draftSnippet) {
      previewTone = 'draft';
      previewText = draftSnippet;
    } else if (cleanedReply) {
      previewText = cleanedReply;
    } else {
      previewTone = 'muted';
      previewText = s.model
        ? `${s.acp_profile ? `acp:${s.acp_profile} · ` : ''}${s.model}`
        : 'No replies yet';
    }

    const isPrioritySection = sectionKind === 'attention' || sectionKind === 'running';
    const isCompactCard = sectionKind === 'recent' || sectionKind === 'pinned';

    const handleSelect = () => {
      if (sectionKind === 'attention') {
        setStickyAttentionKey(compositeId);
      } else {
        setStickyAttentionKey(null);
      }
      onSelectClusterSession(entry.hostNodeId, s.id);
      if (isMobile) onCloseMobile();
    };

    return (
      <div
        key={compositeId}
        role="button"
        tabIndex={0}
        className={`anix-triage-card${isSelected ? ' selected' : ''}${isPrioritySection ? ' priority' : ''}${isCompactCard ? ' compact' : ''}`}
        onClick={handleSelect}
        onKeyDown={(e) => {
          if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            handleSelect();
          }
        }}
        title={[
          s.title,
          `Node: ${entry.nodeId}${entry.isLocal ? ' (local)' : ''}`,
          s.cwd,
          s.active_activity || cleanedReply || null,
        ]
          .filter(Boolean)
          .join('\n')}
      >
        <div className="anix-triage-top">
          {isPinnedSession && (
            <Pin size={10.5} className="anix-session-pin-icon" aria-label={t('sidebar.pin_session')} />
          )}
          {isAuto && (
            <span className="anix-triage-sub-tag" title={s.delegated_by || 'subagent'}>
              {t('sidebar.sub_badge')}
            </span>
          )}
          <span className="anix-triage-title">{cleanTitle}</span>
          <span className="anix-triage-right">
            {statusKind === 'busy' ? (
              <Loader2
                size={12}
                className="anix-spin anix-triage-spin"
                aria-label="Running"
              />
            ) : (
              statusKind && (
                <span
                  className={`anix-triage-dot ${statusKind}`}
                  title={
                    statusKind === 'approval'
                      ? 'Pending approval'
                      : statusKind === 'elicitation'
                        ? 'Waiting for input'
                        : 'Unread reply'
                  }
                />
              )
            )}
          </span>
          <span className="anix-triage-actions">
            {isUnread && onMarkReadClusterSession && (
              <button
                type="button"
                className="anix-row-action-btn"
                title={t('sidebar.mark_read')}
                onClick={(e) => {
                  e.stopPropagation();
                  if (stickyAttentionKey === compositeId) setStickyAttentionKey(null);
                  onMarkReadClusterSession(entry.hostNodeId, s.id);
                }}
              >
                <Check size={12.5} />
              </button>
            )}
            {!isUnread && !s.is_busy && onMarkUnreadClusterSession && (
              <button
                type="button"
                className="anix-row-action-btn"
                title={t('sidebar.mark_unread')}
                onClick={(e) => {
                  e.stopPropagation();
                  onMarkUnreadClusterSession(entry.hostNodeId, s.id);
                }}
              >
                <Mail size={12.5} />
              </button>
            )}
            <button
              type="button"
              className={`anix-row-action-btn${isPinnedSession ? ' active-pin' : ''}`}
              title={isPinnedSession ? t('sidebar.unpin_session') : t('sidebar.pin_session')}
              onClick={(e) => {
                e.stopPropagation();
                togglePinSession(compositeId);
              }}
            >
              {isPinnedSession ? <PinOff size={12.5} /> : <Pin size={12.5} />}
            </button>
            {hasParentBinding && onDetachClusterSession && (
              <button
                type="button"
                className="anix-row-action-btn"
                title={t('sidebar.detach_session')}
                onClick={(e) => {
                  e.stopPropagation();
                  onDetachClusterSession(entry.hostNodeId, s.id);
                }}
              >
                <Unlink size={12.5} />
              </button>
            )}
            {!isSelected && (
              <button
                type="button"
                className="anix-row-action-btn danger"
                title={t('sidebar.delete_session')}
                onClick={(e) => {
                  e.stopPropagation();
                  if (
                    window.confirm(
                      t('sidebar.confirm_delete_session', {
                        title: cleanTitle,
                        node: entry.nodeId,
                      }),
                    )
                  ) {
                    if (stickyAttentionKey === compositeId) setStickyAttentionKey(null);
                    onDeleteClusterSession(entry.hostNodeId, s.id);
                  }
                }}
              >
                <Trash2 size={12.5} />
              </button>
            )}
          </span>
        </div>

        <div className={`anix-triage-preview tone-${previewTone}`}>
          {previewTone === 'draft' && (
            <span className="anix-draft-prefix">{t('sidebar.draft_prefix')}</span>
          )}
          {previewText}
        </div>

        <div className="anix-triage-meta">
          <span className="anix-triage-meta-loc">
            {isAllNodesScope && (
              <span className="anix-triage-node" title={entry.nodeId}>
                {shortNodeTag(entry.nodeId)}
              </span>
            )}
            <span className="anix-triage-meta-folder" title={s.cwd}>
              {folder}
            </span>
          </span>
          <span className="anix-triage-meta-right">
            {s.has_pending_approval && <span className="anix-triage-pill error">{t('sidebar.pill_approval')}</span>}
            {!s.has_pending_approval && s.has_pending_elicitation && (
              <span className="anix-triage-pill warn">{t('sidebar.pill_input')}</span>
            )}
            {!s.has_pending_approval && !s.has_pending_elicitation && s.is_busy && (
              <span className="anix-triage-pill success">{t('sidebar.pill_running')}</span>
            )}
            <span className="anix-triage-time">{fmtRelativeTime(s.updated_at)}</span>
          </span>
        </div>
      </div>
    );
  };

  const cycleTheme = () => {
    const order: ThemePref[] = ['light', 'dark', 'system'];
    const next = order[(order.indexOf(themePref) + 1) % order.length];
    onChangeTheme(next);
  };

  if (collapsed && !isMobile) {
    if (hidePrimaryNav) return null;
    return (
      <aside className="anix-sidebar collapsed">
        <div className="anix-logo-row">
          <button
            type="button"
            className="anix-rail-btn anix-rail-toggle"
            title={t('sidebar.expand')}
            onClick={onToggleCollapse}
          >
            <span className="anix-rail-mark">
              <AnixMark size={22} />
            </span>
            <span className="anix-rail-expand">
              <PanelLeft size={18} />
            </span>
          </button>
        </div>

        <button
          type="button"
          className={`anix-rail-btn${activeView === 'chat' ? ' active' : ''}`}
          title={t('sidebar.chat_workbench_tip')}
          onClick={() => onChangeView('chat')}
        >
          <MessageSquare size={17} />
        </button>

        {resolvedNav.pinned.map((item) => {
          const meta = describeNavItem(item, 17);
          return (
            <button
              key={item.id}
              type="button"
              className={`anix-rail-btn${meta.isActive ? ' active' : ''}`}
              title={meta.title}
              style={{ marginTop: 4, position: 'relative' }}
              onClick={meta.onActivate}
            >
              {meta.icon}
              {(meta.badgeTone !== null) && (
                <span className={`anix-rail-badge-dot tone-${meta.badgeTone}`} aria-hidden="true" />
              )}
            </button>
          );
        })}

        {resolvedNav.overflow.length > 0 && (
          <>
            <div className="anix-rail-sep" aria-hidden="true" />
            {resolvedNav.overflow.map((item) => {
              const meta = describeNavItem(item, 16);
              return (
                <button
                  key={item.id}
                  type="button"
                  className={`anix-rail-btn anix-rail-btn-overflow${meta.isActive ? ' active' : ''}`}
                  title={meta.title}
                  style={{ marginTop: 4 }}
                  onClick={meta.onActivate}
                >
                  {meta.icon}
                </button>
              );
            })}
          </>
        )}

        <button
          type="button"
          className="anix-rail-btn"
          title={t('new_session.title')}
          style={{ marginTop: 8 }}
          onClick={() => {
            onChangeView('chat');
            onOpenNewModal();
            if (isMobile) onCloseMobile();
          }}
        >
          <SquarePen size={17} />
        </button>

        <button
          type="button"
          className="anix-rail-btn"
          title={t('sidebar.command_palette_tip')}
          style={{ marginTop: 4 }}
          onClick={onOpenCommandPalette}
        >
          <Search size={17} />
        </button>

        <div style={{ flex: 1 }} />

        {onOpenSettings && (
          <button
            type="button"
            className="anix-rail-btn"
            title={t('header.settings_tip')}
            onClick={() => onOpenSettings()}
          >
            <Settings size={16} />
          </button>
        )}

        {onOpenSecurity && (
          <button
            type="button"
            className="anix-rail-btn"
            title={t('header.security_tip')}
            style={{ marginTop: 2 }}
            onClick={onOpenSecurity}
          >
            <ShieldCheck size={16} />
          </button>
        )}

        <button
          type="button"
          className="anix-rail-btn"
          title={t('sidebar.appearance_cycle', {
            theme:
              themePref === 'light'
                ? t('sidebar.theme_light')
                : themePref === 'dark'
                  ? t('sidebar.theme_dark')
                  : t('sidebar.theme_auto'),
          })}
          style={{ marginTop: 2 }}
          onClick={cycleTheme}
        >
          {themePref === 'light' ? (
            <Sun size={16} />
          ) : themePref === 'dark' ? (
            <Moon size={16} />
          ) : (
            <Monitor size={16} />
          )}
        </button>
      </aside>
    );
  }

  const moreHasActive = resolvedNav.overflow.some((item) => describeNavItem(item, 14).isActive);
  const moreHasAlert = resolvedNav.overflow.some(
    (item) => describeNavItem(item, 14).badgeTone !== null,
  );
  const scopeTitle =
    !showNodeScopeBar || isAllNodesScope
      ? mobileFullPage && isMobile
        ? t('nav.chat')
        : 'Anix'
      : effectiveNodeScope === localGatewayId
        ? mobileFullPage && isMobile
          ? t('nav.chat')
          : 'Anix'
        : shortNodeTag(effectiveNodeScope);

  return (
    <>
      {isMobile && !mobileFullPage && mobileOpen && (
        <div className="anix-mobile-backdrop" onClick={onCloseMobile} aria-hidden="true" />
      )}
      <aside
        data-testid={isMobile && mobileFullPage ? 'mobile-sessions-view' : undefined}
        className={`anix-sidebar${dragging ? ' dragging' : ''}${
          isMobile
            ? mobileFullPage
              ? ' mobile-full'
              : ` mobile-drawer${mobileOpen ? ' open' : ''}`
            : ''
        }`}
        style={isMobile ? undefined : { width }}
      >
        {/* Top Row — ChatGPT Desktop style: [Anix ∨] on left, [≡] [🔍] [◧] on right */}
        <div className="anix-logo-row">
          <div className="anix-scope-anchor" ref={scopeMenuRef}>
            {showNodeScopeBar ? (
              <button
                type="button"
                className={`anix-scope-trigger${scopeMenuOpen ? ' open' : ''}${
                  !isAllNodesScope && effectiveNodeScope !== localGatewayId ? ' remote' : ''
                }`}
                aria-expanded={scopeMenuOpen}
                aria-haspopup="menu"
                title={
                  host
                    ? `${t('sidebar.node_scope_tip')} · Anix v${host.version}`
                    : t('sidebar.node_scope_tip')
                }
                onClick={() => setScopeMenuOpen((v) => !v)}
              >
                <span className="anix-brand-name">{scopeTitle}</span>
                {syncProgress ? (
                  <Loader2
                    size={12}
                    className="anix-spin anix-scope-caret"
                    aria-label={`Syncing ${syncProgress.done}/${syncProgress.total} nodes`}
                  />
                ) : (
                  <ChevronDown size={13} className="anix-scope-caret" aria-hidden="true" />
                )}
              </button>
            ) : (
              <div className="anix-brand" title={host ? `Anix v${host.version}` : 'Anix'}>
                <span className="anix-brand-name">
                  {(mobileFullPage && isMobile) || onSwitchToImView ? t('nav.chat') : 'Anix'}
                </span>
              </div>
            )}

            {scopeMenuOpen && showNodeScopeBar && (
              <div className="anix-sidebar-popover" role="menu">
                {workbenchGateways.length > 1 && (
                  <button
                    type="button"
                    role="menuitem"
                    className={`anix-sidebar-pop-item${isAllNodesScope ? ' active' : ''}`}
                    onClick={() => {
                      onChangeSidebarNodeScope('__all__');
                      setScopeMenuOpen(false);
                    }}
                  >
                    <Layers size={13.5} />
                    <span>{t('sidebar.all_nodes_online', { count: workbenchGateways.length })}</span>
                    {isAllNodesScope && <Check size={13} className="anix-sidebar-pop-check" />}
                  </button>
                )}
                {workbenchGateways.map((gw) => {
                  const selected = !isAllNodesScope && effectiveNodeScope === gw.id;
                  return (
                    <button
                      key={gw.id}
                      type="button"
                      role="menuitem"
                      className={`anix-sidebar-pop-item${selected ? ' active' : ''}`}
                      onClick={() => {
                        onChangeSidebarNodeScope(gw.id);
                        setScopeMenuOpen(false);
                      }}
                    >
                      {gw.is_local ? <Laptop size={13.5} /> : <Server size={13.5} />}
                      <span>
                        {gw.is_local ? `${gw.id} (${t('common.this_computer')})` : gw.id}
                      </span>
                      {selected && <Check size={13} className="anix-sidebar-pop-check" />}
                    </button>
                  );
                })}
              </div>
            )}
          </div>

          <div className="anix-logo-actions">
            <button
              type="button"
              className={`anix-triage-toggle-btn${sidebarViewMode === 'priority' ? ' active' : ''}`}
              title={
                sidebarViewMode === 'priority'
                  ? t('sidebar.switch_projects_view')
                  : priorityCount > 0
                    ? t('sidebar.switch_priority_view_active', { count: priorityCount })
                    : t('sidebar.switch_priority_view')
              }
              aria-pressed={sidebarViewMode === 'priority'}
              onClick={() =>
                onChangeSidebarViewMode(sidebarViewMode === 'priority' ? 'projects' : 'priority')
              }
            >
              <ListFilter size={14.5} />
              {sidebarViewMode !== 'priority' && priorityCount > 0 && (
                <span className="anix-triage-toggle-badge">
                  {priorityCount > 9 ? '9+' : priorityCount}
                </span>
              )}
            </button>
            <button
              type="button"
              className="anix-icon-btn"
              title={t('sidebar.command_palette_tip')}
              aria-label={t('sidebar.command_palette_tip')}
              onClick={() => {
                onOpenCommandPalette();
                if (isMobile) onCloseMobile();
              }}
            >
              <Search size={14.5} />
            </button>
            {onSwitchToImView && (
              <button
                type="button"
                className="anix-icon-btn"
                data-testid="conv-view-toggle-im"
                title={t('conv.switch_to_im')}
                aria-label={t('conv.switch_to_im')}
                onClick={onSwitchToImView}
              >
                <MessageSquare size={14.5} />
              </button>
            )}
            {onOpenCreateBot ? (
              <div className="anix-im-new-wrap" ref={newMenuRef}>
                <button
                  type="button"
                  className={`anix-icon-btn${newMenuOpen ? ' active' : ''}`}
                  data-testid="conv-new-btn"
                  title={t('conv.new_btn')}
                  aria-label={t('conv.new_btn')}
                  aria-expanded={newMenuOpen}
                  aria-haspopup="menu"
                  onClick={() => setNewMenuOpen((v) => !v)}
                >
                  <Plus size={15} />
                </button>
                {newMenuOpen && (
                  <div
                    className="anix-im-new-popover"
                    role="menu"
                    data-testid="conv-new-menu"
                  >
                    <button
                      type="button"
                      role="menuitem"
                      data-testid="conv-new-bot"
                      className="anix-im-new-item"
                      onClick={() => {
                        setNewMenuOpen(false);
                        const targetHost =
                          isAllNodesScope || effectiveNodeScope === '__all__'
                            ? activeNodeId
                            : effectiveNodeScope === localGatewayId
                              ? null
                              : effectiveNodeScope;
                        onOpenCreateBot(targetHost);
                      }}
                    >
                      <Bot size={14} strokeWidth={1.8} />
                      <span>{t('conv.new_bot')}</span>
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      data-testid="conv-new-chat"
                      className="anix-im-new-item"
                      onClick={() => {
                        setNewMenuOpen(false);
                        const targetHost =
                          isAllNodesScope || effectiveNodeScope === '__all__'
                            ? activeNodeId
                            : effectiveNodeScope === localGatewayId
                              ? null
                              : effectiveNodeScope;
                        onOpenNewModal(undefined, targetHost);
                      }}
                    >
                      <SquarePen size={14} strokeWidth={1.8} />
                      <span>{t('conv.new_chat')}</span>
                    </button>
                  </div>
                )}
              </div>
            ) : isMobile && mobileFullPage ? (
              <button
                type="button"
                className="anix-icon-btn"
                title={t('sidebar.new_session')}
                aria-label={t('sidebar.new_session')}
                onClick={() => {
                  onChangeView('chat');
                  const targetHost =
                    isAllNodesScope || effectiveNodeScope === '__all__'
                      ? activeNodeId
                      : effectiveNodeScope === localGatewayId
                        ? null
                        : effectiveNodeScope;
                  onOpenNewModal(undefined, targetHost);
                }}
              >
                <SquarePen size={15.5} />
              </button>
            ) : (
              <button
                type="button"
                className="anix-icon-btn anix-collapse-subtle"
                title={isMobile ? t('sidebar.close_menu') : t('sidebar.collapse')}
                onClick={isMobile ? onCloseMobile : onToggleCollapse}
              >
                {isMobile ? <X size={16} /> : <PanelLeft size={14.5} />}
              </button>
            )}
          </div>
        </div>

        {/* Subtle default-OFF filter to surface Bot underlying & delegated subagent sessions in Directory view */}
        {(onToggleIncludeBotInternals || archivedLoading) && (
          <div className="anix-dir-internals-bar">
            {onToggleIncludeBotInternals && (
              <button
                type="button"
                data-testid="dir-toggle-bot-internals"
                className={`anix-dir-internals-pill${includeBotInternals ? ' active' : ''}`}
                aria-pressed={includeBotInternals}
                onClick={onToggleIncludeBotInternals}
              >
                <Bot size={11.5} />
                <span>{t('conv.dir_include_bot_internals')}</span>
                {!includeBotInternals && hiddenBotInternalsCount > 0 && (
                  <span className="anix-dir-internals-cnt">{hiddenBotInternalsCount}</span>
                )}
              </button>
            )}
            {archivedLoading && (
              <span
                className="anix-dir-archived-loading"
                data-testid="dir-archived-loading"
                role="status"
                aria-live="polite"
              >
                <Loader2 size={11} className="anix-spin" />
                <span>{t('conv.loading_archived')}</span>
              </span>
            )}
          </div>
        )}

        {/* Airy Borderless Primary Nav — omitted in Mobile Tier-1 & Unified Directory mode */}
        {!(isMobile && mobileFullPage) && !(hidePrimaryNav && onOpenCreateBot) && (
        <nav className="anix-sidebar-nav" aria-label="Workspace View">
          <button
            type="button"
            className="anix-nav-row"
            onClick={() => {
              onChangeView('chat');
              const targetHost =
                isAllNodesScope || effectiveNodeScope === '__all__'
                  ? activeNodeId
                  : effectiveNodeScope === localGatewayId
                    ? null
                    : effectiveNodeScope;
              onOpenNewModal(undefined, targetHost);
              if (isMobile) onCloseMobile();
            }}
          >
            <SquarePen size={15} strokeWidth={1.75} className="anix-nav-row-ico" />
            <span className="anix-nav-row-label">{t('sidebar.new_session')}</span>
          </button>

          {!hidePrimaryNav && resolvedNav.pinned.map((item) => {
            const meta = describeNavItem(item, 15);
            const isDragging = draggingNavId === item.id;
            const dropPos = navDropTarget?.id === item.id ? navDropTarget.position : null;
            const canReorder = !isMobile && Boolean(onChangeSidebarPinnedNavIds);
            return (
              <div
                key={item.id}
                className={`anix-nav-item${isDragging ? ' is-dragging' : ''}${
                  dropPos === 'before' ? ' is-drop-before' : ''
                }${dropPos === 'after' ? ' is-drop-after' : ''}`}
                draggable={canReorder}
                onDragStart={(e) => {
                  if (!canReorder) return;
                  setDraggingNavId(item.id);
                  e.dataTransfer.effectAllowed = 'move';
                  e.dataTransfer.setData('application/x-anix-nav-id', item.id);
                }}
                onDragOver={(e) => {
                  if (!draggingNavId || draggingNavId === item.id) return;
                  e.preventDefault();
                  e.dataTransfer.dropEffect = 'move';
                  const rect = e.currentTarget.getBoundingClientRect();
                  const position: 'before' | 'after' =
                    e.clientY < rect.top + rect.height / 2 ? 'before' : 'after';
                  setNavDropTarget((prev) =>
                    prev && prev.id === item.id && prev.position === position
                      ? prev
                      : { id: item.id, position },
                  );
                }}
                onDragLeave={(e) => {
                  if (e.currentTarget.contains(e.relatedTarget as Node | null)) return;
                  setNavDropTarget((prev) => (prev?.id === item.id ? null : prev));
                }}
                onDrop={(e) => {
                  if (!draggingNavId) return;
                  e.preventDefault();
                  const rect = e.currentTarget.getBoundingClientRect();
                  const position: 'before' | 'after' =
                    e.clientY < rect.top + rect.height / 2 ? 'before' : 'after';
                  handleNavDrop(item.id, position);
                }}
                onDragEnd={() => {
                  setDraggingNavId(null);
                  setNavDropTarget(null);
                }}
              >
                <button
                  type="button"
                  className={`anix-nav-row${meta.isActive ? ' active' : ''}`}
                  onClick={meta.onActivate}
                  title={meta.title}
                >
                  <span className="anix-nav-row-ico">{meta.icon}</span>
                  <span className="anix-nav-row-label">{meta.label}</span>
                  {meta.badge !== null ? (
                    <span
                      className={
                        meta.badgeTone
                          ? `anix-nav-row-meta anix-nav-badge-pill tone-${meta.badgeTone}`
                          : 'anix-nav-row-meta'
                      }
                    >
                      {meta.badge}
                    </span>
                  ) : meta.badgeDot && meta.badgeTone ? (
                    <span
                      className={`anix-nav-row-meta anix-nav-badge-dot tone-${meta.badgeTone}`}
                      aria-hidden="true"
                    />
                  ) : null}
                </button>
                {onChangeSidebarPinnedNavIds && (
                  <button
                    type="button"
                    className="anix-nav-pin-btn"
                    title={
                      item.kind === 'settings'
                        ? t('settings.unpin_from_sidebar')
                        : t('sidebar.nav_unpin')
                    }
                    aria-label={
                      item.kind === 'settings'
                        ? t('settings.unpin_from_sidebar')
                        : t('sidebar.nav_unpin')
                    }
                    onClick={(e) => {
                      e.stopPropagation();
                      handleTogglePinNav(item.id);
                    }}
                  >
                    <PinOff size={12} />
                  </button>
                )}
              </div>
            );
          })}

          {!hidePrimaryNav && (
          <div className="anix-more-nav-anchor" ref={moreMenuRef}>
            <button
              type="button"
              className={`anix-nav-row${moreMenuOpen || moreHasActive ? ' active' : ''}`}
              aria-expanded={moreMenuOpen}
              aria-haspopup="menu"
              onClick={() => setMoreMenuOpen((v) => !v)}
            >
              <LayoutGrid size={15} strokeWidth={1.75} className="anix-nav-row-ico" />
              <span className="anix-nav-row-label">{t('sidebar.more_nav')}</span>
              {moreHasAlert && (
                <span className="anix-nav-row-meta anix-nav-badge-dot tone-danger" aria-hidden="true" />
              )}
            </button>

            {moreMenuOpen && (
              <div className="anix-sidebar-popover" role="menu">
                {resolvedNav.overflow.map((item) => {
                  const meta = describeNavItem(item, 14);
                  return (
                    <div key={item.id} className="anix-sidebar-pop-row">
                      <button
                        type="button"
                        role="menuitem"
                        className={`anix-sidebar-pop-item${meta.isActive ? ' active' : ''}`}
                        title={meta.title}
                        onClick={() => {
                          meta.onActivate();
                          setMoreMenuOpen(false);
                        }}
                      >
                        {meta.icon}
                        <span>{meta.label}</span>
                        {meta.badge !== null ? (
                          <em
                            className={
                              meta.badgeTone
                                ? `anix-sidebar-pop-meta anix-nav-badge-pill tone-${meta.badgeTone}`
                                : 'anix-sidebar-pop-meta'
                            }
                          >
                            {meta.badge}
                          </em>
                        ) : meta.badgeDot && meta.badgeTone ? (
                          <span
                            className={`anix-sidebar-pop-meta anix-nav-badge-dot tone-${meta.badgeTone}`}
                            aria-hidden="true"
                          />
                        ) : null}
                      </button>
                      {onChangeSidebarPinnedNavIds && (
                        <button
                          type="button"
                          className="anix-sidebar-pop-pin"
                          title={t('sidebar.nav_pin')}
                          aria-label={t('sidebar.nav_pin')}
                          onClick={(e) => {
                            e.stopPropagation();
                            handleTogglePinNav(item.id);
                          }}
                        >
                          <Pin size={12} />
                        </button>
                      )}
                    </div>
                  );
                })}
                {resolvedNav.overflow.length > 0 && <div className="anix-sidebar-pop-sep" />}
                <button
                  type="button"
                  role="menuitem"
                  className="anix-sidebar-pop-item"
                  onClick={() => {
                    setMoreMenuOpen(false);
                    onOpenCommandPalette();
                    if (isMobile) onCloseMobile();
                  }}
                >
                  <Search size={14} />
                  <span>{t('header.search')}</span>
                  <kbd className="anix-header-more-kbd">⌘K</kbd>
                </button>
                {onOpenSettings && (
                  <button
                    type="button"
                    role="menuitem"
                    className="anix-sidebar-pop-item"
                    onClick={() => {
                      setMoreMenuOpen(false);
                      onOpenSettings('display');
                      if (isMobile) onCloseMobile();
                    }}
                  >
                    <Settings size={14} />
                    <span>{t('sidebar.more_open_settings')}</span>
                  </button>
                )}
                {resolvedNav.isCustomized && onChangeSidebarPinnedNavIds && (
                  <button
                    type="button"
                    role="menuitem"
                    className="anix-sidebar-pop-item"
                    onClick={() => {
                      onChangeSidebarPinnedNavIds(null);
                      setMoreMenuOpen(false);
                    }}
                  >
                    <RotateCcw size={13.5} />
                    <span>{t('sidebar.nav_reset')}</span>
                  </button>
                )}
              </div>
            )}
          </div>
          )}
        </nav>
        )}

        <div className="anix-sidebar-scroll">
          {sidebarViewMode === 'priority' ? (
            /* ─────────────────── PRIORITY / TRIAGE INBOX VIEW ─────────────────── */
            <div className="anix-triage-feed">
              {(priorityFeed.hiddenAutomatedCount > 0 ||
                priorityShowAutomated ||
                priorityFeed.clearableUnreadEntries.length > 0) && (
                <div className="anix-triage-toolbar">
                  {(priorityFeed.hiddenAutomatedCount > 0 || priorityShowAutomated) && (
                    <button
                      type="button"
                      className={`anix-triage-filter-pill${priorityShowAutomated ? ' active' : ''}`}
                      aria-pressed={priorityShowAutomated}
                      onClick={togglePriorityShowAutomated}
                      title={
                        priorityShowAutomated
                          ? t('sidebar.priority_subs_shown_tip')
                          : t('sidebar.priority_subs_hidden_tip', {
                              count: priorityFeed.hiddenAutomatedCount,
                            })
                      }
                    >
                      <Bot size={11.5} />
                      <span>{t('sidebar.priority_subs_toggle')}</span>
                      {!priorityShowAutomated && priorityFeed.hiddenAutomatedRunningCount > 0 ? (
                        <span className="anix-triage-filter-live">
                          {t('sidebar.priority_subs_running', {
                            count: priorityFeed.hiddenAutomatedRunningCount,
                          })}
                        </span>
                      ) : !priorityShowAutomated && priorityFeed.hiddenAutomatedCount > 0 ? (
                        <span className="anix-triage-filter-cnt">
                          {priorityFeed.hiddenAutomatedCount}
                        </span>
                      ) : null}
                    </button>
                  )}

                  {priorityFeed.clearableUnreadEntries.length > 0 &&
                    onMarkAllReadClusterSessions && (
                      <button
                        type="button"
                        className="anix-triage-clear-btn"
                        title={t('sidebar.mark_all_read_tip', {
                          count: priorityFeed.clearableUnreadEntries.length,
                        })}
                        onClick={() => {
                          setStickyAttentionKey(null);
                          onMarkAllReadClusterSessions(
                            priorityFeed.clearableUnreadEntries.map((e) => ({
                              hostNodeId: e.hostNodeId,
                              sessionId: e.session.id,
                            })),
                          );
                        }}
                      >
                        <CheckCheck size={12} />
                        <span>{t('sidebar.mark_all_read')}</span>
                      </button>
                    )}
                </div>
              )}

              {priorityFeed.attentionEntries.length === 0 &&
              priorityFeed.pinnedEntries.length === 0 &&
              priorityFeed.runningEntries.length === 0 &&
              priorityFeed.timeBuckets.length === 0 ? (
                <div
                  style={{
                    padding: '28px 12px',
                    textAlign: 'center',
                    fontSize: 12.5,
                    color: 'var(--anix-alias-label-tertiary)',
                  }}
                >
                  {query ? t('sidebar.no_sessions') : t('sidebar.priority_empty')}
                </div>
              ) : (
                <>
                  {priorityFeed.attentionEntries.length > 0 && (
                    <div className="anix-triage-section">
                      <div className="anix-triage-section-hdr">
                        <span>{t('sidebar.priority_needs_attention')}</span>
                        <span className="anix-triage-section-count">
                          {priorityFeed.attentionEntries.length}
                        </span>
                      </div>
                      <div className="anix-triage-list">
                        {priorityFeed.attentionEntries.map((entry) =>
                          renderTriageCard(entry, 'attention'),
                        )}
                      </div>
                    </div>
                  )}

                  {priorityFeed.pinnedEntries.length > 0 && (
                    <div className="anix-triage-section">
                      <div className="anix-triage-section-hdr">
                        <span>{t('sidebar.priority_pinned')}</span>
                        <span className="anix-triage-section-count">
                          {priorityFeed.pinnedEntries.length}
                        </span>
                      </div>
                      <div className="anix-triage-list">
                        {priorityFeed.pinnedEntries.map((entry) =>
                          renderTriageCard(entry, 'pinned'),
                        )}
                      </div>
                    </div>
                  )}

                  {priorityFeed.runningEntries.length > 0 && (
                    <div className="anix-triage-section">
                      <div className="anix-triage-section-hdr">
                        <span>{t('sidebar.priority_running')}</span>
                        <span className="anix-triage-section-count">
                          {priorityFeed.runningEntries.length}
                        </span>
                      </div>
                      <div className="anix-triage-list">
                        {priorityFeed.runningEntries.map((entry) =>
                          renderTriageCard(entry, 'running'),
                        )}
                      </div>
                    </div>
                  )}

                  {priorityFeed.timeBuckets.map((bucket) => (
                    <div key={bucket.label} className="anix-triage-section">
                      <div className="anix-triage-section-hdr">
                        <span>{bucket.label}</span>
                      </div>
                      <div className="anix-triage-list">
                        {bucket.items.map((entry) => renderTriageCard(entry, 'recent'))}
                      </div>
                    </div>
                  ))}
                </>
              )}
            </div>
          ) : workspaceGroups.length === 0 && visibleIotNodes.length === 0 && automatedEntries.length === 0 ? (
            <div
              style={{
                padding: '28px 12px',
                textAlign: 'center',
                fontSize: 12.5,
                color: 'var(--anix-alias-label-tertiary)',
              }}
            >
              {query ? t('sidebar.no_sessions') : t('sidebar.no_sessions_yet')}
            </div>
          ) : (
            /* ─────────────────── PROJECT FOLDER TREE VIEW (SCHEME A) ─────────────────── */
            <>
              <div className="anix-sidebar-section-label">{t('sidebar.projects_section')}</div>
              {workspaceGroups.map((grp) => {
              const hasQuery = Boolean(query.trim());
              const isClosed = Boolean(collapsedGroups[grp.groupKey]) && !hasQuery;
              const isExpanded = Boolean(expandedProjects[grp.groupKey]) || hasQuery;
              const menuOpen = openMenuKey === grp.groupKey;
              const perFolderLimit = displayPrefs.sidebarSessionsPerFolder;
              const visibleItems = (() => {
                if (isExpanded || perFolderLimit === 0 || grp.items.length <= perFolderLimit) {
                  return grp.items;
                }
                const head = grp.items.slice(0, perFolderLimit);
                const extras: ClusterSessionEntry[] = [];
                for (const it of grp.items.slice(perFolderLimit)) {
                  const cid = sessionCompositeId(it);
                  const kids = childrenByRoot.get(cid) ?? [];
                  const hasActiveOrUnreadChild = kids.some(
                    (c) =>
                      isEntryActive(c) ||
                      (Boolean(c.session.has_unread) && !c.session.is_busy) ||
                      c.session.is_busy,
                  );
                  if (
                    pinnedSessionSet.has(cid) ||
                    isEntryActive(it) ||
                    it.session.has_unread ||
                    hasActiveOrUnreadChild
                  ) {
                    extras.push(it);
                  }
                }
                return extras.length > 0 ? [...head, ...extras] : head;
              })();
              const unreadInGroup = grp.items.reduce((acc, it) => {
                let n = Boolean(it.session.has_unread) && !it.session.is_busy ? 1 : 0;
                for (const c of childrenByRoot.get(`${it.nodeId}:${it.session.id}`) ?? []) {
                  if (Boolean(c.session.has_unread) && !c.session.is_busy) n++;
                }
                return acc + n;
              }, 0);
              const hasActiveSession = grp.items.some((it) => {
                if (isEntryActive(it)) return true;
                return (childrenByRoot.get(`${it.nodeId}:${it.session.id}`) ?? []).some((c) =>
                  isEntryActive(c),
                );
              });
              const hiddenCount = grp.items.length - visibleItems.length;
              const deletableItems = grp.items.filter((it) => !isEntryActive(it));
              const canDragProject =
                !hasQuery &&
                !grp.isWorktreeFallback &&
                workspaceGroups.filter((g) => !g.isWorktreeFallback).length > 1;
              const isDraggingThis = draggingProjectKey === grp.pinKey;
              const isDropBefore =
                dropTarget?.pinKey === grp.pinKey &&
                dropTarget.position === 'before' &&
                draggingProjectKey !== grp.pinKey;
              const isDropAfter =
                dropTarget?.pinKey === grp.pinKey &&
                dropTarget.position === 'after' &&
                draggingProjectKey !== grp.pinKey;

              return (
                <div
                  key={grp.groupKey}
                  className={`anix-project-group${menuOpen ? ' has-open-menu' : ''}${
                    isDraggingThis ? ' is-dragging' : ''
                  }${isDropBefore ? ' is-drop-before' : ''}${isDropAfter ? ' is-drop-after' : ''}`}
                  ref={menuOpen ? menuContainerRef : undefined}
                  onDragOver={(e) => {
                    if (!canDragProject || !draggingProjectKey || draggingProjectKey === grp.pinKey) {
                      return;
                    }
                    e.preventDefault();
                    e.dataTransfer.dropEffect = 'move';
                    const rect = e.currentTarget.getBoundingClientRect();
                    const position: 'before' | 'after' =
                      e.clientY < rect.top + rect.height / 2 ? 'before' : 'after';
                    setDropTarget((prev) =>
                      prev && prev.pinKey === grp.pinKey && prev.position === position
                        ? prev
                        : { pinKey: grp.pinKey, position },
                    );
                  }}
                  onDragLeave={(e) => {
                    if (
                      dropTarget?.pinKey === grp.pinKey &&
                      !e.currentTarget.contains(e.relatedTarget as Node | null)
                    ) {
                      setDropTarget(null);
                    }
                  }}
                  onDrop={(e) => {
                    if (!canDragProject) return;
                    e.preventDefault();
                    const draggedKey =
                      draggingProjectKey || e.dataTransfer.getData('text/plain');
                    const pos =
                      dropTarget?.pinKey === grp.pinKey ? dropTarget.position : 'before';
                    setDraggingProjectKey(null);
                    setDropTarget(null);
                    if (!draggedKey || draggedKey === grp.pinKey) return;
                    const res = reorderProjects({
                      visibleGroups: workspaceGroups,
                      pinnedProjects,
                      projectOrder,
                      draggedPinKey: draggedKey,
                      targetPinKey: grp.pinKey,
                      position: pos,
                    });
                    setPinnedProjects(res.pinnedProjects);
                    setProjectOrder(res.projectOrder);
                    saveStorageJson(PINNED_PROJECTS_KEY, res.pinnedProjects);
                    saveStorageJson(PROJECT_ORDER_KEY, res.projectOrder);
                  }}
                >
                  <div
                    className={`anix-project-row${menuOpen ? ' menu-open' : ''}${
                      hasActiveSession ? ' has-active' : ''
                    }${canDragProject ? ' draggable' : ''}`}
                    draggable={canDragProject}
                    onDragStart={(e) => {
                      if (!canDragProject) return;
                      setOpenMenuKey(null);
                      setDraggingProjectKey(grp.pinKey);
                      e.dataTransfer.effectAllowed = 'move';
                      e.dataTransfer.setData('text/plain', grp.pinKey);
                    }}
                    onDragEnd={() => {
                      setDraggingProjectKey(null);
                      setDropTarget(null);
                    }}
                    title={
                      grp.isWorktreeFallback
                        ? `${grp.nodeId}: Orphan delegated worktrees`
                        : `${grp.nodeId}: ${grp.cwd}`
                    }
                    onClick={() =>
                      setCollapsedGroups((prev) => ({
                        ...prev,
                        [grp.groupKey]: !prev[grp.groupKey],
                      }))
                    }
                  >
                    <span className={`anix-project-slot${hasActiveSession ? ' active-folder' : ''}`}>
                      <Folder size={13.5} className="anix-project-folder" />
                      <ChevronRight
                        size={13.5}
                        className="anix-project-chevron"
                        style={{
                          transform: isClosed ? undefined : 'rotate(90deg)',
                          transition: 'transform 150ms ease',
                        }}
                      />
                    </span>
                    <span className="anix-project-name">{grp.name}</span>
                    {isAllNodesScope && displayPrefs.sidebarShowNodeTag && (
                      <span
                        className="anix-folder-node-pill"
                        title={`Hosted on ${grp.nodeId}`}
                      >
                        {shortNodeTag(grp.nodeId)}
                      </span>
                    )}
                    {isClosed && unreadInGroup > 0 && (
                      <span
                        className="anix-folder-unread-badge"
                        title={`${unreadInGroup} session(s) with unread reply`}
                      >
                        {unreadInGroup}
                      </span>
                    )}
                    {grp.isPinned && (
                      <Pin
                        size={11}
                        className="anix-project-pin-icon"
                        aria-label="Pinned project"
                      />
                    )}
                    <span className="anix-project-actions">
                      {!grp.isWorktreeFallback && (
                        <>
                          <button
                            type="button"
                            className="anix-row-action-btn"
                            title="Project actions"
                            aria-expanded={menuOpen}
                            onClick={(e) => {
                              e.stopPropagation();
                              setOpenMenuKey((prev) => (prev === grp.groupKey ? null : grp.groupKey));
                            }}
                          >
                            <MoreHorizontal size={14} />
                          </button>
                          <button
                            type="button"
                            className="anix-row-action-btn"
                            title={`New session in ${grp.name}${isAllNodesScope ? ` (${grp.nodeId})` : ''}`}
                            onClick={(e) => {
                              e.stopPropagation();
                              setOpenMenuKey(null);
                              onChangeView('chat');
                              onOpenNewModal(grp.cwd, grp.hostNodeId);
                              if (isMobile) onCloseMobile();
                            }}
                          >
                            <SquarePen size={13} />
                          </button>
                        </>
                      )}
                    </span>
                  </div>

                  {menuOpen && !grp.isWorktreeFallback && (
                    <div className="anix-project-menu" role="menu">
                      <button
                        type="button"
                        role="menuitem"
                        className="anix-project-menu-item"
                        onClick={() => {
                          togglePinProject(grp.pinKey, grp.cwd);
                          setOpenMenuKey(null);
                        }}
                      >
                        {grp.isPinned ? <PinOff size={13} /> : <Pin size={13} />}
                        <span>{grp.isPinned ? 'Unpin project' : 'Pin to top'}</span>
                      </button>
                      <button
                        type="button"
                        role="menuitem"
                        className="anix-project-menu-item"
                        onClick={() => {
                          setOpenMenuKey(null);
                          onChangeView('chat');
                          onOpenNewModal(grp.cwd, grp.hostNodeId);
                          if (isMobile) onCloseMobile();
                        }}
                      >
                        <SquarePen size={13} />
                        <span>
                          New session here{isAllNodesScope ? ` (${shortNodeTag(grp.nodeId)})` : ''}
                        </span>
                      </button>
                      <button
                        type="button"
                        role="menuitem"
                        className="anix-project-menu-item"
                        onClick={() => {
                          setOpenMenuKey(null);
                          void copyTextToClipboard(grp.cwd).then((ok) => {
                            if (ok) onToast?.(`Copied ${grp.cwd}`, 'info');
                          });
                        }}
                      >
                        <Copy size={13} />
                        <span>Copy path</span>
                      </button>
                      {projectOrder.order.length > 0 && (
                        <button
                          type="button"
                          role="menuitem"
                          className="anix-project-menu-item"
                          onClick={() => {
                            resetProjectOrder();
                            setOpenMenuKey(null);
                          }}
                        >
                          <RotateCcw size={13} />
                          <span>Reset project order</span>
                        </button>
                      )}
                      {deletableItems.length > 0 && (
                        <>
                          <div className="anix-project-menu-sep" />
                          <button
                            type="button"
                            role="menuitem"
                            className="anix-project-menu-item danger"
                            onClick={() => {
                              setOpenMenuKey(null);
                              if (
                                window.confirm(
                                  `Delete ${deletableItems.length} non-active session(s) in "${grp.name}" on ${grp.nodeId}?`,
                                )
                              ) {
                                for (const item of deletableItems) {
                                  onDeleteClusterSession(item.hostNodeId, item.session.id);
                                }
                              }
                            }}
                          >
                            <Trash2 size={13} />
                            <span>Clear sessions ({deletableItems.length})</span>
                          </button>
                        </>
                      )}
                    </div>
                  )}

                  {!isClosed &&
                    visibleItems.map((entry) => renderSessionNode(entry, false))}

                  {!isClosed &&
                    !hasQuery &&
                    perFolderLimit > 0 &&
                    grp.items.length > perFolderLimit && (
                    <button
                      type="button"
                      className="anix-project-more-btn"
                      onClick={() =>
                        setExpandedProjects((prev) => ({
                          ...prev,
                          [grp.groupKey]: !isExpanded,
                        }))
                      }
                    >
                      {isExpanded ? 'Show less' : `Show more (+${hiddenCount})`}
                    </button>
                  )}
                </div>
              );
            })}

              {visibleIotNodes.map((iot) => {
                const iotKey = `iot::${iot.id}`;
                const isClosed = Boolean(collapsedGroups[iotKey]) && !query.trim();
                const isSelected = activeLightNodeId === iot.id;
                const chipHint = iot.labels?.chip || iot.os || 'iot';
                return (
                  <div key={iotKey} className="anix-project-group">
                    <div
                      className={`anix-project-row${isSelected ? ' has-active' : ''}`}
                      title={`${iot.id} (${chipHint} · ${iot.online ? 'online' : 'offline'})`}
                      onClick={() =>
                        setCollapsedGroups((prev) => ({
                          ...prev,
                          [iotKey]: !prev[iotKey],
                        }))
                      }
                    >
                      <span className={`anix-project-slot${isSelected ? ' active-folder' : ''}`}>
                        <Cpu size={13.5} className="anix-project-folder" />
                        <ChevronRight
                          size={13.5}
                          className="anix-project-chevron"
                          style={{
                            transform: isClosed ? undefined : 'rotate(90deg)',
                            transition: 'transform 150ms ease',
                          }}
                        />
                      </span>
                      <span className="anix-project-name">{iot.id}</span>
                      {displayPrefs.sidebarShowNodeTag && (
                        <span className="anix-folder-node-pill" title={chipHint}>
                          iot
                        </span>
                      )}
                    </div>

                    {!isClosed && (
                      <div className="anix-session-tree-node">
                        <div
                          className={`anix-session-row${isSelected ? ' selected' : ''}`}
                          onClick={() => {
                            onSelectLightNode?.(iot.id);
                            if (isMobile) onCloseMobile();
                          }}
                          title={`Chat & Device Controls · ${iot.id} (${iot.online ? 'online' : 'offline'})`}
                        >
                          <span className="anix-session-slot">
                            <span
                              className={`anix-state-dot ${iot.online ? 'unread' : 'offline'}`}
                              title={iot.online ? 'Online' : 'Offline'}
                            />
                          </span>
                          <span className="anix-session-title">
                            {iot.labels?.session_id || `${iot.id} · main`}
                          </span>
                          {displayPrefs.sidebarShowAcpChip && (
                            <span className="anix-acp-chip" title={chipHint}>
                              {iot.os || 'iot'}
                            </span>
                          )}
                        </div>
                      </div>
                    )}
                  </div>
                );
              })}

              {automatedEntries.length > 0 && (() => {
                const hasQuery = Boolean(query.trim());
                const hasSelectedAutomated = automatedEntries.some((it) => isEntryActive(it));
                const approvalAutomatedCount = automatedEntries.filter(
                  (it) => it.session.has_pending_approval || it.session.has_pending_elicitation,
                ).length;
                const busyAutomatedCount = automatedEntries.filter((it) => it.session.is_busy).length;
                const isAutoOpen =
                  automatedExpanded ||
                  hasQuery ||
                  hasSelectedAutomated ||
                  approvalAutomatedCount > 0;
                return (
                  <div className="anix-project-group anix-automated-group">
                    <div
                      className={`anix-project-row${hasSelectedAutomated ? ' has-active' : ''}`}
                      title={t('sidebar.automated_group_tip', { count: automatedEntries.length })}
                      onClick={() => setAutomatedExpanded((v) => !v)}
                    >
                      <span className={`anix-project-slot${hasSelectedAutomated ? ' active-folder' : ''}`}>
                        <Bot size={13.5} className="anix-project-folder" />
                        <ChevronRight
                          size={13.5}
                          className="anix-project-chevron"
                          style={{
                            transform: isAutoOpen ? 'rotate(90deg)' : undefined,
                            transition: 'transform 150ms ease',
                          }}
                        />
                      </span>
                      <span className="anix-project-name">{t('sidebar.automated_group')}</span>
                      {approvalAutomatedCount > 0 ? (
                        <span className="anix-folder-unread-badge" style={{ background: 'var(--anix-alias-state-error-primary)' }}>
                          {approvalAutomatedCount}
                        </span>
                      ) : busyAutomatedCount > 0 ? (
                        <span className="anix-folder-unread-badge">
                          {busyAutomatedCount}/{automatedEntries.length}
                        </span>
                      ) : (
                        <span className="anix-folder-node-pill">{automatedEntries.length}</span>
                      )}
                    </div>
                    {isAutoOpen &&
                      automatedEntries.map((entry) => renderSessionNode(entry, false))}
                  </div>
                );
              })()}
            </>
          )}
        </div>

        {!hidePrimaryNav && (
        <div className="anix-sidebar-footer">
          <div className="anix-sidebar-util-bar">
            {onOpenSettings && (
              <button
                type="button"
                className="anix-sidebar-util-main"
                title={t('header.settings_tip')}
                onClick={() => {
                  onOpenSettings();
                  if (isMobile) onCloseMobile();
                }}
              >
                <Settings size={14} />
                <span>{t('sidebar.settings_label')}</span>
              </button>
            )}
            <button
              type="button"
              className="anix-icon-btn quiet"
              title={t('sidebar.appearance_cycle', {
                theme:
                  themePref === 'light'
                    ? t('sidebar.theme_light')
                    : themePref === 'dark'
                      ? t('sidebar.theme_dark')
                      : t('sidebar.theme_auto'),
              })}
              aria-label={t('sidebar.appearance_aria')}
              onClick={cycleTheme}
            >
              {themePref === 'light' ? (
                <Sun size={14.5} />
              ) : themePref === 'dark' ? (
                <Moon size={14.5} />
              ) : (
                <Monitor size={14.5} />
              )}
            </button>
            {onOpenSecurity && (
              <button
                type="button"
                className="anix-icon-btn quiet"
                title={t('header.security_tip')}
                aria-label={t('sidebar.security_label')}
                onClick={() => {
                  onOpenSecurity();
                  if (isMobile) onCloseMobile();
                }}
              >
                <ShieldCheck size={14.5} />
              </button>
            )}
          </div>
        </div>
        )}
      </aside>
    </>
  );
}
