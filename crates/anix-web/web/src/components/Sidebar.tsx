import { useMemo, useState } from 'react';
import {
  Folder,
  GitBranch,
  Monitor,
  Moon,
  PanelLeftClose,
  Plus,
  Search,
  Sun,
  Trash2,
} from 'lucide-react';
import type { ThemePref } from '../hooks/useTheme';
import { fmtRelativeTime, shortPath } from '../lib/format';
import type { HostInfo, SessionListItem } from '../types';

interface SidebarProps {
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

export function Sidebar({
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

  const { currentProject, otherWorkspaces } = useMemo(() => {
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

    const cur: SessionListItem[] = [];
    const other: SessionListItem[] = [];
    for (const s of filtered) {
      if (s.is_current_project) cur.push(s);
      else other.push(s);
    }
    return { currentProject: cur, otherWorkspaces: other };
  }, [sessions, query]);

  const renderRow = (s: SessionListItem) => {
    const isActive = s.id === activeSessionId || s.id === switchingSessionId;
    const cleanTitle = s.title.replace(/^\[acp:[^\]]+\]\s*/, '');
    return (
      <div
        key={s.id}
        className={`dsw-session-row${isActive ? ' active' : ''}`}
        onClick={() => onSelectSession(s.id)}
        title={`${s.title}\n${s.cwd}`}
      >
        {s.has_pending_approval ? (
          <span className="dsw-session-dot approval" title="Approval pending" />
        ) : s.is_busy ? (
          <span className="dsw-session-dot busy" title="Running" />
        ) : null}

        <div className="dsw-session-body">
          <div className="dsw-session-title">{cleanTitle || 'Untitled session'}</div>
          <div className="dsw-session-meta">
            {s.acp_profile && <span className="dsw-session-tag">acp:{s.acp_profile}</span>}
            {!s.is_current_project && (
              <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                {shortPath(s.cwd)}
              </span>
            )}
            <span style={{ marginLeft: 'auto', flexShrink: 0 }}>
              {fmtRelativeTime(s.updated_at)}
            </span>
          </div>
        </div>

        {s.id !== activeSessionId && (
          <div className="dsw-session-hover-actions">
            <button
              type="button"
              className="dsw-session-hover-btn danger"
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
          </div>
        )}
      </div>
    );
  };

  return (
    <aside className={`dsw-sidebar${collapsed ? ' collapsed' : ''}`}>
      <div className="dsw-sidebar-top">
        <div className="dsw-brand">
          <span className="dsw-brand-mark">A</span>
          <span>Anix</span>
        </div>
        <button
          type="button"
          className="dsw-icon-btn"
          title="Collapse sidebar (⌘B)"
          onClick={onToggleCollapse}
        >
          <PanelLeftClose size={16} />
        </button>
      </div>

      <div className="dsw-sidebar-actions">
        <button type="button" className="dsw-btn-primary" onClick={onOpenNewModal}>
          <Plus size={15} />
          <span>New Session</span>
        </button>
        <div className="dsw-search-wrap">
          <Search size={13} className="dsw-search-icon" />
          <input
            type="text"
            className="dsw-search-input"
            placeholder="Filter sessions…"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
      </div>

      <div className="dsw-session-list">
        {currentProject.length > 0 && (
          <>
            <div className="dsw-session-group-label">Current workspace</div>
            {currentProject.map(renderRow)}
          </>
        )}
        {otherWorkspaces.length > 0 && (
          <>
            <div className="dsw-session-group-label">Other workspaces</div>
            {otherWorkspaces.map(renderRow)}
          </>
        )}
        {currentProject.length === 0 && otherWorkspaces.length === 0 && (
          <div
            style={{
              padding: '24px 12px',
              textAlign: 'center',
              fontSize: 12,
              color: 'var(--dsw-text-muted)',
            }}
          >
            {query ? 'No matching sessions' : 'No sessions yet'}
          </div>
        )}
      </div>

      <div className="dsw-sidebar-footer">
        {host && (
          <div className="dsw-ws-info">
            <span className="dsw-ws-cwd" title={host.cwd}>
              <Folder size={12} style={{ flexShrink: 0 }} />
              {shortPath(host.cwd)}
            </span>
            {host.git_branch && (
              <span
                style={{
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 3,
                  flexShrink: 0,
                  fontFamily: 'var(--dsw-font-mono)',
                  fontSize: 11,
                }}
                title={host.git_dirty ? 'Dirty working tree' : 'Clean working tree'}
              >
                <GitBranch size={11} />
                {host.git_branch}
                {host.git_dirty ? '*' : ''}
              </span>
            )}
          </div>
        )}

        <div className="dsw-theme-seg" role="radiogroup" aria-label="Theme">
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
              className={`dsw-theme-btn${themePref === val ? ' active' : ''}`}
              onClick={() => onChangeTheme(val)}
            >
              <Icon size={11} />
              <span>{label}</span>
            </button>
          ))}
        </div>
      </div>
    </aside>
  );
}
