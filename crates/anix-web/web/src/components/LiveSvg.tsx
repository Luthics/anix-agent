import React, { useId, useMemo, useState } from 'react';
import {
  parseDataSetActions,
  parseSafeSvg,
  type SafeSvgElement,
  type SafeSvgNode,
} from '../lib/safeSvg';
import type { LiveUiEnv } from '../lib/liveUi';

export interface LiveSvgProps {
  code: string;
  env: LiveUiEnv;
  title?: string;
  subtitle?: string;
  bg?: string;
  bare?: boolean;
  maxWidth?: number;
  streaming?: boolean;
  onSetVar: (name: string, val: unknown) => void;
}

const NON_VISUAL_SVG_TAGS = new Set([
  'defs',
  'title',
  'desc',
  'symbol',
  'clipPath',
  'mask',
  'pattern',
  'marker',
  'filter',
  'linearGradient',
  'radialGradient',
]);

function hasVisibleSvgGraphics(root: SafeSvgElement): boolean {
  for (const child of root.children) {
    if (child.kind === 'element' && !NON_VISUAL_SVG_TAGS.has(child.tag)) {
      return true;
    }
  }
  return false;
}

export const LiveSvg: React.FC<LiveSvgProps> = function LiveSvg({
  code,
  env,
  title = '',
  subtitle = '',
  bg = 'default',
  bare = false,
  maxWidth,
  streaming = false,
  onSetVar,
}) {
  const uid = useId().replace(/[^a-zA-Z0-9_-]/g, '');
  const [hoverTip, setHoverTip] = useState<string | null>(null);

  const rootSvg = useMemo(() => parseSafeSvg(code, `svg_${uid}`), [code, uid]);

  const renderNode = (node: SafeSvgNode, key: string): React.ReactNode => {
    if (node.kind === 'text') return node.text;

    const props: Record<string, unknown> = { key, ...node.attrs };
    if (node.style) props.style = node.style;

    const classes: string[] = [];
    if (node.tag === 'svg') {
      classes.push('anix-lui-svg-root');
      // Ensure responsive scaling while preserving aspect ratio via viewBox.
      if (props.viewBox) {
        delete props.width;
        delete props.height;
      }
      if (!props.role) props.role = 'img';
      if (!props['aria-label'] && title) props['aria-label'] = title;
    }

    if (node.dataSet) {
      classes.push('anix-lui-scene-clickable');
      const rawSet = node.dataSet;
      props.onClick = (e: React.MouseEvent) => {
        e.stopPropagation();
        const actions = parseDataSetActions(rawSet, env);
        for (const [k, v] of actions) {
          onSetVar(k, v);
        }
      };
    }

    if (node.dataTip) {
      const tip = node.dataTip;
      props.onMouseEnter = () => setHoverTip(tip);
      props.onMouseLeave = () => setHoverTip((cur) => (cur === tip ? null : cur));
    }

    if (node.dataActive) {
      classes.push('is-active');
    }

    if (classes.length > 0) {
      props.className = classes.join(' ');
    }

    const children =
      node.children.length > 0
        ? node.children.map((ch, idx) => renderNode(ch, `${key}.${idx}`))
        : undefined;

    return React.createElement(node.tag, props, children);
  };

  if (!rootSvg) {
    return streaming ? <div className="anix-lui-skeleton" style={{ height: 180 }} /> : null;
  }

  const bgClass =
    bg === 'dots'
      ? ' is-dots'
      : bg === 'dark'
        ? ' is-dark'
        : bg === 'transparent' || bg === 'none'
          ? ' is-transparent'
          : '';

  const wrapStyle: React.CSSProperties | undefined =
    maxWidth && maxWidth > 0 ? { maxWidth: `${Math.round(maxWidth)}px`, margin: '0 auto' } : undefined;

  const showDefsShimmer = streaming && !hasVisibleSvgGraphics(rootSvg as SafeSvgElement);

  const content = (
    <div
      className={`anix-lui-svg-wrap${bgClass}${bare ? ' is-bare' : ''}${streaming ? ' is-streaming' : ''}`}
      style={wrapStyle}
    >
      {renderNode(rootSvg as SafeSvgElement, 'r')}
      {showDefsShimmer && <div className="anix-lui-svg-streaming-shimmer" aria-hidden="true" />}
      {hoverTip && <div className="anix-lui-scene-tooltip">{hoverTip}</div>}
    </div>
  );

  if (bare && !title && !subtitle) {
    return content;
  }

  return (
    <div className={`anix-lui-svg-card${bare ? ' is-bare' : ''}`}>
      {(title || subtitle) && (
        <div className="anix-lui-scene-head">
          <div className="anix-lui-scene-titles">
            {title && <div className="anix-lui-chart-title">{title}</div>}
            {subtitle && <div className="anix-lui-scene-sub">{subtitle}</div>}
          </div>
        </div>
      )}
      {content}
    </div>
  );
};
