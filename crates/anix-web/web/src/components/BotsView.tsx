import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  Bot,
  Check,
  ChevronRight,
  Clock,
  Code2,
  Copy,
  ExternalLink,
  FileText,
  Folder,
  HelpCircle,
  KeyRound,
  Menu,
  Play,
  Plus,
  Power,
  RefreshCw,
  Save,
  Server,
  ShieldAlert,
  Sparkles,
  Trash2,
  Webhook,
  X,
  Zap,
} from 'lucide-react';
import {
  cancelBotTimer,
  createBot,
  deleteBot,
  deleteTrigger,
  fetchBotDetail,
  fetchBots,
  respondBotRequest,
  toggleTrigger,
  updateBot,
  updateBotMemory,
  upsertTrigger,
  wakeBot,
} from '../api';
import { copyTextToClipboard } from '../lib/clipboard';
import { fmtBytes, fmtRelativeTime } from '../lib/format';
import { useI18n } from '../lib/i18n';
import type {
  BotDetailDto,
  BotListItemDto,
  BotRequestDto,
  BotRuntimeState,
  GlobalMeshNode,
} from '../types';

interface BotsViewProps {
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  gateways: GlobalMeshNode[];
  localGatewayId: string | null;
  selectedNodeId: string | null;
  onSelectNodeId: (nodeId: string | null) => void;
  selectedBotId: string | null;
  onSelectBotId: (botId: string | null) => void;
  onOpenSession: (hostNodeId: string | null, sessionId: string) => void;
  onToast: (text: string, tone?: 'info' | 'error' | 'success') => void;
}

type BotDetailTab = 'overview' | 'requests' | 'triggers' | 'timers' | 'memory';

function fmtUnix(unixSecs?: number | null): string {
  if (!unixSecs) return '';
  try {
    return new Date(unixSecs * 1000).toLocaleString();
  } catch {
    return String(unixSecs);
  }
}

const DELAY_OPTIONS: Array<{
  labelKey:
    | 'bots.wake_now'
    | 'bots.delay_5m'
    | 'bots.delay_15m'
    | 'bots.delay_1h'
    | 'bots.delay_6h'
    | 'bots.delay_1d';
  secs: number;
}> = [
  { labelKey: 'bots.wake_now', secs: 0 },
  { labelKey: 'bots.delay_5m', secs: 300 },
  { labelKey: 'bots.delay_15m', secs: 900 },
  { labelKey: 'bots.delay_1h', secs: 3600 },
  { labelKey: 'bots.delay_6h', secs: 21600 },
  { labelKey: 'bots.delay_1d', secs: 86400 },
];

