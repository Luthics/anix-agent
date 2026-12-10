import { type ReactNode, useEffect, useMemo, useRef, useState } from 'react';
import {
  ChevronRight,
  Copy,
  Folder,
  Laptop,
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
  SquarePen,
  Sun,
  Trash2,
  X,
} from 'lucide-react';
import type { ThemePref } from '../hooks/useTheme';
import { fmtRelativeTime } from '../lib/format';
import type { HostInfo, SessionListItem } from '../types';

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
  onSwitchLocalNode: () => void;
  host: HostInfo | null;
  sessions: SessionListItem[];
  activeSessionId: string | null;
  switchingSessionId: string | null;
  onSelectSession: (id: string) => void;
  onOpenNewModal: (cwd?: string) => void;
  onDeleteSession: (id: string) => void;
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
  const parts = path.replace(/\/+$/, '').split('/').filter(Boolean);
  return parts[parts.length - 1] || path || 'Workspace';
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
  onSwitchLocalNode,
  host,
  sessions,
  activeSessionId,
  switchingSessionId,
  onSelectSession,
  onOpenNewModal,
  onDeleteSession,
  onToast,
  themePref,
  onChangeTheme,
}: SidebarProps) {
  const [query, setQuery] = useState('');
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});
  const [collapsedParents, setCollapsedParents] = useState<Record<string, boolean>>({});
  const [expandedProjects, setExpandedProjects] = useState<Record<string, boolean>>({});
  const [pinnedProjects, setPinnedProjects] = useState<string[]>(() => loadPinnedProjects());
  const [openMenuCwd, setOpenMenuCwd] = useState<string | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);
  const menuContainerRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!openMenuCwd) return;
    const onDown = (e: MouseEvent) => {
      if (menuContainerRef.current && !menuContainerRef.current.contains(e.target as Node)) {
        setOpenMenuCwd(null);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpenMenuCwd(null);
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [openMenuCwd]);

  const togglePinProject = (cwd: string) => {
    setPinnedProjects((prev) => {
      const next = prev.includes(cwd) ? prev.filter((x) => x !== cwd) : [cwd, ...prev];
      try {
        window.localStorage.setItem(PINNED_PROJECTS_KEY, JSON.stringify(next));
      } catch {
        // ignore storage quota errors
      }
      return next;
    });
  };

  // Group top-level sessions by workspace directory and attach delegated child sessions
  // directly beneath their parent session as a collapsible tree (even when the child runs
  // in an isolated git worktree cwd).
  const { workspaceGroups, childrenByParent } = useMemo(() => {
    const q = query.trim().toLowerCase();
    const filtered = q
      ? sessions.filter(
          (s) =>
            s.title.toLowerCase().includes(q) ||
            s.id.toLowerCase().includes(q) ||
            (s.acp_profile && s.acp_profile.toLowerCase().includes(q)) ||
            (s.worktree_branch && s.worktree_branch.toLowerCase().includes(q)) ||
            s.cwd.toLowerCase().includes(q),
        )
      : sessions;

    const filteredById = new Map<string, SessionListItem>();
    for (const s of filtered) {
      filteredById.set(s.id, s);
    }

    const childrenMap = new Map<string, SessionListItem[]>();
    const roots: SessionListItem[] = [];
    for (const s of filtered) {
      const pid = s.parent_session_id;
      if (pid && pid !== s.id && filteredById.has(pid)) {
        const list = childrenMap.get(pid);
        if (list) list.push(s);
        else childrenMap.set(pid, [s]);
      } else {
        roots.push(s);
      }
    }

    const map = new Map<
      string,
      { cwd: string; name: string; isCurrent: boolean; isPinned: boolean; items: SessionListItem[] }
    >();
    const pinnedSet = new Set(pinnedProjects);
    for (const s of roots) {
      const key = s.cwd || host?.cwd || 'Workspace';
      let grp = map.get(key);
      if (!grp) {
        grp = {
          cwd: key,
          name: folderBaseName(key),
          isCurrent: s.is_current_project,
          isPinned: pinnedSet.has(key),
          items: [],
        };
        map.set(key, grp);
      }
      if (s.is_current_project) grp.isCurrent = true;
      grp.items.push(s);
    }
    const sorted = Array.from(map.values()).sort((a, b) => {
      if (a.isPinned !== b.isPinned) return a.isPinned ? -1 : 1;
      if (a.isCurrent !== b.isCurrent) return a.isCurrent ? -1 : 1;
      return a.name.localeCompare(b.name);
    });
    return { workspaceGroups: sorted, childrenByParent: childrenMap };
  }, [sessions, query, host?.cwd, pinnedProjects]);

  const renderSessionNode = (
    s: SessionListItem,
    depth: number,
    visited: Set<string>,
  ): ReactNode => {
    if (visited.has(s.id)) return null;
    const nextVisited = new Set(visited);
    nextVisited.add(s.id);

    const children = childrenByParent.get(s.id) ?? [];
    const hasChildren = children.length > 0;
    const isParentCollapsed = Boolean(collapsedParents[s.id]);
    const isSelected = s.id === activeSessionId || s.id === switchingSessionId;
    const isUnread = Boolean(s.has_unread) && !s.is_busy;
    const isSub = depth > 0 || Boolean(s.parent_session_id || s.delegated_by);
    const cleanTitle = s.title
      .replace(/^\[acp:[^\]]+\]\s*/, '')
      .replace(/^\[(agy|claude|codex|sub)\]\s*/i, '');
    const tooltipLines = [
      s.title,
      isUnread ? 'Unread reply' : null,
      s.parent_session_id ? `Parent: ${s.parent_session_id}` : null,
      s.workspace_mode ? `Workspace: ${s.workspace_mode}` : null,
      s.worktree_branch ? `Branch: ${s.worktree_branch}` : null,
      s.model ? `Model: ${s.model}` : null,
      s.import_source ? `Imported static WAL (${s.import_source})` : null,
      s.cwd,
    ].filter(Boolean);

    return (
      <div key={s.id} className={depth > 0 ? 'dsh-session-tree-node child' : 'dsh-session-tree-node'}>
        <div
          className={`dsh-session-row${isSelected ? ' selected' : ''}${isUnread ? ' unread' : ''}${depth > 0 ? ' child' : ''}`}
          onClick={() => {
            onChangeView('chat');
            onSelectSession(s.id);
            if (isMobile) onCloseMobile();
          }}
          title={tooltipLines.join('\n')}
        >
          {hasChildren && (
            <button
              type="button"
              className="dsh-tree-caret-btn"
              title={isParentCollapsed ? `Expand ${children.length} sub-session(s)` : 'Collapse sub-sessions'}
              onClick={(e) => {
                e.stopPropagation();
                setCollapsedParents((prev) => ({ ...prev, [s.id]: !isParentCollapsed }));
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

          <span className="dsh-session-title">{cleanTitle || 'New session'}</span>

          {isUnread && (
            <span className="dsh-unread-chip" title="New unread reply">
              new
            </span>
          )}

          {hasChildren && isParentCollapsed && (
            <span className="dsh-sub-count-chip" title={`${children.length} delegated sub-session(s)`}>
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

          {s.id !== activeSessionId && (
            <span className="dsh-session-actions">
              <button
                type="button"
                className="dsh-row-action-btn danger"
                title="Delete session"
                onClick={(e) => {
                  e.stopPropagation();
                  if (window.confirm(`Delete session "${cleanTitle}"?`)) {
                    onDeleteSession(s.id);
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
          title="New Session (⌘K)"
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
          title="Search sessions"
          style={{ marginTop: 4 }}
          onClick={() => {
            onToggleCollapse();
            window.setTimeout(() => searchInputRef.current?.focus(), 220);
          }}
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
          <button
            type="button"
            className="dsh-icon-btn"
            title={isMobile ? 'Close menu' : 'Collapse sidebar (⌘B)'}
            onClick={isMobile ? onCloseMobile : onToggleCollapse}
          >
            {isMobile ? <X size={17} /> : <PanelLeft size={16} />}
          </button>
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
          {hiveOnlineCount > 0 && (
            <span className="dsh-mode-badge">{hiveOnlineCount}</span>
          )}
        </button>
      </div>

      {activeNodeId && (
        <div className="dsh-remote-node-banner">
          <span className="dsh-remote-node-label" title={`Connected to remote node ${activeNodeId}`}>
            <Laptop size={12} />
            <span>{activeNodeId}</span>
          </span>
          <button
            type="button"
            className="dsh-remote-node-back"
            onClick={onSwitchLocalNode}
            title="Switch back to this computer"
          >
            Local
          </button>
        </div>
      )}

      <div className="dsh-new-session-wrap">
        <button
          type="button"
          className="dsh-new-session-btn"
          onClick={() => {
            onChangeView('chat');
            onOpenNewModal();
            if (isMobile) onCloseMobile();
          }}
        >
          <Plus size={16} strokeWidth={2} />
          <span>New Session</span>
          <span className="dsh-new-session-kbd">⌘K</span>
        </button>

        <div className="dsh-search-box">
          <Search size={13} className="dsh-search-icon" />
          <input
            ref={searchInputRef}
            type="text"
            className="dsh-search-input"
            placeholder="Search sessions…"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
      </div>

      <div className="dsh-sidebar-scroll">
        {workspaceGroups.length === 0 ? (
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
          workspaceGroups.map((grp) => {
            const hasQuery = Boolean(query.trim());
            const isClosed = Boolean(collapsedGroups[grp.cwd]) && !hasQuery;
            const isExpanded = Boolean(expandedProjects[grp.cwd]) || hasQuery;
            const menuOpen = openMenuCwd === grp.cwd;
            const visibleItems = (() => {
              if (isExpanded || grp.items.length <= DEFAULT_VISIBLE_PER_PROJECT) {
                return grp.items;
              }
              const head = grp.items.slice(0, DEFAULT_VISIBLE_PER_PROJECT);
              const extras: SessionListItem[] = [];
              const activeId = switchingSessionId ?? activeSessionId;
              for (const it of grp.items.slice(DEFAULT_VISIBLE_PER_PROJECT)) {
                if (it.id === activeId || it.has_unread) {
                  extras.push(it);
                }
              }
              return extras.length > 0 ? [...head, ...extras] : head;
            })();
            const unreadInGroup = grp.items.filter((it) => Boolean(it.has_unread) && !it.is_busy).length;
            const hiddenCount = grp.items.length - visibleItems.length;
            const deletableItems = grp.items.filter((it) => it.id !== activeSessionId);

            return (
              <div
                key={grp.cwd}
                className={`dsh-project-group${menuOpen ? ' has-open-menu' : ''}`}
                ref={menuOpen ? menuContainerRef : undefined}
              >
                <div
                  className={`dsh-project-row${menuOpen ? ' menu-open' : ''}`}
                  title={grp.cwd}
                  onClick={() =>
                    setCollapsedGroups((prev) => ({ ...prev, [grp.cwd]: !prev[grp.cwd] }))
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
                  {isClosed && unreadInGroup > 0 && (
                    <span
                      className="dsh-folder-unread-badge"
                      title={`${unreadInGroup} session(s) with unread reply`}
                    >
                      {unreadInGroup}
                    </span>
                  )}
                  {grp.isPinned && (
                    <Pin size={11} className="dsh-project-pin-icon" aria-label="Pinned project" />
                  )}
                  <span className="dsh-project-actions">
                    <button
                      type="button"
                      className="dsh-row-action-btn"
                      title="Project actions"
                      aria-expanded={menuOpen}
                      onClick={(e) => {
                        e.stopPropagation();
                        setOpenMenuCwd((prev) => (prev === grp.cwd ? null : grp.cwd));
                      }}
                    >
                      <MoreHorizontal size={14} />
                    </button>
                    <button
                      type="button"
                      className="dsh-row-action-btn"
                      title={`New session in ${grp.name}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        setOpenMenuCwd(null);
                        onChangeView('chat');
                        onOpenNewModal(grp.cwd);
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
                        togglePinProject(grp.cwd);
                        setOpenMenuCwd(null);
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
                        setOpenMenuCwd(null);
                        onChangeView('chat');
                        onOpenNewModal(grp.cwd);
                        if (isMobile) onCloseMobile();
                      }}
                    >
                      <SquarePen size={13} />
                      <span>New session here</span>
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      className="dsh-project-menu-item"
                      onClick={() => {
                        setOpenMenuCwd(null);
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
                            setOpenMenuCwd(null);
                            if (
                              window.confirm(
                                `Delete ${deletableItems.length} non-active session(s) in "${grp.name}"?`,
                              )
                            ) {
                              for (const item of deletableItems) {
                                onDeleteSession(item.id);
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
                  visibleItems.map((s) => renderSessionNode(s, 0, new Set()))}

                {!isClosed && !hasQuery && grp.items.length > DEFAULT_VISIBLE_PER_PROJECT && (
                  <button
                    type="button"
                    className="dsh-project-more-btn"
                    onClick={() =>
                      setExpandedProjects((prev) => ({ ...prev, [grp.cwd]: !isExpanded }))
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
