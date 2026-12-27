import { useCallback, useMemo, useState } from 'react';
import {
  ArrowUpRight,
  Bot,
  ChevronDown,
  ChevronRight,
  Download,
  Monitor,
  Pause,
  Play,
  Puzzle,
  Smartphone,
  Trash2,
} from 'lucide-react';
import { clearNodeAttentionHistory } from '../api';
import { BACKEND_DISPLAY_LABELS } from '../lib/acpProfiles';
import {
  computeHourlyRhythm,
  computeHourlyScaleMaxSecs,
  fmtDurationSecs,
  fmtLocalClockRange,
  formatHourlyAxisTick,
  summarizeAttentionSpans,
  type HourlyRhythmMode,
  type LocalTimelineBlock,
} from '../lib/attentionMath';
import {
  parseAttentionLogicalId,
  resolvePluginAttentionNavigation,
} from '../lib/attentionTargets';
import { fmtRelativeTime } from '../lib/format';
import { useI18n } from '../lib/i18n';
import type {
  AttentionKind,
  AttentionReportDto,
  AttentionSpanDto,
  InstalledPluginDto,
} from '../types';

export interface AttentionPanelProps {
  reports: Array<{ nodeId: string; isLocal: boolean; report: AttentionReportDto }>;
  selectedNodeId: string | null;
  loading: boolean;
  trackAttention: boolean;
  onToggleTrackAttention: (enabled: boolean) => void;
  onOpenSession: (hostNodeId: string | null, sessionId: string) => void;
  onOpenBot?: (botId: string, hostNodeId?: string | null) => void;
  onOpenPlugin?: (pluginId: string, menuId?: string | null, subpath?: string | null) => void;
  installedPlugins?: InstalledPluginDto[];
  onRefresh: () => void;
  onToast?: (msg: string, tone?: 'info' | 'success' | 'error') => void;
}

type ColorMode = 'kind' | 'device';

const KIND_COLORS: Record<AttentionKind, string> = {
  reading: '#4f7df3',
  composing: '#10b981',
  reviewing: '#e89038',
  browsing: '#8b6cf6',
};

const KIND_LABELS: Record<AttentionKind, string> = {
  reading: 'Reading',
  composing: 'Composing',
  reviewing: 'Reviewing',
  browsing: 'Browsing',
};

const DEVICE_COLORS = {
  desktop: '#4f7df3',
  mobile: '#10b981',
} as const;

function colorForBlock(span: AttentionSpanDto, mode: ColorMode): string {
  if (mode === 'device') {
    return span.device === 'mobile' ? DEVICE_COLORS.mobile : DEVICE_COLORS.desktop;
  }
  return KIND_COLORS[span.kind] || KIND_COLORS.reading;
}

