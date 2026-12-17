import { useEffect, useMemo, useState } from 'react';
import { Folder, Loader2, Search, X } from 'lucide-react';
import { fetchExternalSessions } from '../api';
import {
  KNOWN_ACP_PROFILES,
  formatAcpSessionTitle,
  getAcpModelOptions,
  type KnownAcpProfileId,
} from '../lib/acpProfiles';
import { fmtRelativeTime, shortPath } from '../lib/format';
import { useI18n } from '../lib/i18n';
import type {
  ApprovalPolicy,
  CreateSessionRequest,
  ExternalSessionDto,
  HostInfo,
} from '../types';

interface NewSessionModalProps {
  open: boolean;
  initialTab?: 'new' | 'external';
  initialCwd?: string | null;
  host: HostInfo | null;
  onClose: () => void;
  onCreate: (req: CreateSessionRequest) => Promise<unknown>;
}

type ModalTab = 'new' | 'external';
type EngineChoice = 'native' | KnownAcpProfileId;
type PolicyChoice = 'default' | ApprovalPolicy | 'turbo';

const ENGINES: Array<{ id: EngineChoice; title: string; subtitle: string; acp?: boolean }> = [
  { id: 'native', title: 'Native Anix', subtitle: 'WAL · Fork · Worktrees' },
  ...KNOWN_ACP_PROFILES.map((p) => ({
    id: p.id,
    title: p.title,
    subtitle: `ACP · ${p.id}`,
    acp: true,
  })),
];