export function BotsView({
  isMobile,
  onOpenMobileMenu,
  gateways,
  localGatewayId,
  selectedNodeId,
  onSelectNodeId,
  selectedBotId,
  onSelectBotId,
  onOpenSession,
  onToast,
}: BotsViewProps) {
  const { t } = useI18n();
  const [bots, setBots] = useState<BotListItemDto[]>([]);
  const [loading, setLoading] = useState(true);
  const [detail, setDetail] = useState<BotDetailDto | null>(null);
  const [detailTab, setDetailTab] = useState<BotDetailTab>('overview');

  // Quick Wake / Schedule state
  const [wakePrompt, setWakePrompt] = useState('');
  const [wakeDelaySecs, setWakeDelaySecs] = useState(0);
  const [waking, setWaking] = useState(false);

  // Pending BotRequest answer drafts
  const [reqAnswers, setReqAnswers] = useState<Record<string, string>>({});
  const [respondingReqId, setRespondingReqId] = useState<string | null>(null);

  // Overview edit form
  const [editName, setEditName] = useState('');
  const [editDesc, setEditDesc] = useState('');
  const [editInstr, setEditInstr] = useState('');
  const [editExport, setEditExport] = useState<'private' | 'federated' | 'public'>('private');
  const [editPolicy, setEditPolicy] = useState<'auto' | 'ask' | 'plan'>('auto');
  const [editAcpProfile, setEditAcpProfile] = useState('');
  const [editIdleSleep, setEditIdleSleep] = useState('300');
  const [editMuted, setEditMuted] = useState(true);
  const [savingSpec, setSavingSpec] = useState(false);

  // Memory editor
  const [memoryDraft, setMemoryDraft] = useState('');
  const [savingMemory, setSavingMemory] = useState(false);

  // Create Bot modal
  const [createOpen, setCreateOpen] = useState(false);
  const [newId, setNewId] = useState('');
  const [newName, setNewName] = useState('');
  const [newDesc, setNewDesc] = useState('');
  const [newInstr, setNewInstr] = useState('');
  const [newAcp, setNewAcp] = useState('');
  const [newExport, setNewExport] = useState<'private' | 'federated' | 'public'>('private');
  const [creating, setCreating] = useState(false);

  // Add Trigger inline form
  const [showAddTrig, setShowAddTrig] = useState(false);
  const [trigName, setTrigName] = useState('');
  const [trigPrompt, setTrigPrompt] = useState('');
  const [trigCron, setTrigCron] = useState('');
  const [trigWebhookSlug, setTrigWebhookSlug] = useState('');
  const [trigStoreNs, setTrigStoreNs] = useState('');
  const [trigStorePrefix, setTrigStorePrefix] = useState('');
  const [savingTrig, setSavingTrig] = useState(false);
  const [revealedSecret, setRevealedSecret] = useState<{ slug: string; secret: string } | null>(
    null,
  );

  const effectiveNodeId = selectedNodeId === localGatewayId ? null : selectedNodeId;

  const refreshList = useCallback(async () => {
    try {
      const res = await fetchBots(effectiveNodeId);
      const list = res.bots ?? [];
      setBots(list);
      if (!selectedBotId && list.length > 0) {
        onSelectBotId(list[0].bot.id);
      }
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setLoading(false);
    }
  }, [effectiveNodeId, onSelectBotId, onToast, selectedBotId]);

  const refreshDetail = useCallback(
    async (botId: string | null) => {
      if (!botId) {
        setDetail(null);
        return;
      }
      try {
        const d = await fetchBotDetail(botId, effectiveNodeId);
        setDetail(d);
        setEditName(d.bot.name);
        setEditDesc(d.bot.description);
        setEditInstr(d.bot.instructions);
        setEditExport(d.bot.export);
        setEditPolicy(d.bot.binding.policy);
        setEditAcpProfile(d.bot.binding.acp_profile ?? '');
        setEditIdleSleep(String(d.bot.binding.idle_sleep_secs ?? 300));
        setEditMuted(Boolean(d.bot.binding.muted_in_sidebar));
        setMemoryDraft(d.memory ?? '');
      } catch {
        setDetail(null);
      }
    },
    [effectiveNodeId],
  );

  useEffect(() => {
    void refreshList();
  }, [refreshList]);

  useEffect(() => {
    void refreshDetail(selectedBotId);
  }, [refreshDetail, selectedBotId]);

  const botRequests = useMemo(() => detail?.requests ?? [], [detail?.requests]);
  const pendingRequests = useMemo(
    () => botRequests.filter((r) => r.status === 'pending'),
    [botRequests],
  );

  const agentCardText = useMemo(
    () => (detail?.agent_card ? JSON.stringify(detail.agent_card, null, 2) : ''),
    [detail?.agent_card],
  );

  const onlineGateways = useMemo(
    () => gateways.filter((g) => g.online || g.id === localGatewayId),
    [gateways, localGatewayId],
  );

  const handleCreateBot = async () => {
    const cleanId = newId.trim().toLowerCase();
    if (!cleanId) {
      onToast(t('bots.err_id_required'), 'error');
      return;
    }
    setCreating(true);
    try {
      const created = await createBot(
        {
          id: cleanId,
          name: newName.trim() || cleanId,
          description: newDesc.trim(),
          instructions: newInstr.trim(),
          export: newExport,
          binding: {
            acp_profile: newAcp.trim() || undefined,
            policy: 'auto',
            idle_sleep_secs: 300,
            muted_in_sidebar: true,
          },
        },
        effectiveNodeId,
      );
      setCreateOpen(false);
      setNewId('');
      setNewName('');
      setNewDesc('');
      setNewInstr('');
      setNewAcp('');
      onToast(t('bots.toast_created', { id: created.bot.id }), 'success');
      await refreshList();
      onSelectBotId(created.bot.id);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setCreating(false);
    }
  };

  const handleSaveSpec = async () => {
    if (!detail) return;
    setSavingSpec(true);
    try {
      await updateBot(
        detail.bot.id,
        {
          name: editName.trim() || detail.bot.id,
          description: editDesc.trim(),
          instructions: editInstr.trim(),
          export: editExport,
          binding: {
            policy: editPolicy,
            acp_profile: editAcpProfile.trim(),
            idle_sleep_secs: Math.max(0, Number.parseInt(editIdleSleep, 10) || 0),
            muted_in_sidebar: editMuted,
          },
        },
        effectiveNodeId,
      );
      onToast(t('bots.toast_saved'), 'success');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingSpec(false);
    }
  };

  const handleToggleEnabled = async () => {
    if (!detail) return;
    try {
      await updateBot(detail.bot.id, { enabled: !detail.bot.enabled }, effectiveNodeId);
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleDeleteBot = async () => {
    if (!detail) return;
    if (!window.confirm(t('bots.confirm_delete', { id: detail.bot.id }))) return;
    try {
      await deleteBot(detail.bot.id, true, effectiveNodeId);
      onToast(t('bots.toast_deleted', { id: detail.bot.id }), 'success');
      onSelectBotId(null);
      setDetail(null);
      await refreshList();
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleWake = async () => {
    if (!detail || !wakePrompt.trim()) return;
    setWaking(true);
    try {
      const res = await wakeBot(
        detail.bot.id,
        {
          prompt: wakePrompt.trim(),
          delay_secs: wakeDelaySecs > 0 ? wakeDelaySecs : undefined,
          source: 'webui:wake',
        },
        effectiveNodeId,
      );
      setWakePrompt('');
      onToast(res.scheduled ? t('bots.toast_scheduled') : t('bots.toast_woken'), 'success');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setWaking(false);
    }
  };

  const handleSaveMemory = async () => {
    if (!detail) return;
    setSavingMemory(true);
    try {
      await updateBotMemory(detail.bot.id, memoryDraft, effectiveNodeId);
      onToast(t('bots.toast_memory_saved'), 'success');
      await refreshDetail(detail.bot.id);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingMemory(false);
    }
  };

  const handleAddTrigger = async () => {
    if (!detail) return;
    const cleanName = trigName.trim();
    if (!cleanName) {
      onToast(t('bots.err_trigger_name_required'), 'error');
      return;
    }
    setSavingTrig(true);
    try {
      const res = await upsertTrigger(
        cleanName,
        {
          target_kind: 'bot',
          bot_id: detail.bot.id,
          prompt: trigPrompt.trim(),
          enabled: true,
          schedule: trigCron.trim() || null,
          webhook_slug: trigWebhookSlug.trim() || null,
          store_namespace: trigStoreNs.trim() || null,
          store_key_prefix: trigStorePrefix.trim() || null,
        },
        effectiveNodeId,
      );
      if (res.webhook_secret && res.trigger.webhook?.slug) {
        setRevealedSecret({ slug: res.trigger.webhook.slug, secret: res.webhook_secret });
      }
      setShowAddTrig(false);
      setTrigName('');
      setTrigPrompt('');
      setTrigCron('');
      setTrigWebhookSlug('');
      setTrigStoreNs('');
      setTrigStorePrefix('');
      onToast(t('bots.toast_trigger_saved', { name: cleanName }), 'success');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingTrig(false);
    }
  };

  const handleCancelTimer = async (timerId: string) => {
    if (!detail) return;
    try {
      await cancelBotTimer(detail.bot.id, timerId, effectiveNodeId);
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleRespondRequest = async (
    req: BotRequestDto,
    decision: 'answer' | 'approve' | 'reject' | 'cancel',
    overrideAnswer?: string,
  ) => {
    if (!detail) return;
    const answerText = (overrideAnswer ?? reqAnswers[req.id] ?? '').trim();
    setRespondingReqId(req.id);
    try {
      await respondBotRequest(
        detail.bot.id,
        req.id,
        {
          decision,
          answer: answerText || undefined,
          resolved_by: 'human:webui',
        },
        effectiveNodeId,
      );
      setReqAnswers((prev) => {
        const next = { ...prev };
        delete next[req.id];
        return next;
      });
      onToast(t('bots.toast_request_resolved'), 'success');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setRespondingReqId(null);
    }
  };

  const stateLabel = (state: BotRuntimeState): string => {
    switch (state) {
      case 'running':
        return t('bots.state_running');
      case 'awake':
        return t('bots.state_awake');
      case 'sleeping':
        return t('bots.state_sleeping');
      case 'disabled':
        return t('bots.state_disabled');
    }
  };

  const reqStatusLabel = (status: string): string => {
    switch (status) {
      case 'pending':
        return t('bots.req_status_pending');
      case 'resolved':
        return t('bots.req_status_resolved');
      case 'expired':
        return t('bots.req_status_expired');
      case 'cancelled':
        return t('bots.req_status_cancelled');
      default:
        return status;
    }
  };

  const reqDecisionLabel = (decision: string): string => {
    switch (decision) {
      case 'answered':
      case 'answer':
        return t('bots.req_decision_answered');
      case 'approved':
      case 'approve':
        return t('bots.req_decision_approved');
      case 'rejected':
      case 'reject':
        return t('bots.req_decision_rejected');
      case 'cancelled':
      case 'cancel':
        return t('bots.req_decision_cancelled');
      default:
        return decision;
    }
  };

  return (
    <div className="anix-bots-page">
      {/* Top Header */}
      <header className="anix-bots-header">
        <div className="anix-bots-header-left">
          {isMobile && (
            <button type="button" className="anix-icon-btn" onClick={onOpenMobileMenu}>
              <Menu size={16} />
            </button>
          )}
          <span className="anix-bots-header-ico">
            <Bot size={16} strokeWidth={1.85} />
          </span>
          <div style={{ minWidth: 0 }}>
            <div className="anix-bots-header-title">
              <span>{t('bots.title')}</span>
              {bots.length > 0 && <span className="anix-bots-tab-count">{bots.length}</span>}
            </div>
            <div className="anix-bots-header-sub">{t('bots.subtitle')}</div>
          </div>
        </div>
        <div className="anix-bots-header-actions">
          {onlineGateways.length > 1 && (
            <div className="anix-bots-node-select">
              <Server size={13} />
              <select
                className="anix-input"
                value={selectedNodeId ?? localGatewayId ?? ''}
                onChange={(e) => {
                  const val = e.target.value;
                  onSelectNodeId(val === localGatewayId || !val ? null : val);
                  onSelectBotId(null);
                }}
              >
                {onlineGateways.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.id === localGatewayId ? `${g.id} (${t('common.this_computer')})` : g.id}
                  </option>
                ))}
              </select>
            </div>
          )}
          <button
            type="button"
            className="anix-icon-btn"
            onClick={() => {
              void refreshList();
              if (selectedBotId) void refreshDetail(selectedBotId);
            }}
            title={t('common.refresh')}
          >
            <RefreshCw size={14} />
          </button>
          <button type="button" className="anix-btn primary" onClick={() => setCreateOpen(true)}>
            <Plus size={14} />
            <span>{t('bots.new_btn')}</span>
          </button>
        </div>
      </header>

      {/* Main 2-Pane Body */}
      <div className="anix-bots-body">
        {/* Left Bot Roster Rail */}
        <aside className="anix-bots-rail">
          {loading ? (
            <div className="anix-bots-empty" style={{ border: 'none', padding: '24px 12px' }}>
              {t('common.loading')}
            </div>
          ) : bots.length === 0 ? (
            <div className="anix-bots-empty" style={{ padding: '24px 12px' }}>
              <span className="anix-bots-empty-ico">
                <Bot size={18} />
              </span>
              <span>{t('bots.empty_list')}</span>
            </div>
          ) : (
            bots.map((item) => {
              const active = item.bot.id === selectedBotId;
              return (
                <button
                  key={item.bot.id}
                  type="button"
                  onClick={() => onSelectBotId(item.bot.id)}
                  className={`anix-bots-roster-item${active ? ' active' : ''}`}
                >
                  <span className="anix-bots-avatar">
                    <Bot size={16} strokeWidth={1.8} />
                    <span className={`anix-bots-avatar-dot ${item.state}`} />
                  </span>
                  <span className="anix-bots-roster-copy">
                    <span className="anix-bots-roster-top">
                      <span className="anix-bots-roster-name">{item.bot.name}</span>
                      <span className="anix-bots-roster-pill">{stateLabel(item.state)}</span>
                    </span>
                    <span className="anix-bots-roster-slug">@{item.bot.id}</span>
                    <span className="anix-bots-roster-meta">
                      <span>{t('bots.meta_triggers', { count: item.trigger_count })}</span>
                      {item.scheduled_timers > 0 && (
                        <span>· {t('bots.meta_timers', { count: item.scheduled_timers })}</span>
                      )}
                      {(item.pending_requests ?? 0) > 0 && (
                        <span className="anix-bots-roster-pill warn">
                          {t('bots.meta_requests', { count: item.pending_requests ?? 0 })}
                        </span>
                      )}
                      {item.pending_inbox > 0 && (
                        <span className="anix-bots-roster-pill accent">
                          {t('bots.meta_inbox', { count: item.pending_inbox })}
                        </span>
                      )}
                    </span>
                  </span>
                </button>
              );
            })
          )}
        </aside>

        {/* Right Detail Canvas */}
        <main className="anix-bots-canvas">
          {!detail ? (
            <div className="anix-bots-inner">
              <div className="anix-bots-empty">
                <span className="anix-bots-empty-ico">
                  <Bot size={18} />
                </span>
                <span>{t('bots.select_hint')}</span>
              </div>
            </div>
          ) : (
            <div className="anix-bots-inner">
              {/* Bot Identity Hero */}
              <div className="anix-bots-hero">
                <div className="anix-bots-hero-id">
                  <span className="anix-bots-hero-avatar">
                    <Bot size={21} strokeWidth={1.75} />
                  </span>
                  <div className="anix-bots-hero-copy">
                    <div className="anix-bots-hero-title-row">
                      <h1 className="anix-bots-hero-name">{detail.bot.name}</h1>
                      <span className={`anix-bots-state-pill ${detail.state}`}>
                        <span className="dot" />
                        {stateLabel(detail.state)}
                      </span>
                      <code className="anix-bots-slug-chip">@{detail.bot.id}</code>
                    </div>
                    {detail.bot.description && (
                      <p className="anix-bots-hero-desc">{detail.bot.description}</p>
                    )}
                    <div className="anix-bots-hero-meta">
                      {detail.bot.last_wake_at && (
                        <span>
                          {t('bots.last_wake', { time: fmtRelativeTime(detail.bot.last_wake_at) })}
                        </span>
                      )}
                      {(detail.bot.wake_count ?? 0) > 0 && (
                        <span>· {t('bots.wake_count', { count: detail.bot.wake_count ?? 0 })}</span>
                      )}
                      {detail.bot.binding.cwd && (
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                          · <Folder size={11.5} />
                          <code style={{ fontFamily: 'var(--anix-font-family-code)', fontSize: 11 }}>
                            {detail.bot.binding.cwd}
                          </code>
                        </span>
                      )}
                      {detail.bot.tags && detail.bot.tags.length > 0 && (
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4, flexWrap: 'wrap' }}>
                          {detail.bot.tags.map((tag) => (
                            <span key={tag} className="anix-bots-tag">
                              #{tag}
                            </span>
                          ))}
                        </span>
                      )}
                    </div>
                  </div>
                </div>

                <div className="anix-bots-hero-actions">
                  {detail.bot.session_id && (
                    <button
                      type="button"
                      className="anix-btn primary"
                      onClick={() => onOpenSession(effectiveNodeId, detail.bot.session_id!)}
                    >
                      <ExternalLink size={13} />
                      <span>{t('bots.open_session')}</span>
                    </button>
                  )}
                  <button type="button" className="anix-btn" onClick={handleToggleEnabled}>
                    <Power size={13} />
                    <span>{detail.bot.enabled ? t('bots.disable') : t('bots.enable')}</span>
                  </button>
                  <button
                    type="button"
                    className="anix-btn subtle danger"
                    onClick={handleDeleteBot}
                    title={t('bots.delete')}
                    aria-label={t('bots.delete')}
                    style={{ width: 32, padding: 0 }}
                  >
                    <Trash2 size={14} />
                  </button>
                </div>
              </div>

              {/* Floating Composer-style Quick Wake Bar */}
              <div className="anix-bots-wake">
                <Sparkles size={15} className="anix-bots-wake-ico" />
                <input
                  type="text"
                  className="anix-bots-wake-input"
                  placeholder={t('bots.wake_placeholder')}
                  value={wakePrompt}
                  onChange={(e) => setWakePrompt(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && !e.shiftKey) {
                      e.preventDefault();
                      void handleWake();
                    }
                  }}
                />
                <div className="anix-bots-wake-controls">
                  <select
                    className="anix-bots-wake-select"
                    value={wakeDelaySecs}
                    onChange={(e) => setWakeDelaySecs(Number(e.target.value))}
                  >
                    {DELAY_OPTIONS.map((opt) => (
                      <option key={opt.secs} value={opt.secs}>
                        {t(opt.labelKey)}
                      </option>
                    ))}
                  </select>
                  <button
                    type="button"
                    className="anix-btn primary sm"
                    disabled={waking || !wakePrompt.trim()}
                    onClick={() => void handleWake()}
                  >
                    {wakeDelaySecs > 0 ? <Clock size={12.5} /> : <Play size={12.5} />}
                    <span>{wakeDelaySecs > 0 ? t('bots.schedule_btn') : t('bots.wake_btn')}</span>
                  </button>
                </div>
              </div>

              {/* Pending Async Human Requests Banner */}
              {pendingRequests.length > 0 && (
                <div className="anix-bots-stack" style={{ gap: 10 }}>
                  {pendingRequests.map((req) => {
                    const busy = respondingReqId === req.id;
                    const isPropose = req.kind === 'propose';
                    return (
                      <div
                        key={req.id}
                        className={`anix-bots-card ${isPropose ? 'is-pending-propose' : 'is-pending-ask'}`}
                      >
                        <div className="anix-bots-card-top">
                          <div className="anix-bots-card-title">
                            {isPropose ? (
                              <ShieldAlert size={14} color="var(--anix-alias-state-warn-primary)" />
                            ) : (
                              <HelpCircle size={14} color="var(--anix-alias-state-business-primary)" />
                            )}
                            <span>{req.title}</span>
                            <span className={`anix-bots-code-chip ${isPropose ? 'warn' : ''}`}>
                              {isPropose ? t('bots.req_kind_propose') : t('bots.req_kind_ask')}
                            </span>
                          </div>
                          <code className="anix-bots-card-meta">{req.id}</code>
                        </div>
                        {req.prompt && <div className="anix-bots-card-body">{req.prompt}</div>}
                        {req.action?.cmd && (
                          <pre className="anix-bots-code-pre">{req.action.cmd}</pre>
                        )}
                        {req.choices && req.choices.length > 0 && (
                          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                            {req.choices.map((ch) => (
                              <button
                                key={ch}
                                type="button"
                                className="anix-btn sm"
                                disabled={busy}
                                onClick={() => void handleRespondRequest(req, 'answer', ch)}
                              >
                                {ch}
                              </button>
                            ))}
                          </div>
                        )}
                        <div style={{ display: 'flex', gap: 8, alignItems: 'center', flexWrap: 'wrap' }}>
                          <input
                            type="text"
                            className="anix-input"
                            style={{ flex: '1 1 220px' }}
                            placeholder={
                              isPropose ? t('bots.req_note_ph') : t('bots.req_answer_ph')
                            }
                            value={reqAnswers[req.id] ?? ''}
                            onChange={(e) =>
                              setReqAnswers((prev) => ({ ...prev, [req.id]: e.target.value }))
                            }
                            onKeyDown={(e) => {
                              if (
                                e.key === 'Enter' &&
                                !isPropose &&
                                (reqAnswers[req.id] ?? '').trim()
                              ) {
                                e.preventDefault();
                                void handleRespondRequest(req, 'answer');
                              }
                            }}
                          />
                          {isPropose ? (
                            <>
                              <button
                                type="button"
                                className="anix-btn primary sm"
                                disabled={busy}
                                onClick={() => void handleRespondRequest(req, 'approve')}
                              >
                                <Check size={13} />
                                <span>{t('bots.req_approve')}</span>
                              </button>
                              <button
                                type="button"
                                className="anix-btn sm"
                                disabled={busy}
                                onClick={() => void handleRespondRequest(req, 'reject')}
                              >
                                {t('bots.req_reject')}
                              </button>
                            </>
                          ) : (
                            <>
                              <button
                                type="button"
                                className="anix-btn primary sm"
                                disabled={busy || !(reqAnswers[req.id] ?? '').trim()}
                                onClick={() => void handleRespondRequest(req, 'answer')}
                              >
                                {t('bots.req_send_answer')}
                              </button>
                              <button
                                type="button"
                                className="anix-btn sm"
                                disabled={busy}
                                onClick={() => void handleRespondRequest(req, 'cancel')}
                              >
                                {t('common.cancel')}
                              </button>
                            </>
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}

              {/* Underline Tabs */}
              <nav className="anix-bots-tabs" role="tablist">
                <button
                  type="button"
                  role="tab"
                  aria-selected={detailTab === 'overview'}
                  className={`anix-bots-tab${detailTab === 'overview' ? ' active' : ''}`}
                  onClick={() => setDetailTab('overview')}
                >
                  <Sparkles size={13.5} />
                  <span>{t('bots.tab_overview')}</span>
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={detailTab === 'requests'}
                  className={`anix-bots-tab${detailTab === 'requests' ? ' active' : ''}`}
                  onClick={() => setDetailTab('requests')}
                >
                  <HelpCircle size={13.5} />
                  <span>{t('bots.tab_requests')}</span>
                  <span
                    className={`anix-bots-tab-count${pendingRequests.length > 0 ? ' warn' : ''}`}
                  >
                    {pendingRequests.length > 0
                      ? `${pendingRequests.length}/${botRequests.length}`
                      : botRequests.length}
                  </span>
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={detailTab === 'triggers'}
                  className={`anix-bots-tab${detailTab === 'triggers' ? ' active' : ''}`}
                  onClick={() => setDetailTab('triggers')}
                >
                  <Zap size={13.5} />
                  <span>{t('bots.tab_triggers')}</span>
                  <span className="anix-bots-tab-count">{detail.triggers.length}</span>
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={detailTab === 'timers'}
                  className={`anix-bots-tab${detailTab === 'timers' ? ' active' : ''}`}
                  onClick={() => setDetailTab('timers')}
                >
                  <Clock size={13.5} />
                  <span>{t('bots.tab_timers')}</span>
                  <span className="anix-bots-tab-count">{detail.timers.length}</span>
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={detailTab === 'memory'}
                  className={`anix-bots-tab${detailTab === 'memory' ? ' active' : ''}`}
                  onClick={() => setDetailTab('memory')}
                >
                  <FileText size={13.5} />
                  <span>{t('bots.tab_memory')}</span>
                  {(detail.memory_bytes ?? 0) > 0 && (
                    <span className="anix-bots-tab-count">
                      {fmtBytes(detail.memory_bytes ?? 0)}
                    </span>
                  )}
                </button>
              </nav>

              {/* Tab 1: Overview & A2A */}
              {detailTab === 'overview' && (
                <div className="anix-bots-stack">
                  <section className="anix-bots-section">
                    <div className="anix-bots-section-hdr">
                      <span className="anix-bots-section-title">{t('bots.section_profile')}</span>
                    </div>

                    <div className="anix-bots-grid-profile">
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.field_name')}</span>
                        <input
                          className="anix-input"
                          value={editName}
                          onChange={(e) => setEditName(e.target.value)}
                        />
                      </label>
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.field_desc')}</span>
                        <input
                          className="anix-input"
                          value={editDesc}
                          onChange={(e) => setEditDesc(e.target.value)}
                        />
                      </label>
                    </div>

                    <label className="anix-bots-field">
                      <span className="anix-bots-field-label">{t('bots.field_instructions')}</span>
                      <textarea
                        className="anix-input mono"
                        rows={5}
                        value={editInstr}
                        onChange={(e) => setEditInstr(e.target.value)}
                      />
                    </label>
                  </section>

                  <section className="anix-bots-section">
                    <div className="anix-bots-section-hdr">
                      <span className="anix-bots-section-title">{t('bots.section_runtime')}</span>
                    </div>

                    <div className="anix-bots-grid-2">
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.field_export')}</span>
                        <select
                          className="anix-input"
                          value={editExport}
                          onChange={(e) =>
                            setEditExport(e.target.value as 'private' | 'federated' | 'public')
                          }
                        >
                          <option value="private">{t('bots.export_private')}</option>
                          <option value="federated">{t('bots.export_federated')}</option>
                          <option value="public">{t('bots.export_public')}</option>
                        </select>
                      </label>
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.field_acp')}</span>
                        <input
                          className="anix-input"
                          placeholder={t('bots.field_acp_ph')}
                          value={editAcpProfile}
                          onChange={(e) => setEditAcpProfile(e.target.value)}
                        />
                      </label>
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.field_policy')}</span>
                        <select
                          className="anix-input"
                          value={editPolicy}
                          onChange={(e) =>
                            setEditPolicy(e.target.value as 'auto' | 'ask' | 'plan')
                          }
                        >
                          <option value="auto">{t('bots.policy_auto')}</option>
                          <option value="ask">{t('bots.policy_ask')}</option>
                          <option value="plan">{t('bots.policy_plan')}</option>
                        </select>
                      </label>
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.field_idle_sleep')}</span>
                        <input
                          className="anix-input"
                          type="number"
                          min={0}
                          value={editIdleSleep}
                          onChange={(e) => setEditIdleSleep(e.target.value)}
                        />
                      </label>
                    </div>

                    <div className="anix-bots-toggle-row">
                      <span className="anix-bots-toggle-label">
                        {t('bots.field_muted_sidebar')}
                      </span>
                      <label className="anix-toggle">
                        <input
                          type="checkbox"
                          className="sr-only"
                          style={{ position: 'absolute', opacity: 0, width: 0, height: 0 }}
                          checked={editMuted}
                          onChange={(e) => setEditMuted(e.target.checked)}
                        />
                        <span className="anix-toggle-track" />
                      </label>
                    </div>

                    <div className="anix-bots-save-bar">
                      <span />
                      <button
                        type="button"
                        className="anix-btn primary"
                        disabled={savingSpec}
                        onClick={() => void handleSaveSpec()}
                      >
                        <Save size={13.5} />
                        <span>{t('bots.save_btn')}</span>
                      </button>
                    </div>
                  </section>

                  {/* Collapsible A2A AgentCard Export */}
                  <details className="anix-bots-a2a">
                    <summary className="anix-bots-a2a-summary">
                      <span className="anix-bots-a2a-summary-left">
                        <ChevronRight size={14} />
                        <Code2 size={14} />
                        <span>{t('bots.a2a_card_toggle')}</span>
                        <code className="anix-bots-code-chip">
                          /api/bots/{detail.bot.id}/card
                        </code>
                      </span>
                      <button
                        type="button"
                        className="anix-btn sm"
                        onClick={(e) => {
                          e.preventDefault();
                          e.stopPropagation();
                          void copyTextToClipboard(agentCardText);
                          onToast(t('bots.toast_card_copied'), 'success');
                        }}
                      >
                        <Copy size={12} />
                        <span>{t('common.copy')}</span>
                      </button>
                    </summary>
                    <pre className="anix-bots-a2a-pre">{agentCardText}</pre>
                  </details>
                </div>
              )}

              {/* Tab 2: Async Requests History */}
              {detailTab === 'requests' && (
                <div className="anix-bots-stack" style={{ gap: 10 }}>
                  {botRequests.length === 0 ? (
                    <div className="anix-bots-empty">
                      <span className="anix-bots-empty-ico">
                        <HelpCircle size={17} />
                      </span>
                      <span>{t('bots.no_requests')}</span>
                    </div>
                  ) : (
                    botRequests.map((req) => (
                      <div key={req.id} className="anix-bots-card">
                        <div className="anix-bots-card-top">
                          <div className="anix-bots-card-title">
                            <span>{req.title}</span>
                            <code
                              className={`anix-bots-code-chip${
                                req.status === 'resolved'
                                  ? ' ok'
                                  : req.status === 'pending'
                                    ? ' warn'
                                    : ''
                              }`}
                            >
                              {req.kind === 'propose'
                                ? t('bots.req_kind_propose')
                                : t('bots.req_kind_ask')}{' '}
                              · {reqStatusLabel(req.status)}
                            </code>
                          </div>
                          <span className="anix-bots-card-meta">
                            {fmtUnix(req.created_at_unix)}
                          </span>
                        </div>
                        {req.prompt && <div className="anix-bots-card-body">{req.prompt}</div>}
                        {req.resolution && (
                          <div className="anix-bots-stack" style={{ gap: 6 }}>
                            <div className="anix-bots-card-body">
                              <strong>{reqDecisionLabel(req.resolution.decision)}</strong>
                              {req.resolution.answer ? `: ${req.resolution.answer}` : ''}
                              {req.resolution.exit_code != null
                                ? ` (exit=${req.resolution.exit_code})`
                                : ''}
                            </div>
                            {req.resolution.output && (
                              <pre className="anix-bots-code-pre">{req.resolution.output}</pre>
                            )}
                          </div>
                        )}
                      </div>
                    ))
                  )}
                </div>
              )}

              {/* Tab 3: Unified Triggers */}
              {detailTab === 'triggers' && (
                <div className="anix-bots-stack" style={{ gap: 12 }}>
                  <div className="anix-bots-card-top">
                    <span className="anix-bots-section-sub">{t('bots.triggers_desc')}</span>
                    <button
                      type="button"
                      className="anix-btn primary sm"
                      onClick={() => setShowAddTrig((v) => !v)}
                    >
                      <Plus size={13} />
                      <span>{t('bots.add_trigger')}</span>
                    </button>
                  </div>

                  {revealedSecret && (
                    <div className="anix-bots-secret-banner">
                      <div className="anix-bots-card-top">
                        <strong style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                          <KeyRound size={13} />
                          {t('bots.webhook_secret_once')}
                        </strong>
                        <button
                          type="button"
                          className="anix-icon-btn"
                          onClick={() => setRevealedSecret(null)}
                        >
                          <X size={13} />
                        </button>
                      </div>
                      <code style={{ fontFamily: 'var(--anix-font-family-code)' }}>
                        POST /api/hooks/{revealedSecret.slug}
                      </code>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                        <code
                          style={{
                            fontFamily: 'var(--anix-font-family-code)',
                            wordBreak: 'break-all',
                          }}
                        >
                          {revealedSecret.secret}
                        </code>
                        <button
                          type="button"
                          className="anix-btn sm"
                          onClick={() => {
                            void copyTextToClipboard(revealedSecret.secret);
                            onToast(t('bots.toast_secret_copied'), 'success');
                          }}
                        >
                          <Copy size={12} />
                        </button>
                      </div>
                    </div>
                  )}

                  {showAddTrig && (
                    <div className="anix-bots-card" style={{ gap: 12 }}>
                      <div className="anix-bots-grid-2">
                        <label className="anix-bots-field">
                          <span className="anix-bots-field-label">{t('bots.trig_name')}</span>
                          <input
                            className="anix-input"
                            placeholder="morning-check"
                            value={trigName}
                            onChange={(e) => setTrigName(e.target.value)}
                          />
                        </label>
                        <label className="anix-bots-field">
                          <span className="anix-bots-field-label">{t('bots.trig_cron')}</span>
                          <input
                            className="anix-input"
                            placeholder="*/30 * * * *"
                            value={trigCron}
                            onChange={(e) => setTrigCron(e.target.value)}
                          />
                        </label>
                        <label className="anix-bots-field">
                          <span className="anix-bots-field-label">
                            {t('bots.trig_webhook_slug')}
                          </span>
                          <input
                            className="anix-input"
                            placeholder="ops-alert"
                            value={trigWebhookSlug}
                            onChange={(e) => setTrigWebhookSlug(e.target.value)}
                          />
                        </label>
                        <div className="anix-bots-grid-2" style={{ gap: 8 }}>
                          <label className="anix-bots-field">
                            <span className="anix-bots-field-label">
                              {t('bots.trig_store_ns')}
                            </span>
                            <input
                              className="anix-input"
                              placeholder="board"
                              value={trigStoreNs}
                              onChange={(e) => setTrigStoreNs(e.target.value)}
                            />
                          </label>
                          <label className="anix-bots-field">
                            <span className="anix-bots-field-label">
                              {t('bots.trig_store_prefix')}
                            </span>
                            <input
                              className="anix-input"
                              placeholder="alerts/"
                              value={trigStorePrefix}
                              onChange={(e) => setTrigStorePrefix(e.target.value)}
                            />
                          </label>
                        </div>
                      </div>
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.trig_prompt')}</span>
                        <input
                          className="anix-input"
                          placeholder={t('bots.trig_prompt_ph')}
                          value={trigPrompt}
                          onChange={(e) => setTrigPrompt(e.target.value)}
                        />
                      </label>
                      <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                        <button
                          type="button"
                          className="anix-btn sm"
                          onClick={() => setShowAddTrig(false)}
                        >
                          {t('common.cancel')}
                        </button>
                        <button
                          type="button"
                          className="anix-btn primary sm"
                          disabled={savingTrig}
                          onClick={() => void handleAddTrigger()}
                        >
                          {t('bots.save_trigger')}
                        </button>
                      </div>
                    </div>
                  )}

                  {detail.triggers.length === 0 ? (
                    <div className="anix-bots-empty">
                      <span className="anix-bots-empty-ico">
                        <Zap size={17} />
                      </span>
                      <span>{t('bots.no_triggers')}</span>
                    </div>
                  ) : (
                    detail.triggers.map((tr) => (
                      <div key={tr.name} className="anix-bots-card-row">
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 5, minWidth: 0 }}>
                          <div className="anix-bots-card-title">
                            <span>{tr.name}</span>
                            {tr.schedule && (
                              <code className="anix-bots-code-chip">cron: {tr.schedule}</code>
                            )}
                            {tr.fire_at_unix && (
                              <code className="anix-bots-code-chip">
                                once: {fmtUnix(tr.fire_at_unix)}
                              </code>
                            )}
                            {tr.webhook && (
                              <code className="anix-bots-code-chip">
                                <Webhook size={11} />
                                {tr.webhook.path}
                              </code>
                            )}
                            {tr.store && (
                              <code className="anix-bots-code-chip">
                                store: {tr.store.namespace}
                                {tr.store.key_prefix ? `:${tr.store.key_prefix}` : ''}
                              </code>
                            )}
                          </div>
                          {tr.target.kind === 'bot' && tr.target.prompt && (
                            <div className="anix-bots-card-body">{tr.target.prompt}</div>
                          )}
                        </div>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                          <button
                            type="button"
                            className="anix-btn sm"
                            onClick={async () => {
                              await toggleTrigger(tr.name, !tr.enabled, effectiveNodeId);
                              await refreshDetail(detail.bot.id);
                            }}
                          >
                            {tr.enabled ? t('bots.disable') : t('bots.enable')}
                          </button>
                          <button
                            type="button"
                            className="anix-btn subtle danger sm"
                            style={{ width: 28, padding: 0 }}
                            onClick={async () => {
                              await deleteTrigger(tr.name, effectiveNodeId);
                              await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
                            }}
                          >
                            <Trash2 size={13} />
                          </button>
                        </div>
                      </div>
                    ))
                  )}
                </div>
              )}

              {/* Tab 4: Scheduled Timers */}
              {detailTab === 'timers' && (
                <div className="anix-bots-stack" style={{ gap: 10 }}>
                  {detail.timers.length === 0 ? (
                    <div className="anix-bots-empty">
                      <span className="anix-bots-empty-ico">
                        <Clock size={17} />
                      </span>
                      <span>{t('bots.no_timers')}</span>
                    </div>
                  ) : (
                    detail.timers.map((tm) => (
                      <div key={tm.id} className="anix-bots-card-row">
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 4, minWidth: 0 }}>
                          <div className="anix-bots-card-title" style={{ fontSize: 13 }}>
                            <Clock size={13} />
                            <span>{fmtUnix(tm.fire_at_unix)}</span>
                            <code className="anix-bots-code-chip">{tm.id}</code>
                          </div>
                          <div className="anix-bots-card-body">{tm.prompt}</div>
                        </div>
                        <button
                          type="button"
                          className="anix-btn subtle danger sm"
                          style={{ width: 28, padding: 0 }}
                          onClick={() => void handleCancelTimer(tm.id)}
                          title={t('bots.cancel_timer')}
                        >
                          <Trash2 size={13} />
                        </button>
                      </div>
                    ))
                  )}
                </div>
              )}

              {/* Tab 5: Persistent MEMORY.md */}
              {detailTab === 'memory' && (
                <div className="anix-bots-stack" style={{ gap: 12 }}>
                  <div className="anix-bots-card-top">
                    <span className="anix-bots-section-sub">{t('bots.memory_hint')}</span>
                    <button
                      type="button"
                      className="anix-btn primary sm"
                      disabled={savingMemory}
                      onClick={() => void handleSaveMemory()}
                    >
                      <Save size={13} />
                      <span>{t('bots.save_memory')}</span>
                    </button>
                  </div>
                  <textarea
                    className="anix-bots-memory-editor"
                    rows={15}
                    value={memoryDraft}
                    onChange={(e) => setMemoryDraft(e.target.value)}
                  />
                </div>
              )}
            </div>
          )}
        </main>
      </div>

      {/* Create Bot Modal */}
      {createOpen && (
        <div
          className="anix-modal-backdrop"
          role="dialog"
          aria-modal="true"
          onClick={(e) => {
            if (e.target === e.currentTarget) setCreateOpen(false);
          }}
        >
          <div className="anix-modal" style={{ maxWidth: 520, width: '92vw' }}>
            <div className="anix-modal-header" style={{ justifyContent: 'space-between' }}>
              <span style={{ fontWeight: 600, fontSize: 14.5 }}>{t('bots.create_title')}</span>
              <button
                type="button"
                className="anix-icon-btn"
                onClick={() => setCreateOpen(false)}
              >
                <X size={15} />
              </button>
            </div>
            <div className="anix-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
              <div className="anix-bots-grid-2">
                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_id')}</span>
                  <input
                    className="anix-input"
                    placeholder="ops-watchdog"
                    value={newId}
                    onChange={(e) => setNewId(e.target.value)}
                  />
                </label>
                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_name')}</span>
                  <input
                    className="anix-input"
                    placeholder="Ops Watchdog"
                    value={newName}
                    onChange={(e) => setNewName(e.target.value)}
                  />
                </label>
                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_acp')}</span>
                  <input
                    className="anix-input"
                    placeholder="codex / claude / agy"
                    value={newAcp}
                    onChange={(e) => setNewAcp(e.target.value)}
                  />
                </label>
                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_export')}</span>
                  <select
                    className="anix-input"
                    value={newExport}
                    onChange={(e) =>
                      setNewExport(e.target.value as 'private' | 'federated' | 'public')
                    }
                  >
                    <option value="private">{t('bots.export_private')}</option>
                    <option value="federated">{t('bots.export_federated')}</option>
                    <option value="public">{t('bots.export_public')}</option>
                  </select>
                </label>
              </div>
              <label className="anix-bots-field">
                <span className="anix-bots-field-label">{t('bots.field_desc')}</span>
                <input
                  className="anix-input"
                  value={newDesc}
                  onChange={(e) => setNewDesc(e.target.value)}
                />
              </label>
              <label className="anix-bots-field">
                <span className="anix-bots-field-label">{t('bots.field_instructions')}</span>
                <textarea
                  className="anix-input mono"
                  rows={4}
                  value={newInstr}
                  onChange={(e) => setNewInstr(e.target.value)}
                />
              </label>
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button
                  type="button"
                  className="anix-btn"
                  onClick={() => setCreateOpen(false)}
                >
                  {t('common.cancel')}
                </button>
                <button
                  type="button"
                  className="anix-btn primary"
                  disabled={creating}
                  onClick={() => void handleCreateBot()}
                >
                  {t('bots.create_btn')}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
