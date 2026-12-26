import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  Bot,
  Check,
  Clock,
  Copy,
  ExternalLink,
  FileText,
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
import { fmtRelativeTime } from '../lib/format';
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

function stateBadgeStyle(state: BotRuntimeState): { bg: string; fg: string } {
  switch (state) {
    case 'running':
      return { bg: 'rgba(16, 185, 129, 0.16)', fg: '#10b981' };
    case 'awake':
      return { bg: 'rgba(59, 130, 246, 0.16)', fg: '#3b82f6' };
    case 'sleeping':
      return { bg: 'var(--anix-alias-bg-tertiary)', fg: 'var(--anix-alias-label-secondary)' };
    case 'disabled':
      return { bg: 'rgba(239, 68, 68, 0.12)', fg: 'var(--anix-alias-state-error-primary)' };
  }
}

function fmtUnix(unixSecs?: number | null): string {
  if (!unixSecs) return '';
  try {
    return new Date(unixSecs * 1000).toLocaleString();
  } catch {
    return String(unixSecs);
  }
}

const DELAY_OPTIONS: Array<{ labelKey: 'bots.wake_now' | 'bots.delay_5m' | 'bots.delay_15m' | 'bots.delay_1h' | 'bots.delay_6h' | 'bots.delay_1d'; secs: number }> = [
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
  const [revealedSecret, setRevealedSecret] = useState<{ slug: string; secret: string } | null>(null);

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
      onToast(
        res.scheduled ? t('bots.toast_scheduled') : t('bots.toast_woken'),
        'success',
      );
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

  return (
    <div
      style={{
        display: 'flex',
        flexDirection: 'column',
        height: '100%',
        overflow: 'hidden',
        background: 'var(--anix-alias-bg-primary)',
      }}
    >
      {/* Top header */}
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          gap: 10,
          padding: '12px 18px',
          borderBottom: '1px solid var(--anix-alias-border-primary)',
          flexShrink: 0,
        }}
      >
        <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
          {isMobile && (
            <button type="button" className="anix-icon-btn" onClick={onOpenMobileMenu}>
              <Menu size={16} />
            </button>
          )}
          <Bot size={18} />
          <div>
            <div style={{ fontWeight: 600, fontSize: 15 }}>{t('bots.title')}</div>
            <div style={{ fontSize: 12, color: 'var(--anix-alias-label-tertiary)' }}>
              {t('bots.subtitle')}
            </div>
          </div>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          {onlineGateways.length > 1 && (
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
              <Server size={13} style={{ color: 'var(--anix-alias-label-tertiary)' }} />
              <select
                className="anix-input"
                style={{ width: 'auto', padding: '4px 8px', fontSize: 12 }}
                value={selectedNodeId ?? localGatewayId ?? ''}
                onChange={(e) => {
                  const val = e.target.value;
                  onSelectNodeId(val === localGatewayId || !val ? null : val);
                  onSelectBotId(null);
                }}
              >
                {onlineGateways.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.id === localGatewayId ? `${g.id} (local)` : g.id}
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
          <button
            type="button"
            className="anix-btn primary"
            onClick={() => setCreateOpen(true)}
            style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12.5 }}
          >
            <Plus size={14} />
            {t('bots.new_btn')}
          </button>
        </div>
      </div>

      {/* Main 2-pane body */}
      <div
        style={{
          flex: 1,
          minHeight: 0,
          display: 'grid',
          gridTemplateColumns: isMobile ? '1fr' : '270px 1fr',
          overflow: 'hidden',
        }}
      >
        {/* Left bot roster */}
        <div
          style={{
            borderRight: isMobile ? 'none' : '1px solid var(--anix-alias-border-primary)',
            borderBottom: isMobile ? '1px solid var(--anix-alias-border-primary)' : 'none',
            overflowY: 'auto',
            padding: 12,
            display: 'flex',
            flexDirection: 'column',
            gap: 8,
            maxHeight: isMobile ? '34vh' : undefined,
          }}
        >
          {loading ? (
            <div style={{ padding: 16, fontSize: 12.5, color: 'var(--anix-alias-label-tertiary)' }}>
              {t('common.loading')}
            </div>
          ) : bots.length === 0 ? (
            <div
              style={{
                padding: '24px 12px',
                textAlign: 'center',
                fontSize: 12.5,
                color: 'var(--anix-alias-label-tertiary)',
                lineHeight: 1.5,
              }}
            >
              {t('bots.empty_list')}
            </div>
          ) : (
            bots.map((item) => {
              const active = item.bot.id === selectedBotId;
              const badge = stateBadgeStyle(item.state);
              return (
                <button
                  key={item.bot.id}
                  type="button"
                  onClick={() => onSelectBotId(item.bot.id)}
                  style={{
                    textAlign: 'left',
                    padding: '10px 12px',
                    borderRadius: 10,
                    border: active
                      ? '1px solid var(--anix-alias-accent-primary)'
                      : '1px solid var(--anix-alias-border-primary)',
                    background: active ? 'var(--anix-alias-bg-secondary)' : 'transparent',
                    cursor: 'pointer',
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 6,
                    color: 'inherit',
                  }}
                >
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                    <span style={{ fontWeight: 600, fontSize: 13, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                      {item.bot.name}
                    </span>
                    <span
                      style={{
                        fontSize: 10.5,
                        fontWeight: 600,
                        padding: '1px 7px',
                        borderRadius: 999,
                        background: badge.bg,
                        color: badge.fg,
                        flexShrink: 0,
                      }}
                    >
                      {stateLabel(item.state)}
                    </span>
                  </div>
                  <div
                    style={{
                      fontSize: 11.5,
                      color: 'var(--anix-alias-label-tertiary)',
                      display: 'flex',
                      alignItems: 'center',
                      gap: 8,
                      flexWrap: 'wrap',
                    }}
                  >
                    <span style={{ fontFamily: 'var(--anix-font-family-code)' }}>{item.bot.id}</span>
                    <span>·</span>
                    <span>{t('bots.meta_triggers', { count: item.trigger_count })}</span>
                    {item.scheduled_timers > 0 && (
                      <span>· {t('bots.meta_timers', { count: item.scheduled_timers })}</span>
                    )}
                    {(item.pending_requests ?? 0) > 0 && (
                      <span style={{ color: '#f59e0b', fontWeight: 600 }}>
                        · {t('bots.meta_requests', { count: item.pending_requests ?? 0 })}
                      </span>
                    )}
                    {item.pending_inbox > 0 && (
                      <span style={{ color: 'var(--anix-alias-accent-primary)' }}>
                        · {t('bots.meta_inbox', { count: item.pending_inbox })}
                      </span>
                    )}
                  </div>
                </button>
              );
            })
          )}
        </div>

        {/* Right detail workspace */}
        <div style={{ overflowY: 'auto', padding: '16px 20px', display: 'flex', flexDirection: 'column', gap: 16 }}>
          {!detail ? (
            <div
              style={{
                padding: '48px 16px',
                textAlign: 'center',
                color: 'var(--anix-alias-label-tertiary)',
                fontSize: 13,
              }}
            >
              {t('bots.select_hint')}
            </div>
          ) : (
            <>
              {/* Bot detail header */}
              <div
                style={{
                  display: 'flex',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  gap: 12,
                  flexWrap: 'wrap',
                }}
              >
                <div style={{ display: 'flex', alignItems: 'center', gap: 10, flexWrap: 'wrap' }}>
                  <span style={{ fontSize: 17, fontWeight: 650 }}>{detail.bot.name}</span>
                  <code
                    style={{
                      fontSize: 11.5,
                      padding: '2px 7px',
                      borderRadius: 6,
                      background: 'var(--anix-alias-bg-tertiary)',
                    }}
                  >
                    {detail.bot.id}
                  </code>
                  <span
                    style={{
                      fontSize: 11,
                      fontWeight: 600,
                      padding: '2px 8px',
                      borderRadius: 999,
                      background: stateBadgeStyle(detail.state).bg,
                      color: stateBadgeStyle(detail.state).fg,
                    }}
                  >
                    {stateLabel(detail.state)}
                  </span>
                  {detail.bot.last_wake_at && (
                    <span style={{ fontSize: 11.5, color: 'var(--anix-alias-label-tertiary)' }}>
                      {t('bots.last_wake', { time: fmtRelativeTime(detail.bot.last_wake_at) })}
                    </span>
                  )}
                </div>
                <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                  {detail.bot.session_id && (
                    <button
                      type="button"
                      className="anix-btn"
                      onClick={() => onOpenSession(effectiveNodeId, detail.bot.session_id!)}
                      style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12 }}
                    >
                      <ExternalLink size={13} />
                      {t('bots.open_session')}
                    </button>
                  )}
                  <button
                    type="button"
                    className="anix-btn"
                    onClick={handleToggleEnabled}
                    style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12 }}
                  >
                    <Power size={13} />
                    {detail.bot.enabled ? t('bots.disable') : t('bots.enable')}
                  </button>
                  <button
                    type="button"
                    className="anix-icon-btn"
                    onClick={handleDeleteBot}
                    title={t('bots.delete')}
                  >
                    <Trash2 size={14} />
                  </button>
                </div>
              </div>

              {/* Quick Wake / Self-Schedule Bar */}
              <div
                style={{
                  display: 'flex',
                  gap: 8,
                  padding: 12,
                  borderRadius: 10,
                  border: '1px solid var(--anix-alias-border-primary)',
                  background: 'var(--anix-alias-bg-secondary)',
                  flexWrap: 'wrap',
                }}
              >
                <input
                  type="text"
                  className="anix-input"
                  style={{ flex: '1 1 240px', fontSize: 13 }}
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
                <select
                  className="anix-input"
                  style={{ width: 'auto', fontSize: 12.5 }}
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
                  className="anix-btn primary"
                  disabled={waking || !wakePrompt.trim()}
                  onClick={() => void handleWake()}
                  style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12.5 }}
                >
                  {wakeDelaySecs > 0 ? <Clock size={13} /> : <Play size={13} />}
                  {wakeDelaySecs > 0 ? t('bots.schedule_btn') : t('bots.wake_btn')}
                </button>
              </div>

              {/* Pinned pending async human requests banner */}
              {pendingRequests.length > 0 && (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                  {pendingRequests.map((req) => {
                    const busy = respondingReqId === req.id;
                    const isPropose = req.kind === 'propose';
                    return (
                      <div
                        key={req.id}
                        style={{
                          padding: '12px 14px',
                          borderRadius: 10,
                          border: isPropose
                            ? '1px solid rgba(245, 158, 11, 0.5)'
                            : '1px solid var(--anix-alias-accent-primary)',
                          background: isPropose
                            ? 'rgba(245, 158, 11, 0.08)'
                            : 'var(--anix-alias-bg-secondary)',
                          display: 'flex',
                          flexDirection: 'column',
                          gap: 8,
                        }}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 600, fontSize: 13 }}>
                            {isPropose ? <ShieldAlert size={14} color="#d97706" /> : <HelpCircle size={14} />}
                            <span>{req.title}</span>
                            <span
                              style={{
                                fontSize: 10.5,
                                padding: '1px 6px',
                                borderRadius: 999,
                                background: 'var(--anix-alias-bg-tertiary)',
                                fontWeight: 500,
                              }}
                            >
                              {isPropose ? t('bots.req_kind_propose') : t('bots.req_kind_ask')}
                            </span>
                          </div>
                          <code style={{ fontSize: 11, color: 'var(--anix-alias-label-tertiary)' }}>
                            {req.id}
                          </code>
                        </div>
                        {req.prompt && (
                          <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-secondary)', whiteSpace: 'pre-wrap' }}>
                            {req.prompt}
                          </div>
                        )}
                        {req.action?.cmd && (
                          <pre
                            style={{
                              margin: 0,
                              padding: '8px 10px',
                              borderRadius: 8,
                              background: 'var(--anix-alias-bg-primary)',
                              border: '1px solid var(--anix-alias-border-primary)',
                              fontFamily: 'var(--anix-font-family-code)',
                              fontSize: 12,
                              overflowX: 'auto',
                            }}
                          >
                            {req.action.cmd}
                          </pre>
                        )}
                        {req.choices && req.choices.length > 0 && (
                          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                            {req.choices.map((ch) => (
                              <button
                                key={ch}
                                type="button"
                                className="anix-btn"
                                disabled={busy}
                                style={{ fontSize: 12 }}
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
                            style={{ flex: '1 1 200px', fontSize: 12.5 }}
                            placeholder={isPropose ? t('bots.req_note_ph') : t('bots.req_answer_ph')}
                            value={reqAnswers[req.id] ?? ''}
                            onChange={(e) =>
                              setReqAnswers((prev) => ({ ...prev, [req.id]: e.target.value }))
                            }
                            onKeyDown={(e) => {
                              if (e.key === 'Enter' && !isPropose && (reqAnswers[req.id] ?? '').trim()) {
                                e.preventDefault();
                                void handleRespondRequest(req, 'answer');
                              }
                            }}
                          />
                          {isPropose ? (
                            <>
                              <button
                                type="button"
                                className="anix-btn primary"
                                disabled={busy}
                                onClick={() => void handleRespondRequest(req, 'approve')}
                                style={{ display: 'inline-flex', alignItems: 'center', gap: 4, fontSize: 12 }}
                              >
                                <Check size={13} />
                                {t('bots.req_approve')}
                              </button>
                              <button
                                type="button"
                                className="anix-btn"
                                disabled={busy}
                                onClick={() => void handleRespondRequest(req, 'reject')}
                                style={{ fontSize: 12 }}
                              >
                                {t('bots.req_reject')}
                              </button>
                            </>
                          ) : (
                            <>
                              <button
                                type="button"
                                className="anix-btn primary"
                                disabled={busy || !(reqAnswers[req.id] ?? '').trim()}
                                onClick={() => void handleRespondRequest(req, 'answer')}
                                style={{ fontSize: 12 }}
                              >
                                {t('bots.req_send_answer')}
                              </button>
                              <button
                                type="button"
                                className="anix-btn"
                                disabled={busy}
                                onClick={() => void handleRespondRequest(req, 'cancel')}
                                style={{ fontSize: 12 }}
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

              {/* Tabs */}
              <div style={{ display: 'flex', gap: 6, borderBottom: '1px solid var(--anix-alias-border-primary)', paddingBottom: 8, flexWrap: 'wrap' }}>
                {(
                  [
                    { id: 'overview', label: t('bots.tab_overview'), icon: <Sparkles size={13} /> },
                    {
                      id: 'requests',
                      label: `${t('bots.tab_requests')} (${pendingRequests.length}/${botRequests.length})`,
                      icon: <HelpCircle size={13} />,
                    },
                    {
                      id: 'triggers',
                      label: `${t('bots.tab_triggers')} (${detail.triggers.length})`,
                      icon: <Zap size={13} />,
                    },
                    {
                      id: 'timers',
                      label: `${t('bots.tab_timers')} (${detail.timers.length})`,
                      icon: <Clock size={13} />,
                    },
                    { id: 'memory', label: t('bots.tab_memory'), icon: <FileText size={13} /> },
                  ] as const
                ).map((tab) => (
                  <button
                    key={tab.id}
                    type="button"
                    className={`anix-btn${detailTab === tab.id ? ' primary' : ''}`}
                    onClick={() => setDetailTab(tab.id)}
                    style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12 }}
                  >
                    {tab.icon}
                    {tab.label}
                  </button>
                ))}
              </div>

              {/* Tab 1: Overview & A2A AgentCard */}
              {detailTab === 'overview' && (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                  <div style={{ display: 'grid', gridTemplateColumns: isMobile ? '1fr' : '1fr 1fr', gap: 12 }}>
                    <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                      <span>{t('bots.field_name')}</span>
                      <input className="anix-input" value={editName} onChange={(e) => setEditName(e.target.value)} />
                    </label>
                    <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                      <span>{t('bots.field_export')}</span>
                      <select
                        className="anix-input"
                        value={editExport}
                        onChange={(e) => setEditExport(e.target.value as 'private' | 'federated' | 'public')}
                      >
                        <option value="private">private</option>
                        <option value="federated">federated</option>
                        <option value="public">public</option>
                      </select>
                    </label>
                    <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                      <span>{t('bots.field_acp')}</span>
                      <input
                        className="anix-input"
                        placeholder="codex / claude / agy (empty = native anix)"
                        value={editAcpProfile}
                        onChange={(e) => setEditAcpProfile(e.target.value)}
                      />
                    </label>
                    <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('bots.field_policy')}</span>
                        <select
                          className="anix-input"
                          value={editPolicy}
                          onChange={(e) => setEditPolicy(e.target.value as 'auto' | 'ask' | 'plan')}
                        >
                          <option value="auto">auto</option>
                          <option value="ask">ask</option>
                          <option value="plan">plan</option>
                        </select>
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('bots.field_idle_sleep')}</span>
                        <input
                          className="anix-input"
                          type="number"
                          min={0}
                          value={editIdleSleep}
                          onChange={(e) => setEditIdleSleep(e.target.value)}
                        />
                      </label>
                    </div>
                  </div>
                  <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                    <span>{t('bots.field_desc')}</span>
                    <input className="anix-input" value={editDesc} onChange={(e) => setEditDesc(e.target.value)} />
                  </label>
                  <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                    <span>{t('bots.field_instructions')}</span>
                    <textarea
                      className="anix-input"
                      rows={5}
                      style={{ fontFamily: 'var(--anix-font-family-code)', fontSize: 12 }}
                      value={editInstr}
                      onChange={(e) => setEditInstr(e.target.value)}
                    />
                  </label>
                  <label style={{ display: 'inline-flex', alignItems: 'center', gap: 8, fontSize: 12.5 }}>
                    <input
                      type="checkbox"
                      checked={editMuted}
                      onChange={(e) => setEditMuted(e.target.checked)}
                    />
                    <span>{t('bots.field_muted_sidebar')}</span>
                  </label>
                  <div>
                    <button
                      type="button"
                      className="anix-btn primary"
                      disabled={savingSpec}
                      onClick={() => void handleSaveSpec()}
                      style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12.5 }}
                    >
                      <Save size={13} />
                      {t('bots.save_btn')}
                    </button>
                  </div>

                  {/* A2A AgentCard Export */}
                  <div
                    style={{
                      borderRadius: 10,
                      border: '1px solid var(--anix-alias-border-primary)',
                      padding: 12,
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 8,
                    }}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                      <span style={{ fontWeight: 600, fontSize: 12.5 }}>{t('bots.a2a_card_title')}</span>
                      <button
                        type="button"
                        className="anix-btn"
                        style={{ fontSize: 11.5, display: 'inline-flex', alignItems: 'center', gap: 4 }}
                        onClick={() => {
                          void copyTextToClipboard(agentCardText);
                          onToast(t('bots.toast_card_copied'), 'success');
                        }}
                      >
                        <Copy size={12} />
                        {t('common.copy')}
                      </button>
                    </div>
                    <pre
                      style={{
                        margin: 0,
                        padding: 10,
                        borderRadius: 8,
                        background: 'var(--anix-alias-bg-secondary)',
                        fontFamily: 'var(--anix-font-family-code)',
                        fontSize: 11.5,
                        maxHeight: 220,
                        overflow: 'auto',
                      }}
                    >
                      {agentCardText}
                    </pre>
                  </div>
                </div>
              )}

              {/* Tab 2: Async Requests History */}
              {detailTab === 'requests' && (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  {botRequests.length === 0 ? (
                    <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-tertiary)', padding: '14px 4px' }}>
                      {t('bots.no_requests')}
                    </div>
                  ) : (
                    botRequests.map((req) => (
                      <div
                        key={req.id}
                        style={{
                          padding: '10px 12px',
                          borderRadius: 10,
                          border: '1px solid var(--anix-alias-border-primary)',
                          display: 'flex',
                          flexDirection: 'column',
                          gap: 6,
                        }}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                            <strong style={{ fontSize: 13 }}>{req.title}</strong>
                            <code style={{ fontSize: 11, padding: '1px 6px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)' }}>
                              {req.kind} · {req.status}
                            </code>
                          </div>
                          <span style={{ fontSize: 11, color: 'var(--anix-alias-label-tertiary)' }}>
                            {fmtUnix(req.created_at_unix)}
                          </span>
                        </div>
                        {req.prompt && (
                          <div style={{ fontSize: 12, color: 'var(--anix-alias-label-secondary)', whiteSpace: 'pre-wrap' }}>
                            {req.prompt}
                          </div>
                        )}
                        {req.resolution && (
                          <div style={{ fontSize: 12, color: 'var(--anix-alias-label-secondary)', display: 'flex', flexDirection: 'column', gap: 4 }}>
                            <div>
                              <strong>{req.resolution.decision}</strong>
                              {req.resolution.answer ? `: ${req.resolution.answer}` : ''}
                              {req.resolution.exit_code != null ? ` (exit=${req.resolution.exit_code})` : ''}
                            </div>
                            {req.resolution.output && (
                              <pre
                                style={{
                                  margin: 0,
                                  padding: 8,
                                  borderRadius: 6,
                                  background: 'var(--anix-alias-bg-secondary)',
                                  fontFamily: 'var(--anix-font-family-code)',
                                  fontSize: 11.5,
                                  maxHeight: 160,
                                  overflow: 'auto',
                                }}
                              >
                                {req.resolution.output}
                              </pre>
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
                <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                    <span style={{ fontSize: 12.5, color: 'var(--anix-alias-label-secondary)' }}>
                      {t('bots.triggers_desc')}
                    </span>
                    <button
                      type="button"
                      className="anix-btn primary"
                      onClick={() => setShowAddTrig((v) => !v)}
                      style={{ display: 'inline-flex', alignItems: 'center', gap: 4, fontSize: 12 }}
                    >
                      <Plus size={13} />
                      {t('bots.add_trigger')}
                    </button>
                  </div>

                  {revealedSecret && (
                    <div
                      style={{
                        padding: 12,
                        borderRadius: 10,
                        border: '1px solid rgba(245, 158, 11, 0.45)',
                        background: 'rgba(245, 158, 11, 0.08)',
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 6,
                        fontSize: 12,
                      }}
                    >
                      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                        <strong style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                          <KeyRound size={13} />
                          {t('bots.webhook_secret_once')}
                        </strong>
                        <button type="button" className="anix-icon-btn" onClick={() => setRevealedSecret(null)}>
                          <X size={13} />
                        </button>
                      </div>
                      <code style={{ fontFamily: 'var(--anix-font-family-code)' }}>
                        POST /api/hooks/{revealedSecret.slug}
                      </code>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                        <code style={{ fontFamily: 'var(--anix-font-family-code)', wordBreak: 'break-all' }}>
                          {revealedSecret.secret}
                        </code>
                        <button
                          type="button"
                          className="anix-btn"
                          style={{ fontSize: 11.5 }}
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
                    <div
                      style={{
                        padding: 14,
                        borderRadius: 10,
                        border: '1px solid var(--anix-alias-border-primary)',
                        background: 'var(--anix-alias-bg-secondary)',
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 10,
                      }}
                    >
                      <div style={{ display: 'grid', gridTemplateColumns: isMobile ? '1fr' : '1fr 1fr', gap: 10 }}>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>{t('bots.trig_name')}</span>
                          <input
                            className="anix-input"
                            placeholder="morning-check"
                            value={trigName}
                            onChange={(e) => setTrigName(e.target.value)}
                          />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>{t('bots.trig_cron')}</span>
                          <input
                            className="anix-input"
                            placeholder="*/30 * * * *"
                            value={trigCron}
                            onChange={(e) => setTrigCron(e.target.value)}
                          />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>{t('bots.trig_webhook_slug')}</span>
                          <input
                            className="anix-input"
                            placeholder="ops-alert"
                            value={trigWebhookSlug}
                            onChange={(e) => setTrigWebhookSlug(e.target.value)}
                          />
                        </label>
                        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 6 }}>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>{t('bots.trig_store_ns')}</span>
                            <input
                              className="anix-input"
                              placeholder="board"
                              value={trigStoreNs}
                              onChange={(e) => setTrigStoreNs(e.target.value)}
                            />
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>{t('bots.trig_store_prefix')}</span>
                            <input
                              className="anix-input"
                              placeholder="alerts/"
                              value={trigStorePrefix}
                              onChange={(e) => setTrigStorePrefix(e.target.value)}
                            />
                          </label>
                        </div>
                      </div>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('bots.trig_prompt')}</span>
                        <input
                          className="anix-input"
                          placeholder={t('bots.trig_prompt_ph')}
                          value={trigPrompt}
                          onChange={(e) => setTrigPrompt(e.target.value)}
                        />
                      </label>
                      <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                        <button type="button" className="anix-btn" onClick={() => setShowAddTrig(false)}>
                          {t('common.cancel')}
                        </button>
                        <button
                          type="button"
                          className="anix-btn primary"
                          disabled={savingTrig}
                          onClick={() => void handleAddTrigger()}
                        >
                          {t('bots.save_trigger')}
                        </button>
                      </div>
                    </div>
                  )}

                  {detail.triggers.length === 0 ? (
                    <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-tertiary)', padding: '14px 4px' }}>
                      {t('bots.no_triggers')}
                    </div>
                  ) : (
                    detail.triggers.map((tr) => (
                      <div
                        key={tr.name}
                        style={{
                          padding: '10px 12px',
                          borderRadius: 10,
                          border: '1px solid var(--anix-alias-border-primary)',
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 10,
                          flexWrap: 'wrap',
                        }}
                      >
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                            <strong style={{ fontSize: 13 }}>{tr.name}</strong>
                            {tr.schedule && (
                              <code style={{ fontSize: 11, padding: '1px 6px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)' }}>
                                cron: {tr.schedule}
                              </code>
                            )}
                            {tr.fire_at_unix && (
                              <code style={{ fontSize: 11, padding: '1px 6px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)' }}>
                                once: {fmtUnix(tr.fire_at_unix)}
                              </code>
                            )}
                            {tr.webhook && (
                              <code style={{ fontSize: 11, padding: '1px 6px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)', display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                                <Webhook size={11} />
                                {tr.webhook.path}
                              </code>
                            )}
                            {tr.store && (
                              <code style={{ fontSize: 11, padding: '1px 6px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)' }}>
                                store: {tr.store.namespace}
                                {tr.store.key_prefix ? `:${tr.store.key_prefix}` : ''}
                              </code>
                            )}
                          </div>
                          {tr.target.kind === 'bot' && tr.target.prompt && (
                            <div style={{ fontSize: 12, color: 'var(--anix-alias-label-secondary)' }}>
                              {tr.target.prompt}
                            </div>
                          )}
                        </div>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                          <button
                            type="button"
                            className="anix-btn"
                            style={{ fontSize: 11.5 }}
                            onClick={async () => {
                              await toggleTrigger(tr.name, !tr.enabled, effectiveNodeId);
                              await refreshDetail(detail.bot.id);
                            }}
                          >
                            {tr.enabled ? t('bots.disable') : t('bots.enable')}
                          </button>
                          <button
                            type="button"
                            className="anix-icon-btn"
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

              {/* Tab 3: Scheduled Timers */}
              {detailTab === 'timers' && (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  {detail.timers.length === 0 ? (
                    <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-tertiary)', padding: '14px 4px' }}>
                      {t('bots.no_timers')}
                    </div>
                  ) : (
                    detail.timers.map((tm) => (
                      <div
                        key={tm.id}
                        style={{
                          padding: '10px 12px',
                          borderRadius: 10,
                          border: '1px solid var(--anix-alias-border-primary)',
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 10,
                        }}
                      >
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 3 }}>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 12 }}>
                            <Clock size={12} />
                            <strong>{fmtUnix(tm.fire_at_unix)}</strong>
                            <code style={{ fontSize: 11, color: 'var(--anix-alias-label-tertiary)' }}>
                              {tm.id}
                            </code>
                          </div>
                          <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-secondary)' }}>
                            {tm.prompt}
                          </div>
                        </div>
                        <button
                          type="button"
                          className="anix-icon-btn"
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

              {/* Tab 4: Persistent MEMORY.md */}
              {detailTab === 'memory' && (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  <div style={{ fontSize: 12, color: 'var(--anix-alias-label-tertiary)' }}>
                    {t('bots.memory_hint')}
                  </div>
                  <textarea
                    className="anix-input"
                    rows={14}
                    style={{ fontFamily: 'var(--anix-font-family-code)', fontSize: 12.5, lineHeight: 1.5 }}
                    value={memoryDraft}
                    onChange={(e) => setMemoryDraft(e.target.value)}
                  />
                  <div>
                    <button
                      type="button"
                      className="anix-btn primary"
                      disabled={savingMemory}
                      onClick={() => void handleSaveMemory()}
                      style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12.5 }}
                    >
                      <Save size={13} />
                      {t('bots.save_memory')}
                    </button>
                  </div>
                </div>
              )}
            </>
          )}
        </div>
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
          <div className="anix-modal" style={{ maxWidth: 500, width: '92vw' }}>
            <div className="anix-modal-header" style={{ justifyContent: 'space-between' }}>
              <span style={{ fontWeight: 600, fontSize: 14.5 }}>{t('bots.create_title')}</span>
              <button type="button" className="anix-icon-btn" onClick={() => setCreateOpen(false)}>
                <X size={15} />
              </button>
            </div>
            <div className="anix-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
              <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                <span>{t('bots.field_id')}</span>
                <input
                  className="anix-input"
                  placeholder="ops-watchdog"
                  value={newId}
                  onChange={(e) => setNewId(e.target.value)}
                />
              </label>
              <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                <span>{t('bots.field_name')}</span>
                <input
                  className="anix-input"
                  placeholder="Ops Watchdog"
                  value={newName}
                  onChange={(e) => setNewName(e.target.value)}
                />
              </label>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('bots.field_acp')}</span>
                  <input
                    className="anix-input"
                    placeholder="codex / claude / agy"
                    value={newAcp}
                    onChange={(e) => setNewAcp(e.target.value)}
                  />
                </label>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('bots.field_export')}</span>
                  <select
                    className="anix-input"
                    value={newExport}
                    onChange={(e) => setNewExport(e.target.value as 'private' | 'federated' | 'public')}
                  >
                    <option value="private">private</option>
                    <option value="federated">federated</option>
                    <option value="public">public</option>
                  </select>
                </label>
              </div>
              <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                <span>{t('bots.field_desc')}</span>
                <input className="anix-input" value={newDesc} onChange={(e) => setNewDesc(e.target.value)} />
              </label>
              <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                <span>{t('bots.field_instructions')}</span>
                <textarea
                  className="anix-input"
                  rows={4}
                  value={newInstr}
                  onChange={(e) => setNewInstr(e.target.value)}
                />
              </label>
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button type="button" className="anix-btn" onClick={() => setCreateOpen(false)}>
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