export function NewSessionModal({
  open,
  initialTab = 'new',
  initialCwd = null,
  host,
  onClose,
  onCreate,
}: NewSessionModalProps) {
  const { t } = useI18n();
  const [tab, setTab] = useState<ModalTab>(initialTab);
  const [engine, setEngine] = useState<EngineChoice>('native');
  const [policy, setPolicy] = useState<PolicyChoice>('default');
  const [model, setModel] = useState('');
  const [customModelMode, setCustomModelMode] = useState(false);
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
    setTab(initialTab);
    setError(null);
    setSubmitting(false);
    setResumeId('');
    setModel('');
    setPolicy('default');
    setCustomModelMode(false);
    setCwd(initialCwd || host?.cwd || '');
  }, [open, initialTab, initialCwd, host?.cwd]);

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

  const engineModelChoices = useMemo<Array<{ id: string; label: string }>>(() => {
    if (!host) return [];
    if (engine === 'native') {
      return (host.known_models ?? []).map((m) => ({ id: m, label: m }));
    }
    const opts = getAcpModelOptions(host, engine);
    return opts.map((o) => ({
      id: o.id,
      label: o.group ? `${o.label} · ${o.group}` : o.label,
    }));
  }, [host, engine]);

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
      const isAgyTurbo = engine === 'agy' && policy === 'turbo';
      const effectivePolicy: ApprovalPolicy | undefined =
        policy === 'default' ? undefined : policy === 'turbo' ? 'auto' : policy;
      const req: CreateSessionRequest = {
        policy: effectivePolicy,
        cwd: cwd.trim() || undefined,
        model: model.trim() || undefined,
      };
      if (engine !== 'native') {
        req.acp_profile = engine;
        if (isAgyTurbo) {
          req.acp_mode = 'bypassPermissions';
        }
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
      const isAgyTurbo = ext.acp_profile === 'agy' && policy === 'turbo';
      await onCreate({
        acp_profile: ext.acp_profile,
        acp_resume_session: ext.id,
        acp_mode: isAgyTurbo ? 'bypassPermissions' : undefined,
        cwd: ext.cwd || undefined,
        title: formatAcpSessionTitle(ext.title, ext.acp_profile),
        policy: policy === 'default' ? undefined : policy === 'turbo' ? 'auto' : policy,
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
      className="anix-modal-backdrop"
      onClick={(e) => {
        if (e.target === e.currentTarget && !submitting) onClose();
      }}
    >
      <div className="anix-modal" role="dialog" aria-modal="true" aria-label={t('new_session.title')}>
        <div className="anix-modal-header">
          <h2 className="anix-modal-title">{t('new_session.title')}</h2>
          <button type="button" className="anix-icon-btn" onClick={onClose} disabled={submitting}>
            <X size={16} />
          </button>
        </div>

        <div className="anix-modal-tabs">
          <button
            type="button"
            className={`anix-modal-tab${tab === 'new' ? ' active' : ''}`}
            onClick={() => setTab('new')}
          >
            {t('new_session.tab_create')}
          </button>
          <button
            type="button"
            className={`anix-modal-tab${tab === 'external' ? ' active' : ''}`}
            onClick={() => setTab('external')}
            disabled={host ? !host.acp_available : false}
            title={
              host && !host.acp_available ? t('new_session.acp_unavailable') : undefined
            }
          >
            {t('new_session.tab_external')}
          </button>
        </div>

        <div className="anix-modal-body">
          {error && (
            <div style={{ fontSize: 13, color: 'var(--dsw-alias-state-error-primary)' }}>{error}</div>
          )}

          {tab === 'new' ? (
            <>
              <div>
                <label className="anix-field-label">{t('new_session.engine')}</label>
                <div className="anix-engine-grid">
                  {ENGINES.map((eng) => {
                    const disabled = Boolean(eng.acp && host && !host.acp_available);
                    return (
                      <button
                        key={eng.id}
                        type="button"
                        disabled={disabled}
                        className={`anix-engine-card${engine === eng.id ? ' active' : ''}`}
                        style={{ opacity: disabled ? 0.45 : 1 }}
                        onClick={() => {
                          setEngine(eng.id);
                          setModel('');
                          setCustomModelMode(false);
                          if (eng.id !== 'agy' && policy === 'turbo') {
                            setPolicy('auto');
                          }
                        }}
                      >
                        <span style={{ fontWeight: 500, fontSize: 13 }}>{eng.title}</span>
                        <span style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                          {eng.subtitle}
                        </span>
                      </button>
                    );
                  })}
                </div>
              </div>

              <div>
                <label className="anix-field-label">{t('new_session.model_optional')}</label>
                {engineModelChoices.length > 0 && !customModelMode ? (
                  <select
                    className="anix-modal-input"
                    style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12.5 }}
                    value={model}
                    onChange={(e) => {
                      if (e.target.value === '__custom__') {
                        setModel('');
                        setCustomModelMode(true);
                      } else {
                        setModel(e.target.value);
                      }
                    }}
                  >
                    <option value="">{t('new_session.model_auto')}</option>
                    {engineModelChoices.map((opt) => (
                      <option key={opt.id} value={opt.id}>
                        {opt.label}
                      </option>
                    ))}
                    <option value="__custom__">{t('new_session.model_custom')}</option>
                  </select>
                ) : (
                  <div style={{ display: 'flex', gap: 6 }}>
                    <input
                      type="text"
                      className="anix-modal-input"
                      style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12.5, flex: 1 }}
                      value={model}
                      onChange={(e) => setModel(e.target.value)}
                      placeholder={
                        engine === 'native'
                          ? 'Default (or provider/model)'
                          : `Default (${engine})`
                      }
                    />
                    {engineModelChoices.length > 0 && (
                      <button
                        type="button"
                        className="anix-btn-ghost"
                        style={{ flexShrink: 0, padding: '0 10px', fontSize: 12 }}
                        onClick={() => {
                          setModel('');
                          setCustomModelMode(false);
                        }}
                      >
                        List
                      </button>
                    )}
                  </div>
                )}
              </div>

              <div>
                <label className="anix-field-label">{t('new_session.workspace_dir')}</label>
                <input
                  type="text"
                  className="anix-modal-input"
                  style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12.5 }}
                  value={cwd}
                  onChange={(e) => setCwd(e.target.value)}
                  placeholder="/path/to/workspace"
                />
              </div>

              {engine !== 'native' && (
                <div>
                  <label className="anix-field-label">{t('new_session.resume_acp_id')}</label>
                  <input
                    type="text"
                    className="anix-modal-input"
                    style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12.5 }}
                    value={resumeId}
                    onChange={(e) => setResumeId(e.target.value)}
                    placeholder="Leave blank to start a fresh conversation"
                  />
                </div>
              )}

              <div>
                <label className="anix-field-label">Approval Policy</label>
                <div style={{ display: 'flex', gap: 8 }}>
                  {(engine === 'agy'
                    ? (['default', 'ask', 'auto', 'turbo', 'plan'] as const)
                    : (['default', 'ask', 'auto', 'plan'] as const)
                  ).map((p) => (
                    <button
                      key={p}
                      type="button"
                      className="anix-btn-ghost"
                      title={
                        p === 'default'
                          ? 'Use node default approval policy'
                          : p === 'turbo'
                            ? 'No review or sandbox (--dangerously-skip-permissions)'
                            : undefined
                      }
                      style={{
                        flex: 1,
                        borderColor:
                          policy === p ? 'var(--dsw-alias-state-business-primary)' : undefined,
                        background:
                          policy === p ? 'var(--dsw-alias-state-business-tertiary)' : undefined,
                        color:
                          policy === p ? 'var(--dsw-alias-label-primary-bluish)' : undefined,
                      }}
                      onClick={() => setPolicy(p)}
                    >
                      {p === 'default'
                        ? 'Default'
                        : p === 'ask'
                          ? 'Ask'
                          : p === 'auto'
                            ? 'Auto'
                            : p === 'turbo'
                              ? 'Turbo'
                              : 'Plan'}
                    </button>
                  ))}
                </div>
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button
                  type="button"
                  className="anix-btn-ghost"
                  onClick={onClose}
                  disabled={submitting}
                >
                  Cancel
                </button>
                <button
                  type="button"
                  className="anix-btn-primary"
                  onClick={() => void handleSubmitNew()}
                  disabled={submitting}
                >
                  {submitting && <Loader2 size={14} className="anix-spin" />}
                  <span>{engine === 'native' ? 'Create' : `Start ACP (${engine})`}</span>
                </button>
              </div>
            </>
          ) : (
            <>
              <div style={{ display: 'flex', gap: 8, alignItems: 'center' }}>
                <div className="anix-search-box" style={{ flex: 1 }}>
                  <Search size={13} className="anix-search-icon" />
                  <input
                    type="text"
                    className="anix-search-input"
                    placeholder="Search title, workspace, or ID…"
                    value={extQuery}
                    onChange={(e) => setExtQuery(e.target.value)}
                  />
                </div>
                <div style={{ display: 'flex', gap: 4 }}>
                  {(
                    [
                      ['all', 'All'],
                      ...KNOWN_ACP_PROFILES.filter((p) => p.id !== 'gemini').map(
                        (p) => [p.id, p.shortLabel] as const,
                      ),
                    ] as ReadonlyArray<readonly [string, string]>
                  ).map(([val, label]) => (
                    <button
                      key={val}
                      type="button"
                      className={`anix-dock-tab${extSource === val ? ' active' : ''}`}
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
                    color: 'var(--dsw-alias-label-tertiary)',
                  }}
                >
                  <Loader2 size={15} className="anix-spin" />
                  <span>Discovering local agent sessions…</span>
                </div>
              ) : filteredExternal.length === 0 ? (
                <div
                  style={{
                    padding: '32px 0',
                    textAlign: 'center',
                    color: 'var(--dsw-alias-label-tertiary)',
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
                      className="anix-ext-item"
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
                            fontWeight: 500,
                            fontSize: 13.5,
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {ext.title || ext.id}
                        </span>
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5, flexShrink: 0 }}>
                          {ext.model && (
                            <span className="anix-import-chip">{ext.model}</span>
                          )}
                          <span className="anix-acp-chip">{ext.acp_profile}</span>
                        </span>
                      </div>
                      <div
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          gap: 10,
                          fontSize: 11.5,
                          color: 'var(--dsw-alias-label-tertiary)',
                          width: '100%',
                        }}
                      >
                        {ext.cwd && (
                          <span
                            style={{
                              display: 'inline-flex',
                              alignItems: 'center',
                              gap: 4,
                              fontFamily: 'var(--ds-font-family-code)',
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
                          {ext.message_count > 0
                            ? `${ext.message_count} ${ext.message_count === 1 ? 'turn' : 'turns'} · `
                            : ''}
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
