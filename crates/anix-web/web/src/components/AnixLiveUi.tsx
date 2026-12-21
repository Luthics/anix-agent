import React, { useCallback, useMemo, useState } from 'react';
import {
  AlertCircle,
  AlertTriangle,
  ArrowDown,
  ArrowUp,
  ArrowUpDown,
  Check,
  CheckCircle2,
  Code2,
  Copy,
  CornerDownLeft,
  Info,
  RotateCcw,
  Search,
  Sparkles,
} from 'lucide-react';
import {
  evalExpr,
  evaluateDocumentVars,
  extractBoundVarName,
  extractChildExprs,
  parseLiveUi,
  pickArg,
  splitCallArgs,
  type LiveUiDocument,
  type LiveUiEnv,
  type LiveUiExpr,
} from '../lib/liveUi';
import { useI18n } from '../lib/i18n';
import { LiveScene } from './LiveScene';
import { LiveSvg } from './LiveSvg';

export interface AnixLiveUiProps {
  source: string;
  streaming?: boolean;
  closed?: boolean;
  onPrefillReply?: (text: string) => void;
}

type Tone = 'default' | 'neutral' | 'accent' | 'info' | 'success' | 'warn' | 'danger';

const CHART_COLORS = [
  'var(--dsw-alias-state-business-primary)',
  'var(--dsw-alias-state-success-primary)',
  'var(--dsw-static-violet-400)',
  'var(--dsw-alias-state-warn-primary)',
  'var(--dsw-alias-state-error-primary)',
  '#06b6d4',
];

function normalizeTone(raw: unknown, fallback: Tone = 'default'): Tone {
  const s = String(raw ?? '').trim().toLowerCase();
  switch (s) {
    case 'accent':
    case 'primary':
    case 'brand':
    case 'blue':
      return 'accent';
    case 'info':
      return 'info';
    case 'success':
    case 'green':
    case 'ok':
    case 'positive':
      return 'success';
    case 'warn':
    case 'warning':
    case 'amber':
    case 'yellow':
      return 'warn';
    case 'danger':
    case 'error':
    case 'red':
    case 'negative':
      return 'danger';
    case 'neutral':
    case 'muted':
      return 'neutral';
    default:
      return fallback;
  }
}

function asNumber(v: unknown, fallback: number): number {
  if (typeof v === 'number' && Number.isFinite(v)) return v;
  if (typeof v === 'string') {
    const n = Number(v.replace(/,/g, '').trim());
    if (Number.isFinite(n)) return n;
  }
  return fallback;
}

function asString(v: unknown, fallback = ''): string {
  if (v === null || v === undefined) return fallback;
  return String(v);
}

function asBool(v: unknown, fallback = false): boolean {
  if (typeof v === 'boolean') return v;
  if (typeof v === 'number') return v !== 0;
  if (typeof v === 'string') {
    const s = v.trim().toLowerCase();
    if (s === 'true' || s === 'yes' || s === '1') return true;
    if (s === 'false' || s === 'no' || s === '0') return false;
  }
  return fallback;
}

