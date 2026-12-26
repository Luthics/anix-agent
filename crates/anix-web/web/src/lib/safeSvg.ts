/**
 * Pure TypeScript declarative SVG parser & strict security allowlist sanitizer.
 *
 * Designed for Anix Live UI (`Svg(...)`):
 * - Zero `dangerouslySetInnerHTML`, zero `<script>`, zero `<foreignObject>`, zero `on*` handlers,
 *   zero external URLs (`http:`, `https:`, `data:`, `javascript:`, `//`).
 * - Preserves full expressive vector graphics: `<defs>`, `<linearGradient>`, `<radialGradient>`,
 *   `<filter>` (`feDropShadow`, `feGaussianBlur`, etc.), `<clipPath>`, `<mask>`, `<marker>`,
 *   `<pattern>`, `<path>`, `<rect>`, `<circle>`, `<ellipse>`, `<polygon>`, `<polyline>`, `<line>`,
 *   `<text>`, `<tspan>`, `<g>`, `<use href="#local">`.
 * - Automatically namespaces all `id` attributes and local `#id` / `url(#id)` references per SVG
 *   instance so multiple inline diagrams on the same page never collide.
 * - Extracts declarative interactive hooks (`data-set`, `data-tip`, `data-active`) safely.
 */

import { isSafeSvgPath } from './liveUi';

export interface SafeSvgElement {
  kind: 'element';
  tag: string;
  attrs: Record<string, string>;
  style?: Record<string, string>;
  dataSet?: string;
  dataTip?: string;
  dataActive?: boolean;
  children: SafeSvgNode[];
}

export interface SafeSvgText {
  kind: 'text';
  text: string;
}

export type SafeSvgNode = SafeSvgElement | SafeSvgText;

// Canonical SVG tag names (case-insensitive input maps to exact React SVG tag casing).
const ALLOWED_TAGS = new Map<string, string>([
  ['svg', 'svg'],
  ['g', 'g'],
  ['defs', 'defs'],
  ['symbol', 'symbol'],
  ['use', 'use'],
  ['title', 'title'],
  ['desc', 'desc'],
  ['rect', 'rect'],
  ['circle', 'circle'],
  ['ellipse', 'ellipse'],
  ['line', 'line'],
  ['polyline', 'polyline'],
  ['polygon', 'polygon'],
  ['path', 'path'],
  ['text', 'text'],
  ['tspan', 'tspan'],
  ['lineargradient', 'linearGradient'],
  ['radialgradient', 'radialGradient'],
  ['stop', 'stop'],
  ['pattern', 'pattern'],
  ['clippath', 'clipPath'],
  ['mask', 'mask'],
  ['marker', 'marker'],
  ['filter', 'filter'],
  ['fedropshadow', 'feDropShadow'],
  ['fegaussianblur', 'feGaussianBlur'],
  ['feoffset', 'feOffset'],
  ['feblend', 'feBlend'],
  ['femerge', 'feMerge'],
  ['femergenode', 'feMergeNode'],
  ['feflood', 'feFlood'],
  ['fecomposite', 'feComposite'],
  ['fecolormatrix', 'feColorMatrix'],
  ['fecomponenttransfer', 'feComponentTransfer'],
  ['fefunca', 'feFuncA'],
  ['fefuncr', 'feFuncR'],
  ['fefuncg', 'feFuncG'],
  ['fefuncb', 'feFuncB'],
]);

// Tags whose entire subtrees must be dropped (not unwrapped as text).
const DROP_SUBTREE_TAGS = new Set([
  'script',
  'style',
  'foreignobject',
  'iframe',
  'object',
  'embed',
  'audio',
  'video',
  'canvas',
  'animate',
  'animatetransform',
  'animatemotion',
  'set',
  'handler',
  'feimage',
  'image',
]);

