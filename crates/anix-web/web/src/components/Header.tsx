import { useEffect, useState } from 'react';
import {
  Activity,
  Bell,
  FileDiff,
  GitBranch,
  Menu,
  Network,
  PanelRight,
  Search,
  Settings,
  ShieldCheck,
  WifiOff,
} from 'lucide-react';
import type { WsStatus } from '../hooks/useWorkbench';
import type { SessionSnapshot } from '../types';

export type InspectorTab = 'tree' | 'diff' | 'info' | 'hive';

interface HeaderProps {
  isHero: boolean;
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  snapshot: SessionSnapshot | null;
  wsStatus: WsStatus;
  inspectorTab: InspectorTab | null;
  onToggleInspector: (tab: InspectorTab) => void;
  onFocusWorker: (workerId: string) => void;
  onRenameSession: (title: string) => void;
  unreadNotifications: number;
  onOpenNotifications: () => void;
  onOpenSecurity: () => void;
  onOpenSettings: () => void;
  onOpenCommandPalette: () => void;
}

function folderBaseName(path: string | undefined): string {
  if (!path) return 'Workspace';
  const parts = path.replace(/\/+$/, '').split('/').filter(Boolean);
  return parts[parts.length - 1] || path;
}

export function Header({
  isHero,
  isMobile,
  onOpenMobileMenu,
  snapshot,
  wsStatus,
  inspectorTab,
  onToggleInspector,
  onFocusWorker,
  onRenameSession,
  unreadNotifications,
  onOpenNotifications,
  onOpenSecurity,
  onOpenSettings,
  onOpenCommandPalette,
}: HeaderProps) {
  const [editing, setEditing] = useState(false);
  const [draftTitle, setDraftTitle] = useState('');

  useEffect(() => {
    setEditing(false);
  }, [snapshot?.session_id]);

  const rawTitle = snapshot?.title || 'New session';
  const cleanTitle = rawTitle.replace(/^\[acp:[^\]]+\]\s*/, '');
  const acpProfile =
    snapshot?.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;
  const wsName = folderBaseName(snapshot?.cwd);

  const startEdit = () => {
    if (!snapshot) return;
    setDraftTitle(cleanTitle);
    setEditing(true);
  };

  const commitEdit = () => {
    setEditing(false);
    const trimmed = draftTitle.trim();
    if (!trimmed || !snapshot || trimmed === cleanTitle) return;
    const finalTitle = acpProfile ? `[acp:${acpProfile}] ${trimmed}` : trimmed;
    onRenameSession(finalTitle);
  };

  return (
    <header className={`dsh-header${isHero ? ' blank' : ''}`}>
      <div className="dsh-crumbs">
        {isMobile && (
          <button
            type="button"
            className="dsh-icon-btn dsh-mobile-menu-btn"
            onClick={onOpenMobileMenu}
            aria-label="Open menu"
            title="Sessions & Views"
          >
            <Menu size={18} />
          </button>
        )}
        {!isHero && snapshot && (
          <>
            <span className="dsh-crumb-ws" title={snapshot.cwd}>
              {wsName}
            </span>
            <span className="dsh-crumb-sep">/</span>
            {editing ? (
              <input
                className="dsh-crumb-input"
                value={draftTitle}
                autoFocus
                onChange={(e) => setDraftTitle(e.target.value)}
                onBlur={commitEdit}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') commitEdit();
                  if (e.key === 'Escape') setEditing(false);
                }}
              />
            ) : (
              <span
                className="dsh-crumb-current"
                title="Click to rename session"
                onClick={startEdit}
              >
                {cleanTitle}
              </span>
            )}

            {acpProfile && (
              <span
                className="dsh-header-badge"
                title={snapshot.capabilities.external_session_id || `ACP ${acpProfile}`}
              >
                acp:{acpProfile}
              </span>
            )}

            {snapshot.workers.length > 1 && (
              <div className="dsh-worker-tabs">
                {snapshot.workers.map((w) => (
                  <button
                    key={w.worker_id}
                    type="button"
                    className={`dsh-worker-tab${w.worker_id === snapshot.focused_worker ? ' active' : ''}`}
                    onClick={() => onFocusWorker(w.worker_id)}
                  >
                    {w.busy && <span className="dsh-state-dot busy" />}
                    <span>{w.worker_id}</span>
                  </button>
                ))}
              </div>
            )}
          </>
        )}

        {wsStatus !== 'connected' && (
          <span className="dsh-header-badge warn">
            <WifiOff size={11} />
            {wsStatus === 'connecting' ? 'Connecting…' : 'Reconnecting…'}
          </span>
        )}
      </div>

      <div className="dsh-header-utils">
        {isMobile ? (
          <button
            type="button"
            className="dsh-icon-btn"
            onClick={onOpenCommandPalette}
            title="Command Palette (⌘K)"
            aria-label="Global search and commands"
          >
            <Search size={15} />
          </button>
        ) : (
          <button
            type="button"
            className="dsh-cmdk-trigger"
            onClick={onOpenCommandPalette}
            title="Cross-node Command Palette (⌘K / Ctrl+K)"
          >
            <Search size={13} />
            <span>Search…</span>
            <kbd className="dsh-cmdk-kbd">⌘K</kbd>
          </button>
        )}
        <button
          type="button"
          className="dsh-icon-btn"
          onClick={onOpenSettings}
          title="Node Settings (Providers, Agent Prefs & Hive Config)"
        >
          <Settings size={15} />
        </button>
        <button
          type="button"
          className="dsh-icon-btn"
          onClick={onOpenSecurity}
          title="Cluster Security, Certs, ACL & Browser Sessions"
        >
          <ShieldCheck size={15} />
        </button>
        <button
          type="button"
          className="dsh-icon-btn"
          onClick={onOpenNotifications}
          title={
            unreadNotifications > 0
              ? `Hive Reports (${unreadNotifications} unread)`
              : 'Hive Reports & Notifications'
          }
          style={{ position: 'relative' }}
        >
          <Bell size={15} />
          {unreadNotifications > 0 && (
            <span
              style={{
                position: 'absolute',
                top: 2,
                right: 2,
                minWidth: 14,
                height: 14,
                padding: '0 3px',
                borderRadius: 999,
                background: 'var(--dsw-alias-state-error-primary)',
                color: '#fff',
                fontSize: 9.5,
                fontWeight: 700,
                lineHeight: '14px',
                textAlign: 'center',
              }}
            >
              {unreadNotifications > 9 ? '9+' : unreadNotifications}
            </span>
          )}
        </button>
        {!isMobile && snapshot?.capabilities.supports_wal_tree && (
          <button
            type="button"
            className={`dsh-icon-btn${inspectorTab === 'tree' ? ' active' : ''}`}
            onClick={() => onToggleInspector('tree')}
            title="WAL DAG Tree (⌘J)"
          >
            <GitBranch size={15} />
          </button>
        )}
        {!isMobile && (
          <>
            <button
              type="button"
              className={`dsh-icon-btn${inspectorTab === 'diff' ? ' active' : ''}`}
              onClick={() => onToggleInspector('diff')}
              title="Git Diff"
            >
              <FileDiff size={15} />
            </button>
            <button
              type="button"
              className={`dsh-icon-btn${inspectorTab === 'info' ? ' active' : ''}`}
              onClick={() => onToggleInspector('info')}
              title="Telemetry & Workers"
            >
              <Activity size={15} />
            </button>
            <button
              type="button"
              className={`dsh-icon-btn${inspectorTab === 'hive' ? ' active' : ''}`}
              onClick={() => onToggleInspector('hive')}
              title="Hive Mesh"
            >
              <Network size={15} />
            </button>
          </>
        )}
        <button
          type="button"
          className={`dsh-icon-btn${inspectorTab !== null ? ' active' : ''}`}
          onClick={() =>
            onToggleInspector(
              inspectorTab ?? (snapshot?.capabilities.supports_wal_tree ? 'tree' : 'diff'),
            )
          }
          title={isMobile ? 'Inspect Tree / Diff / Info / Hive' : 'Toggle Right Sidebar (⌘J)'}
        >
          <PanelRight size={isMobile ? 18 : 15} />
        </button>
      </div>
    </header>
  );
}
