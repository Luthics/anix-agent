import { useCallback, useEffect, useState } from 'react';
import { ChevronDown, Folder, Loader2, X } from 'lucide-react';
import { ApprovalBanner } from './components/ApprovalBanner';
import { ElicitationBanner } from './components/ElicitationBanner';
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
  const [newModalTab, setNewModalTab] = useState<'new' | 'external'>('new');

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

  const handleSlashCommand = useCallback(
    (rawLine: string): boolean => {
      if (!snapshot) return false;
      const trimmed = rawLine.trim();
      if (!trimmed.startsWith('/')) return false;

      const spaceIdx = trimmed.indexOf(' ');
      const cmd = (spaceIdx >= 0 ? trimmed.slice(0, spaceIdx) : trimmed).toLowerCase();
      const rest = spaceIdx >= 0 ? trimmed.slice(spaceIdx + 1).trim() : '';

      switch (cmd) {
        case '/new':
        case '/clear': {
          const acpProf =
            snapshot.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : undefined;
          void createNewSession({
            acp_profile: acpProf,
            cwd: snapshot.cwd,
            policy: snapshot.policy,
          }).catch((e: Error) => pushToast(e.message, 'error'));
          return true;
        }
        case '/compact': {
          if (!snapshot.capabilities.supports_compact) {
            pushToast('/compact is only supported on native Anix sessions', 'error');
            return true;
          }
          sendCommand({
            type: 'compact',
            session_id: snapshot.session_id,
            worker_id: snapshot.focused_worker,
          });
          return true;
        }
        case '/tree': {
          if (!snapshot.capabilities.supports_wal_tree) {
            pushToast('/tree is only available on native Anix sessions', 'error');
            return true;
          }
          setInspectorTab('tree');
          return true;
        }
        case '/diff': {
          setInspectorTab('diff');
          return true;
        }
        case '/context':
        case '/workers': {
          setInspectorTab('info');
          return true;
        }
        case '/mode': {
          const next = rest.toLowerCase();
          if (next === 'ask' || next === 'auto' || next === 'plan') {
            sendCommand({
              type: 'set_policy',
              session_id: snapshot.session_id,
              policy: next,
            });
            pushToast(`Approval policy → ${next}`, 'info');
          } else {
            pushToast('Usage: /mode <ask|auto|plan>', 'error');
          }
          return true;
        }
        case '/effort': {
          if (!rest) {
            pushToast('Usage: /effort <level>', 'error');
            return true;
          }
          const focused = snapshot.workers.find((w) => w.worker_id === snapshot.focused_worker);
          const curModel = focused?.model || activeSessionMeta?.model || '';
          sendCommand({
            type: 'set_model',
            session_id: snapshot.session_id,
            model: curModel,
            effort: rest,
          });
          pushToast(`Reasoning effort → ${rest}`, 'info');
          return true;
        }
        case '/model': {
          if (!rest) {
            pushToast('Usage: /model <model> [effort] or /model effort <level>', 'info');
            return true;
          }
          const parts = rest.split(/\s+/);
          if (parts[0].toLowerCase() === 'effort') {
            const lvl = parts[1];
            if (!lvl) {
              pushToast('Usage: /model effort <level>', 'error');
              return true;
            }
            const focused = snapshot.workers.find((w) => w.worker_id === snapshot.focused_worker);
            const curModel = focused?.model || activeSessionMeta?.model || '';
            sendCommand({
              type: 'set_model',
              session_id: snapshot.session_id,
              model: curModel,
              effort: lvl,
            });
            pushToast(`Reasoning effort → ${lvl}`, 'info');
            return true;
          }
          sendCommand({
            type: 'set_model',
            session_id: snapshot.session_id,
            model: parts[0],
            effort: parts[1],
          });
          pushToast(`Switching model → ${parts[0]}`, 'info');
          return true;
        }
        case '/acp': {
          if (!rest || rest.toLowerCase() === 'load') {
            setNewModalTab('external');
            setNewModalOpen(true);
            return true;
          }
          const parts = rest.split(/\s+/);
          const sub = parts[0].toLowerCase();
          if (sub === 'off' || sub === 'native') {
            void createNewSession({ cwd: snapshot.cwd, policy: snapshot.policy }).catch(
              (e: Error) => pushToast(e.message, 'error'),
            );
            return true;
          }
          if (['agy', 'claude', 'codex', 'gemini'].includes(sub)) {
            void createNewSession({
              acp_profile: sub,
              acp_resume_session: parts[1],
              cwd: snapshot.cwd,
              policy: snapshot.policy,
            }).catch((e: Error) => pushToast(e.message, 'error'));
            return true;
          }
          pushToast('Usage: /acp <agy|claude|codex|gemini|load|off>', 'error');
          return true;
        }
        case '/import': {
          setNewModalTab('external');
          setNewModalOpen(true);
          return true;
        }
        case '/fork': {
          if (!snapshot.capabilities.supports_fork) {
            pushToast('/fork is only supported on native Anix sessions', 'error');
            return true;
          }
          sendCommand({
            type: 'fork_leaf',
            session_id: snapshot.session_id,
            name: rest || undefined,
          });
          pushToast(rest ? `Forked branch "${rest}"` : 'Forked new WAL branch', 'info');
          return true;
        }
        case '/rewind':
        case '/undo': {
          if (!snapshot.capabilities.supports_rewind) {
            pushToast('/rewind is only supported on native Anix sessions', 'error');
            return true;
          }
          const leafNum = Number(rest);
          if (rest && Number.isInteger(leafNum) && leafNum > 0) {
            sendCommand({
              type: 'rewind_leaf',
              session_id: snapshot.session_id,
              leaf_id: leafNum,
            });
            pushToast(`Rewound to WAL node #${leafNum}`, 'info');
          } else {
            setInspectorTab('tree');
            pushToast('Select a WAL node in Tree panel to rewind', 'info');
          }
          return true;
        }
        case '/spawn': {
          if (!snapshot.capabilities.supports_worktree_isolation) {
            pushToast('/spawn is only supported on native Anix sessions', 'error');
            return true;
          }
          sendCommand({
            type: 'spawn_worker',
            session_id: snapshot.session_id,
            prompt: rest || undefined,
            worktree: true,
          });
          setInspectorTab('info');
          pushToast('Spawned parallel worker', 'info');
          return true;
        }
        case '/rename': {
          if (!rest) {
            pushToast('Usage: /rename <title>', 'error');
            return true;
          }
          const acpProf =
            snapshot.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;
          sendCommand({
            type: 'rename_session',
            session_id: snapshot.session_id,
            title: acpProf ? `[acp:${acpProf}] ${rest}` : rest,
          });
          return true;
        }
        case '/copy': {
          const lastAssistant = [...snapshot.timeline.items]
            .reverse()
            .find((it) => it.kind === 'assistant_message');
          if (lastAssistant && lastAssistant.kind === 'assistant_message') {
            void navigator.clipboard.writeText(lastAssistant.text).then(() => {
              pushToast('Copied last reply to clipboard', 'info');
            });
          } else {
            pushToast('No assistant reply to copy yet', 'error');
          }
          return true;
        }
        case '/help': {
          pushToast(
            'Slash: /new /model /effort /mode /compact /acp /tree /diff /context /fork /rewind /spawn /import /copy · ⌘B sidebar · ⌘J inspector · ⌘K new',
            'info',
          );
          return true;
        }
        default:
          // Unknown slash commands (custom skills, project commands, or ACP native commands like /goal, /plan)
          // pass through to the backend / ACP engine cleanly!
          return false;
      }
    },
    [snapshot, activeSessionMeta?.model, createNewSession, sendCommand, pushToast],
  );

  const composerElement = (variant: 'hero' | 'docked') => (
    <Composer
      variant={variant}
      host={host}
      snapshot={snapshot}
      fallbackModel={activeSessionMeta?.model}
      onSend={handleSend}
      onSlashCommand={handleSlashCommand}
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
        onOpenNewModal={() => {
          setNewModalTab('new');
          setNewModalOpen(true);
        }}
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
                  onClick={() => {
                    setNewModalTab('new');
                    setNewModalOpen(true);
                  }}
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
            <Timeline
              snapshot={snapshot}
              onInspectCompaction={() => setInspectorTab('tree')}
            />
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
            <ElicitationBanner
              elicitations={snapshot.pending_elicitations ?? []}
              onResolve={(elicitation_id, decision) =>
                sendCommand({
                  type: 'resolve_elicitation',
                  session_id: snapshot.session_id,
                  elicitation_id,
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
        initialTab={newModalTab}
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
