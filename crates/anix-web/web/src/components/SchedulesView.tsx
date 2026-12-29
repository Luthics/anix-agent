import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  ArrowLeft,
  Bot,
  CalendarClock,
  Clock,
  Copy,
  Database,
  KeyRound,
  Pencil,
  Play,
  Plus,
  Power,
  RefreshCw,
  Server,
  Trash2,
  Webhook,
  Workflow,
  X,
} from 'lucide-react';
import {
  cancelBotTimer,
  deleteTrigger,
  fetchBots,
  fetchTriggers,
  fetchWorkflows,
  runTriggerNow,
  toggleTrigger,
  upsertTrigger,
} from '../api';
import { copyTextToClipboard } from '../lib/clipboard';
import { useI18n } from '../lib/i18n';
import type {
  BotListItemDto,
  BotScheduledTimerItemDto,
  DiscoveredWorkflowDto,
  GlobalMeshNode,
  UnifiedTriggerDto,
} from '../types';

interface SchedulesViewProps {
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  gateways: GlobalMeshNode[];
  localGatewayId: string | null;
  selectedNodeId: string | null;
  onSelectNodeId: (nodeId: string | null) => void;
  onOpenBot: (botId: string) => void;
  onOpenWorkflows: () => void;
  onToast: (text: string, tone?: 'info' | 'error' | 'success') => void;
}

type ScheduleFilter = 'all' | 'time' | 'webhook' | 'events' | 'timers';

const CRON_PRESETS: Array<{ label: string; expr: string }> = [
  { label: '15m', expr: '*/15 * * * *' },
  { label: '1h', expr: '0 * * * *' },
  { label: '09:00 UTC', expr: '0 9 * * *' },
  { label: 'Mon–Fri 09:00', expr: '0 9 * * 1-5' },
  { label: '02:00 UTC', expr: '0 2 * * *' },
];

function fmtUnix(unixSecs?: number | null): string {
  if (!unixSecs) return '';
  try {
    return new Date(unixSecs * 1000).toLocaleString();
  } catch {
    return String(unixSecs);
  }
}

function fmtCountdown(unixSecs: number | null | undefined, dueLabel: string): string {
  if (!unixSecs) return '';
  const diff = unixSecs - Math.floor(Date.now() / 1000);
  if (diff <= 0) return dueLabel;
  if (diff < 60) return `${diff}s`;
  if (diff < 3600) return `${Math.ceil(diff / 60)}m`;
  if (diff < 86400) {
    const h = Math.floor(diff / 3600);
    const m = Math.round((diff % 3600) / 60);
    return m > 0 ? `${h}h ${m}m` : `${h}h`;
  }
  const d = Math.floor(diff / 86400);
  const h = Math.round((diff % 86400) / 3600);
  return h > 0 ? `${d}d ${h}h` : `${d}d`;
}

