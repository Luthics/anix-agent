import { useCallback, useEffect, useState } from 'react';
import { ChevronDown, Folder, Loader2, X } from 'lucide-react';
import { ApprovalBanner } from './components/ApprovalBanner';
import { Composer } from './components/Composer';
import { Header, type InspectorTab } from './components/Header';
import { InspectorPanel } from './components/InspectorPanel';
import { NewSessionModal } from './components/NewSessionModal';
import { Sidebar } from './components/Sidebar';
import { Timeline } from './components/Timeline';
import { useTheme } from './hooks/useTheme';
import { useWorkbench } from './hooks/useWorkbench';
import { shortPath } from './lib/format';

const STARTERS = [
  'Summarize this repository architecture',
  'Review uncommitted git changes',
  'Run tests and diagnose failures',
  'Explain the recent commits',
];

function HeroBrandMark() {
  return (
    <svg width="30" height="30" viewBox="0 0 24 24" fill="none" aria-hidden="true">
      <rect width="24" height="24" rx="7" fill="currentColor" />
      <path
        d="M12 5.4L17.9 18.2H14.95L13.7 15.35H10.3L9.05 18.2H6.1L12 5.4ZM12 10.4L10.95 13.15H13.05L12 10.4Z"
        fill="var(--dsw-alias-label-primary-inverted)"
      />
    </svg>
  );
}