function formatCompactNum(n: number): string {
  if (!Number.isFinite(n)) return '0';
  const abs = Math.abs(n);
  if (abs >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(1).replace(/\.0$/, '')}B`;
  if (abs >= 1_000_000) return `${(n / 1_000_000).toFixed(1).replace(/\.0$/, '')}M`;
  if (abs >= 10_000) return `${(n / 1_000).toFixed(1).replace(/\.0$/, '')}k`;
  const hasFrac = Math.abs(n - Math.trunc(n)) > 1e-6;
  return n.toLocaleString('en-US', {
    minimumFractionDigits: 0,
    maximumFractionDigits: hasFrac ? 2 : 0,
  });
}

function formatValueWithUnit(val: number, unit: string, prefix = ''): string {
  const numStr = val.toLocaleString('en-US', { maximumFractionDigits: 4 });
  if (prefix) return `${prefix}${numStr}${unit}`;
  if (unit === '$' || unit === '¥' || unit === '€' || unit === '£') {
    return `${unit}${numStr}`;
  }
  return unit ? `${numStr} ${unit}` : numStr;
}

/**
 * Safely render lightweight inline emphasis (`**bold**` and `` `code` ``) without any HTML parsing.
 */
function renderInlineText(text: string): React.ReactNode {
  if (!text.includes('**') && !text.includes('`')) return text;
  const parts: React.ReactNode[] = [];
  const regex = /(\*\*[^*]+\*\*|`[^`]+`)/g;
  let last = 0;
  let match: RegExpExecArray | null;
  let idx = 0;
  while ((match = regex.exec(text)) !== null) {
    if (match.index > last) {
      parts.push(text.slice(last, match.index));
    }
    const token = match[0];
    if (token.startsWith('**') && token.endsWith('**')) {
      parts.push(<strong key={idx++}>{token.slice(2, -2)}</strong>);
    } else if (token.startsWith('`') && token.endsWith('`')) {
      parts.push(
        <code key={idx++} className="anix-lui-inline-code">
          {token.slice(1, -1)}
        </code>,
      );
    }
    last = match.index + token.length;
  }
  if (last < text.length) parts.push(text.slice(last));
  return parts;
}

function isNodeExpr(expr: LiveUiExpr | undefined, doc: LiveUiDocument): boolean {
  if (!expr) return false;
  if (expr.kind === 'call') return true;
  if (expr.kind === 'ref') return true;
  if (expr.kind === 'array') {
    return expr.items.some((it) => isNodeExpr(it, doc));
  }
  return false;
}

// ---------------------------------------------------------------------------
// Interactive sub-components (Tabs, Checklist, Table, Chart, Button)
// ---------------------------------------------------------------------------

interface LiveTabsItem {
  label: string;
  bodyExprs: LiveUiExpr[];
}

function LiveTabs({
  tabs,
  defaultIndex,
  renderNode,
  pathKey,
}: {
  tabs: LiveTabsItem[];
  defaultIndex: number;
  renderNode: (expr: LiveUiExpr, key: string) => React.ReactNode;
  pathKey: string;
}) {
  const [active, setActive] = useState(
    Math.max(0, Math.min(defaultIndex, Math.max(0, tabs.length - 1))),
  );
  const safeIdx = Math.max(0, Math.min(active, Math.max(0, tabs.length - 1)));
  const current = tabs[safeIdx];

  return (
    <div className="anix-lui-tabs">
      <div className="anix-lui-tab-bar" role="tablist">
        {tabs.map((tab, i) => (
          <button
            key={`${pathKey}-t-${i}`}
            type="button"
            role="tab"
            aria-selected={i === safeIdx}
            className={`anix-lui-tab-btn${i === safeIdx ? ' active' : ''}`}
            onClick={() => setActive(i)}
          >
            {tab.label}
          </button>
        ))}
      </div>
      {current && (
        <div className="anix-lui-tab-panel" role="tabpanel">
          {current.bodyExprs.map((child, idx) =>
            renderNode(child, `${pathKey}-tp-${safeIdx}-${idx}`),
          )}
        </div>
      )}
    </div>
  );
}

interface ChecklistRowData {
  label: string;
  done: boolean;
  note?: string;
}

function LiveChecklist({
  title,
  items,
  boundVar,
  onSetVar,
}: {
  title: string;
  items: ChecklistRowData[];
  boundVar: string | null;
  onSetVar: (name: string, val: unknown) => void;
}) {
  const { t } = useI18n();
  const [checkedMap, setCheckedMap] = useState<Record<number, boolean>>(() => {
    const init: Record<number, boolean> = {};
    items.forEach((it, idx) => {
      if (it.done) init[idx] = true;
    });
    return init;
  });

  const isChecked = (idx: number) =>
    Object.prototype.hasOwnProperty.call(checkedMap, idx)
      ? checkedMap[idx]
      : Boolean(items[idx]?.done);

  const doneCount = items.reduce((acc, _it, idx) => acc + (isChecked(idx) ? 1 : 0), 0);
  const pct = items.length > 0 ? Math.round((doneCount / items.length) * 100) : 0;

  const toggleItem = (idx: number) => {
    setCheckedMap((prev) => {
      const nextVal = !(Object.prototype.hasOwnProperty.call(prev, idx)
        ? prev[idx]
        : Boolean(items[idx]?.done));
      const next = { ...prev, [idx]: nextVal };
      if (boundVar) {
        const nextDone = items.reduce(
          (acc, _it, i) =>
            acc +
            ((Object.prototype.hasOwnProperty.call(next, i)
              ? next[i]
              : Boolean(items[i]?.done))
              ? 1
              : 0),
          0,
        );
        onSetVar(boundVar, nextDone);
      }
      return next;
    });
  };

  return (
    <div className="anix-lui-checklist">
      <div className="anix-lui-checklist-head">
        <span className="anix-lui-checklist-title">{title || t('live_ui.checklist_default')}</span>
        <span className="anix-lui-checklist-count">
          {doneCount}/{items.length} ({pct}%)
        </span>
      </div>
      <div className="anix-lui-progress-track is-thin">
        <div
          className="anix-lui-progress-fill tone-success"
          style={{ width: `${pct}%` }}
        />
      </div>
      <div className="anix-lui-checklist-list">
        {items.map((item, idx) => {
          const done = isChecked(idx);
          return (
            <label
              key={idx}
              className={`anix-lui-check-row${done ? ' is-done' : ''}`}
            >
              <input
                type="checkbox"
                checked={done}
                onChange={() => toggleItem(idx)}
                className="anix-lui-check-input"
              />
              <span className="anix-lui-check-box" aria-hidden="true">
                {done && <Check size={11} strokeWidth={2.8} />}
              </span>
              <span className="anix-lui-check-body">
                <span className="anix-lui-check-label">{renderInlineText(item.label)}</span>
                {item.note && <span className="anix-lui-check-note">{renderInlineText(item.note)}</span>}
              </span>
            </label>
          );
        })}
      </div>
    </div>
  );
}

interface TableColumnSpec {
  key?: string;
  label: string;
  align?: 'left' | 'right' | 'center';
}

function parseNumericCell(val: string): number | null {
  const cleaned = val.replace(/[¥$€£,%+\s]/g, '').replace(/,/g, '');
  if (!cleaned || !/^-?\d+(\.\d+)?$/.test(cleaned)) return null;
  const n = Number(cleaned);
  return Number.isFinite(n) ? n : null;
}

function LiveTable({
  columns,
  rows,
  sortable,
  searchable,
  caption,
}: {
  columns: TableColumnSpec[];
  rows: string[][];
  sortable: boolean;
  searchable: boolean;
  caption: string;
}) {
  const { t } = useI18n();
  const [sortCol, setSortCol] = useState<number | null>(null);
  const [sortDir, setSortDir] = useState<'asc' | 'desc'>('asc');
  const [query, setQuery] = useState('');

  const handleSort = (idx: number) => {
    if (!sortable) return;
    if (sortCol === idx) {
      setSortDir((d) => (d === 'asc' ? 'desc' : 'asc'));
    } else {
      setSortCol(idx);
      setSortDir('asc');
    }
  };

  const displayRows = useMemo(() => {
    const q = query.trim().toLowerCase();
    let filtered = q
      ? rows.filter((r) => r.some((cell) => cell.toLowerCase().includes(q)))
      : rows;
    if (sortCol !== null) {
      filtered = [...filtered].sort((a, b) => {
        const av = a[sortCol] ?? '';
        const bv = b[sortCol] ?? '';
        const an = parseNumericCell(av);
        const bn = parseNumericCell(bv);
        let cmp = 0;
        if (an !== null && bn !== null) {
          cmp = an - bn;
        } else {
          cmp = av.localeCompare(bv, undefined, { numeric: true, sensitivity: 'base' });
        }
        return sortDir === 'asc' ? cmp : -cmp;
      });
    }
    return filtered;
  }, [rows, query, sortCol, sortDir]);

  return (
    <div className="anix-lui-table-wrap">
      {(caption || searchable) && (
        <div className="anix-lui-table-bar">
          {caption && <span className="anix-lui-table-caption">{caption}</span>}
          {searchable && (
            <label className="anix-lui-table-search">
              <Search size={12} />
              <input
                type="text"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                placeholder={t('live_ui.search_placeholder')}
              />
            </label>
          )}
        </div>
      )}
      <div className="anix-lui-table-scroll">
        <table className="anix-lui-table">
          {columns.length > 0 && (
            <thead>
              <tr>
                {columns.map((col, idx) => (
                  <th
                    key={idx}
                    style={col.align ? { textAlign: col.align } : undefined}
                    className={sortable ? 'is-sortable' : undefined}
                    onClick={() => handleSort(idx)}
                  >
                    <span className="anix-lui-th-inner">
                      <span>{col.label}</span>
                      {sortable && (
                        <span className="anix-lui-sort-ico">
                          {sortCol === idx ? (
                            sortDir === 'asc' ? (
                              <ArrowUp size={11} />
                            ) : (
                              <ArrowDown size={11} />
                            )
                          ) : (
                            <ArrowUpDown size={10} />
                          )}
                        </span>
                      )}
                    </span>
                  </th>
                ))}
              </tr>
            </thead>
          )}
          <tbody>
            {displayRows.length === 0 ? (
              <tr>
                <td colSpan={Math.max(1, columns.length)} className="anix-lui-table-empty">
                  {t('live_ui.no_matching_rows')}
                </td>
              </tr>
            ) : (
              displayRows.map((row, rIdx) => (
                <tr key={rIdx}>
                  {columns.map((col, cIdx) => {
                    const cell = row[cIdx] ?? '';
                    const isNum = parseNumericCell(cell) !== null;
                    return (
                      <td
                        key={cIdx}
                        style={col.align ? { textAlign: col.align } : undefined}
                        className={isNum ? 'is-num' : undefined}
                      >
                        {renderInlineText(cell)}
                      </td>
                    );
                  })}
                </tr>
              ))
            )}
          </tbody>
        </table>
      </div>
    </div>
  );
}

function niceChartMax(raw: number): number {
  if (!Number.isFinite(raw) || raw <= 0) return 1;
  const target = raw * 1.08;
  const mag = Math.pow(10, Math.floor(Math.log10(target)));
  const norm = target / mag;
  const step =
    norm <= 1.2
      ? 1.2
      : norm <= 1.6
        ? 1.6
        : norm <= 2
          ? 2
          : norm <= 2.4
            ? 2.4
            : norm <= 3
              ? 3
              : norm <= 4
                ? 4
                : norm <= 5
                  ? 5
                  : norm <= 6
                    ? 6
                    : norm <= 8
                      ? 8
                      : 10;
  return step * mag;
}

interface ChartSeries {
  name: string;
  data: number[];
  color: string;
}

function LiveChart({
  type,
  title,
  labels,
  series,
  unit,
}: {
  type: 'bar' | 'line' | 'area' | 'pie';
  title: string;
  labels: string[];
  series: ChartSeries[];
  unit: string;
}) {
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);

  const count = Math.max(
    labels.length,
    ...series.map((s) => s.data.length),
    0,
  );
  const safeLabels = Array.from({ length: count }, (_, i) => labels[i] ?? `${i + 1}`);

  if (count === 0 || series.length === 0) {
    return (
      <div className="anix-lui-chart">
        {title && <div className="anix-lui-chart-title">{title}</div>}
        <div className="anix-lui-skeleton" style={{ height: 140 }} />
      </div>
    );
  }

  if (type === 'pie') {
    const primary = series[0];
    const total = primary.data.reduce((a, b) => a + Math.max(0, b), 0);
    const radius = 58;
    const innerR = 34;
    const cx = 74;
    const cy = 74;
    let angle = -Math.PI / 2;

    const slices = safeLabels.map((lbl, idx) => {
      const val = Math.max(0, primary.data[idx] ?? 0);
      const frac = total > 0 ? val / total : 0;
      const start = angle;
      const sweep = frac * Math.PI * 2;
      angle += sweep;
      const end = angle;
      const color = CHART_COLORS[idx % CHART_COLORS.length];

      let d = '';
      if (frac >= 0.9999) {
        d = [
          `M ${cx} ${cy - radius}`,
          `A ${radius} ${radius} 0 1 1 ${cx} ${cy + radius}`,
          `A ${radius} ${radius} 0 1 1 ${cx} ${cy - radius}`,
          `M ${cx} ${cy - innerR}`,
          `A ${innerR} ${innerR} 0 1 0 ${cx} ${cy + innerR}`,
          `A ${innerR} ${innerR} 0 1 0 ${cx} ${cy - innerR}`,
          'Z',
        ].join(' ');
      } else if (frac > 0.001) {
        const large = sweep > Math.PI ? 1 : 0;
        const x1 = cx + radius * Math.cos(start);
        const y1 = cy + radius * Math.sin(start);
        const x2 = cx + radius * Math.cos(end);
        const y2 = cy + radius * Math.sin(end);
        const ix1 = cx + innerR * Math.cos(end);
        const iy1 = cy + innerR * Math.sin(end);
        const ix2 = cx + innerR * Math.cos(start);
        const iy2 = cy + innerR * Math.sin(start);
        d = [
          `M ${x1.toFixed(2)} ${y1.toFixed(2)}`,
          `A ${radius} ${radius} 0 ${large} 1 ${x2.toFixed(2)} ${y2.toFixed(2)}`,
          `L ${ix1.toFixed(2)} ${iy1.toFixed(2)}`,
          `A ${innerR} ${innerR} 0 ${large} 0 ${ix2.toFixed(2)} ${iy2.toFixed(2)}`,
          'Z',
        ].join(' ');
      }
      return { lbl, val, frac, color, d, idx };
    });

    const activeSlice = hoverIdx !== null ? slices[hoverIdx] : null;

    return (
      <div className="anix-lui-chart">
        {title && <div className="anix-lui-chart-title">{title}</div>}
        <div className="anix-lui-pie-wrap">
          <svg viewBox="0 0 148 148" className="anix-lui-pie-svg" role="img" aria-label={title || 'Chart'}>
            {slices.map((s) =>
              s.d ? (
                <path
                  key={s.idx}
                  d={s.d}
                  fill={s.color}
                  opacity={hoverIdx === null || hoverIdx === s.idx ? 0.92 : 0.38}
                  className="anix-lui-chart-slice"
                  onMouseEnter={() => setHoverIdx(s.idx)}
                  onMouseLeave={() => setHoverIdx(null)}
                />
              ) : null,
            )}
            <text x={cx} y={cy - 4} textAnchor="middle" className="anix-lui-pie-center-val">
              {activeSlice
                ? `${Math.round(activeSlice.frac * 100)}%`
                : formatCompactNum(total)}
            </text>
            <text x={cx} y={cy + 13} textAnchor="middle" className="anix-lui-pie-center-lbl">
              {activeSlice ? activeSlice.lbl.slice(0, 12) : unit || 'Total'}
            </text>
          </svg>
          <div className="anix-lui-pie-legend">
            {slices.map((s) => (
              <div
                key={s.idx}
                className={`anix-lui-pie-legend-row${hoverIdx === s.idx ? ' active' : ''}`}
                onMouseEnter={() => setHoverIdx(s.idx)}
                onMouseLeave={() => setHoverIdx(null)}
              >
                <span className="anix-lui-legend-dot" style={{ background: s.color }} />
                <span className="anix-lui-legend-name">{s.lbl}</span>
                <span className="anix-lui-legend-val">
                  {formatValueWithUnit(s.val, unit)} ({Math.round(s.frac * 100)}%)
                </span>
              </div>
            ))}
          </div>
        </div>
      </div>
    );
  }

  // Bar / Line / Area SVG chart
  const width = 520;
  const height = 196;
  const padL = 48;
  const padR = 14;
  const padT = 14;
  const padB = 30;
  const plotW = width - padL - padR;
  const plotH = height - padT - padB;

  const allVals = series.flatMap((s) => s.data.filter((n) => Number.isFinite(n)));
  const rawMax = allVals.length > 0 ? Math.max(...allVals) : 1;
  const rawMin = allVals.length > 0 ? Math.min(0, ...allVals) : 0;
  const maxVal = rawMax <= rawMin ? rawMin + 1 : niceChartMax(rawMax);
  const minVal = rawMin;
  const range = maxVal - minVal || 1;

  const yFor = (v: number) => padT + plotH - ((v - minVal) / range) * plotH;
  const zeroY = yFor(0);
  const gridTicks = [0, 0.25, 0.5, 0.75, 1].map((t) => ({
    val: minVal + range * t,
    y: padT + plotH * (1 - t),
  }));

  const stepX = count > 1 ? plotW / (count - 1) : 0;
  const xForPoint = (idx: number) =>
    type === 'bar'
      ? padL + ((idx + 0.5) / count) * plotW
      : count === 1
        ? padL + plotW / 2
        : padL + idx * stepX;

  const handleSvgMouseMove = (e: React.MouseEvent<SVGSVGElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    if (rect.width <= 0 || count === 0) return;
    const svgX = ((e.clientX - rect.left) / rect.width) * width;
    if (svgX < padL - 10 || svgX > width - padR + 10) {
      if (hoverIdx !== null) setHoverIdx(null);
      return;
    }
    let idx: number;
    if (type === 'bar') {
      idx = Math.floor(((svgX - padL) / plotW) * count);
    } else if (count === 1) {
      idx = 0;
    } else {
      idx = Math.round((svgX - padL) / stepX);
    }
    const clamped = Math.max(0, Math.min(count - 1, idx));
    if (clamped !== hoverIdx) setHoverIdx(clamped);
  };

  const handleSvgMouseLeave = () => {
    if (hoverIdx !== null) setHoverIdx(null);
  };

  const tooltipPosStyle = (idx: number): React.CSSProperties => {
    const pct = (xForPoint(idx) / width) * 100;
    if (pct < 26) return { left: '10%' };
    if (pct > 74) return { right: '2%' };
    return { left: `${pct.toFixed(1)}%`, transform: 'translateX(-50%)' };
  };

  const maxLabelChars = count > 8 ? 5 : count > 5 ? 9 : 14;

  return (
    <div className="anix-lui-chart">
      <div className="anix-lui-chart-head">
        {title && <div className="anix-lui-chart-title">{title}</div>}
        {series.length > 1 && (
          <div className="anix-lui-chart-legend">
            {series.map((s, idx) => (
              <span key={idx} className="anix-lui-chart-legend-item">
                <span className="anix-lui-legend-dot" style={{ background: s.color }} />
                <span>{s.name}</span>
              </span>
            ))}
          </div>
        )}
      </div>

      <div className="anix-lui-chart-svg-wrap">
        <svg
          viewBox={`0 0 ${width} ${height}`}
          className="anix-lui-chart-svg"
          role="img"
          aria-label={title || 'Chart'}
          onMouseMove={handleSvgMouseMove}
          onMouseLeave={handleSvgMouseLeave}
        >
          {/* Horizontal grid lines + Y axis ticks */}
          {gridTicks.map((tick, idx) => (
            <g key={idx}>
              <line
                x1={padL}
                y1={tick.y}
                x2={width - padR}
                y2={tick.y}
                className="anix-lui-chart-grid"
              />
              <text
                x={padL - 7}
                y={tick.y + 3.5}
                textAnchor="end"
                className="anix-lui-chart-axis"
              >
                {formatCompactNum(tick.val)}
              </text>
            </g>
          ))}

          {/* Bars */}
          {type === 'bar' && (() => {
            const slotW = plotW / count;
            const groupW = Math.min(slotW * 0.72, 64);
            const barGap = series.length > 1 ? 3 : 0;
            const barW = Math.max(4, (groupW - barGap * (series.length - 1)) / series.length);
            return safeLabels.map((_lbl, i) => {
              const groupLeft = padL + i * slotW + (slotW - groupW) / 2;
              return (
                <g key={i}>
                  {series.map((s, sIdx) => {
                    const v = s.data[i] ?? 0;
                    const y = yFor(Math.max(v, 0));
                    const h = Math.max(1.5, Math.abs(yFor(v) - zeroY));
                    const x = groupLeft + sIdx * (barW + barGap);
                    return (
                      <rect
                        key={sIdx}
                        x={x}
                        y={v >= 0 ? y : zeroY}
                        width={barW}
                        height={h}
                        rx={3}
                        fill={s.color}
                        opacity={hoverIdx === null || hoverIdx === i ? 0.92 : 0.45}
                        className="anix-lui-chart-bar"
                      />
                    );
                  })}
                </g>
              );
            });
          })()}

          {/* Line & Area */}
          {(type === 'line' || type === 'area') && (
            <>
              {series.map((s, sIdx) => {
                const pts = safeLabels.map((_lbl, i) => ({
                  x: xForPoint(i),
                  y: yFor(s.data[i] ?? 0),
                }));
                const lineD = pts
                  .map((p, i) => `${i === 0 ? 'M' : 'L'} ${p.x.toFixed(1)} ${p.y.toFixed(1)}`)
                  .join(' ');
                const areaD =
                  type === 'area' && pts.length > 0
                    ? `${lineD} L ${pts[pts.length - 1].x.toFixed(1)} ${zeroY.toFixed(1)} L ${pts[0].x.toFixed(1)} ${zeroY.toFixed(1)} Z`
                    : '';
                return (
                  <g key={sIdx}>
                    {areaD && <path d={areaD} fill={s.color} opacity={0.16} />}
                    <path
                      d={lineD}
                      fill="none"
                      stroke={s.color}
                      strokeWidth={2.2}
                      strokeLinejoin="round"
                      strokeLinecap="round"
                    />
                    {pts.map((p, i) => (
                      <circle
                        key={i}
                        cx={p.x}
                        cy={p.y}
                        r={hoverIdx === i ? 4.5 : count <= 14 ? 2.8 : 0}
                        fill={s.color}
                        stroke="var(--dsw-alias-bg-layer-1)"
                        strokeWidth={1.5}
                      />
                    ))}
                  </g>
                );
              })}
              {/* Hover guide line */}
              {hoverIdx !== null && (
                <line
                  x1={xForPoint(hoverIdx)}
                  y1={padT}
                  x2={xForPoint(hoverIdx)}
                  y2={padT + plotH}
                  className="anix-lui-chart-guide"
                />
              )}
            </>
          )}

          {/* X-axis labels */}
          {safeLabels.map((lbl, i) => {
            const skipEvery = count > 12 ? Math.ceil(count / 8) : 1;
            if (i % skipEvery !== 0 && i !== count - 1) return null;
            const short = lbl.length > maxLabelChars ? `${lbl.slice(0, maxLabelChars - 1)}…` : lbl;
            return (
              <text
                key={i}
                x={xForPoint(i)}
                y={height - 9}
                textAnchor="middle"
                className="anix-lui-chart-axis"
              >
                {short}
              </text>
            );
          })}
        </svg>

        {hoverIdx !== null && (
          <div className="anix-lui-chart-tooltip" style={tooltipPosStyle(hoverIdx)}>
            <span className="anix-lui-chart-tip-lbl">{safeLabels[hoverIdx]}</span>
            <div className="anix-lui-chart-tip-vals">
              {series.map((s, sIdx) => (
                <span key={sIdx} className="anix-lui-chart-tip-row">
                  <span className="anix-lui-legend-dot" style={{ background: s.color }} />
                  {series.length > 1 && <span>{s.name}:</span>}
                  <strong>{formatValueWithUnit(s.data[hoverIdx] ?? 0, unit)}</strong>
                </span>
              ))}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

function LiveActionButton({
  label,
  action,
  variant,
  targetVar,
  targetValue,
  updates,
  text,
  onSetVar,
  onResetAll,
  onPrefillReply,
}: {
  label: string;
  action: string;
  variant: string;
  targetVar: string | null;
  targetValue: unknown;
  updates: Record<string, unknown> | null;
  text: string;
  onSetVar: (name: string, val: unknown) => void;
  onResetAll: () => void;
  onPrefillReply?: (text: string) => void;
}) {
  const { t } = useI18n();
  const [copied, setCopied] = useState(false);

  const handleClick = () => {
    const act = action.toLowerCase();
    if (act === 'reset') {
      onResetAll();
      return;
    }
    if (act === 'set') {
      if (updates) {
        for (const [k, v] of Object.entries(updates)) {
          onSetVar(k, v);
        }
      } else if (targetVar) {
        onSetVar(targetVar, targetValue);
      }
      return;
    }
    if (act === 'copy') {
      const payload = text || label;
      navigator.clipboard?.writeText(payload).catch(() => {});
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1400);
      return;
    }
    if (act === 'reply') {
      onPrefillReply?.(text || label);
    }
  };

  const cls =
    variant === 'primary'
      ? 'anix-lui-btn is-primary'
      : variant === 'ghost'
        ? 'anix-lui-btn is-ghost'
        : 'anix-lui-btn is-secondary';

  return (
    <button type="button" className={cls} onClick={handleClick}>
      {action === 'copy' && (copied ? <Check size={12} /> : <Copy size={12} />)}
      {action === 'reply' && <CornerDownLeft size={12} />}
      {action === 'reset' && <RotateCcw size={12} />}
      <span>{action === 'copy' && copied ? t('live_ui.copied') : label}</span>
    </button>
  );
}

// ---------------------------------------------------------------------------
// Main AnixLiveUi Component & Extensible Native Catalog
// ---------------------------------------------------------------------------

export const AnixLiveUi: React.FC<AnixLiveUiProps> = React.memo(function AnixLiveUi({
  source,
  streaming = false,
  closed = true,
  onPrefillReply,
}) {
  const { t } = useI18n();
  const [userOverrides, setUserOverrides] = useState<LiveUiEnv>({});
  const [showSource, setShowSource] = useState(false);
  const [copiedSrc, setCopiedSrc] = useState(false);

  const isLiveStreaming = streaming && !closed;

  const doc = useMemo(
    () => parseLiveUi(source, isLiveStreaming),
    [source, isLiveStreaming],
  );

  const env = useMemo(
    () => evaluateDocumentVars(doc, userOverrides),
    [doc, userOverrides],
  );

  const hasOverrides = Object.keys(userOverrides).length > 0;

  const setVar = useCallback((name: string, val: unknown) => {
    setUserOverrides((prev) => ({ ...prev, [name]: val }));
  }, []);

  const resetAll = useCallback(() => {
    setUserOverrides({});
  }, []);

  const copySource = useCallback(() => {
    navigator.clipboard?.writeText(source).catch(() => {});
    setCopiedSrc(true);
    window.setTimeout(() => setCopiedSrc(false), 1400);
  }, [source]);

  const renderExpr = useCallback(
    (
      expr: LiveUiExpr,
      pathKey: string,
      visited: Set<string>,
      localEnv: LiveUiEnv,
    ): React.ReactNode => {
      const evalVal = (e: LiveUiExpr | undefined): unknown =>
        e ? evalExpr(e, localEnv) : undefined;

      if (expr.kind === 'ref') {
        if (visited.has(expr.id)) return null;
        const target = doc.nodes.get(expr.id);
        if (!target) {
          return isLiveStreaming ? (
            <div key={pathKey} className="anix-lui-skeleton" />
          ) : null;
        }
        const nextVisited = new Set(visited);
        nextVisited.add(expr.id);
        return renderExpr(target, `${pathKey}:${expr.id}`, nextVisited, localEnv);
      }

      if (expr.kind === 'array') {
        return (
          <React.Fragment key={pathKey}>
            {expr.items.map((item, idx) =>
              renderExpr(item, `${pathKey}[${idx}]`, visited, localEnv),
            )}
          </React.Fragment>
        );
      }

      if (expr.kind !== 'call') {
        const val = evalVal(expr);
        if (val === null || val === undefined || val === '') return null;
        return (
          <p key={pathKey} className="anix-lui-text">
            {renderInlineText(String(val))}
          </p>
        );
      }

      const comp = expr.name.toLowerCase();
      const parsed = splitCallArgs(expr.args);

      const renderChildList = (listExpr: LiveUiExpr | undefined, subPrefix: string) =>
        extractChildExprs(listExpr).map((ch, idx) =>
          renderExpr(ch, `${pathKey}.${subPrefix}.${idx}`, visited, localEnv),
        );

      switch (comp) {
        case 'if': {
          const cond = evalVal(pickArg(parsed, ['cond', 'when', 'test'], 0));
          const branch = cond
            ? pickArg(parsed, ['then', 'body'], 1)
            : pickArg(parsed, ['else', 'fallback'], 2);
          if (!branch) return null;
          return renderExpr(branch, `${pathKey}:if`, visited, localEnv);
        }

        case 'for':
        case 'repeat': {
          const rawItems = evalVal(pickArg(parsed, ['items', 'in', 'list'], 0));
          const items = Array.isArray(rawItems) ? rawItems.slice(0, 120) : [];
          const asRaw = pickArg(parsed, ['as', 'var'], 1);
          const asName =
            extractBoundVarName(asRaw) || asString(evalVal(asRaw), 'item').replace(/^\$/, '') || 'item';
          const idxRaw = pickArg(parsed, ['index']);
          const idxName =
            extractBoundVarName(idxRaw) || asString(evalVal(idxRaw), 'i').replace(/^\$/, '') || 'i';
          const bodyExpr = pickArg(parsed, ['body', 'do', 'render', 'element'], 2);
          if (!bodyExpr || items.length === 0) return null;
          return (
            <React.Fragment key={pathKey}>
              {items.map((itemVal, idx) => {
                const childEnv: LiveUiEnv = Object.assign(Object.create(null), localEnv);
                childEnv[asName] = itemVal;
                if (idxName !== asName) childEnv[idxName] = idx;
                childEnv._index = idx;
                return renderExpr(bodyExpr, `${pathKey}:f${idx}`, visited, childEnv);
              })}
            </React.Fragment>
          );
        }

        case 'svg': {
          const code = asString(evalVal(pickArg(parsed, ['code', 'src', 'svg', 'content'], 0)));
          const title = asString(evalVal(pickArg(parsed, ['title', 'label'])));
          const subtitle = asString(evalVal(pickArg(parsed, ['subtitle', 'description'])));
          const bg = asString(evalVal(pickArg(parsed, ['bg', 'background'])), 'default').toLowerCase();
          const bare = asBool(evalVal(pickArg(parsed, ['bare', 'plain'])), false);
          const maxWidthRaw = evalVal(pickArg(parsed, ['maxwidth', 'max_width', 'width']));
          const maxWidth = maxWidthRaw !== undefined ? asNumber(maxWidthRaw, 0) : undefined;
          return (
            <LiveSvg
              key={pathKey}
              code={code}
              env={localEnv}
              title={title}
              subtitle={subtitle}
              bg={bg}
              bare={bare}
              maxWidth={maxWidth}
              streaming={isLiveStreaming}
              onSetVar={setVar}
            />
          );
        }

        case 'scene':
        case 'diagram':
        case 'graphic': {
          const width = asNumber(evalVal(pickArg(parsed, ['width', 'w'])), 480);
          const height = asNumber(evalVal(pickArg(parsed, ['height', 'h'])), 280);
          const title = asString(evalVal(pickArg(parsed, ['title', 'label'])));
          const subtitle = asString(evalVal(pickArg(parsed, ['subtitle', 'description'])));
          const scaleLabel = asString(evalVal(pickArg(parsed, ['scale', 'scalelabel'])));
          const showGrid = asBool(evalVal(pickArg(parsed, ['grid'])), true);
          const gridStep = asNumber(evalVal(pickArg(parsed, ['gridstep', 'grid_step', 'step'])), 40);
          const bg = asString(evalVal(pickArg(parsed, ['bg', 'background'])), 'default').toLowerCase();
          const rawLegend = evalVal(pickArg(parsed, ['legend']));
          const legend: Array<{ label: string; color: string }> = [];
          if (Array.isArray(rawLegend)) {
            for (const entry of rawLegend) {
              if (entry && typeof entry === 'object') {
                const rec = entry as Record<string, unknown>;
                legend.push({
                  label: asString(rec.label ?? rec.name),
                  color: asString(rec.color ?? rec.tone, 'accent'),
                });
              }
            }
          }
          const elementsExpr = pickArg(parsed, ['elements', 'children', 'body', 'items'], 0);
          return (
            <LiveScene
              key={pathKey}
              doc={doc}
              env={localEnv}
              width={width}
              height={height}
              title={title}
              subtitle={subtitle}
              scaleLabel={scaleLabel}
              showGrid={showGrid}
              gridStep={gridStep}
              bg={bg}
              legend={legend}
              elementsExpr={elementsExpr}
              onSetVar={setVar}
            />
          );
        }
        case 'stack':
        case 'column':
        case 'vstack': {
          const childrenExpr = pickArg(parsed, ['children', 'body', 'items'], 0);
          const gap = asString(evalVal(pickArg(parsed, ['gap'])), 'md').toLowerCase();
          return (
            <div key={pathKey} className={`anix-lui-stack gap-${gap}`}>
              {renderChildList(childrenExpr, 's')}
            </div>
          );
        }

        case 'row':
        case 'hstack': {
          const childrenExpr = pickArg(parsed, ['children', 'body', 'items'], 0);
          const gap = asString(evalVal(pickArg(parsed, ['gap'])), 'md').toLowerCase();
          const wrap = asBool(evalVal(pickArg(parsed, ['wrap'])), true);
          const align = asString(evalVal(pickArg(parsed, ['align'])), 'stretch').toLowerCase();
          return (
            <div
              key={pathKey}
              className={`anix-lui-row gap-${gap} align-${align}${wrap ? ' is-wrap' : ''}`}
            >
              {renderChildList(childrenExpr, 'r')}
            </div>
          );
        }

        case 'grid': {
          const childrenExpr = pickArg(parsed, ['children', 'body', 'items'], 0);
          const cols = Math.max(1, Math.min(4, Math.round(asNumber(evalVal(pickArg(parsed, ['cols', 'columns'], 1)), 2))));
          const gap = asString(evalVal(pickArg(parsed, ['gap'])), 'md').toLowerCase();
          return (
            <div
              key={pathKey}
              className={`anix-lui-grid cols-${cols} gap-${gap}`}
            >
              {renderChildList(childrenExpr, 'g')}
            </div>
          );
        }

        case 'card': {
          // Support both Card(title="...", body=[...]) and Card("Title", [...]) and Card([...])
          let titleExpr = pickArg(parsed, ['title', 'heading']);
          let bodyExpr = pickArg(parsed, ['body', 'children', 'items']);
          if (!titleExpr && !bodyExpr && parsed.positional.length >= 1) {
            if (isNodeExpr(parsed.positional[0], doc)) {
              bodyExpr = parsed.positional[0];
            } else {
              titleExpr = parsed.positional[0];
              bodyExpr = parsed.positional[1];
            }
          } else if (titleExpr && !bodyExpr && parsed.positional.length >= 1) {
            bodyExpr = parsed.positional[0];
          }
          const title = asString(evalVal(titleExpr));
          const subtitle = asString(evalVal(pickArg(parsed, ['subtitle', 'description'])));
          const badge = asString(evalVal(pickArg(parsed, ['badge'])));
          const tone = normalizeTone(evalVal(pickArg(parsed, ['tone', 'variant'])), 'default');

          return (
            <section key={pathKey} className={`anix-lui-card tone-${tone}`}>
              {(title || subtitle || badge) && (
                <header className="anix-lui-card-head">
                  <div className="anix-lui-card-titles">
                    {title && <h4 className="anix-lui-card-title">{renderInlineText(title)}</h4>}
                    {subtitle && (
                      <p className="anix-lui-card-subtitle">{renderInlineText(subtitle)}</p>
                    )}
                  </div>
                  {badge && <span className={`anix-lui-badge tone-${tone === 'default' ? 'accent' : tone}`}>{badge}</span>}
                </header>
              )}
              {bodyExpr && <div className="anix-lui-card-body">{renderChildList(bodyExpr, 'c')}</div>}
            </section>
          );
        }

        case 'tabs': {
          const tabsExpr = pickArg(parsed, ['tabs', 'items', 'children'], 0);
          const defaultIdx = Math.round(asNumber(evalVal(pickArg(parsed, ['default', 'active'])), 0));
          const items: LiveTabsItem[] = [];
          const rawList = extractChildExprs(tabsExpr);
          for (let i = 0; i < rawList.length; i++) {
            let itemExpr = rawList[i];
            if (itemExpr.kind === 'ref' && doc.nodes.has(itemExpr.id)) {
              itemExpr = doc.nodes.get(itemExpr.id)!;
            }
            if (itemExpr.kind === 'call' && itemExpr.name.toLowerCase() === 'tab') {
              const tp = splitCallArgs(itemExpr.args);
              const label = asString(evalVal(pickArg(tp, ['label', 'title'], 0)), `Tab ${i + 1}`);
              const body = pickArg(tp, ['body', 'children', 'content'], 1);
              items.push({ label, bodyExprs: extractChildExprs(body) });
            } else if (itemExpr.kind === 'object') {
              const lblEntry = itemExpr.entries.find(
                (e) => e.key.toLowerCase() === 'label' || e.key.toLowerCase() === 'title',
              );
              const bodyEntry = itemExpr.entries.find(
                (e) =>
                  e.key.toLowerCase() === 'body' ||
                  e.key.toLowerCase() === 'content' ||
                  e.key.toLowerCase() === 'children',
              );
              items.push({
                label: asString(evalVal(lblEntry?.value), `Tab ${i + 1}`),
                bodyExprs: extractChildExprs(bodyEntry?.value),
              });
            }
          }
          if (items.length === 0) return null;
          return (
            <LiveTabs
              key={pathKey}
              tabs={items}
              defaultIndex={defaultIdx}
              pathKey={pathKey}
              renderNode={(ch, k) => renderExpr(ch, k, visited, localEnv)}
            />
          );
        }

        case 'heading':
        case 'title': {
          const text = asString(evalVal(pickArg(parsed, ['text', 'title', 'label'], 0)));
          const level = Math.max(1, Math.min(4, Math.round(asNumber(evalVal(pickArg(parsed, ['level'], 1)), 2))));
          if (!text) return null;
          return (
            <div key={pathKey} className={`anix-lui-heading lvl-${level}`} role="heading" aria-level={level + 1}>
              {renderInlineText(text)}
            </div>
          );
        }

        case 'text':
        case 'paragraph': {
          const text = asString(evalVal(pickArg(parsed, ['text', 'content', 'value'], 0)));
          const muted = asBool(evalVal(pickArg(parsed, ['muted'])), false);
          const bold = asBool(evalVal(pickArg(parsed, ['bold'])), false);
          const mono = asBool(evalVal(pickArg(parsed, ['mono'])), false);
          const size = asString(evalVal(pickArg(parsed, ['size'])), 'md').toLowerCase();
          const tone = normalizeTone(evalVal(pickArg(parsed, ['tone'])), 'default');
          if (!text) return null;
          return (
            <p
              key={pathKey}
              className={`anix-lui-text size-${size} tone-${tone}${muted ? ' is-muted' : ''}${bold ? ' is-bold' : ''}${mono ? ' is-mono' : ''}`}
            >
              {renderInlineText(text)}
            </p>
          );
        }

        case 'callout':
        case 'alert':
        case 'banner': {
          const hasTwoPos = parsed.positional.length >= 2 && !parsed.named.has('title') && !parsed.named.has('body');
          const title = asString(
            evalVal(hasTwoPos ? parsed.positional[0] : pickArg(parsed, ['title', 'heading'])),
          );
          const body = asString(
            evalVal(
              hasTwoPos
                ? parsed.positional[1]
                : pickArg(parsed, ['body', 'text', 'message', 'content'], 0),
            ),
          );
          const tone = normalizeTone(evalVal(pickArg(parsed, ['tone', 'variant', 'type'])), 'info');
          const Icon =
            tone === 'success'
              ? CheckCircle2
              : tone === 'warn'
                ? AlertTriangle
                : tone === 'danger'
                  ? AlertCircle
                  : Info;
          return (
            <div key={pathKey} className={`anix-lui-callout tone-${tone}`}>
              <Icon size={15} className="anix-lui-callout-ico" />
              <div className="anix-lui-callout-content">
                {title && <div className="anix-lui-callout-title">{renderInlineText(title)}</div>}
                {body && <div className="anix-lui-callout-body">{renderInlineText(body)}</div>}
              </div>
            </div>
          );
        }

        case 'badge':
        case 'tag':
        case 'pill': {
          const label = asString(evalVal(pickArg(parsed, ['label', 'text', 'value'], 0)));
          const tone = normalizeTone(evalVal(pickArg(parsed, ['tone', 'variant'], 1)), 'neutral');
          if (!label) return null;
          return (
            <span key={pathKey} className={`anix-lui-badge tone-${tone}`}>
              {label}
            </span>
          );
        }

        case 'metric':
        case 'stat':
        case 'kpi': {
          const label = asString(evalVal(pickArg(parsed, ['label', 'title'], 0)));
          const value = asString(evalVal(pickArg(parsed, ['value', 'text'], 1)));
          const delta = asString(evalVal(pickArg(parsed, ['delta', 'change', 'trend'])));
          const caption = asString(evalVal(pickArg(parsed, ['caption', 'sub', 'note'])));
          const tone = normalizeTone(evalVal(pickArg(parsed, ['tone', 'variant'])), 'default');
          const deltaTone = delta.startsWith('+')
            ? 'success'
            : delta.startsWith('-')
              ? 'danger'
              : 'neutral';
          return (
            <div key={pathKey} className={`anix-lui-metric tone-${tone}`}>
              <div className="anix-lui-metric-label">{label}</div>
              <div className="anix-lui-metric-row">
                <span className="anix-lui-metric-val">{value}</span>
                {delta && <span className={`anix-lui-metric-delta tone-${deltaTone}`}>{delta}</span>}
              </div>
              {caption && <div className="anix-lui-metric-caption">{caption}</div>}
            </div>
          );
        }

        case 'progress':
        case 'bar': {
          const label = asString(evalVal(pickArg(parsed, ['label', 'title'], 0)));
          const value = asNumber(evalVal(pickArg(parsed, ['value'], 1)), 0);
          const max = Math.max(1e-9, asNumber(evalVal(pickArg(parsed, ['max'], 2)), 100));
          const pct = Math.max(0, Math.min(100, (value / max) * 100));
          const display = asString(
            evalVal(pickArg(parsed, ['display', 'text', 'value_label'])),
            `${Math.round(pct)}%`,
          );
          const tone = normalizeTone(evalVal(pickArg(parsed, ['tone', 'variant'])), 'accent');
          return (
            <div key={pathKey} className="anix-lui-progress">
              <div className="anix-lui-progress-head">
                <span className="anix-lui-progress-label">{label}</span>
                <span className="anix-lui-progress-val">{display}</span>
              </div>
              <div className="anix-lui-progress-track">
                <div
                  className={`anix-lui-progress-fill tone-${tone}`}
                  style={{ width: `${pct}%` }}
                />
              </div>
            </div>
          );
        }

        case 'slider':
        case 'range': {
          const label = asString(evalVal(pickArg(parsed, ['label', 'title'], 0)));
          const bindExpr = pickArg(parsed, ['bind', 'var', 'target'], 1);
          const varName = extractBoundVarName(bindExpr);
          const min = asNumber(evalVal(pickArg(parsed, ['min'], 2)), 0);
          const max = asNumber(evalVal(pickArg(parsed, ['max'], 3)), 100);
          const step = Math.max(1e-6, asNumber(evalVal(pickArg(parsed, ['step'], 4)), 1));
          const unit = asString(evalVal(pickArg(parsed, ['unit', 'suffix'])));
          const prefix = asString(evalVal(pickArg(parsed, ['prefix'])));
          const current = varName !== null ? asNumber(env[varName], min) : min;
          const clamped = Math.max(min, Math.min(max, current));
          const pct = max > min ? ((clamped - min) / (max - min)) * 100 : 0;

          return (
            <div key={pathKey} className="anix-lui-control">
              <div className="anix-lui-control-head">
                <span className="anix-lui-control-label">{label}</span>
                <span className="anix-lui-control-val">
                  {formatValueWithUnit(clamped, unit, prefix)}
                </span>
              </div>
              <input
                type="range"
                className="anix-lui-slider"
                min={min}
                max={max}
                step={step}
                value={clamped}
                style={{ '--lui-pct': `${pct}%` } as React.CSSProperties}
                onChange={(e) => {
                  const next = Number(e.target.value);
                  if (varName && Number.isFinite(next)) setVar(varName, next);
                }}
              />
              <div className="anix-lui-slider-bounds">
                <span>{formatValueWithUnit(min, unit, prefix)}</span>
                <span>{formatValueWithUnit(max, unit, prefix)}</span>
              </div>
            </div>
          );
        }

        case 'input': {
          const label = asString(evalVal(pickArg(parsed, ['label', 'title'], 0)));
          const bindExpr = pickArg(parsed, ['bind', 'var', 'target'], 1);
          const varName = extractBoundVarName(bindExpr);
          const placeholder = asString(evalVal(pickArg(parsed, ['placeholder'])));
          const inputType = asString(evalVal(pickArg(parsed, ['type'])), 'text').toLowerCase();
          const unit = asString(evalVal(pickArg(parsed, ['unit'])));
          const rawVal = varName !== null ? env[varName] : '';
          const strVal = rawVal === null || rawVal === undefined ? '' : String(rawVal);

          return (
            <label key={pathKey} className="anix-lui-control">
              {label && <span className="anix-lui-control-label">{label}</span>}
              <div className="anix-lui-input-box">
                <input
                  type={inputType === 'number' ? 'number' : 'text'}
                  className="anix-lui-input"
                  value={strVal}
                  placeholder={placeholder}
                  onChange={(e) => {
                    if (!varName) return;
                    if (inputType === 'number') {
                      const n = Number(e.target.value);
                      setVar(varName, e.target.value === '' ? 0 : Number.isFinite(n) ? n : 0);
                    } else {
                      setVar(varName, e.target.value);
                    }
                  }}
                />
                {unit && <span className="anix-lui-input-unit">{unit}</span>}
              </div>
            </label>
          );
        }

        case 'toggle':
        case 'switch': {
          const label = asString(evalVal(pickArg(parsed, ['label', 'title'], 0)));
          const bindExpr = pickArg(parsed, ['bind', 'var', 'target'], 1);
          const varName = extractBoundVarName(bindExpr);
          const description = asString(evalVal(pickArg(parsed, ['description', 'note'])));
          const checked = varName !== null ? asBool(env[varName], false) : false;

          return (
            <button
              key={pathKey}
              type="button"
              role="switch"
              aria-checked={checked}
              className={`anix-lui-toggle-row${checked ? ' is-on' : ''}`}
              onClick={() => {
                if (varName) setVar(varName, !checked);
              }}
            >
              <span className="anix-lui-toggle-meta">
                <span className="anix-lui-control-label">{label}</span>
                {description && <span className="anix-lui-toggle-desc">{description}</span>}
              </span>
              <span className="anix-lui-switch" aria-hidden="true">
                <span className="anix-lui-switch-thumb" />
              </span>
            </button>
          );
        }

        case 'select':
        case 'segmented': {
          const label = asString(evalVal(pickArg(parsed, ['label', 'title'], 0)));
          const bindExpr = pickArg(parsed, ['bind', 'var', 'target'], 1);
          const varName = extractBoundVarName(bindExpr);
          const rawOpts = evalVal(pickArg(parsed, ['options', 'items'], 2));
          const options: Array<{ label: string; value: string | number }> = [];
          if (Array.isArray(rawOpts)) {
            for (const o of rawOpts) {
              if (o && typeof o === 'object') {
                const rec = o as Record<string, unknown>;
                const val = rec.value ?? rec.label ?? '';
                options.push({
                  label: String(rec.label ?? rec.value ?? ''),
                  value: typeof val === 'number' ? val : String(val),
                });
              } else if (o !== null && o !== undefined) {
                options.push({
                  label: String(o),
                  value: typeof o === 'number' ? o : String(o),
                });
              }
            }
          }
          const current = varName !== null ? env[varName] : options[0]?.value ?? '';

          return (
            <div key={pathKey} className="anix-lui-control">
              {label && <span className="anix-lui-control-label">{label}</span>}
              {options.length > 0 && options.length <= 4 ? (
                <div className="anix-lui-segmented">
                  {options.map((opt, idx) => {
                    const isActive = String(current) === String(opt.value);
                    return (
                      <button
                        key={idx}
                        type="button"
                        className={`anix-lui-seg-btn${isActive ? ' active' : ''}`}
                        onClick={() => {
                          if (varName) setVar(varName, opt.value);
                        }}
                      >
                        {opt.label}
                      </button>
                    );
                  })}
                </div>
              ) : (
                <select
                  className="anix-lui-select"
                  value={String(current ?? '')}
                  onChange={(e) => {
                    if (!varName) return;
                    const found = options.find((o) => String(o.value) === e.target.value);
                    setVar(varName, found ? found.value : e.target.value);
                  }}
                >
                  {options.map((opt, idx) => (
                    <option key={idx} value={String(opt.value)}>
                      {opt.label}
                    </option>
                  ))}
                </select>
              )}
            </div>
          );
        }

        case 'checklist': {
          const title = asString(evalVal(pickArg(parsed, ['title', 'label'], 0)));
          const rawItems = evalVal(pickArg(parsed, ['items', 'tasks', 'options'], 1));
          const rawChecked = evalVal(pickArg(parsed, ['checked']));
          const checkedIndices = new Set<number>(
            Array.isArray(rawChecked) ? rawChecked.map((x) => Math.trunc(asNumber(x, -1))) : [],
          );
          const bindExpr = pickArg(parsed, ['bind', 'var']);
          const boundVar = extractBoundVarName(bindExpr);
          const items: ChecklistRowData[] = [];
          if (Array.isArray(rawItems)) {
            rawItems.forEach((it, idx) => {
              if (it && typeof it === 'object') {
                const rec = it as Record<string, unknown>;
                items.push({
                  label: asString(rec.label ?? rec.text ?? rec.title),
                  done: asBool(rec.done ?? rec.checked, checkedIndices.has(idx)),
                  note: rec.note ? asString(rec.note) : undefined,
                });
              } else if (it !== null && it !== undefined) {
                items.push({
                  label: String(it),
                  done: checkedIndices.has(idx),
                });
              }
            });
          }
          if (items.length === 0) return null;
          return (
            <LiveChecklist
              key={pathKey}
              title={title}
              items={items}
              boundVar={boundVar}
              onSetVar={setVar}
            />
          );
        }

        case 'table': {
          const rawCols = evalVal(pickArg(parsed, ['columns', 'headers', 'cols'], 0));
          const rawRows = evalVal(pickArg(parsed, ['rows', 'data'], 1));
          const sortable = asBool(evalVal(pickArg(parsed, ['sortable'])), true);
          const searchable = asBool(evalVal(pickArg(parsed, ['searchable', 'filterable'])), false);
          const caption = asString(evalVal(pickArg(parsed, ['title', 'caption'])));

          const columns: TableColumnSpec[] = [];
          if (Array.isArray(rawCols)) {
            for (const c of rawCols) {
              if (c && typeof c === 'object') {
                const rec = c as Record<string, unknown>;
                const alignRaw = asString(rec.align).toLowerCase();
                columns.push({
                  key: rec.key ? asString(rec.key) : undefined,
                  label: asString(rec.label ?? rec.title ?? rec.key),
                  align:
                    alignRaw === 'right' || alignRaw === 'center' || alignRaw === 'left'
                      ? alignRaw
                      : undefined,
                });
              } else if (c !== null && c !== undefined) {
                columns.push({ label: String(c) });
              }
            }
          }

          const rows: string[][] = [];
          if (Array.isArray(rawRows)) {
            for (const r of rawRows) {
              if (Array.isArray(r)) {
                rows.push(r.map((cell) => asString(cell)));
              } else if (r && typeof r === 'object') {
                const rec = r as Record<string, unknown>;
                if (columns.length === 0) {
                  for (const k of Object.keys(rec)) columns.push({ key: k, label: k });
                }
                rows.push(
                  columns.map((col) => asString(rec[col.key ?? col.label] ?? '')),
                );
              }
            }
          }
          if (columns.length === 0 && rows.length === 0) return null;
          return (
            <LiveTable
              key={pathKey}
              columns={columns}
              rows={rows}
              sortable={sortable}
              searchable={searchable}
              caption={caption}
            />
          );
        }

        case 'chart': {
          const typeRaw = asString(evalVal(pickArg(parsed, ['type', 'kind'], 0)), 'bar').toLowerCase();
          const chartType: 'bar' | 'line' | 'area' | 'pie' =
            typeRaw === 'line'
              ? 'line'
              : typeRaw === 'area'
                ? 'area'
                : typeRaw === 'pie' || typeRaw === 'donut'
                  ? 'pie'
                  : 'bar';
          const title = asString(evalVal(pickArg(parsed, ['title', 'label'])));
          const unit = asString(evalVal(pickArg(parsed, ['unit', 'suffix'])));
          const rawLabels = evalVal(pickArg(parsed, ['labels', 'categories', 'x']));
          const rawSeries = evalVal(pickArg(parsed, ['series']));
          const rawData = evalVal(pickArg(parsed, ['data', 'values']));

          let labels: string[] = Array.isArray(rawLabels)
            ? rawLabels.map((x) => asString(x))
            : [];
          const series: ChartSeries[] = [];

          if (Array.isArray(rawSeries) && rawSeries.length > 0) {
            rawSeries.forEach((s, idx) => {
              if (s && typeof s === 'object') {
                const rec = s as Record<string, unknown>;
                const vals = Array.isArray(rec.data ?? rec.values)
                  ? ((rec.data ?? rec.values) as unknown[]).map((v) => asNumber(v, 0))
                  : [];
                series.push({
                  name: asString(rec.name ?? rec.label, `Series ${idx + 1}`),
                  data: vals,
                  color: asString(rec.color) || CHART_COLORS[idx % CHART_COLORS.length],
                });
              }
            });
          } else if (Array.isArray(rawData) && rawData.length > 0) {
            if (typeof rawData[0] === 'object' && rawData[0] !== null) {
              const extractedLabels: string[] = [];
              const extractedVals: number[] = [];
              for (const item of rawData) {
                const rec = item as Record<string, unknown>;
                extractedLabels.push(asString(rec.label ?? rec.name ?? rec.x));
                extractedVals.push(asNumber(rec.value ?? rec.y, 0));
              }
              if (labels.length === 0) labels = extractedLabels;
              series.push({
                name: title || 'Value',
                data: extractedVals,
                color: CHART_COLORS[0],
              });
            } else {
              series.push({
                name: title || 'Value',
                data: rawData.map((v) => asNumber(v, 0)),
                color: CHART_COLORS[0],
              });
            }
          }

          return (
            <LiveChart
              key={pathKey}
              type={chartType}
              title={title}
              labels={labels}
              series={series}
              unit={unit}
            />
          );
        }

        case 'button': {
          const label = asString(evalVal(pickArg(parsed, ['label', 'title'], 0)), 'Action');
          const action = asString(evalVal(pickArg(parsed, ['action', 'type'], 1)), 'set');
          const variant = asString(evalVal(pickArg(parsed, ['variant', 'tone'])), 'secondary').toLowerCase();
          const targetVar = extractBoundVarName(pickArg(parsed, ['target', 'bind', 'var']));
          const targetValue = evalVal(pickArg(parsed, ['value', 'to']));
          const rawUpdates = evalVal(pickArg(parsed, ['updates']));
          const updates =
            rawUpdates && typeof rawUpdates === 'object' && !Array.isArray(rawUpdates)
              ? (rawUpdates as Record<string, unknown>)
              : null;
          const text = asString(evalVal(pickArg(parsed, ['text', 'prompt', 'content'])));

          return (
            <LiveActionButton
              key={pathKey}
              label={label}
              action={action}
              variant={variant}
              targetVar={targetVar}
              targetValue={targetValue}
              updates={updates}
              text={text}
              onSetVar={setVar}
              onResetAll={resetAll}
              onPrefillReply={onPrefillReply}
            />
          );
        }

        case 'divider':
        case 'hr':
          return <hr key={pathKey} className="anix-lui-divider" />;

        case 'spacer':
          return <div key={pathKey} className="anix-lui-spacer" />;

        default: {
          // Graceful fallback for unknown component names: render child body or text if present.
          const fallbackChildren = pickArg(parsed, ['body', 'children', 'items']);
          if (fallbackChildren) {
            return (
              <div key={pathKey} className="anix-lui-stack gap-sm">
                {renderChildList(fallbackChildren, 'fb')}
              </div>
            );
          }
          const fallbackText = asString(evalVal(pickArg(parsed, ['text', 'title', 'label'], 0)));
          if (fallbackText) {
            return (
              <p key={pathKey} className="anix-lui-text">
                {renderInlineText(fallbackText)}
              </p>
            );
          }
          return null;
        }
      }
    },
    [doc, env, isLiveStreaming, onPrefillReply, resetAll, setVar],
  );

  const hasRenderableTree = doc.rootIds.length > 0;

  return (
    <div className={`anix-lui-root${isLiveStreaming ? ' is-streaming' : ''}`}>
      <div className="anix-lui-chrome">
        {isLiveStreaming && (
          <span className="anix-lui-live-pill">
            <Sparkles size={11} />
            <span>{t('live_ui.streaming_badge')}</span>
          </span>
        )}
        <div className="anix-lui-chrome-actions">
          {hasOverrides && (
            <button
              type="button"
              className="anix-lui-chrome-btn"
              onClick={resetAll}
              title={t('live_ui.reset_title')}
            >
              <RotateCcw size={11} />
              <span>{t('live_ui.reset_btn')}</span>
            </button>
          )}
          <button
            type="button"
            className={`anix-lui-chrome-btn${showSource ? ' active' : ''}`}
            onClick={() => setShowSource((v) => !v)}
            title={showSource ? t('live_ui.view_ui') : t('live_ui.view_source')}
          >
            <Code2 size={11} />
            <span>{showSource ? t('live_ui.view_ui') : t('live_ui.view_source')}</span>
          </button>
          {showSource && (
            <button
              type="button"
              className="anix-lui-chrome-btn"
              onClick={copySource}
              title={t('live_ui.copy_source')}
            >
              {copiedSrc ? <Check size={11} /> : <Copy size={11} />}
            </button>
          )}
        </div>
      </div>

      {showSource ? (
        <pre className="anix-lui-source">
          <code>{source}</code>
        </pre>
      ) : hasRenderableTree ? (
        <div className="anix-lui-canvas">
          {doc.rootIds.map((rid) => {
            const node = doc.nodes.get(rid);
            if (!node) return null;
            return renderExpr(node, `root:${rid}`, new Set([rid]), env);
          })}
          {isLiveStreaming && doc.incompleteTail && (
            <div className="anix-lui-skeleton is-compact" />
          )}
        </div>
      ) : isLiveStreaming ? (
        <div className="anix-lui-canvas">
          <div className="anix-lui-skeleton" />
          <div className="anix-lui-skeleton is-compact" />
        </div>
      ) : (
        <pre className="anix-lui-source">
          <code>{source}</code>
        </pre>
      )}
    </div>
  );
});
