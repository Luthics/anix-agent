import { useMemo, useRef, useState } from 'react';
import {
  ChevronRight,
  Folder,
  GitBranch,
  Monitor,
  Moon,
  PanelLeft,
  Plus,
  Search,
  SquarePen,
  Sun,
  Trash2,
} from 'lucide-react';
import type { ThemePref } from '../hooks/useTheme';
import { fmtRelativeTime, shortPath } from '../lib/format';
import type { HostInfo, SessionListItem } from '../types';

interface SidebarProps {
  width: number;
  dragging: boolean;
  collapsed: boolean;
  onToggleCollapse: () => void;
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
  onToggleCollapse,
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

  if (collapsed) {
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
          className="dsh-rail-btn"
          title="New Session (⌘K)"
          onClick={onOpenNewModal}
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
    <aside
      className={`dsh-sidebar${dragging ? ' dragging' : ''}`}
      style={{ width }}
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
          title="Collapse sidebar (⌘B)"
          onClick={onToggleCollapse}
        >
          <PanelLeft size={16} />
        </button>
      </div>

      <div className="dsh-new-session-wrap">
        <button
          type="button"
          className="dsh-new-session-btn"
          onClick={onOpenNewModal}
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
                    const cleanTitle = s.title.replace(/^\[acp:[^\]]+\]\s*/, '');
                    return (
                      <div
                        key={s.id}
                        className={`dsh-session-row${isSelected ? ' selected' : ''}`}
                        onClick={() => onSelectSession(s.id)}
                        title={`${s.title}\n${s.cwd}`}
                      >
                        {(s.has_pending_approval || s.is_busy) && (
                          <span className="dsh-session-slot">
                            <span
                              className={`dsh-state-dot ${
                                s.has_pending_approval ? 'approval' : 'busy'
                              }`}
                            />
                          </span>
                        )}

                        <span className="dsh-session-title">
                          {cleanTitle || 'New session'}
                        </span>

                        {s.acp_profile && (
                          <span className="dsh-acp-chip">{s.acp_profile}</span>
                        )}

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
        {host && (
          <div className="dsh-sidebar-git">
            {host.git_branch ? (
              <span
                title={`${host.cwd} (${host.git_branch})`}
                style={{
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 4,
                  minWidth: 0,
                  overflow: 'hidden',
                  textOverflow: 'ellipsis',
                  whiteSpace: 'nowrap',
                  fontFamily: 'var(--ds-font-family-code)',
                  fontSize: 11,
                }}
              >
                <GitBranch size={11} style={{ flexShrink: 0 }} />
                <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>
                  {host.git_branch}
                  {host.git_dirty ? '*' : ''}
                </span>
              </span>
            ) : (
              <span
                title={host.cwd}
                style={{
                  overflow: 'hidden',
                  textOverflow: 'ellipsis',
                  whiteSpace: 'nowrap',
                  fontFamily: 'var(--ds-font-family-code)',
                  fontSize: 11,
                }}
              >
                {shortPath(host.cwd)}
              </span>
            )}
            <span
              style={{
                flexShrink: 0,
                fontFamily: 'var(--ds-font-family-code)',
                fontSize: 10.5,
                color: 'var(--dsw-alias-label-caption)',
              }}
            >
              {folderBaseName(host.cwd)}
            </span>
          </div>
        )}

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
  );
}