// Map lowercase SVG attribute name -> React camelCase / standard attribute name.
const ALLOWED_ATTRS = new Map<string, string>([
  ['id', 'id'],
  ['viewbox', 'viewBox'],
  ['preserveaspectratio', 'preserveAspectRatio'],
  ['width', 'width'],
  ['height', 'height'],
  ['x', 'x'],
  ['y', 'y'],
  ['x1', 'x1'],
  ['y1', 'y1'],
  ['x2', 'x2'],
  ['y2', 'y2'],
  ['cx', 'cx'],
  ['cy', 'cy'],
  ['r', 'r'],
  ['rx', 'rx'],
  ['ry', 'ry'],
  ['fx', 'fx'],
  ['fy', 'fy'],
  ['fr', 'fr'],
  ['dx', 'dx'],
  ['dy', 'dy'],
  ['d', 'd'],
  ['points', 'points'],
  ['transform', 'transform'],
  ['gradientunits', 'gradientUnits'],
  ['gradienttransform', 'gradientTransform'],
  ['spreadmethod', 'spreadMethod'],
  ['patternunits', 'patternUnits'],
  ['patterncontentunits', 'patternContentUnits'],
  ['patterntransform', 'patternTransform'],
  ['clippathunits', 'clipPathUnits'],
  ['maskunits', 'maskUnits'],
  ['maskcontentunits', 'maskContentUnits'],
  ['filterunits', 'filterUnits'],
  ['primitiveunits', 'primitiveUnits'],
  ['markerwidth', 'markerWidth'],
  ['markerheight', 'markerHeight'],
  ['markerunits', 'markerUnits'],
  ['refx', 'refX'],
  ['refy', 'refY'],
  ['orient', 'orient'],
  ['offset', 'offset'],
  ['stop-color', 'stopColor'],
  ['stop-opacity', 'stopOpacity'],
  ['fill', 'fill'],
  ['fill-opacity', 'fillOpacity'],
  ['fill-rule', 'fillRule'],
  ['stroke', 'stroke'],
  ['stroke-width', 'strokeWidth'],
  ['stroke-opacity', 'strokeOpacity'],
  ['stroke-linecap', 'strokeLinecap'],
  ['stroke-linejoin', 'strokeLinejoin'],
  ['stroke-dasharray', 'strokeDasharray'],
  ['stroke-dashoffset', 'strokeDashoffset'],
  ['stroke-miterlimit', 'strokeMiterlimit'],
  ['opacity', 'opacity'],
  ['color', 'color'],
  ['vector-effect', 'vectorEffect'],
  ['shape-rendering', 'shapeRendering'],
  ['paint-order', 'paintOrder'],
  ['font-family', 'fontFamily'],
  ['font-size', 'fontSize'],
  ['font-weight', 'fontWeight'],
  ['font-style', 'fontStyle'],
  ['letter-spacing', 'letterSpacing'],
  ['text-anchor', 'textAnchor'],
  ['dominant-baseline', 'dominantBaseline'],
  ['alignment-baseline', 'alignmentBaseline'],
  ['text-decoration', 'textDecoration'],
  ['clip-path', 'clipPath'],
  ['clip-rule', 'clipRule'],
  ['mask', 'mask'],
  ['filter', 'filter'],
  ['marker-start', 'markerStart'],
  ['marker-mid', 'markerMid'],
  ['marker-end', 'markerEnd'],
  ['href', 'href'],
  ['xlink:href', 'href'],
  // Filter primitive attributes
  ['stddeviation', 'stdDeviation'],
  ['flood-color', 'floodColor'],
  ['flood-opacity', 'floodOpacity'],
  ['in', 'in'],
  ['in2', 'in2'],
  ['result', 'result'],
  ['mode', 'mode'],
  ['operator', 'operator'],
  ['k1', 'k1'],
  ['k2', 'k2'],
  ['k3', 'k3'],
  ['k4', 'k4'],
  ['type', 'type'],
  ['values', 'values'],
  ['slope', 'slope'],
  ['intercept', 'intercept'],
  ['tablevalues', 'tableValues'],
  ['edgeMode'.toLowerCase(), 'edgeMode'],
  ['aria-label', 'aria-label'],
  ['role', 'role'],
]);

