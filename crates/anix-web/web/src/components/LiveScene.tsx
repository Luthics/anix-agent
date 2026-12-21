import React, { useId, useState } from 'react';
import {
  evalExpr,
  extractBoundVarName,
  extractChildExprs,
  isSafeCssColor,
  isSafeSvgPath,
  pickArg,
  splitCallArgs,
  type LiveUiDocument,
  type LiveUiEnv,
  type LiveUiExpr,
} from '../lib/liveUi';

export interface LiveSceneProps {
  doc: LiveUiDocument;
  env: LiveUiEnv;
  width: number;
  height: number;
  title: string;
  subtitle: string;
  scaleLabel: string;
  showGrid: boolean;
  gridStep: number;
  bg: string;
  legend: Array<{ label: string; color: string }>;
  elementsExpr: LiveUiExpr | undefined;
  onSetVar: (name: string, val: unknown) => void;
}

const MAX_FOR_ITEMS = 120;

function asNum(v: unknown, fallback: number): number {
  if (typeof v === 'number' && Number.isFinite(v)) return v;
  if (typeof v === 'string') {
    const n = Number(v.replace(/,/g, '').trim());
    if (Number.isFinite(n)) return n;
  }
  return fallback;
}

function asStr(v: unknown, fallback = ''): string {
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

export function resolveSceneColor(raw: unknown, fallback = 'none'): string {
  const s = String(raw ?? '').trim();
  if (!s) return fallback;
  switch (s.toLowerCase()) {
    case 'none':
    case 'transparent':
      return 'none';
    case 'accent':
    case 'primary':
    case 'brand':
    case 'blue':
      return 'var(--dsw-alias-state-business-primary)';
    case 'success':
    case 'green':
      return 'var(--dsw-alias-state-success-primary)';
    case 'warn':
    case 'warning':
    case 'amber':
    case 'gold':
    case 'yellow':
      return 'var(--dsw-alias-state-warn-primary)';
    case 'danger':
    case 'error':
    case 'red':
      return 'var(--dsw-alias-state-error-primary)';
    case 'violet':
    case 'purple':
      return 'var(--dsw-static-violet-400)';
    case 'cyan':
    case 'teal':
      return '#06b6d4';
    case 'surface':
    case 'bg':
      return 'var(--dsw-alias-bg-layer-1)';
    case 'panel':
    case 'card':
      return 'var(--dsw-alias-bg-layer-2)';
    case 'border':
      return 'var(--dsw-alias-border-l3)';
    case 'muted':
    case 'subtle':
    case 'gray':
    case 'grey':
      return 'var(--dsw-alias-label-tertiary)';
    case 'ink':
    case 'text':
    case 'fg':
      return 'var(--dsw-alias-label-primary)';
    case 'shadow':
      return 'rgba(0, 0, 0, 0.34)';
    case 'white':
      return '#ffffff';
    case 'black':
      return '#0f1115';
    default:
      return isSafeCssColor(s) ? s : fallback;
  }
}

function sanitizeDash(raw: unknown): string | undefined {
  const s = String(raw ?? '').trim();
  if (!s) return undefined;
  return /^[0-9.,\s]+$/.test(s) ? s : undefined;
}

function parsePoints(raw: unknown): Array<[number, number]> {
  if (!Array.isArray(raw)) return [];
  const pts: Array<[number, number]> = [];
  for (const item of raw) {
    if (Array.isArray(item) && item.length >= 2) {
      pts.push([asNum(item[0], 0), asNum(item[1], 0)]);
    } else if (item && typeof item === 'object') {
      const rec = item as Record<string, unknown>;
      pts.push([asNum(rec.x, 0), asNum(rec.y, 0)]);
    }
  }
  return pts;
}

function buildArcPath(
  cx: number,
  cy: number,
  r: number,
  startDeg: number,
  endDeg: number,
  pie: boolean,
): string {
  const radR = Math.max(0.5, r);
  const delta = endDeg - startDeg;
  if (Math.abs(delta) >= 359.9) {
    return [
      `M ${(cx + radR).toFixed(2)} ${cy.toFixed(2)}`,
      `A ${radR.toFixed(2)} ${radR.toFixed(2)} 0 1 1 ${(cx - radR).toFixed(2)} ${cy.toFixed(2)}`,
      `A ${radR.toFixed(2)} ${radR.toFixed(2)} 0 1 1 ${(cx + radR).toFixed(2)} ${cy.toFixed(2)}`,
      'Z',
    ].join(' ');
  }
  const sRad = (startDeg * Math.PI) / 180;
  const eRad = (endDeg * Math.PI) / 180;
  const x1 = cx + radR * Math.cos(sRad);
  const y1 = cy + radR * Math.sin(sRad);
  const x2 = cx + radR * Math.cos(eRad);
  const y2 = cy + radR * Math.sin(eRad);
  const large = Math.abs(delta) > 180 ? 1 : 0;
  const sweep = delta >= 0 ? 1 : 0;
  if (pie) {
    return `M ${cx.toFixed(2)} ${cy.toFixed(2)} L ${x1.toFixed(2)} ${y1.toFixed(2)} A ${radR.toFixed(2)} ${radR.toFixed(2)} 0 ${large} ${sweep} ${x2.toFixed(2)} ${y2.toFixed(2)} Z`;
  }
  return `M ${x1.toFixed(2)} ${y1.toFixed(2)} A ${radR.toFixed(2)} ${radR.toFixed(2)} 0 ${large} ${sweep} ${x2.toFixed(2)} ${y2.toFixed(2)}`;
}

function estimateTextPillWidth(text: string, fontSize: number): number {
  let units = 0;
  for (const ch of text) {
    units += ch.charCodeAt(0) > 255 ? 1.05 : 0.62;
  }
  return Math.max(24, Math.round(units * fontSize + 14));
}

export const LiveScene: React.FC<LiveSceneProps> = function LiveScene({
  doc,
  env,
  width,
  height,
  title,
  subtitle,
  scaleLabel,
  showGrid,
  gridStep,
  bg,
  legend,
  elementsExpr,
  onSetVar,
}) {
  const uid = useId().replace(/[^a-zA-Z0-9_-]/g, '');
  const [hoverTip, setHoverTip] = useState<string | null>(null);

  const safeW = Math.max(120, Math.min(1200, Math.round(width || 480)));
  const safeH = Math.max(80, Math.min(900, Math.round(height || 280)));
  const safeGrid = Math.max(12, Math.min(120, Math.round(gridStep || 40)));

  // Collect per-color SVG arrow markers dynamically so arrows match their exact stroke color.
  const arrowMarkers = new Map<string, string>();
  const ensureArrowMarker = (color: string): string => {
    const existing = arrowMarkers.get(color);
    if (existing) return existing;
    const id = `lui-arr-${uid}-${arrowMarkers.size}`;
    arrowMarkers.set(color, id);
    return id;
  };

  const renderEl = (
    expr: LiveUiExpr,
    key: string,
    visited: Set<string>,
    localEnv: LiveUiEnv,
  ): React.ReactNode => {
    const ev = (e: LiveUiExpr | undefined): unknown => (e ? evalExpr(e, localEnv) : undefined);

    if (expr.kind === 'ref') {
      if (visited.has(expr.id)) return null;
      const target = doc.nodes.get(expr.id);
      if (!target) return null;
      const nextVisited = new Set(visited);
      nextVisited.add(expr.id);
      return renderEl(target, `${key}:${expr.id}`, nextVisited, localEnv);
    }

    if (expr.kind === 'array') {
      return (
        <React.Fragment key={key}>
          {expr.items.map((it, idx) => renderEl(it, `${key}[${idx}]`, visited, localEnv))}
        </React.Fragment>
      );
    }

    if (expr.kind !== 'call') return null;

    const comp = expr.name.toLowerCase();
    const parsed = splitCallArgs(expr.args);

    // Control flow inside Scene: If & For
    if (comp === 'if') {
      const cond = ev(pickArg(parsed, ['cond', 'when', 'test'], 0));
      const branch = cond
        ? pickArg(parsed, ['then', 'body'], 1)
        : pickArg(parsed, ['else', 'fallback'], 2);
      if (!branch) return null;
      return renderEl(branch, `${key}:if`, visited, localEnv);
    }

    if (comp === 'for' || comp === 'repeat') {
      const rawItems = ev(pickArg(parsed, ['items', 'in', 'list'], 0));
      const items = Array.isArray(rawItems) ? rawItems.slice(0, MAX_FOR_ITEMS) : [];
      const asRaw = pickArg(parsed, ['as', 'var'], 1);
      const asName = extractBoundVarName(asRaw) || asStr(ev(asRaw), 'item').replace(/^\$/, '') || 'item';
      const idxRaw = pickArg(parsed, ['index']);
      const idxName = extractBoundVarName(idxRaw) || asStr(ev(idxRaw), 'i').replace(/^\$/, '') || 'i';
      const bodyExpr = pickArg(parsed, ['body', 'do', 'render', 'element'], 2);
      if (!bodyExpr || items.length === 0) return null;
      return (
        <React.Fragment key={key}>
          {items.map((itemVal, idx) => {
            const childEnv: LiveUiEnv = Object.assign(Object.create(null), localEnv);
            childEnv[asName] = itemVal;
            if (idxName !== asName) childEnv[idxName] = idx;
            childEnv._index = idx;
            return renderEl(bodyExpr, `${key}:f${idx}`, visited, childEnv);
          })}
        </React.Fragment>
      );
    }

    // Shared interactive handlers (`set={...}`, `target=$v, value=...`, `tooltip="..."`, `active`)
    const rawSet = ev(pickArg(parsed, ['set', 'updates']));
    const targetVar = extractBoundVarName(pickArg(parsed, ['target', 'selectvar']));
    const targetVal = ev(pickArg(parsed, ['value', 'selectval']));
    const tooltip = asStr(ev(pickArg(parsed, ['tooltip', 'hint'])));
    const active = asBool(ev(pickArg(parsed, ['active', 'selected'])), false);

    const hasClick =
      (rawSet && typeof rawSet === 'object' && !Array.isArray(rawSet)) || targetVar !== null;

    const handleClick = hasClick
      ? (e: React.MouseEvent) => {
          e.stopPropagation();
          if (rawSet && typeof rawSet === 'object' && !Array.isArray(rawSet)) {
            for (const [k, v] of Object.entries(rawSet as Record<string, unknown>)) {
              onSetVar(k, v);
            }
          }
          if (targetVar) {
            onSetVar(targetVar, targetVal);
          }
        }
      : undefined;

    const interactiveProps: React.SVGProps<SVGGElement> = {
      className: `${hasClick ? 'anix-lui-scene-clickable' : ''}${active ? ' is-active' : ''}`.trim() || undefined,
      onClick: handleClick,
      onMouseEnter: tooltip ? () => setHoverTip(tooltip) : undefined,
      onMouseLeave: tooltip ? () => setHoverTip((cur) => (cur === tooltip ? null : cur)) : undefined,
    };

    switch (comp) {
      case 'group':
      case 'g': {
        const x = asNum(ev(pickArg(parsed, ['x'])), 0);
        const y = asNum(ev(pickArg(parsed, ['y'])), 0);
        const rotate = asNum(ev(pickArg(parsed, ['rotate', 'angle'])), 0);
        const scale = asNum(ev(pickArg(parsed, ['scale'])), 1);
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), 1);
        const childrenExpr = pickArg(parsed, ['elements', 'children', 'body', 'items'], 0);
        const transforms: string[] = [];
        if (x !== 0 || y !== 0) transforms.push(`translate(${x.toFixed(2)}, ${y.toFixed(2)})`);
        if (rotate !== 0) transforms.push(`rotate(${rotate.toFixed(2)})`);
        if (scale !== 1) transforms.push(`scale(${scale.toFixed(3)})`);

        return (
          <g
            key={key}
            transform={transforms.length > 0 ? transforms.join(' ') : undefined}
            opacity={opacity !== 1 ? opacity : undefined}
            {...interactiveProps}
          >
            {extractChildExprs(childrenExpr).map((ch, idx) =>
              renderEl(ch, `${key}.g${idx}`, visited, localEnv),
            )}
          </g>
        );
      }

      case 'rect':
      case 'box': {
        const x = asNum(ev(pickArg(parsed, ['x'], 0)), 0);
        const y = asNum(ev(pickArg(parsed, ['y'], 1)), 0);
        const w = Math.max(0, asNum(ev(pickArg(parsed, ['w', 'width'], 2)), 40));
        const h = Math.max(0, asNum(ev(pickArg(parsed, ['h', 'height'], 3)), 24));
        const rx = Math.max(0, asNum(ev(pickArg(parsed, ['rx', 'radius'])), 4));
        const fill = resolveSceneColor(ev(pickArg(parsed, ['fill'])), 'var(--dsw-alias-bg-layer-1)');
        const stroke = resolveSceneColor(
          ev(pickArg(parsed, ['stroke'])),
          active ? 'var(--dsw-alias-state-business-primary)' : 'var(--dsw-alias-border-l3)',
        );
        const strokeWidth = asNum(ev(pickArg(parsed, ['strokewidth', 'stroke_width', 'sw'])), active ? 2 : 1.25);
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), 1);
        const dash = sanitizeDash(ev(pickArg(parsed, ['dash'])));
        const rotate = asNum(ev(pickArg(parsed, ['rotate', 'angle'])), 0);
        const label = asStr(ev(pickArg(parsed, ['label', 'text'])));
        const labelColor = resolveSceneColor(ev(pickArg(parsed, ['labelcolor', 'textcolor'])), 'var(--dsw-alias-label-primary)');
        const cx = x + w / 2;
        const cy = y + h / 2;

        return (
          <g
            key={key}
            transform={rotate !== 0 ? `rotate(${rotate.toFixed(2)} ${cx.toFixed(2)} ${cy.toFixed(2)})` : undefined}
            {...interactiveProps}
          >
            <rect
              x={x}
              y={y}
              width={w}
              height={h}
              rx={rx}
              fill={fill}
              stroke={stroke}
              strokeWidth={strokeWidth}
              strokeDasharray={dash}
              opacity={opacity}
            />
            {label && (
              <text
                x={cx}
                y={cy + 3.8}
                textAnchor="middle"
                className="anix-lui-scene-text"
                fill={labelColor}
              >
                {label}
              </text>
            )}
          </g>
        );
      }

      case 'circle': {
        const cx = asNum(ev(pickArg(parsed, ['cx', 'x'], 0)), 0);
        const cy = asNum(ev(pickArg(parsed, ['cy', 'y'], 1)), 0);
        const r = Math.max(0.5, asNum(ev(pickArg(parsed, ['r', 'radius'], 2)), 12));
        const fill = resolveSceneColor(ev(pickArg(parsed, ['fill'])), 'var(--dsw-alias-state-business-primary)');
        const stroke = resolveSceneColor(
          ev(pickArg(parsed, ['stroke'])),
          active ? 'var(--dsw-alias-label-primary)' : 'none',
        );
        const strokeWidth = asNum(ev(pickArg(parsed, ['strokewidth', 'stroke_width', 'sw'])), active ? 2 : 1.5);
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), 1);
        const dash = sanitizeDash(ev(pickArg(parsed, ['dash'])));
        const label = asStr(ev(pickArg(parsed, ['label', 'text'])));
        const labelColor = resolveSceneColor(ev(pickArg(parsed, ['labelcolor', 'textcolor'])), 'var(--dsw-alias-label-primary)');

        return (
          <g key={key} {...interactiveProps}>
            {active && (
              <circle
                cx={cx}
                cy={cy}
                r={r + 5}
                fill="none"
                stroke={fill !== 'none' ? fill : 'var(--dsw-alias-state-business-primary)'}
                strokeWidth={1.5}
                opacity={0.45}
              />
            )}
            <circle
              cx={cx}
              cy={cy}
              r={r}
              fill={fill}
              stroke={stroke}
              strokeWidth={strokeWidth}
              strokeDasharray={dash}
              opacity={opacity}
            />
            {label && (
              <text
                x={cx}
                y={cy + 3.8}
                textAnchor="middle"
                className="anix-lui-scene-text"
                fill={labelColor}
              >
                {label}
              </text>
            )}
          </g>
        );
      }

      case 'ellipse': {
        const cx = asNum(ev(pickArg(parsed, ['cx', 'x'], 0)), 0);
        const cy = asNum(ev(pickArg(parsed, ['cy', 'y'], 1)), 0);
        const rx = Math.max(0.5, asNum(ev(pickArg(parsed, ['rx'], 2)), 20));
        const ry = Math.max(0.5, asNum(ev(pickArg(parsed, ['ry'], 3)), 12));
        const fill = resolveSceneColor(ev(pickArg(parsed, ['fill'])), 'var(--dsw-alias-state-business-primary)');
        const stroke = resolveSceneColor(ev(pickArg(parsed, ['stroke'])), 'none');
        const strokeWidth = asNum(ev(pickArg(parsed, ['strokewidth', 'stroke_width', 'sw'])), 1.5);
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), 1);
        const dash = sanitizeDash(ev(pickArg(parsed, ['dash'])));
        const rotate = asNum(ev(pickArg(parsed, ['rotate', 'angle'])), 0);

        return (
          <g
            key={key}
            transform={rotate !== 0 ? `rotate(${rotate.toFixed(2)} ${cx.toFixed(2)} ${cy.toFixed(2)})` : undefined}
            {...interactiveProps}
          >
            <ellipse
              cx={cx}
              cy={cy}
              rx={rx}
              ry={ry}
              fill={fill}
              stroke={stroke}
              strokeWidth={strokeWidth}
              strokeDasharray={dash}
              opacity={opacity}
            />
          </g>
        );
      }

      case 'line': {
        const x1 = asNum(ev(pickArg(parsed, ['x1'], 0)), 0);
        const y1 = asNum(ev(pickArg(parsed, ['y1'], 1)), 0);
        const x2 = asNum(ev(pickArg(parsed, ['x2'], 2)), 0);
        const y2 = asNum(ev(pickArg(parsed, ['y2'], 3)), 0);
        const stroke = resolveSceneColor(ev(pickArg(parsed, ['stroke', 'color'])), 'var(--dsw-alias-label-tertiary)');
        const sw = asNum(ev(pickArg(parsed, ['width', 'strokewidth', 'stroke_width'])), 1.5);
        const dash = sanitizeDash(ev(pickArg(parsed, ['dash'])));
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), 1);
        const arrowRaw = ev(pickArg(parsed, ['arrow']));
        const arrowMode =
          arrowRaw === true
            ? 'end'
            : typeof arrowRaw === 'string'
              ? arrowRaw.trim().toLowerCase()
              : '';
        const markerId = arrowMode && stroke !== 'none' ? ensureArrowMarker(stroke) : null;
        const label = asStr(ev(pickArg(parsed, ['label', 'text'])));
        const mx = (x1 + x2) / 2;
        const my = (y1 + y2) / 2;
        const pillW = label ? estimateTextPillWidth(label, 10.5) : 0;

        return (
          <g key={key} {...interactiveProps}>
            <line
              x1={x1}
              y1={y1}
              x2={x2}
              y2={y2}
              stroke={stroke}
              strokeWidth={sw}
              strokeDasharray={dash}
              strokeLinecap="round"
              opacity={opacity}
              markerEnd={markerId && (arrowMode === 'end' || arrowMode === 'both') ? `url(#${markerId})` : undefined}
              markerStart={markerId && (arrowMode === 'start' || arrowMode === 'both') ? `url(#${markerId})` : undefined}
            />
            {label && (
              <g>
                <rect
                  x={mx - pillW / 2}
                  y={my - 9}
                  width={pillW}
                  height={18}
                  rx={5}
                  fill="var(--dsw-alias-bg-layer-1)"
                  stroke="var(--dsw-alias-border-l2)"
                  strokeWidth={0.75}
                />
                <text
                  x={mx}
                  y={my + 3.5}
                  textAnchor="middle"
                  className="anix-lui-scene-pill-text"
                  fill={stroke === 'none' ? 'var(--dsw-alias-label-secondary)' : stroke}
                >
                  {label}
                </text>
              </g>
            )}
          </g>
        );
      }

      case 'polygon': {
        const pts = parsePoints(ev(pickArg(parsed, ['points', 'pts'], 0)));
        if (pts.length < 3) return null;
        const ptsStr = pts.map(([x, y]) => `${x.toFixed(1)},${y.toFixed(1)}`).join(' ');
        const fill = resolveSceneColor(ev(pickArg(parsed, ['fill'])), 'var(--dsw-alias-state-business-primary)');
        const stroke = resolveSceneColor(ev(pickArg(parsed, ['stroke'])), 'none');
        const sw = asNum(ev(pickArg(parsed, ['strokewidth', 'stroke_width', 'width'])), 1.5);
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), 0.22);
        const dash = sanitizeDash(ev(pickArg(parsed, ['dash'])));

        return (
          <polygon
            key={key}
            points={ptsStr}
            fill={fill}
            stroke={stroke}
            strokeWidth={sw}
            strokeDasharray={dash}
            strokeLinejoin="round"
            opacity={opacity}
            {...(interactiveProps as React.SVGProps<SVGPolygonElement>)}
          />
        );
      }

      case 'polyline': {
        const pts = parsePoints(ev(pickArg(parsed, ['points', 'pts'], 0)));
        if (pts.length < 2) return null;
        const ptsStr = pts.map(([x, y]) => `${x.toFixed(1)},${y.toFixed(1)}`).join(' ');
        const stroke = resolveSceneColor(ev(pickArg(parsed, ['stroke', 'color'])), 'var(--dsw-alias-state-business-primary)');
        const sw = asNum(ev(pickArg(parsed, ['width', 'strokewidth', 'stroke_width'])), 2);
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), 1);
        const dash = sanitizeDash(ev(pickArg(parsed, ['dash'])));
        const arrowRaw = ev(pickArg(parsed, ['arrow']));
        const arrowMode =
          arrowRaw === true
            ? 'end'
            : typeof arrowRaw === 'string'
              ? arrowRaw.trim().toLowerCase()
              : '';
        const markerId = arrowMode && stroke !== 'none' ? ensureArrowMarker(stroke) : null;

        return (
          <polyline
            key={key}
            points={ptsStr}
            fill="none"
            stroke={stroke}
            strokeWidth={sw}
            strokeDasharray={dash}
            strokeLinejoin="round"
            strokeLinecap="round"
            opacity={opacity}
            markerEnd={markerId && (arrowMode === 'end' || arrowMode === 'both') ? `url(#${markerId})` : undefined}
            {...(interactiveProps as React.SVGProps<SVGPolylineElement>)}
          />
        );
      }

      case 'arc': {
        const cx = asNum(ev(pickArg(parsed, ['cx', 'x'], 0)), 0);
        const cy = asNum(ev(pickArg(parsed, ['cy', 'y'], 1)), 0);
        const r = Math.max(1, asNum(ev(pickArg(parsed, ['r', 'radius'], 2)), 30));
        const start = asNum(ev(pickArg(parsed, ['start'], 3)), 0);
        const end = asNum(ev(pickArg(parsed, ['end'], 4)), 90);
        const pie = asBool(ev(pickArg(parsed, ['pie', 'sector'])), false);
        const fill = resolveSceneColor(ev(pickArg(parsed, ['fill'])), pie ? 'var(--dsw-alias-state-business-primary)' : 'none');
        const stroke = resolveSceneColor(ev(pickArg(parsed, ['stroke', 'color'])), pie ? 'none' : 'var(--dsw-alias-state-warn-primary)');
        const sw = asNum(ev(pickArg(parsed, ['width', 'strokewidth', 'stroke_width'])), 1.5);
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), pie ? 0.2 : 0.9);
        const dash = sanitizeDash(ev(pickArg(parsed, ['dash'])));
        const label = asStr(ev(pickArg(parsed, ['label', 'text'])));
        const d = buildArcPath(cx, cy, r, start, end, pie);
        const midRad = (((start + end) / 2) * Math.PI) / 180;
        const lr = pie ? r * 0.62 : r + 14;
        const lx = cx + lr * Math.cos(midRad);
        const ly = cy + lr * Math.sin(midRad);

        return (
          <g key={key} {...interactiveProps}>
            <path
              d={d}
              fill={fill}
              stroke={stroke}
              strokeWidth={sw}
              strokeDasharray={dash}
              opacity={opacity}
            />
            {label && (
              <text
                x={lx}
                y={ly + 3.5}
                textAnchor="middle"
                className="anix-lui-scene-pill-text"
                fill={stroke !== 'none' ? stroke : 'var(--dsw-alias-label-secondary)'}
              >
                {label}
              </text>
            )}
          </g>
        );
      }

      case 'path': {
        const d = asStr(ev(pickArg(parsed, ['d'], 0)));
        if (!isSafeSvgPath(d)) return null;
        const fill = resolveSceneColor(ev(pickArg(parsed, ['fill'])), 'none');
        const stroke = resolveSceneColor(ev(pickArg(parsed, ['stroke', 'color'])), 'var(--dsw-alias-state-business-primary)');
        const sw = asNum(ev(pickArg(parsed, ['width', 'strokewidth', 'stroke_width'])), 2);
        const opacity = asNum(ev(pickArg(parsed, ['opacity'])), 1);
        const dash = sanitizeDash(ev(pickArg(parsed, ['dash'])));

        return (
          <path
            key={key}
            d={d}
            fill={fill}
            stroke={stroke}
            strokeWidth={sw}
            strokeDasharray={dash}
            strokeLinecap="round"
            strokeLinejoin="round"
            opacity={opacity}
            {...(interactiveProps as React.SVGProps<SVGPathElement>)}
          />
        );
      }

      case 'label':
      case 'text': {
        const x = asNum(ev(pickArg(parsed, ['x'], 0)), 0);
        const y = asNum(ev(pickArg(parsed, ['y'], 1)), 0);
        const text = asStr(ev(pickArg(parsed, ['text', 'label'], 2)));
        if (!text) return null;
        const size = Math.max(8, Math.min(28, asNum(ev(pickArg(parsed, ['size'])), 11)));
        const alignRaw = asStr(ev(pickArg(parsed, ['align', 'anchor'])), 'middle').toLowerCase();
        const anchor = alignRaw === 'left' || alignRaw === 'start' ? 'start' : alignRaw === 'right' || alignRaw === 'end' ? 'end' : 'middle';
        const color = resolveSceneColor(ev(pickArg(parsed, ['color', 'tone', 'fill'])), 'var(--dsw-alias-label-primary)');
        const bold = asBool(ev(pickArg(parsed, ['bold'])), false);
        const bgPill = asBool(ev(pickArg(parsed, ['bg', 'pill'])), false);
        const pillW = bgPill ? estimateTextPillWidth(text, size) : 0;
        const pillX = anchor === 'start' ? x - 6 : anchor === 'end' ? x - pillW + 6 : x - pillW / 2;

        return (
          <g key={key} {...interactiveProps}>
            {bgPill && (
              <rect
                x={pillX}
                y={y - size * 0.85}
                width={pillW}
                height={size + 8}
                rx={5}
                fill="var(--dsw-alias-bg-layer-1)"
                stroke="var(--dsw-alias-border-l2)"
                strokeWidth={0.75}
                opacity={0.92}
              />
            )}
            <text
              x={x}
              y={y + size * 0.35}
              textAnchor={anchor}
              fill={color}
              fontSize={size}
              fontWeight={bold ? 650 : 500}
              className="anix-lui-scene-text"
            >
              {text}
            </text>
          </g>
        );
      }

      case 'pin': {
        const x = asNum(ev(pickArg(parsed, ['x', 'cx'], 0)), 0);
        const y = asNum(ev(pickArg(parsed, ['y', 'cy'], 1)), 0);
        const label = asStr(ev(pickArg(parsed, ['label', 'text'], 2)));
        const sub = asStr(ev(pickArg(parsed, ['sub', 'note'])));
        const color = resolveSceneColor(ev(pickArg(parsed, ['color', 'tone'])), 'var(--dsw-alias-state-business-primary)');
        const pillW = label ? estimateTextPillWidth(label, 11) : 0;

        return (
          <g key={key} {...interactiveProps}>
            <circle cx={x} cy={y} r={active ? 13 : 10} fill={color} opacity={active ? 0.28 : 0.16} />
            <circle
              cx={x}
              cy={y}
              r={active ? 6 : 5}
              fill={color}
              stroke="var(--dsw-alias-bg-layer-1)"
              strokeWidth={2}
            />
            {label && (
              <g>
                <rect
                  x={x - pillW / 2}
                  y={y - 31}
                  width={pillW}
                  height={19}
                  rx={6}
                  fill={active ? color : 'var(--dsw-alias-bg-layer-1)'}
                  stroke={color}
                  strokeWidth={active ? 1.2 : 0.9}
                />
                <text
                  x={x}
                  y={y - 18}
                  textAnchor="middle"
                  className="anix-lui-scene-pill-text"
                  fill={active ? 'var(--dsw-alias-label-on-color)' : 'var(--dsw-alias-label-primary)'}
                >
                  {label}
                </text>
              </g>
            )}
            {sub && (
              <text
                x={x}
                y={y + 18}
                textAnchor="middle"
                className="anix-lui-scene-sub-text"
              >
                {sub}
              </text>
            )}
          </g>
        );
      }

      default:
        return null;
    }
  };

  const renderedElements = extractChildExprs(elementsExpr).map((el, idx) =>
    renderEl(el, `sc-${idx}`, new Set(), env),
  );

  const bgClass =
    bg === 'blueprint'
      ? ' is-blueprint'
      : bg === 'dark'
        ? ' is-dark'
        : '';

  return (
    <div className="anix-lui-scene">
      {(title || subtitle || legend.length > 0) && (
        <div className="anix-lui-scene-head">
          <div className="anix-lui-scene-titles">
            {title && <div className="anix-lui-chart-title">{title}</div>}
            {subtitle && <div className="anix-lui-scene-sub">{subtitle}</div>}
          </div>
          {legend.length > 0 && (
            <div className="anix-lui-chart-legend">
              {legend.map((item, idx) => (
                <span key={idx} className="anix-lui-chart-legend-item">
                  <span
                    className="anix-lui-legend-dot"
                    style={{ background: resolveSceneColor(item.color, 'var(--dsw-alias-state-business-primary)') }}
                  />
                  <span>{item.label}</span>
                </span>
              ))}
            </div>
          )}
        </div>
      )}

      <div className={`anix-lui-scene-wrap${bgClass}`}>
        <svg
          viewBox={`0 0 ${safeW} ${safeH}`}
          className="anix-lui-scene-svg"
          role="img"
          aria-label={title || 'Spatial diagram'}
        >
          <defs>
            {showGrid && (
              <pattern
                id={`lui-grid-${uid}`}
                width={safeGrid}
                height={safeGrid}
                patternUnits="userSpaceOnUse"
              >
                <path
                  d={`M ${safeGrid} 0 L 0 0 0 ${safeGrid}`}
                  fill="none"
                  className="anix-lui-scene-grid-line"
                />
              </pattern>
            )}
            {Array.from(arrowMarkers.entries()).map(([color, id]) => (
              <marker
                key={id}
                id={id}
                viewBox="0 0 10 10"
                refX="8.5"
                refY="5"
                markerWidth="6.5"
                markerHeight="6.5"
                orient="auto-start-reverse"
              >
                <path d="M 1 1.5 L 9 5 L 1 8.5 z" fill={color} />
              </marker>
            ))}
          </defs>

          {showGrid && (
            <rect
              x={0}
              y={0}
              width={safeW}
              height={safeH}
              fill={`url(#lui-grid-${uid})`}
            />
          )}

          {renderedElements}

          {scaleLabel && (
            <g>
              <text
                x={safeW - 10}
                y={safeH - 10}
                textAnchor="end"
                className="anix-lui-scene-scale"
              >
                {scaleLabel}
              </text>
            </g>
          )}
        </svg>

        {hoverTip && (
          <div className="anix-lui-scene-tooltip">
            {hoverTip}
          </div>
        )}
      </div>
    </div>
  );
};