export function App() {
  const { pref: themePref, setPref: setThemePref } = useTheme();
  const {
    host,
    sessions,
    snapshot,
    wsStatus,
    toasts,
    switchingSessionId,
    sendCommand,
    selectSession,
    createNewSession,
    removeSession,
    pushToast,
    dismissToast,
  } = useWorkbench();

  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [sidebarWidth, setSidebarWidth] = useState(260);
  const [sidebarDragging, setSidebarDragging] = useState(false);
  const [inspectorTab, setInspectorTab] = useState<InspectorTab | null>(null);
  const [inspectorWidth, setInspectorWidth] = useState(390);
  const [newModalOpen, setNewModalOpen] = useState(false);

  const toggleInspector = useCallback((tab: InspectorTab) => {
    setInspectorTab((prev) => (prev === tab ? null : tab));
  }, []);

  // Resizable left sidebar sash
  useEffect(() => {
    if (!sidebarDragging) return;
    const onMove = (e: MouseEvent) => {
      const next = Math.min(400, Math.max(210, e.clientX));
      setSidebarWidth(next);
    };
    const onUp = () => setSidebarDragging(false);
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
    return () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
    };
  }, [sidebarDragging]);

  useEffect(() => {
    if (inspectorTab === 'tree' && snapshot && !snapshot.capabilities.supports_wal_tree) {
      setInspectorTab('info');
    }
  }, [inspectorTab, snapshot]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const mod = e.metaKey || e.ctrlKey;
      if (mod && e.key.toLowerCase() === 'b') {
        e.preventDefault();
        setSidebarCollapsed((v) => !v);
      } else if (mod && e.key.toLowerCase() === 'j') {
        e.preventDefault();
        setInspectorTab((prev) =>
          prev ? null : snapshot?.capabilities.supports_wal_tree ? 'tree' : 'diff',
        );
      } else if (mod && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setNewModalOpen((v) => !v);
      } else if (e.key === 'Escape' && newModalOpen) {
        setNewModalOpen(false);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [newModalOpen, snapshot?.capabilities.supports_wal_tree]);

  const handleSend = useCallback(
    (text: string, mediaIds: string[] = []) => {
      if (!snapshot) return;
      sendCommand({
        type: 'send_prompt',
        session_id: snapshot.session_id,
        worker_id: snapshot.focused_worker,
        text,
        media_ids: mediaIds,
      });
    },
    [sendCommand, snapshot],
  );

  const isHero = Boolean(
    snapshot && snapshot.timeline.items.length === 0 && !snapshot.acp_replay_pending,
  );
  const acpProfile =
    snapshot?.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;

  const activeSessionMeta = sessions.find((s) => s.id === snapshot?.session_id);

  const composerElement = (variant: 'hero' | 'docked') => (
    <Composer
      variant={variant}
      host={host}
      snapshot={snapshot}
      fallbackModel={activeSessionMeta?.model}
      onSend={handleSend}
      onInterrupt={() => {
        if (!snapshot) return;
        sendCommand({
          type: 'interrupt',
          session_id: snapshot.session_id,
          worker_id: snapshot.focused_worker,
        });
      }}
      onSetModel={(model, effort) => {
        if (!snapshot) return;
        sendCommand({
          type: 'set_model',
          session_id: snapshot.session_id,
          model,
          effort,
        });
      }}
      onSetPolicy={(policy) => {
        if (!snapshot) return;
        sendCommand({
          type: 'set_policy',
          session_id: snapshot.session_id,
          policy,
        });
      }}
      onCompact={() => {
        if (!snapshot) return;
        sendCommand({
          type: 'compact',
          session_id: snapshot.session_id,
          worker_id: snapshot.focused_worker,
        });
      }}
      onError={(msg) => pushToast(msg, 'error')}
    />
  );

  return (
    <div className="dsh-frame">
      <Sidebar
        width={sidebarWidth}
        dragging={sidebarDragging}
        collapsed={sidebarCollapsed}
        onToggleCollapse={() => setSidebarCollapsed((v) => !v)}
        host={host}
        sessions={sessions}
        activeSessionId={snapshot?.session_id ?? null}
        switchingSessionId={switchingSessionId}
        onSelectSession={selectSession}
        onOpenNewModal={() => setNewModalOpen(true)}
        onDeleteSession={(id) => {
          void removeSession(id).catch((e: Error) => pushToast(e.message, 'error'));
        }}
        themePref={themePref}
        onChangeTheme={setThemePref}
      />

      {!sidebarCollapsed && (
        <div
          className={`dsh-sidebar-sash${sidebarDragging ? ' dragging' : ''}`}
          onMouseDown={() => setSidebarDragging(true)}
        />
      )}

      <main className="dsh-center">
        <Header
          isHero={isHero}
          snapshot={snapshot}
          wsStatus={wsStatus}
          inspectorTab={inspectorTab}
          onToggleInspector={toggleInspector}
          onFocusWorker={(wid) => {
            if (!snapshot) return;
            sendCommand({
              type: 'focus_worker',
              session_id: snapshot.session_id,
              worker_id: wid,
            });
          }}
          onRenameSession={(title) => {
            if (!snapshot) return;
            sendCommand({
              type: 'rename_session',
              session_id: snapshot.session_id,
              title,
            });
          }}
        />

        {!snapshot ? (
          <div className="dsh-hero-root">
            <div style={{ display: 'flex', alignItems: 'center', gap: 10, color: 'var(--dsw-alias-label-tertiary)' }}>
              <Loader2 size={16} className="dsh-spin" />
              <span>Connecting to Anix Workbench…</span>
            </div>
          </div>
        ) : isHero ? (
          <div className="dsh-hero-root">
            <div className="dsh-hero-stack">
              <div className="dsh-hero-headline">
                <span className="dsh-hero-mark">
                  <HeroBrandMark />
                </span>
                <span>Anix Workbench</span>
                <span className="dsh-hero-sup">
                  {acpProfile ? `acp:${acpProfile}` : host ? `v${host.version}` : 'local'}
                </span>
              </div>

              <div className="dsh-hero-ws-row">
                <button
                  type="button"
                  className="dsh-hero-ws-btn"
                  title={snapshot.cwd}
                  onClick={() => setNewModalOpen(true)}
                >
                  <Folder size={14} />
                  <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                    {shortPath(snapshot.cwd)}
                  </span>
                  <ChevronDown size={13} style={{ color: 'var(--dsw-alias-label-caption)' }} />
                </button>
              </div>

              {composerElement('hero')}

              <div className="dsh-hero-starters">
                {STARTERS.map((s) => (
                  <button
                    key={s}
                    type="button"
                    className="dsh-starter-pill"
                    onClick={() => handleSend(s, [])}
                  >
                    {s}
                  </button>
                ))}
              </div>
            </div>
          </div>
        ) : (
          <>
            <Timeline snapshot={snapshot} />
            <ApprovalBanner
              approvals={snapshot.pending_approvals}
              onResolve={(approval_id, decision) =>
                sendCommand({
                  type: 'resolve_approval',
                  session_id: snapshot.session_id,
                  approval_id,
                  decision,
                })
              }
            />
            {composerElement('docked')}
          </>
        )}
      </main>

      <InspectorPanel
        tab={inspectorTab}
        width={inspectorWidth}
        onResize={setInspectorWidth}
        onChangeTab={setInspectorTab}
        onClose={() => setInspectorTab(null)}
        snapshot={snapshot}
        onRewindLeaf={(leaf_id) => {
          if (!snapshot) return;
          sendCommand({
            type: 'rewind_leaf',
            session_id: snapshot.session_id,
            leaf_id,
          });
        }}
        onForkLeaf={(leaf_id) => {
          if (!snapshot) return;
          sendCommand({
            type: 'fork_leaf',
            session_id: snapshot.session_id,
            leaf_id,
          });
        }}
        onSpawnWorker={(prompt, worktree, fork) => {
          if (!snapshot) return;
          sendCommand({
            type: 'spawn_worker',
            session_id: snapshot.session_id,
            prompt: prompt || undefined,
            worktree,
            fork,
          });
        }}
      />

      <NewSessionModal
        open={newModalOpen}
        host={host}
        onClose={() => setNewModalOpen(false)}
        onCreate={createNewSession}
      />

      {toasts.length > 0 && (
        <div className="dsh-toasts">
          {toasts.map((t) => (
            <div key={t.id} className={`dsh-toast${t.kind === 'error' ? ' error' : ''}`}>
              <span>{t.text}</span>
              <button type="button" onClick={() => dismissToast(t.id)}>
                <X size={13} />
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