const URL_REF_ATTRS = new Set([
  'fill',
  'stroke',
  'clipPath',
  'mask',
  'filter',
  'markerStart',
  'markerMid',
  'markerEnd',
]);

const SAFE_ID_RE = /^[A-Za-z_][A-Za-z0-9_.-]*$/;
const SAFE_COLOR_VALUE_RE =
  /^(none|transparent|currentcolor|inherit|#[0-9a-fA-F]{3,8}|[a-zA-Z]{3,24}|rgba?\(\s*[0-9.%\s,/]+\)|hsla?\(\s*[0-9.%\s,/degturnrad]+\)|var\(--anix-[a-zA-Z0-9-]+\))$/i;
const SAFE_TRANSFORM_FN_RE =
  /^\s*((translate|scale|rotate|skewX|skewY|matrix)\(\s*[0-9eE.+\-,\s]+\)\s*)+$/;
const SAFE_STYLE_PROPS = new Map<string, string>([
  ['opacity', 'opacity'],
  ['font-style', 'fontStyle'],
  ['font-weight', 'fontWeight'],
  ['letter-spacing', 'letterSpacing'],
  ['mix-blend-mode', 'mixBlendMode'],
  ['text-transform', 'textTransform'],
  ['font-variant-numeric', 'fontVariantNumeric'],
]);

const MAX_NODES = 1200;
const MAX_DEPTH = 24;

function decodeXmlEntities(raw: string): string {
  if (!raw.includes('&')) return raw;
  return raw.replace(/&(#x[0-9a-fA-F]+|#[0-9]+|amp|lt|gt|quot|apos);/g, (_m, ent: string) => {
    switch (ent) {
      case 'amp':
        return '&';
      case 'lt':
        return '<';
      case 'gt':
        return '>';
      case 'quot':
        return '"';
      case 'apos':
        return "'";
      default: {
        const code = ent.startsWith('#x')
          ? Number.parseInt(ent.slice(2), 16)
          : Number.parseInt(ent.slice(1), 10);
        return Number.isFinite(code) && code > 0 && code <= 0x10ffff
          ? String.fromCodePoint(code)
          : '';
      }
    }
  });
}

function namespaceId(ns: string, id: string): string {
  return `${ns}_${id}`;
}

function sanitizePaintOrUrlAttr(
  reactAttr: string,
  val: string,
  ns: string,
): string | null {
  const trimmed = val.trim();
  if (!trimmed) return null;

  // Reject any external or scriptable URL scheme outright.
  const lower = trimmed.toLowerCase();
  if (
    lower.includes('javascript:') ||
    lower.includes('data:') ||
    lower.includes('http:') ||
    lower.includes('https:') ||
    lower.includes('//')
  ) {
    return null;
  }

  // Local `url(#id)` reference -> rewrite to namespaced ID.
  const urlMatch = trimmed.match(/^url\(\s*['"]?#([A-Za-z_][A-Za-z0-9_.-]*)['"]?\s*\)$/i);
  if (urlMatch) {
    return `url(#${namespaceId(ns, urlMatch[1])})`;
  }
  if (lower.includes('url(')) {
    return null;
  }

  if (reactAttr === 'fill' || reactAttr === 'stroke') {
    return SAFE_COLOR_VALUE_RE.test(trimmed) ? trimmed : null;
  }
  // clipPath / mask / filter / marker* only accept `none` or `url(#localId)`
  return lower === 'none' ? 'none' : null;
}

function sanitizeInlineStyle(raw: string): Record<string, string> | undefined {
  const out: Record<string, string> = {};
  let count = 0;
  for (const part of raw.split(';')) {
    const colon = part.indexOf(':');
    if (colon <= 0) continue;
    const prop = part.slice(0, colon).trim().toLowerCase();
    const val = part.slice(colon + 1).trim();
    const reactProp = SAFE_STYLE_PROPS.get(prop);
    if (!reactProp || !val) continue;
    if (/url\(|expression\(|javascript:/i.test(val)) continue;
    if (/^[a-zA-Z0-9.%+\-\s]+$/.test(val)) {
      out[reactProp] = val;
      count++;
    }
  }
  return count > 0 ? out : undefined;
}

function sanitizeAttrValue(
  reactAttr: string,
  rawValue: string,
  ns: string,
): string | null {
  const val = decodeXmlEntities(rawValue).trim();
  if (!val) return null;

  if (reactAttr === 'id') {
    return SAFE_ID_RE.test(val) ? namespaceId(ns, val) : null;
  }

  if (reactAttr === 'href') {
    const m = val.match(/^#([A-Za-z_][A-Za-z0-9_.-]*)$/);
    return m ? `#${namespaceId(ns, m[1])}` : null;
  }

  if (URL_REF_ATTRS.has(reactAttr)) {
    return sanitizePaintOrUrlAttr(reactAttr, val, ns);
  }

  if (reactAttr === 'd') {
    return isSafeSvgPath(val) ? val : null;
  }

  if (reactAttr === 'transform' || reactAttr === 'gradientTransform' || reactAttr === 'patternTransform') {
    return SAFE_TRANSFORM_FN_RE.test(val) ? val : null;
  }

  if (reactAttr === 'stopColor' || reactAttr === 'floodColor' || reactAttr === 'color') {
    return SAFE_COLOR_VALUE_RE.test(val) ? val : null;
  }

  if (reactAttr === 'fontFamily') {
    const cleaned = val.replace(/['"]/g, '').trim();
    if (!cleaned || !/^[A-Za-z0-9_,\-\s]+$/.test(cleaned)) return null;
    return cleaned.slice(0, 80);
  }

  // Block any dangerous substring in remaining scalar attributes.
  if (/javascript:|data:|url\(/i.test(val)) return null;
  return val.slice(0, 256);
}

/**
 * Parse and strictly sanitize a raw `<svg>...</svg>` string into a safe React-renderable AST.
 * Returns `null` if no root `<svg>` element is present.
 */
export function parseSafeSvg(source: string, namespace: string): SafeSvgElement | null {
  const ns = namespace.replace(/[^A-Za-z0-9_-]/g, '') || 'lui';
  const startIdx = source.search(/<svg[\s>]/i);
  if (startIdx === -1) return null;

  const input = source.slice(startIdx);
  const len = input.length;
  let i = 0;
  let nodeCount = 0;

  interface StackFrame {
    tagLower: string;
    element: SafeSvgElement | null; // null when inside a dropped subtree
    dropDepth: number;
  }

  const stack: StackFrame[] = [];
  let rootSvg: SafeSvgElement | null = null;

  const appendChild = (child: SafeSvgNode) => {
    for (let k = stack.length - 1; k >= 0; k--) {
      if (stack[k].dropDepth > 0) return;
      if (stack[k].element) {
        stack[k].element!.children.push(child);
        return;
      }
    }
  };

  while (i < len && nodeCount < MAX_NODES) {
    const lt = input.indexOf('<', i);
    if (lt === -1) {
      const tail = decodeXmlEntities(input.slice(i));
      if (tail.trim()) appendChild({ kind: 'text', text: tail });
      break;
    }

    if (lt > i) {
      const text = decodeXmlEntities(input.slice(i, lt));
      if (text.trim()) appendChild({ kind: 'text', text });
    }

    // Comment <!-- ... -->
    if (input.startsWith('<!--', lt)) {
      const end = input.indexOf('-->', lt + 4);
      if (end === -1) break;
      i = end + 3;
      continue;
    }

    // XML declaration / DOCTYPE / CDATA -> skip safely
    if (input.startsWith('<?', lt)) {
      const end = input.indexOf('?>', lt + 2);
      if (end === -1) break;
      i = end + 2;
      continue;
    }
    if (input.startsWith('<![CDATA[', lt)) {
      const end = input.indexOf(']]>', lt + 9);
      if (end === -1) break;
      i = end + 3;
      continue;
    }
    if (input.startsWith('<!', lt)) {
      const end = input.indexOf('>', lt + 2);
      if (end === -1) break;
      i = end + 1;
      continue;
    }

    // Closing tag </tag>
    if (input[lt + 1] === '/') {
      const gt = input.indexOf('>', lt + 2);
      if (gt === -1) break;
      const closeName = input.slice(lt + 2, gt).trim().toLowerCase();
      for (let k = stack.length - 1; k >= 0; k--) {
        if (stack[k].tagLower === closeName) {
          stack.length = k;
          break;
        }
      }
      i = gt + 1;
      continue;
    }

    // Opening tag <tag attr="val" ... [/]>
    let p = lt + 1;
    while (p < len && /[A-Za-z0-9:_-]/.test(input[p])) p++;
    const rawTag = input.slice(lt + 1, p);
    const tagLower = rawTag.toLowerCase();
    if (!rawTag) {
      i = lt + 1;
      continue;
    }

    const rawAttrs: Array<[string, string]> = [];
    let selfClosing = false;
    let foundClose = false;

    while (p < len) {
      while (p < len && /\s/.test(input[p])) p++;
      if (p >= len) break;
      if (input[p] === '>') {
        p++;
        foundClose = true;
        break;
      }
      if (input[p] === '/' && input[p + 1] === '>') {
        selfClosing = true;
        p += 2;
        foundClose = true;
        break;
      }

      // Attribute name
      const attrStart = p;
      while (p < len && /[A-Za-z0-9:_-]/.test(input[p])) p++;
      const attrName = input.slice(attrStart, p);
      if (!attrName) {
        p++;
        continue;
      }
      while (p < len && /\s/.test(input[p])) p++;

      let attrVal = '';
      if (input[p] === '=') {
        p++;
        while (p < len && /\s/.test(input[p])) p++;
        const q = input[p];
        if (q === '"' || q === "'") {
          p++;
          const valStart = p;
          while (p < len && input[p] !== q) p++;
          attrVal = input.slice(valStart, p);
          if (p < len && input[p] === q) p++;
        } else {
          const valStart = p;
          while (p < len && !/[\s/>]/.test(input[p])) p++;
          attrVal = input.slice(valStart, p);
        }
      }
      rawAttrs.push([attrName, attrVal]);
    }

    if (!foundClose) {
      // Truncated tag during live streaming — stop cleanly without corrupting prior elements.
      break;
    }
    i = p;

    const parentDrop = stack.length > 0 && stack[stack.length - 1].dropDepth > 0;
    const canonicalTag = ALLOWED_TAGS.get(tagLower);

    if (parentDrop || DROP_SUBTREE_TAGS.has(tagLower) || !canonicalTag || stack.length >= MAX_DEPTH) {
      if (!selfClosing) {
        stack.push({
          tagLower,
          element: null,
          dropDepth: parentDrop || DROP_SUBTREE_TAGS.has(tagLower) || !canonicalTag ? 1 : 0,
        });
      }
      continue;
    }

    const safeAttrs: Record<string, string> = {};
    let styleObj: Record<string, string> | undefined;
    let dataSet: string | undefined;
    let dataTip: string | undefined;
    let dataActive: boolean | undefined;

    for (const [k, v] of rawAttrs) {
      const kl = k.toLowerCase();
      if (kl.startsWith('on')) continue; // Hard block all event handler attributes.
      if (kl === 'data-set') {
        const cleaned = decodeXmlEntities(v).trim();
        if (cleaned) dataSet = cleaned;
        continue;
      }
      if (kl === 'data-tip' || kl === 'data-tooltip') {
        const cleaned = decodeXmlEntities(v).trim();
        if (cleaned) dataTip = cleaned;
        continue;
      }
      if (kl === 'data-active') {
        const cleaned = decodeXmlEntities(v).trim().toLowerCase();
        dataActive = cleaned === 'true' || cleaned === '1';
        continue;
      }
      if (kl === 'style') {
        styleObj = sanitizeInlineStyle(decodeXmlEntities(v));
        continue;
      }
      const reactAttr = ALLOWED_ATTRS.get(kl);
      if (!reactAttr) continue;
      const safeVal = sanitizeAttrValue(reactAttr, v, ns);
      if (safeVal !== null) {
        safeAttrs[reactAttr] = safeVal;
      }
    }

    const elem: SafeSvgElement = {
      kind: 'element',
      tag: canonicalTag,
      attrs: safeAttrs,
      ...(styleObj ? { style: styleObj } : {}),
      ...(dataSet ? { dataSet } : {}),
      ...(dataTip ? { dataTip } : {}),
      ...(dataActive !== undefined ? { dataActive } : {}),
      children: [],
    };
    nodeCount++;

    if (!rootSvg) {
      if (canonicalTag === 'svg') {
        rootSvg = elem;
        if (!selfClosing) {
          stack.push({ tagLower, element: elem, dropDepth: 0 });
        }
      }
      continue;
    }

    appendChild(elem);
    if (!selfClosing) {
      stack.push({ tagLower, element: elem, dropDepth: 0 });
    }
  }

  return rootSvg;
}

const FORBIDDEN_KEYS = new Set(['__proto__', 'prototype', 'constructor']);

/**
 * Parse a declarative `data-set` attribute into `(varName, nextValue)` updates against `env`.
 *
 * Supports:
 * - Semicolon/comma pairs: `"focus=wing; wing=toggle; level=3"`
 * - Colon pairs: `"focus:wing, pse:toggle"`
 * - JSON object: `'{"focus":"wing","pse":true}'`
 */
export function parseDataSetActions(
  raw: string,
  env: Record<string, unknown>,
): Array<[string, unknown]> {
  const trimmed = raw.trim();
  if (!trimmed) return [];

  const coerce = (key: string, valRaw: string): unknown => {
    const v = valRaw.trim();
    if (v === 'toggle') return !Boolean(env[key]);
    if (v === 'true') return true;
    if (v === 'false') return false;
    if (v === 'null') return null;
    if (
      (v.startsWith('"') && v.endsWith('"')) ||
      (v.startsWith("'") && v.endsWith("'"))
    ) {
      return v.slice(1, -1);
    }
    if (/^-?\d+(\.\d+)?$/.test(v)) {
      const n = Number(v);
      if (Number.isFinite(n)) return n;
    }
    return v;
  };

  if (trimmed.startsWith('{') && trimmed.endsWith('}')) {
    try {
      const parsed = JSON.parse(trimmed) as Record<string, unknown>;
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        const out: Array<[string, unknown]> = [];
        for (const [k, v] of Object.entries(parsed)) {
          const cleanKey = k.trim().replace(/^\$/, '');
          if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(cleanKey) || FORBIDDEN_KEYS.has(cleanKey)) continue;
          out.push([cleanKey, v === 'toggle' ? !Boolean(env[cleanKey]) : v]);
        }
        return out;
      }
    } catch {
      // Fall through to key=value parser
    }
  }

  const out: Array<[string, unknown]> = [];
  const parts = trimmed.split(/[;,]+/);
  for (const part of parts) {
    const seg = part.trim();
    if (!seg) continue;
    const sepIdx = seg.search(/[=:]/);
    if (sepIdx <= 0) continue;
    const key = seg.slice(0, sepIdx).trim().replace(/^\$/, '');
    if (!/^[A-Za-z_][A-Za-z0-9_]*$/.test(key) || FORBIDDEN_KEYS.has(key)) continue;
    const valRaw = seg.slice(sepIdx + 1);
    out.push([key, coerce(key, valRaw)]);
  }
  return out;
}
