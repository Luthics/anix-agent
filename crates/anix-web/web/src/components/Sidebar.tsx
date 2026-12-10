import { type ReactNode, useEffect, useMemo, useRef, useState } from 'react';
import {
  ChevronRight,
  Copy,
  Folder,
  Laptop,
  Layers,
  ListFilter,
  Loader2,
  MessageSquare,
  Monitor,
  Moon,
  MoreHorizontal,
  Network,
  PanelLeft,
  Pin,
  PinOff,
  Plus,
  Search,
  Server,
  SquarePen,
  Sun,
  Trash2,
  X,
} from 'lucide-react';
import {
  type ClusterSessionEntry,
  isSessionPriority,
  sessionPriorityRank,
} from '../hooks/useClusterSessions';
import type { ThemePref } from '../hooks/useTheme';
import { fmtRelativeTime } from '../lib/format';
import { isLightNode } from '../lib/lightNode';
import type { GlobalMeshNode, HostInfo } from '../types';

export type SidebarViewMode = 'projects' | 'priority';

interface SidebarProps {
  width: number;
  dragging: boolean;
  collapsed: boolean;
  isMobile: boolean;
  mobileOpen: boolean;
  onCloseMobile: () => void;
  onToggleCollapse: () => void;
  activeView: 'chat' | 'hive';
  onChangeView: (view: 'chat' | 'hive') => void;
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
  onOpenCommandPalette: () => void;
  onSwitchLocalNode: () => void;
  host: HostInfo | null;
  activeSessionId: string | null;
  switchingSessionId: string | null;
  onSelectClusterSession: (hostNodeId: string | null, sessionId: string) => void;
  onOpenNewModal: (cwd?: string, hostNodeId?: string | null) => void;
  onDeleteClusterSession: (hostNodeId: string | null, sessionId: string) => void;
  onToast?: (text: string, kind?: 'info' | 'error' | 'success') => void;
  themePref: ThemePref;
  onChangeTheme: (pref: ThemePref) => void;
}

const DEFAULT_VISIBLE_PER_PROJECT = 5;
const PINNED_PROJECTS_KEY = 'anix.sidebar.pinnedProjects';

function loadPinnedProjects(): string[] {
  try {
    const raw = window.localStorage.getItem(PINNED_PROJECTS_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((x): x is string => typeof x === 'string') : [];
  } catch {
    return [];
  }
}

function AnixMark({ size = 20 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <rect width="24" height="24" rx="6.5" fill="currentColor" />
      <path
        d="M12 5.4L17.9 18.2H14.95L13.7 15.35H10.3L9.05 18.2H6.1L12 5.4ZM12 10.4L10.95 13.15H13.05L12 10.4Z"
        fill="var(--dsw-alias-label-primary-inverted)"
      />
    </svg>
  );
}

function folderBaseName(path: string): string {
  const parts = path.replace(/[\\/]+$/, '').split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || path || 'Workspace';
}

function cleanSessionTitle(raw: string): string {
  return (
    raw
      .replace(/^\[acp:[^\]]+\]\s*/, '')
      .replace(/^\[(agy|claude|codex|sub)\]\s*/i, '')
      .trim() || 'New session'
  );
}

