import { useEffect, useMemo, useState } from 'react';
import { Folder, Loader2, Search, X } from 'lucide-react';
import { fetchExternalSessions } from '../api';
import { fmtRelativeTime, shortPath } from '../lib/format';
import type {
  ApprovalPolicy,
  CreateSessionRequest,
  ExternalSessionDto,
  HostInfo,
} from '../types';

interface NewSessionModalProps {
  open: boolean;
  host: HostInfo | null;
  onClose: () => void;
  onCreate: (req: CreateSessionRequest) => Promise<unknown>;
}

type ModalTab = 'new' | 'external';
type EngineChoice = 'native' | 'agy' | 'claude' | 'codex' | 'gemini';

const ENGINES: Array<{ id: EngineChoice; title: string; subtitle: string; acp?: boolean }> = [
  { id: 'native', title: 'Native Anix', subtitle: 'WAL DAG · Fork · Worktrees' },
  { id: 'agy', title: 'Antigravity', subtitle: 'ACP · agy', acp: true },
  { id: 'claude', title: 'Claude Code', subtitle: 'ACP · claude', acp: true },
  { id: 'codex', title: 'Codex CLI', subtitle: 'ACP · codex', acp: true },
  { id: 'gemini', title: 'Gemini CLI', subtitle: 'ACP · gemini', acp: true },
];

