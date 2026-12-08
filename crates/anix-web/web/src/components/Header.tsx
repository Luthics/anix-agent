import { useEffect, useState } from 'react';
import {
  Activity,
  FileDiff,
  GitBranch,
  Menu,
  Network,
  PanelRight,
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