function shortNodeTag(nodeId: string): string {
  return nodeId.length > 16 ? `${nodeId.slice(0, 15)}…` : nodeId;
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
  onCloseMobile,
  onToggleCollapse,
  activeView,
  onChangeView,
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
  onOpenCommandPalette,
  onSwitchLocalNode,
  host,
  activeSessionId,
  switchingSessionId,
  onSelectClusterSession,
  onOpenNewModal,
  onDeleteClusterSession,
  onToast,
  themePref,
  onChangeTheme,
}: SidebarProps) {
  const [query, setQuery] = useState('');
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});
  const [collapsedParents, setCollapsedParents] = useState<Record<string, boolean>>({});
  const [expandedProjects, setExpandedProjects] = useState<Record<string, boolean>>({});
  const [pinnedProjects, setPinnedProjects] = useState<string[]>(() => loadPinnedProjects());
  const [openMenuKey, setOpenMenuKey] = useState<string | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);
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

  const togglePinProject = (pinKey: string) => {
    setPinnedProjects((prev) => {
      const next = prev.includes(pinKey) ? prev.filter((x) => x !== pinKey) : [pinKey, ...prev];
      try {
        window.localStorage.setItem(PINNED_PROJECTS_KEY, JSON.stringify(next));
      } catch {
        // ignore storage quota errors
      }
      return next;
    });
  };

  // Online workbench-capable gateways available for the top node scope switcher.
  const workbenchGateways = useMemo(() => {
    return gateways
      .filter((g) => g.online && g.workbench_available !== false && !isLightNode(g))
      .sort((a, b) => {
        if (a.is_local !== b.is_local) return a.is_local ? -1 : 1;
        return a.id.localeCompare(b.id);
      });
  }, [gateways]);

  const showNodeScopeBar = workbenchGateways.length > 1 || activeNodeId !== null;
  const isAllNodesScope = sidebarNodeScope === '__all__' && workbenchGateways.length > 1;

  // Scope-filtered sessions (All online workbench nodes OR one specific machine).
  const scopedEntries = useMemo(() => {
    if (isAllNodesScope) return clusterSessions;
    const targetId =
      sidebarNodeScope === '__all__' ? (activeNodeId ?? localGatewayId) : sidebarNodeScope;
    return clusterSessions.filter((e) => e.nodeId === targetId);
  }, [clusterSessions, isAllNodesScope, sidebarNodeScope, activeNodeId, localGatewayId]);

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
        s.id,
        s.cwd,
        e.nodeId,
        s.acp_profile ?? '',
        s.model ?? '',
        s.worktree_branch ?? '',
      ]
        .join(' ')
        .toLowerCase();
      return tokens.every((t) => hay.includes(t));
    });
  }, [scopedEntries, query]);

  // Live priority count across the active node scope (shown on the Priority toggle icon).
  const priorityCount = useMemo(
    () => scopedEntries.filter((e) => isSessionPriority(e.session)).length,
    [scopedEntries],
  );

  // Project Tree grouping (Scheme A: distinct folder per `(nodeId, cwd)` in All-Nodes scope).
  const { workspaceGroups, childrenByParent } = useMemo(() => {
    const byCompositeId = new Map<string, ClusterSessionEntry>();
    for (const entry of filteredEntries) {
      byCompositeId.set(`${entry.nodeId}:${entry.session.id}`, entry);
    }

    const childrenMap = new Map<string, ClusterSessionEntry[]>();
    const roots: ClusterSessionEntry[] = [];
    for (const entry of filteredEntries) {
      const pid = entry.session.parent_session_id;
      const parentKey = pid ? `${entry.nodeId}:${pid}` : null;
      if (parentKey && pid !== entry.session.id && byCompositeId.has(parentKey)) {
        const list = childrenMap.get(parentKey);
        if (list) list.push(entry);
        else childrenMap.set(parentKey, [entry]);
      } else {
        roots.push(entry);
      }
    }

    const map = new Map<
      string,
      {
        groupKey: string;
        pinKey: string;
        cwd: string;
        name: string;
        nodeId: string;
        hostNodeId: string | null;
        isLocalNode: boolean;
        isCurrent: boolean;
        isPinned: boolean;
        latestUpdated: string;
        items: ClusterSessionEntry[];
      }
    >();
    const pinnedSet = new Set(pinnedProjects);

    for (const entry of roots) {
      const s = entry.session;
      const cwd = s.cwd || (entry.isLocal ? host?.cwd : undefined) || 'Workspace';
      const groupKey = isAllNodesScope ? `${entry.nodeId}::${cwd}` : cwd;
      const pinKey = isAllNodesScope ? `${entry.nodeId}::${cwd}` : cwd;
      let grp = map.get(groupKey);
      if (!grp) {
        grp = {
          groupKey,
          pinKey,
          cwd,
          name: folderBaseName(cwd),
          nodeId: entry.nodeId,
          hostNodeId: entry.hostNodeId,
          isLocalNode: entry.isLocal,
          isCurrent: s.is_current_project && entry.hostNodeId === activeNodeId,
          isPinned: pinnedSet.has(pinKey) || (!isAllNodesScope && pinnedSet.has(cwd)),
          latestUpdated: s.updated_at,
          items: [],
        };
        map.set(groupKey, grp);
      }
      if (s.is_current_project && entry.hostNodeId === activeNodeId) grp.isCurrent = true;
      if (s.updated_at > grp.latestUpdated) grp.latestUpdated = s.updated_at;
      grp.items.push(entry);
    }

    const sorted = Array.from(map.values()).sort((a, b) => {
      if (a.isPinned !== b.isPinned) return a.isPinned ? -1 : 1;
      if (a.isCurrent !== b.isCurrent) return a.isCurrent ? -1 : 1;
      if (isAllNodesScope) {
        return b.latestUpdated.localeCompare(a.latestUpdated);
      }
      return a.name.localeCompare(b.name);
    });
    return { workspaceGroups: sorted, childrenByParent: childrenMap };
  }, [filteredEntries, host?.cwd, pinnedProjects, isAllNodesScope, activeNodeId]);

  // Priority / Triage feed data (Priority section + chronological time buckets).
  const { priorityEntries, timeBuckets } = useMemo(() => {
    const prio: ClusterSessionEntry[] = [];
    const rest: ClusterSessionEntry[] = [];

    for (const entry of filteredEntries) {
      if (isSessionPriority(entry.session)) {
        prio.push(entry);
      } else {
        rest.push(entry);
      }
    }

    prio.sort((a, b) => {
      const ar = sessionPriorityRank(a.session);
      const br = sessionPriorityRank(b.session);
      if (ar !== br) return br - ar;
      return b.session.updated_at.localeCompare(a.session.updated_at);
    });

    rest.sort((a, b) => b.session.updated_at.localeCompare(a.session.updated_at));

    const buckets: Array<{ label: string; items: ClusterSessionEntry[] }> = [];
    const bucketMap = new Map<string, ClusterSessionEntry[]>();
    for (const entry of rest) {
      const label = timeBucketLabel(entry.session.updated_at);
      let arr = bucketMap.get(label);
      if (!arr) {
        arr = [];
        bucketMap.set(label, arr);
        buckets.push({ label, items: arr });
      }
      arr.push(entry);
    }

    return { priorityEntries: prio, timeBuckets: buckets };
  }, [filteredEntries]);

  const isEntryActive = (entry: ClusterSessionEntry) => {
    const sameHost = entry.hostNodeId === activeNodeId;
    if (!sameHost) return false;
    return entry.session.id === activeSessionId || entry.session.id === switchingSessionId;
  };

  const renderSessionNode = (
    entry: ClusterSessionEntry,
    depth: number,
    visited: Set<string>,
  ): ReactNode => {
    const s = entry.session;
    const compositeId = `${entry.nodeId}:${s.id}`;
    if (visited.has(compositeId)) return null;
    const nextVisited = new Set(visited);
    nextVisited.add(compositeId);

    const children = childrenByParent.get(compositeId) ?? [];
    const hasChildren = children.length > 0;
    const isParentCollapsed = Boolean(collapsedParents[compositeId]);
    const isSelected = isEntryActive(entry);
    const isUnread = Boolean(s.has_unread) && !s.is_busy;
    const isSub = depth > 0 || Boolean(s.parent_session_id || s.delegated_by);
    const cleanTitle = cleanSessionTitle(s.title);
    const tooltipLines = [
      s.title,
      `Node: ${entry.nodeId}${entry.isLocal ? ' (local)' : ''}`,
      isUnread ? 'Unread reply' : null,
      s.last_preview ? `Latest: ${s.last_preview}` : null,
      s.parent_session_id ? `Parent: ${s.parent_session_id}` : null,
      s.workspace_mode ? `Workspace: ${s.workspace_mode}` : null,
      s.worktree_branch ? `Branch: ${s.worktree_branch}` : null,
      s.model ? `Model: ${s.model}` : null,
      s.import_source ? `Imported static WAL (${s.import_source})` : null,
      s.cwd,
    ].filter(Boolean);

    return (
      <div
        key={compositeId}
        className={depth > 0 ? 'dsh-session-tree-node child' : 'dsh-session-tree-node'}
      >
        <div
          className={`dsh-session-row${isSelected ? ' selected' : ''}${isUnread ? ' unread' : ''}${depth > 0 ? ' child' : ''}`}
          onClick={() => {
            onSelectClusterSession(entry.hostNodeId, s.id);
            if (isMobile) onCloseMobile();
          }}
          title={tooltipLines.join('\n')}
        >
          {hasChildren && (
            <button
              type="button"
              className="dsh-tree-caret-btn"
              title={
                isParentCollapsed
                  ? `Expand ${children.length} sub-session(s)`
                  : 'Collapse sub-sessions'
              }
              onClick={(e) => {
                e.stopPropagation();
                setCollapsedParents((prev) => ({ ...prev, [compositeId]: !isParentCollapsed }));
              }}
            >
              <ChevronRight
                size={12}
                style={{
                  transform: isParentCollapsed ? 'rotate(0deg)' : 'rotate(90deg)',
                  transition: 'transform 120ms ease',
                }}
              />
            </button>
          )}

          {(s.has_pending_approval || s.has_pending_elicitation || s.is_busy || isUnread) && (
            <span className="dsh-session-slot">
              <span
                className={`dsh-state-dot ${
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

          <span className="dsh-session-title">{cleanTitle}</span>

          {isUnread && (
            <span className="dsh-unread-chip" title="New unread reply">
              new
            </span>
          )}

          {hasChildren && isParentCollapsed && (
            <span
              className="dsh-sub-count-chip"
              title={`${children.length} delegated sub-session(s)`}
            >
              +{children.length}
            </span>
          )}

          {isSub && (
            <span
              className="dsh-sub-chip"
              title={
                s.worktree_branch
                  ? `Delegated worktree (${s.worktree_branch})`
                  : 'Delegated subagent session'
              }
            >
              {s.workspace_mode === 'worktree' ? 'wt' : 'sub'}
            </span>
          )}

          {s.acp_profile ? (
            <span className="dsh-acp-chip" title={`Live ACP (${s.acp_profile})`}>
              {s.acp_profile}
            </span>
          ) : s.import_source ? (
            <span
              className="dsh-import-chip"
              title={`Static WAL snapshot imported from ${s.import_source}`}
            >
              import
            </span>
          ) : null}

          <span className="dsh-session-time">{fmtRelativeTime(s.updated_at)}</span>

          {!isSelected && (
            <span className="dsh-session-actions">
              <button
                type="button"
                className="dsh-row-action-btn danger"
                title="Delete session"
                onClick={(e) => {
                  e.stopPropagation();
                  if (window.confirm(`Delete session "${cleanTitle}" on ${entry.nodeId}?`)) {
                    onDeleteClusterSession(entry.hostNodeId, s.id);
                  }
                }}
              >
                <Trash2 size={13} />
              </button>
            </span>
          )}
        </div>

        {hasChildren && !isParentCollapsed && (
          <div className="dsh-session-children">
            {children.map((child) => renderSessionNode(child, depth + 1, nextVisited))}
          </div>
        )}
      </div>
    );
  };

  const renderTriageCard = (entry: ClusterSessionEntry, isPrioritySection: boolean) => {
    const s = entry.session;
    const compositeId = `${entry.nodeId}:${s.id}`;
    const isSelected = isEntryActive(entry);
    const cleanTitle = cleanSessionTitle(s.title);
    const folder = folderBaseName(s.cwd);
    const statusKind = s.has_pending_approval
      ? 'approval'
      : s.has_pending_elicitation
        ? 'elicitation'
        : s.is_busy
          ? 'busy'
          : s.has_unread
            ? 'unread'
            : null;
    const previewText =
      s.last_preview ||
      (s.is_busy
        ? 'Agent is currently working…'
        : s.model
          ? `${s.acp_profile ? `acp:${s.acp_profile} · ` : ''}${s.model}`
          : folder);

    return (
      <button
        key={compositeId}
        type="button"
        className={`dsh-triage-card${isSelected ? ' selected' : ''}${isPrioritySection ? ' priority' : ''}`}
        onClick={() => {
          onSelectClusterSession(entry.hostNodeId, s.id);
          if (isMobile) onCloseMobile();
        }}
        title={[
          s.title,
          `Node: ${entry.nodeId}${entry.isLocal ? ' (local)' : ''}`,
          s.cwd,
          s.last_preview || null,
        ]
          .filter(Boolean)
          .join('\n')}
      >
        <div className="dsh-triage-top">
          <span className="dsh-triage-title">{cleanTitle}</span>
          <span className="dsh-triage-right">
            {!isPrioritySection && (
              <span className="dsh-triage-folder" title={s.cwd}>
                {folder}
              </span>
            )}
            {statusKind && (
              <span
                className={`dsh-triage-dot ${statusKind}`}
                title={
                  statusKind === 'approval'
                    ? 'Pending approval'
                    : statusKind === 'elicitation'
                      ? 'Waiting for input'
                      : statusKind === 'busy'
                        ? 'Running'
                        : 'Unread reply'
                }
              />
            )}
          </span>
        </div>

        <div className="dsh-triage-preview">{previewText}</div>

        {(isAllNodesScope || isPrioritySection) && (
          <div className="dsh-triage-meta">
            {isAllNodesScope && (
              <span className="dsh-triage-node">{shortNodeTag(entry.nodeId)}</span>
            )}
            {isPrioritySection && <span className="dsh-triage-meta-folder">{folder}</span>}
            {s.has_pending_approval && <span className="dsh-triage-pill error">approval</span>}
            {s.has_pending_elicitation && <span className="dsh-triage-pill warn">input</span>}
            {s.is_busy && <span className="dsh-triage-pill success">busy</span>}
            <span className="dsh-triage-time">{fmtRelativeTime(s.updated_at)}</span>
          </div>
        )}
      </button>
    );
  };

  const cycleTheme = () => {
    const order: ThemePref[] = ['light', 'dark', 'system'];
    const next = order[(order.indexOf(themePref) + 1) % order.length];
    onChangeTheme(next);
  };

  if (collapsed && !isMobile) {
    return (
      <aside className="dsh-sidebar collapsed">
        <div className="dsh-logo-row">
          <button
            type="button"
            className="dsh-rail-btn dsh-rail-toggle"
            title="Expand sidebar (⌘B)"
            onClick={onToggleCollapse}
          >
            <span className="dsh-rail-mark">
              <AnixMark size={22} />
            </span>
            <span className="dsh-rail-expand">
              <PanelLeft size={18} />
            </span>
          </button>
        </div>

        <button
          type="button"
          className={`dsh-rail-btn${activeView === 'chat' ? ' active' : ''}`}
          title="Chat Workbench (⌘1)"
          onClick={() => onChangeView('chat')}
        >
          <MessageSquare size={17} />
        </button>

        <button
          type="button"
          className={`dsh-rail-btn${activeView === 'hive' ? ' active' : ''}`}
          title={`Hive Mesh Topology (⌘2 · ${hiveOnlineCount} online)`}
          style={{ marginTop: 4 }}
          onClick={() => onChangeView('hive')}
        >
          <Network size={17} />
        </button>

        <button
          type="button"
          className="dsh-rail-btn"
          title="New Session"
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
          className="dsh-rail-btn"
          title="Command Palette (⌘K)"
          style={{ marginTop: 4 }}
          onClick={onOpenCommandPalette}
        >
          <Search size={17} />
        </button>

        <div style={{ flex: 1 }} />

        <button
          type="button"
          className="dsh-rail-btn"
          title={`Appearance: ${themePref} (click to cycle)`}
          onClick={cycleTheme}
        >
          {themePref === 'light' ? (
            <Sun size={17} />
          ) : themePref === 'dark' ? (
            <Moon size={17} />
          ) : (
            <Monitor size={17} />
          )}
        </button>
      </aside>
    );
  }

  return (
    <>
      {isMobile && mobileOpen && (
        <div className="dsh-mobile-backdrop" onClick={onCloseMobile} aria-hidden="true" />
      )}
      <aside
        className={`dsh-sidebar${dragging ? ' dragging' : ''}${
          isMobile ? ` mobile-drawer${mobileOpen ? ' open' : ''}` : ''
        }`}
        style={isMobile ? undefined : { width }}
      >
        <div className="dsh-logo-row">
          <div className="dsh-brand">
            <AnixMark size={21} />
            <span className="dsh-brand-name">Anix</span>
            {host && <span className="dsh-brand-ver">v{host.version}</span>}
          </div>
          <div className="dsh-logo-actions">
            <button
              type="button"
              className={`dsh-triage-toggle-btn${sidebarViewMode === 'priority' ? ' active' : ''}`}
              title={
                sidebarViewMode === 'priority'
                  ? 'Switch to Project Folder view'
                  : `Switch to Priority Inbox view${priorityCount > 0 ? ` (${priorityCount} active)` : ''}`
              }
              aria-pressed={sidebarViewMode === 'priority'}
              onClick={() =>
                onChangeSidebarViewMode(sidebarViewMode === 'priority' ? 'projects' : 'priority')
              }
            >
              <ListFilter size={15} />
              {sidebarViewMode !== 'priority' && priorityCount > 0 && (
                <span className="dsh-triage-toggle-badge">
                  {priorityCount > 9 ? '9+' : priorityCount}
                </span>
              )}
            </button>
            <button
              type="button"
              className="dsh-icon-btn"
              title="Command Palette (⌘K)"
              onClick={onOpenCommandPalette}
            >
              <Search size={15} />
            </button>
            <button
              type="button"
              className="dsh-icon-btn"
              title={isMobile ? 'Close menu' : 'Collapse sidebar (⌘B)'}
              onClick={isMobile ? onCloseMobile : onToggleCollapse}
            >
              {isMobile ? <X size={17} /> : <PanelLeft size={16} />}
            </button>
          </div>
        </div>

        <div className="dsh-mode-switch" role="tablist" aria-label="Workspace View">
          <button
            type="button"
            role="tab"
            aria-selected={activeView === 'chat'}
            className={`dsh-mode-tab${activeView === 'chat' ? ' active' : ''}`}
            onClick={() => {
              onChangeView('chat');
              if (isMobile) onCloseMobile();
            }}
            title="Chat Workbench (⌘1)"
          >
            <MessageSquare size={13} />
            <span>Chat</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={activeView === 'hive'}
            className={`dsh-mode-tab${activeView === 'hive' ? ' active' : ''}`}
            onClick={() => {
              onChangeView('hive');
              if (isMobile) onCloseMobile();
            }}
            title="Hive Mesh Topology (⌘2)"
          >
            <Network size={13} />
            <span>Hive</span>
            {hiveOnlineCount > 0 && <span className="dsh-mode-badge">{hiveOnlineCount}</span>}
          </button>
        </div>

        {/* Multi-node scope switcher (All Nodes vs specific machine) */}
        {showNodeScopeBar && (
          <div className="dsh-node-scope-row">
            <span className="dsh-node-scope-ico">
              {isAllNodesScope ? (
                <Layers size={13} />
              ) : sidebarNodeScope === localGatewayId ? (
                <Laptop size={13} />
              ) : (
                <Server size={13} />
              )}
            </span>
            <select
              className="dsh-node-scope-select"
              aria-label="Filter sessions by Hive node"
              value={isAllNodesScope ? '__all__' : sidebarNodeScope}
              onChange={(e) => onChangeSidebarNodeScope(e.target.value)}
            >
              {workbenchGateways.length > 1 && (
                <option value="__all__">
                  All nodes ({workbenchGateways.length} online)
                </option>
              )}
              {workbenchGateways.map((gw) => (
                <option key={gw.id} value={gw.id}>
                  {gw.is_local ? `${gw.id} (This computer)` : gw.id}
                </option>
              ))}
            </select>
            {syncProgress && (
              <Loader2
                size={12}
                className="dsh-spin dsh-node-scope-spin"
                aria-label={`Syncing ${syncProgress.done}/${syncProgress.total} nodes`}
              />
            )}
            {!isAllNodesScope && activeNodeId && (
              <button
                type="button"
                className="dsh-remote-node-back"
                onClick={() => {
                  onChangeSidebarNodeScope(localGatewayId);
                  onSwitchLocalNode();
                }}
                title="Switch back to this computer"
              >
                Local
              </button>
            )}
          </div>
        )}

        <div className="dsh-new-session-wrap">
          <button
            type="button"
            className="dsh-new-session-btn"
            onClick={() => {
              onChangeView('chat');
              const targetHost =
                isAllNodesScope
                  ? activeNodeId
                  : sidebarNodeScope === localGatewayId
                    ? null
                    : sidebarNodeScope;
              onOpenNewModal(undefined, targetHost);
              if (isMobile) onCloseMobile();
            }}
          >
            <Plus size={16} strokeWidth={2} />
            <span>New Session</span>
          </button>

          <div className="dsh-search-box">
            <Search size={13} className="dsh-search-icon" />
            <input
              ref={searchInputRef}
              type="text"
              className="dsh-search-input"
              placeholder={
                isAllNodesScope
                  ? 'Filter all nodes & sessions…'
                  : 'Filter sessions…'
              }
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
          </div>
        </div>

        <div className="dsh-sidebar-scroll">
          {sidebarViewMode === 'priority' ? (
            /* ─────────────────── PRIORITY / TRIAGE INBOX VIEW ─────────────────── */
            priorityEntries.length === 0 && timeBuckets.length === 0 ? (
              <div
                style={{
                  padding: '28px 12px',
                  textAlign: 'center',
                  fontSize: 12.5,
                  color: 'var(--dsw-alias-label-tertiary)',
                }}
              >
                {query ? 'No matching sessions' : 'No sessions yet'}
              </div>
            ) : (
              <div className="dsh-triage-feed">
                {priorityEntries.length > 0 && (
                  <div className="dsh-triage-section">
                    <div className="dsh-triage-section-hdr">
                      <span>Priority</span>
                      <span className="dsh-triage-section-count">{priorityEntries.length}</span>
                    </div>
                    <div className="dsh-triage-list">
                      {priorityEntries.map((entry) => renderTriageCard(entry, true))}
                    </div>
                  </div>
                )}

                {timeBuckets.map((bucket) => (
                  <div key={bucket.label} className="dsh-triage-section">
                    <div className="dsh-triage-section-hdr">
                      <span>{bucket.label}</span>
                    </div>
                    <div className="dsh-triage-list">
                      {bucket.items.map((entry) => renderTriageCard(entry, false))}
                    </div>
                  </div>
                ))}
              </div>
            )
          ) : workspaceGroups.length === 0 ? (
            <div
              style={{
                padding: '28px 12px',
                textAlign: 'center',
                fontSize: 12.5,
                color: 'var(--dsw-alias-label-tertiary)',
              }}
            >
              {query ? 'No matching sessions' : 'No sessions yet'}
            </div>
          ) : (
            /* ─────────────────── PROJECT FOLDER TREE VIEW (SCHEME A) ─────────────────── */
            workspaceGroups.map((grp) => {
              const hasQuery = Boolean(query.trim());
              const isClosed = Boolean(collapsedGroups[grp.groupKey]) && !hasQuery;
              const isExpanded = Boolean(expandedProjects[grp.groupKey]) || hasQuery;
              const menuOpen = openMenuKey === grp.groupKey;
              const visibleItems = (() => {
                if (isExpanded || grp.items.length <= DEFAULT_VISIBLE_PER_PROJECT) {
                  return grp.items;
                }
                const head = grp.items.slice(0, DEFAULT_VISIBLE_PER_PROJECT);
                const extras: ClusterSessionEntry[] = [];
                for (const it of grp.items.slice(DEFAULT_VISIBLE_PER_PROJECT)) {
                  if (isEntryActive(it) || it.session.has_unread) {
                    extras.push(it);
                  }
                }
                return extras.length > 0 ? [...head, ...extras] : head;
              })();
              const unreadInGroup = grp.items.filter(
                (it) => Boolean(it.session.has_unread) && !it.session.is_busy,
              ).length;
              const hiddenCount = grp.items.length - visibleItems.length;
              const deletableItems = grp.items.filter((it) => !isEntryActive(it));

              return (
                <div
                  key={grp.groupKey}
                  className={`dsh-project-group${menuOpen ? ' has-open-menu' : ''}`}
                  ref={menuOpen ? menuContainerRef : undefined}
                >
                  <div
                    className={`dsh-project-row${menuOpen ? ' menu-open' : ''}`}
                    title={`${grp.nodeId}: ${grp.cwd}`}
                    onClick={() =>
                      setCollapsedGroups((prev) => ({
                        ...prev,
                        [grp.groupKey]: !prev[grp.groupKey],
                      }))
                    }
                  >
                    <span className={`dsh-project-slot${grp.isCurrent ? ' active-folder' : ''}`}>
                      <Folder size={14} className="dsh-project-folder" />
                      <ChevronRight
                        size={14}
                        className="dsh-project-chevron"
                        style={{
                          transform: isClosed ? undefined : 'rotate(90deg)',
                          transition: 'transform 150ms ease',
                        }}
                      />
                    </span>
                    <span className="dsh-project-name">{grp.name}</span>
                    {isAllNodesScope && (
                      <span
                        className="dsh-folder-node-pill"
                        title={`Hosted on ${grp.nodeId}`}
                      >
                        {shortNodeTag(grp.nodeId)}
                      </span>
                    )}
                    {isClosed && unreadInGroup > 0 && (
                      <span
                        className="dsh-folder-unread-badge"
                        title={`${unreadInGroup} session(s) with unread reply`}
                      >
                        {unreadInGroup}
                      </span>
                    )}
                    {grp.isPinned && (
                      <Pin
                        size={11}
                        className="dsh-project-pin-icon"
                        aria-label="Pinned project"
                      />
                    )}
                    <span className="dsh-project-actions">
                      <button
                        type="button"
                        className="dsh-row-action-btn"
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
                        className="dsh-row-action-btn"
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
                    </span>
                  </div>

                  {menuOpen && (
                    <div className="dsh-project-menu" role="menu">
                      <button
                        type="button"
                        role="menuitem"
                        className="dsh-project-menu-item"
                        onClick={() => {
                          togglePinProject(grp.pinKey);
                          setOpenMenuKey(null);
                        }}
                      >
                        {grp.isPinned ? <PinOff size={13} /> : <Pin size={13} />}
                        <span>{grp.isPinned ? 'Unpin project' : 'Pin to top'}</span>
                      </button>
                      <button
                        type="button"
                        role="menuitem"
                        className="dsh-project-menu-item"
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
                        className="dsh-project-menu-item"
                        onClick={() => {
                          setOpenMenuKey(null);
                          void navigator.clipboard.writeText(grp.cwd).then(() => {
                            onToast?.(`Copied ${grp.cwd}`, 'info');
                          });
                        }}
                      >
                        <Copy size={13} />
                        <span>Copy path</span>
                      </button>
                      {deletableItems.length > 0 && (
                        <>
                          <div className="dsh-project-menu-sep" />
                          <button
                            type="button"
                            role="menuitem"
                            className="dsh-project-menu-item danger"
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
                    visibleItems.map((entry) => renderSessionNode(entry, 0, new Set()))}

                  {!isClosed && !hasQuery && grp.items.length > DEFAULT_VISIBLE_PER_PROJECT && (
                    <button
                      type="button"
                      className="dsh-project-more-btn"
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
            })
          )}
        </div>

        <div className="dsh-sidebar-footer">
          <div className="dsh-segmented" role="radiogroup" aria-label="Appearance">
            {(
              [
                ['light', Sun, 'Light'],
                ['dark', Moon, 'Dark'],
                ['system', Monitor, 'Auto'],
              ] as const
            ).map(([val, Icon, label]) => (
              <button
                key={val}
                type="button"
                className={`dsh-seg-btn${themePref === val ? ' active' : ''}`}
                onClick={() => onChangeTheme(val)}
              >
                <Icon size={12} />
                <span>{label}</span>
              </button>
            ))}
          </div>
        </div>
      </aside>
    </>
  );
}
