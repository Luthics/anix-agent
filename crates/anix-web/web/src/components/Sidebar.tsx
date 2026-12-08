import { useMemo, useRef, useState } from 'react';
import {
  ChevronRight,
  Folder,
  Laptop,
  MessageSquare,
  Monitor,
  Moon,
  Network,
  PanelLeft,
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
  onOpenNewModal: () => void;
  onDeleteSession: (id: string) => void;
  themePref: ThemePref;
  onChangeTheme: (pref: ThemePref) => void;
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
  themePref,
  onChangeTheme,
}: SidebarProps) {
  const [query, setQuery] = useState('');
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});
  const searchInputRef = useRef<HTMLInputElement | null>(null);

  // Group sessions by workspace directory just like DSH Desktop's WorkspaceBrowser
  const workspaceGroups = useMemo(() => {
    const q = query.trim().toLowerCase();
    const filtered = q
      ? sessions.filter(
          (s) =>
            s.title.toLowerCase().includes(q) ||
            s.id.toLowerCase().includes(q) ||
            (s.acp_profile && s.acp_profile.toLowerCase().includes(q)) ||
            s.cwd.toLowerCase().includes(q),
        )
      : sessions;

    const map = new Map<string, { cwd: string; name: string; isCurrent: boolean; items: SessionListItem[] }>();
    for (const s of filtered) {
      const key = s.cwd || host?.cwd || 'Workspace';
      let grp = map.get(key);
      if (!grp) {
        grp = {
          cwd: key,
          name: folderBaseName(key),
          isCurrent: s.is_current_project,
          items: [],
        };
        map.set(key, grp);
      }
      if (s.is_current_project) grp.isCurrent = true;
      grp.items.push(s);
    }
    return Array.from(map.values()).sort((a, b) => {
      if (a.isCurrent !== b.isCurrent) return a.isCurrent ? -1 : 1;
      return a.name.localeCompare(b.name);
    });
  }, [sessions, query, host?.cwd]);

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
            const isClosed = Boolean(collapsedGroups[grp.cwd]) && !query.trim();
            return (
              <div key={grp.cwd} style={{ marginBottom: 4 }}>
                <div
                  className="dsh-project-row"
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
                </div>

                {!isClosed &&
                  grp.items.map((s) => {
                    const isSelected = s.id === activeSessionId || s.id === switchingSessionId;
                    const cleanTitle = s.title
                      .replace(/^\[acp:[^\]]+\]\s*/, '')
                      .replace(/^\[(agy|claude|codex)\]\s*/i, '');
                    const tooltipLines = [
                      s.title,
                      s.model ? `Model: ${s.model}` : null,
                      s.import_source ? `Imported static WAL (${s.import_source})` : null,
                      s.cwd,
                    ].filter(Boolean);
                    return (
                      <div
                        key={s.id}
                        className={`dsh-session-row${isSelected ? ' selected' : ''}`}
                        onClick={() => {
                          onChangeView('chat');
                          onSelectSession(s.id);
                          if (isMobile) onCloseMobile();
                        }}
                        title={tooltipLines.join('\n')}
                      >
                        {(s.has_pending_approval || s.has_pending_elicitation || s.is_busy) && (
                          <span className="dsh-session-slot">
                            <span
                              className={`dsh-state-dot ${
                                s.has_pending_approval
                                  ? 'approval'
                                  : s.has_pending_elicitation
                                    ? 'elicitation'
                                    : 'busy'
                              }`}
                              title={
                                s.has_pending_approval
                                  ? 'Pending approval'
                                  : s.has_pending_elicitation
                                    ? 'Waiting for input'
                                    : 'Running'
                              }
                            />
                          </span>
                        )}

                        <span className="dsh-session-title">
                          {cleanTitle || 'New session'}
                        </span>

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

                        <span className="dsh-session-time">
                          {fmtRelativeTime(s.updated_at)}
                        </span>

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
                    );
                  })}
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