export function NewSessionModal({ open, host, onClose, onCreate }: NewSessionModalProps) {
  const [tab, setTab] = useState<ModalTab>('new');
  const [engine, setEngine] = useState<EngineChoice>('native');
  const [policy, setPolicy] = useState<ApprovalPolicy>('ask');
  const [cwd, setCwd] = useState('');
  const [resumeId, setResumeId] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [extSessions, setExtSessions] = useState<ExternalSessionDto[]>([]);
  const [extLoading, setExtLoading] = useState(false);
  const [extQuery, setExtQuery] = useState('');
  const [extSource, setExtSource] = useState<string>('all');

  useEffect(() => {
    if (!open) return;
    setError(null);
    setSubmitting(false);
    setResumeId('');
    setCwd(host?.cwd || '');
  }, [open, host?.cwd]);

  useEffect(() => {
    if (!open || tab !== 'external') return;
    let cancelled = false;
    setExtLoading(true);
    fetchExternalSessions()
      .then((list) => {
        if (!cancelled) setExtSessions(list);
      })
      .catch((e: Error) => {
        if (!cancelled) setError(e.message);
      })
      .finally(() => {
        if (!cancelled) setExtLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [open, tab]);

  const filteredExternal = useMemo(() => {
    const q = extQuery.trim().toLowerCase();
    return extSessions.filter((s) => {
      if (extSource !== 'all' && s.acp_profile !== extSource) return false;
      if (!q) return true;
      return (
        s.title.toLowerCase().includes(q) ||
        s.id.toLowerCase().includes(q) ||
        (s.cwd && s.cwd.toLowerCase().includes(q))
      );
    });
  }, [extSessions, extQuery, extSource]);

  if (!open) return null;

  const handleSubmitNew = async () => {
    setSubmitting(true);
    setError(null);
    try {
      const req: CreateSessionRequest = {
        policy,
        cwd: cwd.trim() || undefined,
      };
      if (engine !== 'native') {
        req.acp_profile = engine;
        if (resumeId.trim()) {
          req.acp_resume_session = resumeId.trim();
        }
      }
      await onCreate(req);
      onClose();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSubmitting(false);
    }
  };

  const handleLoadExternal = async (ext: ExternalSessionDto) => {
    setSubmitting(true);
    setError(null);
    try {
      await onCreate({
        acp_profile: ext.acp_profile,
        acp_resume_session: ext.id,
        cwd: ext.cwd || undefined,
        title: `[acp:${ext.acp_profile}] ${ext.title}`,
        policy,
      });
      onClose();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      className="dsw-modal-backdrop"
      onClick={(e) => {
        if (e.target === e.currentTarget && !submitting) onClose();
      }}
    >
      <div className="dsw-modal" role="dialog" aria-modal="true" aria-label="New Session">
        <div className="dsw-modal-head">
          <div style={{ fontWeight: 600, fontSize: 15 }}>Start or Load Session</div>
          <button type="button" className="dsw-icon-btn" onClick={onClose} disabled={submitting}>
            <X size={16} />
          </button>
        </div>

        <div className="dsw-modal-tabs">
          <button
            type="button"
            className={`dsw-modal-tab${tab === 'new' ? ' active' : ''}`}
            onClick={() => setTab('new')}
          >
            New Session
          </button>
          <button
            type="button"
            className={`dsw-modal-tab${tab === 'external' ? ' active' : ''}`}
            onClick={() => setTab('external')}
            disabled={host ? !host.acp_available : false}
            title={host && !host.acp_available ? 'Install anix-acp to load external sessions' : undefined}
          >
            Load External (ACP)
          </button>
        </div>

        <div className="dsw-modal-body">
          {error && <div className="dsw-notice error">{error}</div>}

          {tab === 'new' ? (
            <>
              <div className="dsw-field">
                <label className="dsw-label">Backend Engine</label>
                <div className="dsw-engine-grid">
                  {ENGINES.map((eng) => {
                    const disabled = Boolean(eng.acp && host && !host.acp_available);
                    return (
                      <button
                        key={eng.id}
                        type="button"
                        disabled={disabled}
                        className={`dsw-engine-card${engine === eng.id ? ' active' : ''}`}
                        style={{ opacity: disabled ? 0.45 : 1 }}
                        onClick={() => setEngine(eng.id)}
                      >
                        <span style={{ fontWeight: 550, fontSize: 13 }}>{eng.title}</span>
                        <span style={{ fontSize: 11, color: 'var(--dsw-text-muted)' }}>
                          {eng.subtitle}
                        </span>
                      </button>
                    );
                  })}
                </div>
              </div>

              <div className="dsw-field">
                <label className="dsw-label">Workspace Directory</label>
                <input
                  type="text"
                  className="dsw-input"
                  style={{ fontFamily: 'var(--dsw-font-mono)', fontSize: 12 }}
                  value={cwd}
                  onChange={(e) => setCwd(e.target.value)}
                  placeholder="/path/to/workspace"
                />
              </div>

              {engine !== 'native' && (
                <div className="dsw-field">
                  <label className="dsw-label">Resume ACP Session ID (optional)</label>
                  <input
                    type="text"
                    className="dsw-input"
                    style={{ fontFamily: 'var(--dsw-font-mono)', fontSize: 12 }}
                    value={resumeId}
                    onChange={(e) => setResumeId(e.target.value)}
                    placeholder="Leave blank for a brand new conversation"
                  />
                </div>
              )}

              <div className="dsw-field">
                <label className="dsw-label">Approval Policy</label>
                <div style={{ display: 'flex', gap: 6 }}>
                  {(['ask', 'auto', 'plan'] as const).map((p) => (
                    <button
                      key={p}
                      type="button"
                      className="dsw-btn-secondary"
                      style={{
                        flex: 1,
                        borderColor: policy === p ? 'var(--dsw-accent)' : undefined,
                        background: policy === p ? 'var(--dsw-accent-soft)' : undefined,
                        color: policy === p ? 'var(--dsw-accent)' : undefined,
                      }}
                      onClick={() => setPolicy(p)}
                    >
                      {p === 'ask' ? 'Ask' : p === 'auto' ? 'Auto' : 'Plan (Read-only)'}
                    </button>
                  ))}
                </div>
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button
                  type="button"
                  className="dsw-btn-secondary"
                  onClick={onClose}
                  disabled={submitting}
                >
                  Cancel
                </button>
                <button
                  type="button"
                  className="dsw-btn-primary"
                  onClick={() => void handleSubmitNew()}
                  disabled={submitting}
                >
                  {submitting && <Loader2 size={14} className="dsw-spin" />}
                  <span>{engine === 'native' ? 'Create Session' : `Start ACP (${engine})`}</span>
                </button>
              </div>
            </>
          ) : (
            <>
              <div style={{ display: 'flex', gap: 8, alignItems: 'center' }}>
                <div className="dsw-search-wrap" style={{ flex: 1 }}>
                  <Search size={13} className="dsw-search-icon" />
                  <input
                    type="text"
                    className="dsw-search-input"
                    placeholder="Search title, workspace, or session ID…"
                    value={extQuery}
                    onChange={(e) => setExtQuery(e.target.value)}
                  />
                </div>
                <div style={{ display: 'flex', gap: 4 }}>
                  {(
                    [
                      ['all', 'All'],
                      ['agy', 'AGY'],
                      ['claude', 'Claude'],
                      ['codex', 'Codex'],
                    ] as const
                  ).map(([val, label]) => (
                    <button
                      key={val}
                      type="button"
                      className={`dsw-panel-toggle${extSource === val ? ' active' : ''}`}
                      onClick={() => setExtSource(val)}
                    >
                      {label}
                    </button>
                  ))}
                </div>
              </div>

              {extLoading ? (
                <div
                  style={{
                    padding: '32px 0',
                    display: 'flex',
                    alignItems: 'center',
                    justifyContent: 'center',
                    gap: 8,
                    color: 'var(--dsw-text-muted)',
                  }}
                >
                  <Loader2 size={15} className="dsw-spin" />
                  <span>Discovering local agent sessions…</span>
                </div>
              ) : filteredExternal.length === 0 ? (
                <div
                  style={{
                    padding: '32px 0',
                    textAlign: 'center',
                    color: 'var(--dsw-text-muted)',
                    fontSize: 13,
                  }}
                >
                  No matching external sessions found.
                </div>
              ) : (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                  {filteredExternal.map((ext) => (
                    <button
                      key={`${ext.acp_profile}:${ext.id}`}
                      type="button"
                      className="dsw-ext-row"
                      disabled={submitting}
                      onClick={() => void handleLoadExternal(ext)}
                    >
                      <div
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 8,
                          width: '100%',
                        }}
                      >
                        <span
                          style={{
                            fontWeight: 550,
                            fontSize: 13,
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {ext.title || ext.id}
                        </span>
                        <span className="dsw-session-tag">acp:{ext.acp_profile}</span>
                      </div>
                      <div
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          gap: 10,
                          fontSize: 11.5,
                          color: 'var(--dsw-text-muted)',
                          width: '100%',
                        }}
                      >
                        {ext.cwd && (
                          <span
                            style={{
                              display: 'inline-flex',
                              alignItems: 'center',
                              gap: 4,
                              fontFamily: 'var(--dsw-font-mono)',
                              overflow: 'hidden',
                              textOverflow: 'ellipsis',
                              whiteSpace: 'nowrap',
                            }}
                          >
                            <Folder size={11} />
                            {shortPath(ext.cwd)}
                          </span>
                        )}
                        <span style={{ marginLeft: 'auto', flexShrink: 0 }}>
                          {ext.message_count > 0 ? `${ext.message_count} turns · ` : ''}
                          {fmtRelativeTime(ext.updated_at)}
                        </span>
                      </div>
                    </button>
                  ))}
                </div>
              )}
            </>
          )}
        </div>
      </div>
    </div>
  );
}