export function SchedulesView({
  isMobile,
  onOpenMobileMenu,
  gateways,
  localGatewayId,
  selectedNodeId,
  onSelectNodeId,
  onOpenBot,
  onOpenWorkflows,
  onToast,
}: SchedulesViewProps) {
  const { t } = useI18n();
  const [triggers, setTriggers] = useState<UnifiedTriggerDto[]>([]);
  const [botTimers, setBotTimers] = useState<BotScheduledTimerItemDto[]>([]);
  const [configPath, setConfigPath] = useState('');
  const [bots, setBots] = useState<BotListItemDto[]>([]);
  const [workflows, setWorkflows] = useState<DiscoveredWorkflowDto[]>([]);
  const [loading, setLoading] = useState(true);
  const [filter, setFilter] = useState<ScheduleFilter>('all');
  const [runningName, setRunningName] = useState<string | null>(null);
  const [revealedSecret, setRevealedSecret] = useState<{ slug: string; secret: string } | null>(null);

  // Create / Edit modal state
  const [modalOpen, setModalOpen] = useState(false);
  const [isEdit, setIsEdit] = useState(false);
  const [name, setName] = useState('');
  const [targetKind, setTargetKind] = useState<'bot' | 'bot_say' | 'workflow'>('bot');
  const [botId, setBotId] = useState('');
  const [wfPath, setWfPath] = useState('');
  const [prompt, setPrompt] = useState('');
  const [cron, setCron] = useState('');
  const [onceDelaySecs, setOnceDelaySecs] = useState('');
  const [webhookSlug, setWebhookSlug] = useState('');
  const [rotateSecret, setRotateSecret] = useState(false);
  const [storeNs, setStoreNs] = useState('');
  const [storePrefix, setStorePrefix] = useState('');
  const [storeDebounceSecs, setStoreDebounceSecs] = useState('');
  const [hiveAllow, setHiveAllow] = useState('');
  const [enabled, setEnabled] = useState(true);
  const [saving, setSaving] = useState(false);

  const effectiveNodeId = selectedNodeId === localGatewayId ? null : selectedNodeId;

  const refresh = useCallback(async () => {
    try {
      const [trigRes, botsRes, wfRes] = await Promise.all([
        fetchTriggers({}, effectiveNodeId),
        fetchBots(effectiveNodeId).catch(() => ({ bots: [] })),
        fetchWorkflows(effectiveNodeId).catch(() => ({ workflows: [], triggers: [], config_path: '' })),
      ]);
      setTriggers(trigRes.triggers ?? []);
      setBotTimers(trigRes.bot_timers ?? []);
      setConfigPath(trigRes.config_path ?? '');
      setBots(botsRes.bots ?? []);
      setWorkflows(wfRes.workflows ?? []);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setLoading(false);
    }
  }, [effectiveNodeId, onToast]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const openCreateModal = () => {
    setIsEdit(false);
    setName('');
    const defaultKind = bots.length > 0 ? 'bot' : workflows.length > 0 ? 'workflow' : 'bot';
    setTargetKind(defaultKind);
    setBotId(bots[0]?.bot.id ?? '');
    setWfPath(workflows[0]?.path ?? '');
    setPrompt('');
    setCron('0 9 * * *');
    setOnceDelaySecs('');
    setWebhookSlug('');
    setRotateSecret(false);
    setStoreNs('');
    setStorePrefix('');
    setStoreDebounceSecs('');
    setHiveAllow('');
    setEnabled(true);
    setModalOpen(true);
  };

  const openEditModal = (tr: UnifiedTriggerDto) => {
    setIsEdit(true);
    setName(tr.name);
    setTargetKind(tr.target_kind);
    if (tr.target.kind === 'bot') {
      setBotId(tr.target.bot_id);
      setPrompt(tr.target.prompt ?? '');
      setWfPath('');
    } else if (tr.target.kind === 'bot_say') {
      setBotId(tr.target.bot_id);
      setPrompt(tr.target.text ?? '');
      setWfPath('');
    } else {
      setWfPath(tr.target.path ?? tr.path ?? '');
      setBotId('');
      setPrompt('');
    }
    setCron(tr.schedule ?? '');
    setOnceDelaySecs('');
    setWebhookSlug(tr.webhook?.slug ?? '');
    setRotateSecret(false);
    setStoreNs(tr.store?.namespace ?? '');
    setStorePrefix(tr.store?.key_prefix ?? '');
    setStoreDebounceSecs(
      tr.store?.debounce_secs && tr.store.debounce_secs > 0 ? String(tr.store.debounce_secs) : '',
    );
    setHiveAllow(tr.hive?.allow?.join(', ') ?? '');
    setEnabled(tr.enabled);
    setModalOpen(true);
  };

  const handleSave = async () => {
    const cleanName = name.trim();
    if (!cleanName) {
      onToast(t('schedules.err_name_required'), 'error');
      return;
    }
    if ((targetKind === 'bot' || targetKind === 'bot_say') && !botId.trim()) {
      onToast(t('schedules.err_bot_required'), 'error');
      return;
    }
    if (targetKind === 'workflow' && !wfPath.trim()) {
      onToast(t('schedules.err_wf_required'), 'error');
      return;
    }
    setSaving(true);
    try {
      const delayVal = Number.parseInt(onceDelaySecs, 10);
      const debounceVal = Number.parseInt(storeDebounceSecs, 10);
      const res = await upsertTrigger(
        cleanName,
        {
          target_kind: targetKind,
          bot_id: targetKind === 'bot' || targetKind === 'bot_say' ? botId.trim() : undefined,
          prompt: targetKind === 'bot' ? prompt.trim() : undefined,
          text: targetKind === 'bot_say' ? prompt.trim() : undefined,
          path: targetKind === 'workflow' ? wfPath.trim() : undefined,
          enabled,
          schedule: cron.trim() || null,
          delay_secs: Number.isFinite(delayVal) && delayVal > 0 ? delayVal : null,
          webhook_slug: webhookSlug.trim() || null,
          rotate_webhook_secret: rotateSecret,
          clear_webhook: isEdit && !webhookSlug.trim(),
          store_namespace: storeNs.trim() || null,
          store_key_prefix: storePrefix.trim() || null,
          store_debounce_secs:
            Number.isFinite(debounceVal) && debounceVal > 0 ? debounceVal : 0,
          hive_allow: hiveAllow
            .split(',')
            .map((s) => s.trim())
            .filter(Boolean),
        },
        effectiveNodeId,
      );
      if (res.webhook_secret && res.trigger.webhook?.slug) {
        setRevealedSecret({ slug: res.trigger.webhook.slug, secret: res.webhook_secret });
      }
      setModalOpen(false);
      onToast(t('schedules.toast_saved', { name: cleanName }), 'success');
      await refresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSaving(false);
    }
  };

  const handleRunNow = async (trigName: string) => {
    setRunningName(trigName);
    try {
      await runTriggerNow(trigName, effectiveNodeId);
      onToast(t('schedules.toast_triggered', { name: trigName }), 'success');
      await refresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setRunningName(null);
    }
  };

  const counts = useMemo(() => {
    let time = 0;
    let webhook = 0;
    let events = 0;
    for (const tr of triggers) {
      if (tr.schedule || tr.fire_at_unix) time++;
      if (tr.webhook) webhook++;
      if (tr.store || tr.hive) events++;
    }
    return {
      all: triggers.length + botTimers.length,
      time,
      webhook,
      events,
      timers: botTimers.length,
    };
  }, [triggers, botTimers]);

  const filteredTriggers = useMemo(() => {
    if (filter === 'timers') return [];
    const list = triggers.filter((tr) => {
      if (filter === 'time') return Boolean(tr.schedule || tr.fire_at_unix);
      if (filter === 'webhook') return Boolean(tr.webhook);
      if (filter === 'events') return Boolean(tr.store || tr.hive);
      return true;
    });
    return [...list].sort((a, b) => {
      if (a.enabled !== b.enabled) return a.enabled ? -1 : 1;
      const na = a.next_fire_unix ?? Number.MAX_SAFE_INTEGER;
      const nb = b.next_fire_unix ?? Number.MAX_SAFE_INTEGER;
      return na - nb || a.name.localeCompare(b.name);
    });
  }, [triggers, filter]);

  const showTimers = filter === 'all' || filter === 'timers';
  const onlineGateways = useMemo(
    () => gateways.filter((g) => g.online || g.id === localGatewayId),
    [gateways, localGatewayId],
  );

  return (
    <div className="anix-bots-page">
      {/* Top header */}
      <header className="anix-bots-header">
        <div className="anix-bots-header-left">
          {isMobile && (
            <button
              type="button"
              className="anix-icon-btn anix-mobile-back-icon"
              onClick={onOpenMobileMenu}
              aria-label={t('mobile.back')}
            >
              <ArrowLeft size={18} />
            </button>
          )}
          <span className="anix-bots-header-ico">
            <CalendarClock size={16} strokeWidth={1.85} />
          </span>
          <div style={{ minWidth: 0 }}>
            <div className="anix-bots-header-title">
              <span>{t('schedules.title')}</span>
              {counts.all > 0 && <span className="anix-bots-tab-count">{counts.all}</span>}
            </div>
            <div className="anix-bots-header-sub">{t('schedules.subtitle')}</div>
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
            onClick={() => void refresh()}
            title={t('common.refresh')}
          >
            <RefreshCw size={14} />
          </button>
          <button type="button" className="anix-btn primary" onClick={openCreateModal}>
            <Plus size={14} />
            <span>{t('schedules.new_btn')}</span>
          </button>
        </div>
      </header>

      {/* Centered content column (ChatGPT Schedules aesthetic) */}
      <div className="anix-bots-canvas">
        <div className="anix-bots-inner" style={{ maxWidth: 880 }}>
          {/* Filter bar */}
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}>
            <div className="anix-disp-seg" role="tablist">
              {(
                [
                  { id: 'all', label: `${t('common.all')} (${counts.all})` },
                  { id: 'time', label: `${t('schedules.filter_time')} (${counts.time})` },
                  { id: 'webhook', label: `${t('schedules.filter_webhook')} (${counts.webhook})` },
                  { id: 'events', label: `${t('schedules.filter_events')} (${counts.events})` },
                  { id: 'timers', label: `${t('schedules.filter_timers')} (${counts.timers})` },
                ] as const
              ).map((f) => (
                <button
                  key={f.id}
                  type="button"
                  className={`anix-disp-seg-btn${filter === f.id ? ' active' : ''}`}
                  onClick={() => setFilter(f.id)}
                >
                  {f.label}
                </button>
              ))}
            </div>
            {configPath && (
              <code style={{ fontSize: 11, color: 'var(--anix-alias-label-tertiary)' }}>
                {configPath}
              </code>
            )}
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

          {loading ? (
            <div style={{ padding: 24, fontSize: 13, color: 'var(--anix-alias-label-tertiary)' }}>
              {t('common.loading')}
            </div>
          ) : (
            <>
              {/* Centralized Triggers List */}
              {filter !== 'timers' && (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
                  {filteredTriggers.length === 0 && (!showTimers || botTimers.length === 0) ? (
                    <div
                      style={{
                        padding: '36px 16px',
                        textAlign: 'center',
                        borderRadius: 12,
                        border: '1px dashed var(--anix-alias-border-primary)',
                        color: 'var(--anix-alias-label-tertiary)',
                        fontSize: 13,
                      }}
                    >
                      {t('schedules.empty')}
                    </div>
                  ) : (
                    filteredTriggers.map((tr) => {
                      const isBotLike = tr.target.kind === 'bot' || tr.target.kind === 'bot_say';
                      const isBotSay = tr.target.kind === 'bot_say';
                      const botSayPreview =
                        tr.target.kind === 'bot_say'
                          ? tr.target.file
                            ? `file: ${tr.target.file}`
                            : tr.target.text
                          : '';
                      return (
                        <div
                          key={tr.name}
                          style={{
                            padding: '13px 15px',
                            borderRadius: 12,
                            border: '1px solid var(--anix-alias-border-primary)',
                            background: tr.enabled ? 'var(--anix-alias-bg-secondary)' : 'transparent',
                            opacity: tr.enabled ? 1 : 0.68,
                            display: 'flex',
                            alignItems: 'flex-start',
                            justifyContent: 'space-between',
                            gap: 12,
                            flexWrap: 'wrap',
                          }}
                        >
                          <div style={{ display: 'flex', flexDirection: 'column', gap: 6, flex: '1 1 320px' }}>
                            <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                              <strong style={{ fontSize: 14 }}>{tr.name}</strong>
                              <button
                                type="button"
                                className="anix-btn"
                                style={{
                                  fontSize: 11,
                                  padding: '1px 7px',
                                  display: 'inline-flex',
                                  alignItems: 'center',
                                  gap: 4,
                                }}
                                onClick={() => {
                                  if (tr.target.kind === 'bot' || tr.target.kind === 'bot_say') {
                                    onOpenBot(tr.target.bot_id);
                                  } else {
                                    onOpenWorkflows();
                                  }
                                }}
                              >
                                {isBotLike ? <Bot size={11} /> : <Workflow size={11} />}
                                {tr.target.kind === 'bot' || tr.target.kind === 'bot_say'
                                  ? `bot:${tr.target.bot_id}`
                                  : `wf:${(tr.target.path || '').split('/').pop() || tr.name}`}
                              </button>
                              {isBotLike && (
                                <span
                                  data-testid={`trigger-mode-badge-${tr.name}`}
                                  style={{
                                    fontSize: 10.5,
                                    padding: '1px 7px',
                                    borderRadius: 999,
                                    fontWeight: 600,
                                    background: isBotSay
                                      ? 'color-mix(in srgb, var(--anix-alias-state-business-primary) 14%, transparent)'
                                      : 'var(--anix-alias-bg-tertiary)',
                                    color: isBotSay
                                      ? 'var(--anix-alias-state-business-primary)'
                                      : 'var(--anix-alias-label-secondary)',
                                  }}
                                >
                                  {isBotSay
                                    ? tr.target.kind === 'bot_say' && tr.target.file
                                      ? t('schedules.badge_direct_say_file')
                                      : t('schedules.badge_direct_say')
                                    : t('schedules.badge_wake')}
                                </span>
                              )}
                              {tr.next_fire_unix && tr.enabled && (
                                <span
                                  style={{
                                    fontSize: 11,
                                    padding: '1px 7px',
                                    borderRadius: 999,
                                    background: 'rgba(16, 185, 129, 0.14)',
                                    color: '#10b981',
                                    fontWeight: 600,
                                  }}
                                  title={fmtUnix(tr.next_fire_unix)}
                                >
                                  {t('schedules.next_in', { time: fmtCountdown(tr.next_fire_unix, t('schedules.due_now')) })}
                                </span>
                              )}
                            </div>

                            {/* Source badges */}
                            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                              {tr.schedule && (
                                <code style={{ fontSize: 11, padding: '2px 7px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)', display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                                  <Clock size={11} />
                                  cron: {tr.schedule}
                                </code>
                              )}
                              {tr.fire_at_unix && (
                                <code style={{ fontSize: 11, padding: '2px 7px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)' }}>
                                  once: {fmtUnix(tr.fire_at_unix)}
                                  {tr.fired_at_unix ? ` (${t('schedules.fired_tag')})` : ''}
                                </code>
                              )}
                              {tr.webhook && (
                                <code style={{ fontSize: 11, padding: '2px 7px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)', display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                                  <Webhook size={11} />
                                  POST {tr.webhook.path}
                                </code>
                              )}
                              {tr.store && (
                                <code style={{ fontSize: 11, padding: '2px 7px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)', display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                                  <Database size={11} />
                                  store: {tr.store.namespace}
                                  {tr.store.key_prefix ? `:${tr.store.key_prefix}` : ''}
                                  {tr.store.debounce_secs ? ` · ${tr.store.debounce_secs}s` : ''}
                                </code>
                              )}
                              {tr.hive && (
                                <code style={{ fontSize: 11, padding: '2px 7px', borderRadius: 6, background: 'var(--anix-alias-bg-tertiary)' }}>
                                  hive: {tr.hive.allow.join(', ')}
                                </code>
                              )}
                            </div>

                            {tr.target.kind === 'bot' && tr.target.prompt && (
                              <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-secondary)' }}>
                                {tr.target.prompt}
                              </div>
                            )}
                            {tr.target.kind === 'bot_say' && botSayPreview && (
                              <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-secondary)' }}>
                                {botSayPreview}
                              </div>
                            )}
                          </div>

                          <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                            <button
                              type="button"
                              className="anix-btn"
                              disabled={runningName === tr.name}
                              onClick={() => void handleRunNow(tr.name)}
                              title={t('schedules.run_now')}
                              style={{ display: 'inline-flex', alignItems: 'center', gap: 4, fontSize: 12 }}
                            >
                              <Play size={12} />
                              {t('schedules.run_now')}
                            </button>
                            <button
                              type="button"
                              className="anix-btn"
                              onClick={async () => {
                                await toggleTrigger(tr.name, !tr.enabled, effectiveNodeId);
                                await refresh();
                              }}
                              style={{ display: 'inline-flex', alignItems: 'center', gap: 4, fontSize: 12 }}
                            >
                              <Power size={12} />
                              {tr.enabled ? t('bots.disable') : t('bots.enable')}
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              onClick={() => openEditModal(tr)}
                              title={t('common.edit')}
                            >
                              <Pencil size={13} />
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              onClick={async () => {
                                await deleteTrigger(tr.name, effectiveNodeId);
                                await refresh();
                              }}
                              title={t('common.delete')}
                            >
                              <Trash2 size={13} />
                            </button>
                          </div>
                        </div>
                      );
                    })
                  )}
                </div>
              )}

              {/* Upcoming Bot Self-Scheduled Timers */}
              {showTimers && botTimers.length > 0 && (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                  <div style={{ fontSize: 12, fontWeight: 600, color: 'var(--anix-alias-label-secondary)', marginTop: 4 }}>
                    {t('schedules.bot_timers_heading', { count: botTimers.length })}
                  </div>
                  {botTimers.map((tm) => {
                    const actionKind = tm.action?.kind ?? 'wake';
                    const isDirect = actionKind === 'say' || actionKind === 'say_file';
                    const bodyPreview =
                      tm.action?.kind === 'say'
                        ? tm.action.text
                        : tm.action?.kind === 'say_file'
                          ? `file: ${tm.action.path}`
                          : tm.prompt;
                    return (
                      <div
                        key={`${tm.bot_id}:${tm.id}`}
                        style={{
                          padding: '10px 14px',
                          borderRadius: 10,
                          border: '1px solid var(--anix-alias-border-primary)',
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 10,
                          flexWrap: 'wrap',
                        }}
                      >
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 3 }}>
                          <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap', fontSize: 12.5 }}>
                            <Clock size={12} />
                            <strong>{fmtUnix(tm.fire_at_unix)}</strong>
                            <span style={{ fontSize: 11, color: 'var(--anix-alias-accent-primary)' }}>
                              ({fmtCountdown(tm.fire_at_unix, t('schedules.due_now'))})
                            </span>
                            <button
                              type="button"
                              className="anix-btn"
                              style={{ fontSize: 11, padding: '1px 6px', display: 'inline-flex', alignItems: 'center', gap: 4 }}
                              onClick={() => onOpenBot(tm.bot_id)}
                            >
                              <Bot size={11} />
                              {tm.bot_name || tm.bot_id}
                            </button>
                            <span
                              data-testid={`timer-mode-badge-${tm.id}`}
                              style={{
                                fontSize: 10.5,
                                padding: '1px 7px',
                                borderRadius: 999,
                                fontWeight: 600,
                                background: isDirect
                                  ? 'color-mix(in srgb, var(--anix-alias-state-business-primary) 14%, transparent)'
                                  : 'var(--anix-alias-bg-tertiary)',
                                color: isDirect
                                  ? 'var(--anix-alias-state-business-primary)'
                                  : 'var(--anix-alias-label-secondary)',
                              }}
                            >
                              {actionKind === 'say_file'
                                ? t('schedules.badge_direct_say_file')
                                : actionKind === 'say'
                                  ? t('schedules.badge_direct_say')
                                  : t('schedules.badge_wake')}
                            </span>
                          </div>
                          <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-secondary)' }}>
                            {bodyPreview}
                          </div>
                        </div>
                        <button
                          type="button"
                          className="anix-icon-btn"
                          title={t('bots.cancel_timer')}
                          onClick={async () => {
                            await cancelBotTimer(tm.bot_id, tm.id, effectiveNodeId);
                            await refresh();
                          }}
                        >
                          <Trash2 size={13} />
                        </button>
                      </div>
                    );
                  })}
                </div>
              )}
            </>
          )}
        </div>
      </div>

      {/* Create / Edit Schedule Modal */}
      {modalOpen && (
        <div
          className="anix-modal-backdrop"
          role="dialog"
          aria-modal="true"
          onClick={(e) => {
            if (e.target === e.currentTarget) setModalOpen(false);
          }}
        >
          <div className="anix-modal" style={{ maxWidth: 560, width: '94vw' }}>
            <div className="anix-modal-header" style={{ justifyContent: 'space-between' }}>
              <span style={{ fontWeight: 600, fontSize: 14.5 }}>
                {isEdit ? t('schedules.edit_title') : t('schedules.create_title')}
              </span>
              <button type="button" className="anix-icon-btn" onClick={() => setModalOpen(false)}>
                <X size={15} />
              </button>
            </div>
            <div className="anix-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 11 }}>
              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('bots.trig_name')}</span>
                  <input
                    className="anix-input"
                    disabled={isEdit}
                    placeholder="daily-briefing"
                    value={name}
                    onChange={(e) => setName(e.target.value)}
                  />
                </label>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('schedules.field_target_kind')}</span>
                  <select
                    className="anix-input"
                    value={targetKind}
                    onChange={(e) =>
                      setTargetKind(e.target.value as 'bot' | 'bot_say' | 'workflow')
                    }
                  >
                    <option value="bot">{t('schedules.target_bot')}</option>
                    <option value="bot_say">{t('schedules.target_bot_say')}</option>
                    <option value="workflow">{t('schedules.target_workflow')}</option>
                  </select>
                </label>
              </div>

              {targetKind === 'bot' || targetKind === 'bot_say' ? (
                <>
                  <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                    <span>{t('schedules.field_bot')}</span>
                    {bots.length > 0 ? (
                      <select
                        className="anix-input"
                        value={botId}
                        onChange={(e) => setBotId(e.target.value)}
                      >
                        <option value="">--</option>
                        {bots.map((b) => (
                          <option key={b.bot.id} value={b.bot.id}>
                            {b.bot.name} ({b.bot.id})
                          </option>
                        ))}
                      </select>
                    ) : (
                      <input
                        className="anix-input"
                        placeholder="ops-watchdog"
                        value={botId}
                        onChange={(e) => setBotId(e.target.value)}
                      />
                    )}
                  </label>
                  <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                    <span>
                      {targetKind === 'bot_say'
                        ? t('schedules.field_say_text')
                        : t('bots.trig_prompt')}
                    </span>
                    <textarea
                      className="anix-input"
                      rows={3}
                      placeholder={t('bots.trig_prompt_ph')}
                      value={prompt}
                      onChange={(e) => setPrompt(e.target.value)}
                    />
                  </label>
                </>
              ) : (
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('schedules.field_workflow')}</span>
                  <input
                    className="anix-input"
                    placeholder="/path/to/workflow.sh"
                    list="anix-schedule-wf-list"
                    value={wfPath}
                    onChange={(e) => setWfPath(e.target.value)}
                  />
                  <datalist id="anix-schedule-wf-list">
                    {workflows.map((w) => (
                      <option key={w.path} value={w.path}>
                        {w.name}
                      </option>
                    ))}
                  </datalist>
                </label>
              )}

              <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('bots.trig_cron')}</span>
                  <input
                    className="anix-input"
                    placeholder="0 9 * * *"
                    value={cron}
                    onChange={(e) => setCron(e.target.value)}
                  />
                </label>
                <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                  {CRON_PRESETS.map((p) => (
                    <button
                      key={p.expr}
                      type="button"
                      className="anix-btn"
                      style={{ fontSize: 11, padding: '2px 7px' }}
                      onClick={() => setCron(p.expr)}
                    >
                      {p.label}
                    </button>
                  ))}
                  {cron && (
                    <button
                      type="button"
                      className="anix-btn"
                      style={{ fontSize: 11, padding: '2px 7px' }}
                      onClick={() => setCron('')}
                    >
                      {t('common.clear')}
                    </button>
                  )}
                </div>
              </div>

              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('schedules.field_once_delay')}</span>
                  <input
                    className="anix-input"
                    type="number"
                    min={0}
                    placeholder="0"
                    value={onceDelaySecs}
                    onChange={(e) => setOnceDelaySecs(e.target.value)}
                  />
                </label>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('bots.trig_webhook_slug')}</span>
                  <input
                    className="anix-input"
                    placeholder="daily-hook"
                    value={webhookSlug}
                    onChange={(e) => setWebhookSlug(e.target.value)}
                  />
                </label>
              </div>

              <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr 110px', gap: 10 }}>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('bots.trig_store_ns')}</span>
                  <input
                    className="anix-input"
                    placeholder="board"
                    value={storeNs}
                    onChange={(e) => setStoreNs(e.target.value)}
                  />
                </label>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('bots.trig_store_prefix')}</span>
                  <input
                    className="anix-input"
                    placeholder="alerts/"
                    value={storePrefix}
                    onChange={(e) => setStorePrefix(e.target.value)}
                  />
                </label>
                <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                  <span>{t('bots.trig_store_debounce')}</span>
                  <input
                    className="anix-input"
                    type="number"
                    min={0}
                    max={3600}
                    placeholder="0"
                    value={storeDebounceSecs}
                    onChange={(e) => setStoreDebounceSecs(e.target.value)}
                  />
                </label>
              </div>

              <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                <span>{t('schedules.field_hive_allow')}</span>
                <input
                  className="anix-input"
                  placeholder="node:esp32-door, role:admin"
                  value={hiveAllow}
                  onChange={(e) => setHiveAllow(e.target.value)}
                />
              </label>

              <div style={{ display: 'flex', gap: 14, flexWrap: 'wrap', fontSize: 12 }}>
                <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                  <input type="checkbox" checked={enabled} onChange={(e) => setEnabled(e.target.checked)} />
                  <span>{t('bots.enable')}</span>
                </label>
                {isEdit && webhookSlug.trim() && (
                  <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                    <input
                      type="checkbox"
                      checked={rotateSecret}
                      onChange={(e) => setRotateSecret(e.target.checked)}
                    />
                    <span>{t('schedules.rotate_secret')}</span>
                  </label>
                )}
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button type="button" className="anix-btn" onClick={() => setModalOpen(false)}>
                  {t('common.cancel')}
                </button>
                <button
                  type="button"
                  className="anix-btn primary"
                  disabled={saving}
                  onClick={() => void handleSave()}
                >
                  {t('common.save')}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