export function AttentionPanel({
  reports,
  selectedNodeId,
  loading,
  trackAttention,
  onToggleTrackAttention,
  onOpenSession,
  onOpenBot,
  onOpenPlugin,
  installedPlugins = [],
  onRefresh,
  onToast,
}: AttentionPanelProps) {
  const { t } = useI18n();
  const labelForSpan = useCallback(
    (span: AttentionSpanDto): string => {
      if (span.session_title?.trim()) return span.session_title.trim();
      if (span.session_id?.trim()) {
        const parsed = parseAttentionLogicalId(span.session_id);
        if (parsed.kind === 'bot') return `Bot · ${parsed.botId}`;
        if (parsed.kind === 'plugin') {
          const plug = installedPlugins.find((p) => p.id === parsed.pluginId);
          const plugName = plug?.attention?.label || plug?.name || parsed.pluginId;
          return parsed.itemId ? `${plugName} · ${parsed.itemId}` : plugName;
        }
        return span.session_id.trim();
      }
      switch (span.view) {
        case 'bots':
          return t('attention.view_bots');
        case 'schedules':
          return t('attention.view_schedules');
        case 'plugin':
          return t('attention.view_plugin');
        case 'tasks':
          return t('attention.view_tasks');
        case 'hive':
          return t('attention.view_hive');
        case 'workflows':
          return t('nav.workflows');
        case 'usage':
          return t('attention.view_usage');
        case 'iot':
          return t('attention.view_iot');
        default:
          return t('attention.view_workbench');
      }
    },
    [installedPlugins, t],
  );
  const kindLabel = useCallback(
    (k: AttentionKind): string => {
      switch (k) {
        case 'reading':
          return t('attention.kind_reading');
        case 'composing':
          return t('attention.kind_composing');
        case 'reviewing':
          return t('attention.kind_reviewing');
        case 'browsing':
          return t('attention.kind_browsing');
      }
    },
    [t],
  );
  const [colorMode, setColorMode] = useState<ColorMode>('kind');
  const [rhythmMode, setRhythmMode] = useState<HourlyRhythmMode>('avg');
  const [hoveredBlock, setHoveredBlock] = useState<LocalTimelineBlock | null>(null);
  const [expandedDay, setExpandedDay] = useState<string | null>(null);
  const [showAllDays, setShowAllDays] = useState(false);
  const [hoveredHour, setHoveredHour] = useState<number | null>(null);
  const [confirmClear, setConfirmClear] = useState(false);
  const [clearing, setClearing] = useState(false);

  const summary = useMemo(() => {
    const combined: AttentionSpanDto[] = [];
    for (const item of reports) {
      for (const s of item.report.spans || []) {
        // Normalize local spans from remote nodes so clicking opens the right node.
        const effectiveNodeId =
          s.node_id && s.node_id.trim()
            ? s.node_id.trim()
            : item.isLocal
              ? null
              : item.nodeId;
        combined.push({ ...s, node_id: effectiveNodeId });
      }
    }
    return summarizeAttentionSpans(combined);
  }, [reports]);

  const anyTruncated = useMemo(
    () => reports.some((r) => Boolean(r.report.truncated)),
    [reports],
  );

  const localGatewayIds = useMemo(
    () => new Set(reports.filter((r) => r.isLocal).map((r) => r.nodeId)),
    [reports],
  );

  const resolveOpenTarget = useCallback(
    (nodeId: string | null | undefined): string | null => {
      if (!nodeId || !nodeId.trim()) return null;
      return localGatewayIds.has(nodeId) ? null : nodeId;
    },
    [localGatewayIds],
  );

  const handleOpenAttentionTarget = useCallback(
    (nodeId: string | null | undefined, sessionId: string) => {
      const parsed = parseAttentionLogicalId(sessionId);
      if (parsed.kind === 'bot') {
        if (onOpenBot) {
          onOpenBot(parsed.botId, resolveOpenTarget(nodeId));
          return;
        }
      } else if (parsed.kind === 'plugin') {
        if (onOpenPlugin) {
          const nav = resolvePluginAttentionNavigation(
            parsed.pluginId,
            parsed.itemId,
            installedPlugins,
          );
          onOpenPlugin(nav.pluginId, nav.menuId, nav.subpath);
          return;
        }
      }
      onOpenSession(resolveOpenTarget(nodeId), sessionId);
    },
    [installedPlugins, onOpenBot, onOpenPlugin, onOpenSession, resolveOpenTarget],
  );

  const readingPct =
    summary.totalSecs > 0 ? (summary.byKind.reading / summary.totalSecs) * 100 : 0;
  const mobilePct =
    summary.totalSecs > 0 ? (summary.mobileSecs / summary.totalSecs) * 100 : 0;
  const desktopPct =
    summary.totalSecs > 0 ? (summary.desktopSecs / summary.totalSecs) * 100 : 0;
  const avgDailySecs =
    summary.activeDays > 0 ? Math.round(summary.totalSecs / summary.activeDays) : 0;
  const switchesPerHour =
    summary.totalSecs >= 300 ? (summary.contextSwitches / (summary.totalSecs / 3600)).toFixed(1) : null;

  const visibleDays = showAllDays ? summary.dailyRows : summary.dailyRows.slice(0, 7);
  const hourlySlots = useMemo(
    () => computeHourlyRhythm(summary, rhythmMode),
    [summary, rhythmMode],
  );
  const hourScaleMaxSecs = useMemo(
    () =>
      computeHourlyScaleMaxSecs(
        hourlySlots.reduce((m, slot) => Math.max(m, slot.totalSecs), 0),
      ),
    [hourlySlots],
  );

  const activityItems = useMemo(() => {
    const kinds: AttentionKind[] = ['reading', 'composing', 'reviewing', 'browsing'];
    return kinds.map((k) => {
      const value = summary.byKind[k] || 0;
      return {
        key: k,
        label: kindLabel(k),
        value,
        pct: summary.totalSecs > 0 ? (value / summary.totalSecs) * 100 : 0,
        color: KIND_COLORS[k],
      };
    });
  }, [kindLabel, summary.byKind, summary.totalSecs]);

  const handleExport = useCallback(() => {
    const payload = {
      exported_at: new Date().toISOString(),
      scope: selectedNodeId ?? 'all_hive',
      summary: {
        total_secs: summary.totalSecs,
        desktop_secs: summary.desktopSecs,
        mobile_secs: summary.mobileSecs,
        by_kind: summary.byKind,
        context_switches: summary.contextSwitches,
        avg_focus_secs: summary.avgFocusSecs,
        longest_focus_secs: summary.longestFocusSecs,
        active_sessions: summary.activeSessions,
      },
      spans: summary.spans,
    };
    const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `anix-attention-${new Date().toISOString().slice(0, 10)}.json`;
    a.click();
    URL.revokeObjectURL(url);
    onToast?.(`Exported ${summary.spans.length} attention spans`, 'success');
  }, [selectedNodeId, summary, onToast]);

  const handleClear = useCallback(async () => {
    if (!confirmClear) {
      setConfirmClear(true);
      window.setTimeout(() => setConfirmClear(false), 4_000);
      return;
    }
    setClearing(true);
    setConfirmClear(false);
    try {
      const targetNode =
        selectedNodeId && !localGatewayIds.has(selectedNodeId) ? selectedNodeId : null;
      await clearNodeAttentionHistory(targetNode);
      onToast?.(t('attention.cleared_toast'), 'success');
      onRefresh();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      onToast?.(t('attention.clear_failed_toast', { error: msg }), 'error');
    } finally {
      setClearing(false);
    }
  }, [confirmClear, selectedNodeId, localGatewayIds, onRefresh, onToast, t]);

  const hoveredHourSlot =
    hoveredHour !== null && hoveredHour >= 0 && hoveredHour < 24
      ? hourlySlots[hoveredHour]
      : null;
  const rhythmSubtitle =
    rhythmMode === 'last24h'
      ? t('attention.rhythm_sub_24h')
      : rhythmMode === 'total'
        ? t('attention.rhythm_sub_total', { days: Math.max(1, summary.activeDays) })
        : summary.activeDays > 1
          ? t('attention.rhythm_sub_avg', { days: summary.activeDays })
          : t('attention.rhythm_sub');
  const hoveredHourSummary = hoveredHourSlot
    ? `${String(hoveredHourSlot.hour).padStart(2, '0')}:00–${String((hoveredHourSlot.hour + 1) % 24).padStart(2, '0')}:00 · ${
        rhythmMode === 'avg' && summary.activeDays > 1
          ? t('attention.rhythm_hover_avg', {
              avg: fmtDurationSecs(hoveredHourSlot.totalSecs),
              total: fmtDurationSecs(hoveredHourSlot.sumTotalSecs),
            })
          : fmtDurationSecs(hoveredHourSlot.totalSecs)
      } (${fmtDurationSecs(hoveredHourSlot.desktopSecs)} ${t('attention.device_desktop')} · ${fmtDurationSecs(hoveredHourSlot.mobileSecs)} ${t('attention.device_mobile')})`
    : null;

  return (
    <div className="anix-attn-stack">
      {/* Compact control bar: Tracking status + Color mode + Export + Clear */}
      <div className="anix-attn-toolbar">
        <div className="anix-attn-toolbar-left">
          <button
            type="button"
            className={`anix-attn-status-pill${trackAttention ? ' is-on' : ''}`}
            onClick={() => onToggleTrackAttention(!trackAttention)}
            title={
              trackAttention
                ? t('attention.tracking_on_tip')
                : t('attention.tracking_paused_tip')
            }
          >
            {trackAttention ? <Pause size={11} /> : <Play size={11} />}
            <span>{trackAttention ? t('attention.tracking_on') : t('attention.tracking_paused')}</span>
          </button>
          <span className="anix-attn-toolbar-hint">
            {t('attention.toolbar_hint')}
            {anyTruncated ? t('attention.toolbar_truncated') : ''}
          </span>
        </div>

        <div className="anix-attn-toolbar-right">
          <div className="anix-usage-seg is-subtle" role="group" aria-label="Timeline color mode">
            <button
              type="button"
              className={`anix-usage-seg-btn${colorMode === 'kind' ? ' active' : ''}`}
              onClick={() => setColorMode('kind')}
            >
              {t('attention.mode_activity')}
            </button>
            <button
              type="button"
              className={`anix-usage-seg-btn${colorMode === 'device' ? ' active' : ''}`}
              onClick={() => setColorMode('device')}
            >
              {t('attention.mode_device')}
            </button>
          </div>

          <button
            type="button"
            className="anix-attn-action-btn"
            onClick={handleExport}
            disabled={summary.spans.length === 0}
            title={t('attention.export_tip')}
          >
            <Download size={12} />
            <span>{t('common.export')}</span>
          </button>

          <button
            type="button"
            className={`anix-attn-action-btn${confirmClear ? ' is-danger' : ''}`}
            onClick={() => void handleClear()}
            disabled={clearing || summary.spans.length === 0}
            title={t('attention.clear_tip')}
          >
            <Trash2 size={12} />
            <span>{confirmClear ? t('common.confirm_clear') : t('common.clear')}</span>
          </button>
        </div>
      </div>

      {/* ROW 1: Metric Strip + Daily Attention Timeline (00:00 -> 24:00) */}
      <section className="anix-usage-surface anix-usage-hero">
        <div className="anix-usage-metric-strip">
          <div className="anix-usage-metric-cell">
            <span className="anix-usage-metric-lbl">{t('attention.kpi_time')}</span>
            <span className="anix-usage-metric-val">{fmtDurationSecs(summary.totalSecs)}</span>
            <span className="anix-usage-metric-sub">
              {summary.activeDays > 0
                ? t('attention.kpi_per_active_day', { duration: fmtDurationSecs(avgDailySecs) })
                : t('attention.kpi_no_spans')}
            </span>
          </div>

          <div className="anix-usage-metric-cell">
            <span className="anix-usage-metric-lbl">{t('attention.kpi_reading')}</span>
            <span className="anix-usage-metric-val">{readingPct.toFixed(0)}%</span>
            <span className="anix-usage-metric-sub">
              {t('attention.kpi_read_type', {
                read: fmtDurationSecs(summary.byKind.reading),
                type: fmtDurationSecs(summary.byKind.composing),
              })}
            </span>
          </div>

          <div className="anix-usage-metric-cell">
            <span className="anix-usage-metric-lbl">{t('attention.kpi_switches')}</span>
            <span className="anix-usage-metric-val">
              {summary.contextSwitches.toLocaleString()}
            </span>
            <span className="anix-usage-metric-sub">
              {switchesPerHour !== null
                ? t('attention.kpi_switches_rate', {
                    rate: switchesPerHour,
                    sessions: summary.activeSessions,
                  })
                : t('attention.kpi_active_sessions', { sessions: summary.activeSessions })}
            </span>
          </div>

          <div className="anix-usage-metric-cell">
            <span className="anix-usage-metric-lbl">{t('attention.kpi_focus_depth')}</span>
            <span className="anix-usage-metric-val">
              {summary.longestFocusSecs > 0 ? fmtDurationSecs(summary.longestFocusSecs) : '—'}
            </span>
            <span className="anix-usage-metric-sub">
              {summary.avgFocusSecs > 0
                ? t('attention.kpi_focus_avg', {
                    avg: fmtDurationSecs(summary.avgFocusSecs),
                    pct: mobilePct.toFixed(0),
                  })
                : t('attention.kpi_desk_mob', {
                    desk: fmtDurationSecs(summary.desktopSecs),
                    mob: fmtDurationSecs(summary.mobileSecs),
                  })}
            </span>
          </div>
        </div>

        {/* Daily 00:00 -> 24:00 Attention Time-Block Gantt */}
        <div className="anix-usage-chart-panel">
          <div className="anix-usage-panel-head">
            <div className="anix-usage-panel-title-wrap">
              <span className="anix-usage-panel-title">{t('attention.daily_timeline')}</span>
              {hoveredBlock ? (
                <span className="anix-usage-panel-hover-inline">
                  {hoveredBlock.date} ·{' '}
                  {fmtLocalClockRange(hoveredBlock.startSec, hoveredBlock.endSec)} (
                  {fmtDurationSecs(hoveredBlock.durationSecs)}) ·{' '}
                  {kindLabel(hoveredBlock.span.kind)} ·{' '}
                  {hoveredBlock.span.device === 'mobile'
                    ? t('attention.device_mobile')
                    : t('attention.device_desktop')}{' '}
                  · {labelForSpan(hoveredBlock.span)}
                </span>
              ) : (
                <span className="anix-usage-meta-mono">{t('attention.daily_hint')}</span>
              )}
            </div>
            {summary.dailyRows.length > 7 && (
              <button
                type="button"
                className="anix-attn-link-btn"
                onClick={() => setShowAllDays((v) => !v)}
              >
                {showAllDays
                  ? t('attention.show_7_days')
                  : t('attention.show_all_days', { count: summary.dailyRows.length })}
              </button>
            )}
          </div>

          {summary.dailyRows.length === 0 ? (
            <div className="anix-attn-empty-box">
              {loading ? (
                <span>{t('attention.loading')}</span>
              ) : (
                <>
                  <strong>{t('attention.empty_title')}</strong>
                  <span>{t('attention.empty_desc')}</span>
                </>
              )}
            </div>
          ) : (
            <div className="anix-attn-gantt">
              <div className="anix-attn-gantt-axis">
                <span className="anix-attn-gantt-date-spacer" />
                <div className="anix-attn-gantt-ticks">
                  <span>00:00</span>
                  <span>06:00</span>
                  <span>12:00</span>
                  <span>18:00</span>
                  <span>24:00</span>
                </div>
                <span className="anix-attn-gantt-dur-spacer" />
              </div>

              {visibleDays.map((day) => {
                const isOpen = expandedDay === day.date;
                return (
                  <div key={day.date} className="anix-attn-day-group">
                    <div
                      className={`anix-attn-day-row${isOpen ? ' is-open' : ''}`}
                      onClick={() => setExpandedDay(isOpen ? null : day.date)}
                      role="button"
                      tabIndex={0}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' || e.key === ' ') {
                          e.preventDefault();
                          setExpandedDay(isOpen ? null : day.date);
                        }
                      }}
                    >
                      <span className="anix-attn-day-date">
                        {isOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                        <span>{day.date.slice(5)}</span>
                      </span>

                      <div className="anix-attn-track" onMouseLeave={() => setHoveredBlock(null)}>
                        {[25, 50, 75].map((pct) => (
                          <span
                            key={pct}
                            className="anix-attn-track-grid"
                            style={{ left: `${pct}%` }}
                          />
                        ))}
                        {day.blocks.map((blk, i) => {
                          const leftPct = (blk.startMin / 1440) * 100;
                          const rawWidthPct = ((blk.endMin - blk.startMin) / 1440) * 100;
                          const color = colorForBlock(blk.span, colorMode);
                          const openable = Boolean(blk.span.session_id);
                          return (
                            <span
                              key={`${blk.startSec}-${blk.endSec}-${i}`}
                              className={`anix-attn-block${openable ? ' is-openable' : ''}`}
                              style={{
                                left: `${leftPct}%`,
                                width: `max(3px, ${rawWidthPct}%)`,
                                background: color,
                              }}
                              onMouseEnter={() => setHoveredBlock(blk)}
                              onClick={(e) => {
                                e.stopPropagation();
                                setHoveredBlock(blk);
                                if (blk.span.session_id) {
                                  handleOpenAttentionTarget(blk.span.node_id, blk.span.session_id);
                                }
                              }}
                              title={`${fmtLocalClockRange(blk.startSec, blk.endSec)} (${fmtDurationSecs(blk.durationSecs)}) · ${KIND_LABELS[blk.span.kind]} · ${blk.span.device} · ${labelForSpan(blk.span)}`}
                            />
                          );
                        })}
                      </div>

                      <span className="anix-attn-day-dur">
                        <strong>{fmtDurationSecs(day.totalSecs)}</strong>
                        {day.switches > 0 && (
                          <span className="anix-attn-day-sw">{day.switches}sw</span>
                        )}
                      </span>
                    </div>

                    {isOpen && (
                      <div className="anix-attn-day-detail">
                        {[...day.blocks].reverse().map((blk, i) => {
                          const openable = Boolean(blk.span.session_id);
                          const parsedEntity = blk.span.session_id
                            ? parseAttentionLogicalId(blk.span.session_id)
                            : null;
                          return (
                            <div
                              key={`${blk.startSec}-${blk.endSec}-d-${i}`}
                              className={`anix-attn-detail-row${openable ? ' is-openable' : ''}`}
                              onClick={() => {
                                if (blk.span.session_id) {
                                  handleOpenAttentionTarget(blk.span.node_id, blk.span.session_id);
                                }
                              }}
                            >
                              <span className="anix-attn-detail-clock">
                                {fmtLocalClockRange(blk.startSec, blk.endSec)}
                              </span>
                              <span
                                className="anix-usage-dot"
                                style={{ background: colorForBlock(blk.span, colorMode) }}
                              />
                              {parsedEntity?.kind === 'bot' && (
                                <span className="anix-attn-entity-chip bot">
                                  <Bot size={10} />
                                  <span>{t('attention.badge_bot')}</span>
                                </span>
                              )}
                              {parsedEntity?.kind === 'plugin' && (
                                <span className="anix-attn-entity-chip plugin">
                                  <Puzzle size={10} />
                                  <span>{t('attention.badge_plugin')}</span>
                                </span>
                              )}
                              <span className="anix-attn-detail-title">
                                {labelForSpan(blk.span)}
                              </span>
                              <span className="anix-attn-detail-tags">
                                <span className="anix-usage-tag">
                                  {kindLabel(blk.span.kind)}
                                </span>
                                <span className="anix-attn-dev-chip">
                                  {blk.span.device === 'mobile' ? (
                                    <Smartphone size={10} />
                                  ) : (
                                    <Monitor size={10} />
                                  )}
                                  <span>{blk.span.device === 'mobile' ? 'Mob' : 'Desk'}</span>
                                </span>
                                <strong>{fmtDurationSecs(blk.durationSecs)}</strong>
                                {openable && <ArrowUpRight size={12} />}
                              </span>
                            </div>
                          );
                        })}
                      </div>
                    )}
                  </div>
                );
              })}

              <div className="anix-usage-legend">
                {colorMode === 'kind'
                  ? activityItems.map((it) => (
                      <span key={it.key} className="anix-usage-legend-item">
                        <span className="anix-usage-dot" style={{ background: it.color }} />
                        <span className="anix-usage-legend-name">{it.label}</span>
                        <span className="anix-usage-legend-pct">{it.pct.toFixed(0)}%</span>
                      </span>
                    ))
                  : [
                      {
                        key: 'desktop',
                        label: 'Desktop',
                        pct: desktopPct,
                        color: DEVICE_COLORS.desktop,
                      },
                      {
                        key: 'mobile',
                        label: 'Mobile / PWA',
                        pct: mobilePct,
                        color: DEVICE_COLORS.mobile,
                      },
                    ].map((it) => (
                      <span key={it.key} className="anix-usage-legend-item">
                        <span className="anix-usage-dot" style={{ background: it.color }} />
                        <span className="anix-usage-legend-name">{it.label}</span>
                        <span className="anix-usage-legend-pct">{it.pct.toFixed(0)}%</span>
                      </span>
                    ))}
              </div>
            </div>
          )}
        </div>
      </section>

      {/* ROW 2: 24h Circadian Rhythm + Activity & Device Breakdown */}
      <div className="anix-usage-bento-top">
        <section className="anix-usage-surface anix-usage-chart-panel anix-attn-rhythm-card">
          <div className="anix-usage-panel-head anix-attn-rhythm-head">
            <div className="anix-usage-panel-title-wrap anix-attn-rhythm-title-wrap">
              <span className="anix-usage-panel-title">{t('attention.rhythm_title')}</span>
              {hoveredHourSlot && hoveredHourSlot.totalSecs > 0 && hoveredHourSummary ? (
                <span
                  className="anix-usage-panel-hover-inline anix-attn-rhythm-sub"
                  title={hoveredHourSummary}
                >
                  {hoveredHourSummary}
                </span>
              ) : (
                <span className="anix-usage-meta-mono anix-attn-rhythm-sub" title={rhythmSubtitle}>
                  {rhythmSubtitle}
                </span>
              )}
            </div>
            <div
              className="anix-usage-seg is-subtle anix-attn-rhythm-seg"
              role="group"
              aria-label={t('attention.rhythm_title')}
            >
              {(['avg', 'total', 'last24h'] as const).map((mode) => (
                <button
                  key={mode}
                  type="button"
                  className={`anix-usage-seg-btn${rhythmMode === mode ? ' active' : ''}`}
                  onClick={() => setRhythmMode(mode)}
                >
                  {mode === 'avg'
                    ? t('attention.rhythm_mode_avg')
                    : mode === 'total'
                      ? t('attention.rhythm_mode_total')
                      : t('attention.rhythm_mode_24h')}
                </button>
              ))}
            </div>
          </div>

          <div
            className="anix-attn-hourly-chart"
            onMouseLeave={() => setHoveredHour(null)}
            role="img"
            aria-label={`24-hour local attention distribution (scale 0 to ${formatHourlyAxisTick(hourScaleMaxSecs)})`}
          >
            <div className="anix-attn-hourly-yaxis" aria-hidden="true">
              <span>{formatHourlyAxisTick(hourScaleMaxSecs)}</span>
              <span>{formatHourlyAxisTick(hourScaleMaxSecs / 2)}</span>
              <span>0</span>
            </div>

            <div className="anix-attn-hourly-plot-wrap">
              <div className="anix-attn-hourly-gridlines" aria-hidden="true">
                <span />
                <span />
                <span />
              </div>

              <div className="anix-attn-hourly-plot">
                {hourlySlots.map((slot) => {
                  const totalPct =
                    hourScaleMaxSecs > 0 && slot.totalSecs > 0
                      ? Math.min(100, Math.max(2, (slot.totalSecs / hourScaleMaxSecs) * 100))
                      : 0;
                  const segs =
                    colorMode === 'device'
                      ? [
                          { key: 'desktop', val: slot.desktopSecs, color: DEVICE_COLORS.desktop },
                          { key: 'mobile', val: slot.mobileSecs, color: DEVICE_COLORS.mobile },
                        ]
                      : (['reading', 'composing', 'reviewing', 'browsing'] as const).map((k) => ({
                          key: k,
                          val: slot.byKind[k],
                          color: KIND_COLORS[k],
                        }));
                  const isMajorTick = slot.hour % 6 === 0;
                  const isMinorTick = !isMajorTick && slot.hour % 3 === 0;
                  return (
                    <div
                      key={slot.hour}
                      className={`anix-attn-hour-col${hoveredHour === slot.hour ? ' is-hovered' : ''}`}
                      onMouseEnter={() => setHoveredHour(slot.hour)}
                    >
                      <div className="anix-attn-hour-bar-wrap">
                        {totalPct > 0 && (
                          <div className="anix-attn-hour-stack" style={{ height: `${totalPct}%` }}>
                            {segs
                              .filter((s) => s.val > 0)
                              .reverse()
                              .map((s) => (
                                <div
                                  key={s.key}
                                  className="anix-usage-bar-seg"
                                  style={{
                                    height: `${(s.val / Math.max(1, slot.totalSecs)) * 100}%`,
                                    background: s.color,
                                  }}
                                />
                              ))}
                          </div>
                        )}
                      </div>
                      <span
                        className={`anix-attn-hour-lbl${isMinorTick ? ' is-minor-tick' : ''}`}
                      >
                        {isMajorTick || isMinorTick ? String(slot.hour).padStart(2, '0') : ''}
                      </span>
                    </div>
                  );
                })}
              </div>
            </div>
          </div>
        </section>

        <div className="anix-usage-side-rail">
          <section className="anix-usage-surface anix-usage-comp-card">
            <div className="anix-usage-panel-head">
              <span className="anix-usage-panel-title">{t('attention.activity_mix')}</span>
              <span className="anix-usage-meta-mono">{fmtDurationSecs(summary.totalSecs)}</span>
            </div>

            <div className="anix-usage-comp-bar">
              {summary.totalSecs > 0 ? (
                activityItems
                  .filter((it) => it.value > 0)
                  .map((it) => (
                    <div
                      key={it.key}
                      className="anix-usage-comp-seg"
                      style={{ width: `${Math.max(2, it.pct)}%`, background: it.color }}
                      title={`${it.label}: ${fmtDurationSecs(it.value)} (${it.pct.toFixed(1)}%)`}
                    />
                  ))
              ) : (
                <div className="anix-usage-comp-empty-bar" />
              )}
            </div>

            <div className="anix-usage-comp-grid-2x2">
              {activityItems.map((it) => (
                <div key={it.key} className="anix-usage-comp-stat">
                  <span className="anix-usage-comp-stat-lbl">
                    <span className="anix-usage-dot" style={{ background: it.color }} />
                    <span>{it.label}</span>
                  </span>
                  <span className="anix-usage-comp-stat-val">
                    <strong>{fmtDurationSecs(it.value)}</strong>
                    <span>{it.pct.toFixed(0)}%</span>
                  </span>
                </div>
              ))}
            </div>
          </section>

          <section className="anix-usage-surface anix-usage-comp-card">
            <div className="anix-usage-panel-head">
              <span className="anix-usage-panel-title">{t('attention.device_mix')}</span>
              <span className="anix-usage-meta-mono">
                {t('attention.spans_count', { count: summary.spans.length })}
              </span>
            </div>

            <div className="anix-usage-comp-bar">
              {summary.totalSecs > 0 ? (
                <>
                  {summary.desktopSecs > 0 && (
                    <div
                      className="anix-usage-comp-seg"
                      style={{
                        width: `${Math.max(2, desktopPct)}%`,
                        background: DEVICE_COLORS.desktop,
                      }}
                      title={`Desktop: ${fmtDurationSecs(summary.desktopSecs)} (${desktopPct.toFixed(1)}%)`}
                    />
                  )}
                  {summary.mobileSecs > 0 && (
                    <div
                      className="anix-usage-comp-seg"
                      style={{
                        width: `${Math.max(2, mobilePct)}%`,
                        background: DEVICE_COLORS.mobile,
                      }}
                      title={`Mobile / PWA: ${fmtDurationSecs(summary.mobileSecs)} (${mobilePct.toFixed(1)}%)`}
                    />
                  )}
                </>
              ) : (
                <div className="anix-usage-comp-empty-bar" />
              )}
            </div>

            <div className="anix-usage-comp-grid-2x2">
              <div className="anix-usage-comp-stat">
                <span className="anix-usage-comp-stat-lbl">
                  <Monitor size={12} style={{ color: DEVICE_COLORS.desktop }} />
                  <span>{t('attention.device_desktop')}</span>
                </span>
                <span className="anix-usage-comp-stat-val">
                  <strong>{fmtDurationSecs(summary.desktopSecs)}</strong>
                  <span>{desktopPct.toFixed(0)}%</span>
                </span>
              </div>
              <div className="anix-usage-comp-stat">
                <span className="anix-usage-comp-stat-lbl">
                  <Smartphone size={12} style={{ color: DEVICE_COLORS.mobile }} />
                  <span>{t('attention.device_mobile')}</span>
                </span>
                <span className="anix-usage-comp-stat-val">
                  <strong>{fmtDurationSecs(summary.mobileSecs)}</strong>
                  <span>{mobilePct.toFixed(0)}%</span>
                </span>
              </div>
            </div>
          </section>
        </div>
      </div>

      {/* ROW 3: Top Attention-Consuming Sessions */}
      <section className="anix-usage-surface anix-usage-table-card">
        <div className="anix-usage-panel-head">
          <span className="anix-usage-panel-title">{t('attention.top_sessions')}</span>
          <span className="anix-usage-meta-mono">
            {t('attention.top_sessions_meta', { count: summary.activeSessions })}
          </span>
        </div>

        <div className="anix-usage-sessions">
          {summary.topSessions.slice(0, 12).map((s) => {
            const readShare = s.total_secs > 0 ? Math.round((s.reading_secs / s.total_secs) * 100) : 0;
            const mobShare = s.total_secs > 0 ? Math.round((s.mobile_secs / s.total_secs) * 100) : 0;
            const targetNode = resolveOpenTarget(s.node_id);
            const parsedTarget = parseAttentionLogicalId(s.session_id);
            const backendLabel =
              parsedTarget.kind === 'plugin'
                ? t('attention.badge_plugin')
                : parsedTarget.kind === 'bot'
                  ? s.backend && s.backend !== 'bot'
                    ? `${t('attention.badge_bot')} · ${BACKEND_DISPLAY_LABELS[s.backend] || s.backend}`
                    : t('attention.badge_bot')
                  : s.backend
                    ? BACKEND_DISPLAY_LABELS[s.backend] || s.backend
                    : 'Anix';
            return (
              <div
                key={`${s.node_id ?? 'local'}:${s.session_id}`}
                className="anix-usage-session-item is-openable"
                onClick={() => handleOpenAttentionTarget(s.node_id, s.session_id)}
                title={`Open ${s.title}`}
              >
                {parsedTarget.kind === 'bot' ? (
                  <span className="anix-attn-rank-ico bot">
                    <Bot size={13} />
                  </span>
                ) : parsedTarget.kind === 'plugin' ? (
                  <span className="anix-attn-rank-ico plugin">
                    <Puzzle size={13} />
                  </span>
                ) : (
                  <span
                    className="anix-usage-dot"
                    style={{
                      background:
                        mobShare >= 50 ? DEVICE_COLORS.mobile : KIND_COLORS.reading,
                    }}
                  />
                )}
                <div className="anix-usage-session-body">
                  <span className="anix-usage-session-title">
                    {s.title}
                    {parsedTarget.kind === 'bot' && (
                      <span className="anix-attn-entity-chip bot">{t('attention.badge_bot')}</span>
                    )}
                    {parsedTarget.kind === 'plugin' && (
                      <span className="anix-attn-entity-chip plugin">
                        {t('attention.badge_plugin')}
                      </span>
                    )}
                  </span>
                  <span className="anix-usage-session-meta">
                    <span>{backendLabel}</span>
                    {!selectedNodeId && targetNode && parsedTarget.kind !== 'plugin' && (
                      <>
                        <span>·</span>
                        <span>{targetNode}</span>
                      </>
                    )}
                    <span>·</span>
                    <span>{t('attention.read_pct', { pct: readShare })}</span>
                    {mobShare > 0 && (
                      <>
                        <span>·</span>
                        <span>{t('attention.mobile_pct', { pct: mobShare })}</span>
                      </>
                    )}
                    <span>·</span>
                    <span>
                      {s.visits === 1
                        ? t('attention.visit_one')
                        : t('attention.visit_many', { count: s.visits })}
                    </span>
                    {s.last_seen > 0 && (
                      <>
                        <span>·</span>
                        <span>{fmtRelativeTime(new Date(s.last_seen * 1000).toISOString())}</span>
                      </>
                    )}
                  </span>
                </div>
                <div className="anix-usage-session-right">
                  <strong>{fmtDurationSecs(s.total_secs)}</strong>
                  <span>{t('attention.read_dur', { duration: fmtDurationSecs(s.reading_secs) })}</span>
                  <ArrowUpRight size={13} className="anix-usage-row-arrow" />
                </div>
              </div>
            );
          })}
          {summary.topSessions.length === 0 && (
            <div className="anix-usage-empty">{t('attention.top_sessions_empty')}</div>
          )}
        </div>
      </section>
    </div>
  );
}
