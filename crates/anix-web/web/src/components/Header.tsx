import { useEffect, useState } from 'react';
import {
  Activity,
  FileDiff,
  GitBranch,
  PanelLeftOpen,
  WifiOff,
} from 'lucide-react';
import type { WsStatus } from '../hooks/useWorkbench';
import type { SessionSnapshot } from '../types';

export type InspectorTab = 'tree' | 'diff' | 'info';

interface HeaderProps {
  sidebarCollapsed: boolean;
  onExpandSidebar: () => void;
  snapshot: SessionSnapshot | null;
  wsStatus: WsStatus;
  inspectorTab: InspectorTab | null;
  onToggleInspector: (tab: InspectorTab) => void;
  onFocusWorker: (workerId: string) => void;
  onRenameSession: (title: string) => void;
}

export function Header({
  sidebarCollapsed,
  onExpandSidebar,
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

  const rawTitle = snapshot?.title || 'Anix Workbench';
  const cleanTitle = rawTitle.replace(/^\[acp:[^\]]+\]\s*/, '');
  const isAcp = snapshot?.capabilities.kind.type === 'acp';
  const acpProfile = snapshot?.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;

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
    <header className="dsw-header">
      <div className="dsw-header-left">
        {sidebarCollapsed && (
          <button
            type="button"
            className="dsw-icon-btn"
            title="Expand sidebar (⌘B)"
            onClick={onExpandSidebar}
          >
            <PanelLeftOpen size={16} />
          </button>
        )}

        {editing ? (
          <input
            className="dsw-header-title-input"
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
          <div
            className="dsw-header-title"
            title="Click to rename session"
            onClick={startEdit}
          >
            {cleanTitle}
          </div>
        )}

        {isAcp && acpProfile && (
          <span
            className="dsw-pill acp"
            title={snapshot?.capabilities.external_session_id || `ACP ${acpProfile}`}
          >
            ACP · {acpProfile}
          </span>
        )}

        {wsStatus !== 'connected' && (
          <span className="dsw-pill warn">
            <WifiOff size={11} />
            {wsStatus === 'connecting' ? 'Connecting…' : 'Reconnecting…'}
          </span>
        )}

        {snapshot && snapshot.workers.length > 1 && (
          <div className="dsw-worker-tabs">
            {snapshot.workers.map((w) => (
              <button
                key={w.worker_id}
                type="button"
                className={`dsw-worker-tab${w.worker_id === snapshot.focused_worker ? ' active' : ''}`}
                onClick={() => onFocusWorker(w.worker_id)}
              >
                {w.busy && <span className="dsw-session-dot busy" style={{ width: 5, height: 5 }} />}
                <span>{w.worker_id}</span>
              </button>
            ))}
          </div>
        )}
      </div>

      <div className="dsw-header-right">
        {snapshot?.capabilities.supports_wal_tree && (
          <button
            type="button"
            className={`dsw-panel-toggle${inspectorTab === 'tree' ? ' active' : ''}`}
            onClick={() => onToggleInspector('tree')}
            title="WAL Tree (⌘J)"
          >
            <GitBranch size={14} />
            <span>Tree</span>
          </button>
        )}
        <button
          type="button"
          className={`dsw-panel-toggle${inspectorTab === 'diff' ? ' active' : ''}`}
          onClick={() => onToggleInspector('diff')}
          title="Git Diff"
        >
          <FileDiff size={14} />
          <span>Diff</span>
        </button>
        <button
          type="button"
          className={`dsw-panel-toggle${inspectorTab === 'info' ? ' active' : ''}`}
          onClick={() => onToggleInspector('info')}
          title="Telemetry & Workers"
        >
          <Activity size={14} />
          <span>Info</span>
        </button>
      </div>
    </header>
  );
}
