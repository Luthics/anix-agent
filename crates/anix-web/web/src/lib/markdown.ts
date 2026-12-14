import DOMPurify from 'dompurify';
import hljs from 'highlight.js/lib/core';
import bash from 'highlight.js/lib/languages/bash';
import c from 'highlight.js/lib/languages/c';
import cpp from 'highlight.js/lib/languages/cpp';
import css from 'highlight.js/lib/languages/css';
import diff from 'highlight.js/lib/languages/diff';
import dockerfile from 'highlight.js/lib/languages/dockerfile';
import go from 'highlight.js/lib/languages/go';
import ini from 'highlight.js/lib/languages/ini';
import java from 'highlight.js/lib/languages/java';
import javascript from 'highlight.js/lib/languages/javascript';
import json from 'highlight.js/lib/languages/json';
import makefile from 'highlight.js/lib/languages/makefile';
import markdown from 'highlight.js/lib/languages/markdown';
import powershell from 'highlight.js/lib/languages/powershell';
import python from 'highlight.js/lib/languages/python';
import rust from 'highlight.js/lib/languages/rust';
import sql from 'highlight.js/lib/languages/sql';
import typescript from 'highlight.js/lib/languages/typescript';
import xml from 'highlight.js/lib/languages/xml';
import yaml from 'highlight.js/lib/languages/yaml';
import { Marked, Renderer, type TokenizerAndRendererExtension, type Tokens } from 'marked';
import { buildNodeFileTransferUrl, resolveMediaUrl } from '../api';
import { getLoadedKatex, renderKatexSync } from './richRender';

export interface MarkdownRenderContext {
  nodeId?: string | null;
  sessionId?: string | null;
}

let activeRenderContext: MarkdownRenderContext = {};

/**
 * Resolve a Markdown image `href` (relative workspace path like `.playwright-cli/page.png`,
 * absolute Unix/Windows path, `file://` URI, `/api/media/...`, or web URL) to a browser-loadable
 * URL. Local and relative paths route through the node's authenticated `/api/file?raw=true` endpoint.
 */
export function resolveMarkdownImageSrc(
  rawHref: string,
  ctx?: MarkdownRenderContext,
): string {
  const trimmed = (rawHref || '').trim();
  if (!trimmed) return '';
  if (/^(?:https?:|blob:)/i.test(trimmed)) return trimmed;
  if (/^data:image\//i.test(trimmed)) return trimmed;
  if (/^(?:javascript|vbscript|data|mailto):/i.test(trimmed)) return '';
  if (trimmed.startsWith('/api/media/')) {
    return resolveMediaUrl(trimmed, ctx?.nodeId ?? null);
  }
  if (/^\/api\/(?:nodes\/[^/]+\/api\/)?file\?/i.test(trimmed)) {
    return trimmed;
  }

  let candidate = trimmed;
  if (/^file:\/\//i.test(candidate)) {
    candidate = candidate.replace(/^file:\/\//i, '');
    if (/^localhost\//i.test(candidate)) {
      candidate = candidate.slice('localhost'.length);
    }
    if (/^\/[A-Za-z]:[\\/]/.test(candidate)) {
      candidate = candidate.slice(1);
    }
  }
  try {
    candidate = decodeURIComponent(candidate);
  } catch {
    // Keep raw path if not valid percent-encoding
  }
  if (!candidate) return '';
  return buildNodeFileTransferUrl(
    candidate,
    'raw',
    ctx?.nodeId ?? null,
    ctx?.sessionId ?? null,
  );
}

hljs.registerLanguage('bash', bash);
hljs.registerLanguage('sh', bash);
hljs.registerLanguage('shell', bash);
hljs.registerLanguage('zsh', bash);
hljs.registerLanguage('c', c);
hljs.registerLanguage('cpp', cpp);
hljs.registerLanguage('css', css);
hljs.registerLanguage('diff', diff);
hljs.registerLanguage('patch', diff);
hljs.registerLanguage('dockerfile', dockerfile);
hljs.registerLanguage('docker', dockerfile);
hljs.registerLanguage('go', go);
hljs.registerLanguage('ini', ini);
hljs.registerLanguage('toml', ini);
hljs.registerLanguage('java', java);
hljs.registerLanguage('javascript', javascript);
hljs.registerLanguage('js', javascript);
hljs.registerLanguage('jsx', javascript);
hljs.registerLanguage('json', json);
hljs.registerLanguage('makefile', makefile);
hljs.registerLanguage('make', makefile);
hljs.registerLanguage('markdown', markdown);
hljs.registerLanguage('md', markdown);
hljs.registerLanguage('powershell', powershell);
hljs.registerLanguage('ps1', powershell);
hljs.registerLanguage('python', python);
hljs.registerLanguage('py', python);
hljs.registerLanguage('rust', rust);
hljs.registerLanguage('rs', rust);
hljs.registerLanguage('sql', sql);
hljs.registerLanguage('typescript', typescript);
hljs.registerLanguage('ts', typescript);
hljs.registerLanguage('tsx', typescript);
hljs.registerLanguage('xml', xml);
hljs.registerLanguage('html', xml);
hljs.registerLanguage('vue', xml);
hljs.registerLanguage('yaml', yaml);
hljs.registerLanguage('yml', yaml);

function escapeHtml(s: string): string {
  return s
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

export interface ParsedLocalFileLink {
  path: string;
  lineStart?: number;
  lineEnd?: number;
}

const UNIX_LOCAL_PREFIXES = [
  '/Users/',
  '/home/',
  '/root/',
  '/data/',
  '/etc/',
  '/var/',
  '/tmp/',
  '/opt/',
  '/srv/',
  '/mnt/',
  '/Volumes/',
  '/Library/',
  '/private/',
  '/usr/',
  '/app/',
  '/workspace/',
  '/workspaces/',
];

/**
 * Detect local filesystem links emitted by AI agents (`agy` uses `file:///...#L10-L20`;
 * `codex` uses bare `/Users/.../file.rs:10` or `/Users/.../report.json`; Windows uses `C:\...`).
 * Returns `null` for normal web URLs (`http://`, `https://`, `mailto:`, `#anchor`, WebUI routes).
 */
export function parseLocalFileHref(rawHref: string): ParsedLocalFileLink | null {
  const trimmed = (rawHref || '').trim();
  if (!trimmed) return null;
  if (/^(?:https?|mailto|tel|vscode|cursor|data|javascript):/i.test(trimmed)) {
    return null;
  }

  let candidate = trimmed;
  let isExplicitFileScheme = false;
  if (/^file:\/\//i.test(candidate)) {
    isExplicitFileScheme = true;
    candidate = candidate.replace(/^file:\/\//i, '');
    // `file://localhost/Users/...`
    if (/^localhost\//i.test(candidate)) {
      candidate = candidate.slice('localhost'.length);
    }
    // `file:///C:/...` -> `C:/...`
    if (/^\/[A-Za-z]:[\\/]/.test(candidate)) {
      candidate = candidate.slice(1);
    }
  } else {
    const isUnixLocal = UNIX_LOCAL_PREFIXES.some((p) => candidate.startsWith(p));
    const isWinLocal = /^[A-Za-z]:[\\/]/.test(candidate);
    if (!isUnixLocal && !isWinLocal) {
      return null;
    }
  }

  let lineStart: number | undefined;
  let lineEnd: number | undefined;

  // 1. Parse GitHub/AGY `#L10` / `#L10-L20` / `#L10-20`
  const hashIdx = candidate.indexOf('#');
  if (hashIdx >= 0) {
    const hash = candidate.slice(hashIdx + 1);
    candidate = candidate.slice(0, hashIdx);
    const lm = /^L?(\d+)(?:-L?(\d+))?/i.exec(hash);
    if (lm) {
      lineStart = Number.parseInt(lm[1], 10);
      if (lm[2]) lineEnd = Number.parseInt(lm[2], 10);
    }
  }

  // 2. Parse Codex `:line` / `:line:col` / `:line-end` (preserving Windows `C:` drive prefix)
  if (lineStart === undefined) {
    const drivePrefixLen = /^[A-Za-z]:/.test(candidate) ? 2 : 0;
    const tail = candidate.slice(drivePrefixLen);
    const cm = /^(.*?):(\d+)(?:(?:-(\d+))|(?::\d+))?$/.exec(tail);
    if (cm && cm[1]) {
      candidate = candidate.slice(0, drivePrefixLen) + cm[1];
      lineStart = Number.parseInt(cm[2], 10);
      if (cm[3]) lineEnd = Number.parseInt(cm[3], 10);
    }
  }

  try {
    candidate = decodeURIComponent(candidate);
  } catch {
    // Keep undecoded path if percent sequence is literal
  }

  if (!candidate || (!isExplicitFileScheme && candidate.length < 3)) {
    return null;
  }
  return { path: candidate, lineStart, lineEnd };
}

/** Highlight code via our shared highlight.js instance for `FilePreviewModal`. */
export function highlightCodeHtml(code: string, lang?: string): string {
  const cleanLang = (lang || '').trim().toLowerCase();
  if (cleanLang && hljs.getLanguage(cleanLang)) {
    try {
      return hljs.highlight(code, { language: cleanLang, ignoreIllegals: true }).value;
    } catch {
      return escapeHtml(code);
    }
  }
  return escapeHtml(code);
}

function renderMathNode(expr: string, displayMode: boolean): string {
  const encoded = encodeURIComponent(expr);
  const tag = displayMode ? 'div' : 'span';
  const cls = displayMode ? 'dsw-math-block' : 'dsw-math-inline';
  const mode = displayMode ? 'block' : 'inline';
  const rendered = renderKatexSync(expr, displayMode);
  if (rendered !== null) {
    return `<${tag} class="${cls}" data-math-display="${mode}" data-math-src="${encoded}" data-math-rendered="1">${rendered}</${tag}>`;
  }
  return `<${tag} class="${cls}" data-math-display="${mode}" data-math-src="${encoded}"><code class="dsw-math-fallback">${escapeHtml(expr)}</code></${tag}>`;
}

// Block LaTeX math: `$$ ... $$` or `\[ ... \]`
const blockMathExtension: TokenizerAndRendererExtension = {
  name: 'blockMath',
  level: 'block',
  start(src: string) {
    const idx = src.search(/\$\$|\\\[/);
    return idx >= 0 ? idx : undefined;
  },
  tokenizer(src: string) {
    const dollarMatch = /^\$\$([\s\S]+?)\$\$(?:\n+|$)/.exec(src);
    if (dollarMatch) {
      const expr = dollarMatch[1].trim();
      if (expr) {
        return {
          type: 'blockMath',
          raw: dollarMatch[0],
          text: expr,
        };
      }
    }
    const bracketMatch = /^\\\[([\s\S]+?)\\\](?:\n+|$)/.exec(src);
    if (bracketMatch) {
      const expr = bracketMatch[1].trim();
      if (expr) {
        return {
          type: 'blockMath',
          raw: bracketMatch[0],
          text: expr,
        };
      }
    }
    return undefined;
  },
  renderer(token) {
    return renderMathNode(String(token.text ?? ''), true);
  },
};

// Inline LaTeX math: `$...$` (currency-safe), `$$...$$`, or `\(...\)`
const inlineMathExtension: TokenizerAndRendererExtension = {
  name: 'inlineMath',
  level: 'inline',
  start(src: string) {
    const idx = src.search(/\$|\\\(/);
    return idx >= 0 ? idx : undefined;
  },
  tokenizer(src: string) {
    const parenMatch = /^\\\((.+?)\\\)/.exec(src);
    if (parenMatch && !parenMatch[1].includes('\n')) {
      const expr = parenMatch[1].trim();
      if (expr) {
        return {
          type: 'inlineMath',
          raw: parenMatch[0],
          text: expr,
          display: false,
        };
      }
    }
    if (src.startsWith('$$')) {
      const ddMatch = /^\$\$([\s\S]+?)\$\$/.exec(src);
      if (ddMatch) {
        const expr = ddMatch[1].trim();
        if (expr) {
          return {
            type: 'inlineMath',
            raw: ddMatch[0],
            text: expr,
            display: true,
          };
        }
      }
      return undefined;
    }
    if (src.startsWith('$')) {
      const match = /^\$(?!\s)((?:\\.|[^$\\\n])+?)(?<!\s)\$(?!\d)/.exec(src);
      if (match) {
        const expr = match[1];
        if (!/^\d+(?:[.,]\d+)?$/.test(expr)) {
          return {
            type: 'inlineMath',
            raw: match[0],
            text: expr,
            display: false,
          };
        }
      }
    }
    return undefined;
  },
  renderer(token) {
    return renderMathNode(String(token.text ?? ''), Boolean(token.display));
  },
};

// Inline `==highlight==` -> `<mark>`
const highlightMarkExtension: TokenizerAndRendererExtension = {
  name: 'highlightMark',
  level: 'inline',
  start(src: string) {
    const idx = src.indexOf('==');
    return idx >= 0 ? idx : undefined;
  },
  tokenizer(src: string) {
    const match = /^==(?!\s)([^=\n]+?)(?<!\s)==/.exec(src);
    if (match) {
      return {
        type: 'highlightMark',
        raw: match[0],
        text: match[1],
      };
    }
    return undefined;
  },
  renderer(token) {
    return `<mark>${escapeHtml(String(token.text ?? ''))}</mark>`;
  },
};

const ALERT_KINDS: Record<string, { label: string; cls: string }> = {
  NOTE: { label: 'Note', cls: 'note' },
  TIP: { label: 'Tip', cls: 'tip' },
  IMPORTANT: { label: 'Important', cls: 'important' },
  WARNING: { label: 'Warning', cls: 'warning' },
  CAUTION: { label: 'Caution', cls: 'caution' },
};

/**
 * Detect Unicode terminal QR codes rendered with half-blocks (`█`, `▀`, `▄`, ` `) or
 * double-width full-blocks (`██`, `  `), and convert them into a crisp scannable vector SVG
 * (normalizing dark-terminal inverted polarity onto a clean white quiet zone).
 */
export function renderUnicodeQrSvg(raw: string): string | null {
  const allLines = raw.replace(/\r\n?/g, '\n').split('\n');
  let first = 0;
  while (first < allLines.length && allLines[first].trim() === '') first++;
  let last = allLines.length - 1;
  while (last >= first && allLines[last].trim() === '') last--;
  const lines = allLines.slice(first, last + 1);
  if (lines.length < 10 || lines.length > 120) return null;

  let minIndent = Infinity;
  for (const ln of lines) {
    if (!/^[\u2588\u2580\u2584 \u00a0]+$/.test(ln)) return null;
    const m = /^[ \u00a0]+/.exec(ln);
    minIndent = Math.min(minIndent, m ? m[0].length : 0);
  }
  const normalized = minIndent > 0 && Number.isFinite(minIndent)
    ? lines.map((ln) => ln.slice(minIndent))
    : lines;

  let hasFull = false;
  let hasHalf = false;
  let maxW = 0;
  for (const ln of normalized) {
    if (ln.length > maxW) maxW = ln.length;
    if (ln.includes('\u2588')) hasFull = true;
    if (ln.includes('\u2580') || ln.includes('\u2584')) hasHalf = true;
  }
  if (!hasFull || maxW < 21 || maxW > 200) return null;

  let grid: number[][] = [];
  let cols = 0;
  let rows = 0;

  if (hasHalf) {
    // Half-block mode: 1 char wide x 2 modules tall (`█`=1/1, `▀`=1/0, `▄`=0/1, ` `=0/0).
    cols = maxW;
    rows = normalized.length * 2;
    if (Math.abs(cols - rows) > 6) return null;
    for (const ln of normalized) {
      const topRow = new Array<number>(cols).fill(0);
      const botRow = new Array<number>(cols).fill(0);
      for (let x = 0; x < ln.length; x++) {
        const ch = ln[x];
        if (ch === '\u2588') {
          topRow[x] = 1;
          botRow[x] = 1;
        } else if (ch === '\u2580') {
          topRow[x] = 1;
        } else if (ch === '\u2584') {
          botRow[x] = 1;
        }
      }
      grid.push(topRow, botRow);
    }
  } else {
    // Double-width full-block mode: 2 chars wide (`██` / `  `) x 1 module tall.
    if (maxW % 2 !== 0) return null;
    cols = maxW / 2;
    rows = normalized.length;
    if (cols < 21 || Math.abs(cols - rows) > 4) return null;
    for (const ln of normalized) {
      const row = new Array<number>(cols).fill(0);
      for (let x = 0; x < cols; x++) {
        const a = ln[x * 2] ?? ' ';
        const b = ln[x * 2 + 1] ?? ' ';
        const aOne = a === '\u2588';
        const bOne = b === '\u2588';
        if (aOne !== bOne) return null;
        row[x] = aOne ? 1 : 0;
      }
      grid.push(row);
    }
  }

  // Trim any single blank bottom padding row produced by odd-sized QR codes in half-block mode
  // when the inverted quiet-zone border is `1` (`█` on top row, `▀` on last line).
  const countRowOnes = (r: number[]) => r.reduce((acc, v) => acc + v, 0);
  if (hasHalf && rows > cols && countRowOnes(grid[rows - 1]) === 0 && countRowOnes(grid[0]) > cols * 0.8) {
    grid = grid.slice(0, rows - 1);
    rows -= 1;
  }

  // Detect polarity from perimeter quiet zone: if perimeter is mostly `1`s, it's a dark-terminal
  // inverted QR (`1` = white background, `0` = black module).
  let borderTotal = 0;
  let borderOnes = 0;
  for (let x = 0; x < cols; x++) {
    borderTotal += 2;
    borderOnes += grid[0][x] + grid[rows - 1][x];
  }
  for (let y = 1; y < rows - 1; y++) {
    borderTotal += 2;
    borderOnes += grid[y][0] + grid[y][cols - 1];
  }
  const darkIsZero = borderTotal > 0 && borderOnes / borderTotal > 0.6;
  const darkVal = darkIsZero ? 0 : 1;

  // Trim excessive existing quiet zone so we render a clean uniform 2-module white border.
  let minX = cols;
  let maxX = -1;
  let minY = rows;
  let maxY = -1;
  for (let y = 0; y < rows; y++) {
    for (let x = 0; x < cols; x++) {
      if (grid[y][x] === darkVal) {
        if (x < minX) minX = x;
        if (x > maxX) maxX = x;
        if (y < minY) minY = y;
        if (y > maxY) maxY = y;
      }
    }
  }
  if (maxX < minX || maxY < minY) return null;
  const qrW = maxX - minX + 1;
  const qrH = maxY - minY + 1;
  if (qrW < 19 || qrH < 19 || Math.abs(qrW - qrH) > 2) return null;

  const pad = 2;
  const viewW = qrW + pad * 2;
  const viewH = qrH + pad * 2;
  const rects: string[] = [];
  for (let y = minY; y <= maxY; y++) {
    let x = minX;
    while (x <= maxX) {
      if (grid[y][x] !== darkVal) {
        x++;
        continue;
      }
      const start = x;
      while (x <= maxX && grid[y][x] === darkVal) x++;
      rects.push(
        `<rect x="${start - minX + pad}" y="${y - minY + pad}" width="${x - start}" height="1"/>`,
      );
    }
  }
  if (rects.length < 40) return null;
  return (
    `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${viewW} ${viewH}" shape-rendering="crispEdges" role="img" aria-label="QR Code">` +
    `<rect width="${viewW}" height="${viewH}" fill="#ffffff"/>` +
    `<g fill="#000000">${rects.join('')}</g>` +
    `</svg>`
  );
}

export function isBlockArtCode(text: string): boolean {
  const nonEmpty = text.split('\n').filter((l) => l.trim().length > 0);
  if (nonEmpty.length < 4) return false;
  let blockLines = 0;
  for (const ln of nonEmpty) {
    if (/[\u2580-\u259f]/.test(ln)) blockLines++;
  }
  return blockLines / nonEmpty.length >= 0.6;
}

const markedInstance = new Marked({
  gfm: true,
  breaks: true,
  renderer: {
    code({ text, lang }: { text: string; lang?: string }) {
      const cleanLang = (lang || '').trim().split(/\s+/)[0]?.toLowerCase() || '';
      const encoded = encodeURIComponent(text);

      if (cleanLang === 'mermaid') {
        return (
          `<div class="dsw-codeblock dsw-mermaid-wrap" data-mermaid-src="${encoded}">` +
          `<div class="dsw-codeblock-head">` +
          `<span class="dsw-codeblock-lang">mermaid</span>` +
          `<div class="dsw-codeblock-actions">` +
          `<button type="button" class="dsw-codeblock-copy" data-mermaid-toggle="1">Source</button>` +
          `<button type="button" class="dsw-codeblock-copy" data-mermaid-zoom="1">Expand</button>` +
          `<button type="button" class="dsw-codeblock-copy" data-copy-code="${encoded}">Copy</button>` +
          `</div>` +
          `</div>` +
          `<div class="dsw-mermaid-stage"></div>` +
          `<pre class="dsw-mermaid-fallback"><code class="hljs language-mermaid">${escapeHtml(text)}</code></pre>` +
          `</div>`
        );
      }

      if (!cleanLang || cleanLang === 'text' || cleanLang === 'txt' || cleanLang === 'qr' || cleanLang === 'ascii') {
        const qrSvg = renderUnicodeQrSvg(text);
        if (qrSvg) {
          return (
            `<div class="dsw-codeblock dsw-qr-wrap is-block-art">` +
            `<div class="dsw-codeblock-head">` +
            `<span class="dsw-codeblock-lang">qr</span>` +
            `<div class="dsw-codeblock-actions">` +
            `<button type="button" class="dsw-codeblock-copy" data-qr-toggle="1">Text</button>` +
            `<button type="button" class="dsw-codeblock-copy" data-copy-code="${encoded}">Copy</button>` +
            `</div>` +
            `</div>` +
            `<div class="dsw-qr-stage">${qrSvg}</div>` +
            `<pre class="dsw-qr-fallback"><code class="hljs language-text">${escapeHtml(text)}</code></pre>` +
            `</div>`
          );
        }
      }

      const highlighted = highlightCodeHtml(text, cleanLang);
      const label = cleanLang || 'text';
      const artCls = isBlockArtCode(text) ? ' is-block-art' : '';
      return (
        `<div class="dsw-codeblock${artCls}">` +
        `<div class="dsw-codeblock-head">` +
        `<span class="dsw-codeblock-lang">${escapeHtml(label)}</span>` +
        `<button type="button" class="dsw-codeblock-copy" data-copy-code="${encoded}">Copy</button>` +
        `</div>` +
        `<pre><code class="hljs language-${escapeHtml(label)}">${highlighted}</code></pre>` +
        `</div>`
      );
    },
    link({ href, title, text }: { href: string; title?: string | null; text: string }) {
      const local = parseLocalFileHref(href || '');
      if (local) {
        const lineBadge =
          local.lineStart !== undefined
            ? local.lineEnd && local.lineEnd !== local.lineStart
              ? `:${local.lineStart}-${local.lineEnd}`
              : `:${local.lineStart}`
            : '';
        // Avoid duplicating `:1122` when label already ends with the line number.
        const showBadge = lineBadge && !new RegExp(`(?::|#L)${local.lineStart}(?:-L?\\d+)?$`).test(text);
        const encPath = encodeURIComponent(local.path);
        const startAttr = local.lineStart !== undefined ? ` data-file-line-start="${local.lineStart}"` : '';
        const endAttr = local.lineEnd !== undefined ? ` data-file-line-end="${local.lineEnd}"` : '';
        const tooltip = escapeHtml(
          lineBadge ? `${local.path}${lineBadge}` : local.path,
        );
        return (
          `<button type="button" class="dsw-file-link" data-file-path="${encPath}"${startAttr}${endAttr} title="${tooltip}">` +
          `<span class="dsw-file-link-name">${text}</span>` +
          (showBadge ? `<span class="dsw-file-link-line">${lineBadge}</span>` : '') +
          `</button>`
        );
      }
      const safeHref = escapeHtml(href || '');
      const titleAttr = title ? ` title="${escapeHtml(title)}"` : '';
      return `<a href="${safeHref}"${titleAttr} target="_blank" rel="noopener noreferrer">${text}</a>`;
    },
    image({ href, title, text }: { href: string; title?: string | null; text: string }) {
      const resolved = resolveMarkdownImageSrc(href || '', activeRenderContext);
      if (!resolved) {
        return escapeHtml(text || '');
      }
      const altAttr = escapeHtml(text || '');
      const titleAttr = title ? ` title="${escapeHtml(title)}"` : '';
      return `<img src="${escapeHtml(resolved)}" alt="${altAttr}"${titleAttr} loading="lazy" />`;
    },
    table(this: Renderer, token: Tokens.Table) {
      const colCount = token.header.length;
      const visualLen = (raw: string): number => {
        const plain = raw
          .replace(/`([^`]+)`/g, '$1')
          .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
          .replace(/[*_~]+/g, '')
          .trim();
        let w = 0;
        for (const ch of plain) {
          const cp = ch.codePointAt(0) ?? 0;
          w += cp > 0x2e80 ? 1.8 : 1;
        }
        return w;
      };

      const colClasses: string[] = [];
      for (let c = 0; c < colCount; c++) {
        const hdrLen = visualLen(token.header[c]?.text ?? '');
        let maxBodyLen = 0;
        for (const row of token.rows) {
          const cellLen = visualLen(row[c]?.text ?? '');
          if (cellLen > maxBodyLen) maxBodyLen = cellLen;
        }
        const peak = Math.max(hdrLen, maxBodyLen);
        if (peak <= 18) {
          colClasses.push('anix-col-compact');
        } else if (peak <= 38) {
          colClasses.push('anix-col-medium');
        } else {
          colClasses.push('anix-col-prose');
        }
      }

      const alignAttr = (a: 'center' | 'left' | 'right' | null | undefined): string =>
        a ? ` style="text-align:${a}"` : '';

      const headCells = token.header
        .map((cell, idx) => {
          const content = this.parser.parseInline(cell.tokens);
          return `<th class="${colClasses[idx] || ''}"${alignAttr(token.align[idx])}>${content}</th>`;
        })
        .join('');

      const bodyRows = token.rows
        .map((row) => {
          const cells = row
            .map((cell, idx) => {
              const content = this.parser.parseInline(cell.tokens);
              return `<td class="${colClasses[idx] || ''}"${alignAttr(token.align[idx])}>${content}</td>`;
            })
            .join('');
          return `<tr>${cells}</tr>`;
        })
        .join('\n');

      const inner = `<table><thead><tr>${headCells}</tr></thead><tbody>${bodyRows}</tbody></table>`;
      return (
        `<div class="anix-table-wrap" data-cols="${colCount}">` +
        `<div class="anix-table-actions">` +
        `<button type="button" class="anix-table-btn anix-table-expand" data-expand-table="1" title="Expand wide table">Expand</button>` +
        `<button type="button" class="anix-table-btn" data-copy-table="1" title="Copy table as TSV">Copy</button>` +
        `</div>` +
        `<div class="anix-table-scroll">${inner}</div>` +
        `</div>`
      );
    },
    blockquote(this: Renderer, token: Tokens.Blockquote) {
      const body = this.parser.parse(token.tokens);
      const alertMatch = /^\s*<p>\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\](?:<br\s*\/?>|\s*)([\s\S]*)/i.exec(
        body,
      );
      if (alertMatch) {
        const meta = ALERT_KINDS[alertMatch[1].toUpperCase()];
        if (meta) {
          const rest = alertMatch[2];
          const content = rest.startsWith('</p>') ? rest.slice(4) : `<p>${rest}`;
          return (
            `<div class="dsw-alert dsw-alert-${meta.cls}">` +
            `<div class="dsw-alert-title">${meta.label}</div>` +
            `<div class="dsw-alert-body">${content}</div>` +
            `</div>`
          );
        }
      }
      return `<blockquote>\n${body}</blockquote>\n`;
    },
  },
});

markedInstance.use({
  extensions: [blockMathExtension, inlineMathExtension, highlightMarkExtension],
});

/**
 * Lightweight GFM footnote preprocessor (`[^id]` + `[^id]: text`), skipping fenced code blocks.
 */
export function preprocessFootnotes(source: string): { body: string; footnotesHtml: string } {
  if (!source.includes('[^')) {
    return { body: source, footnotesHtml: '' };
  }
  const lines = source.split('\n');
  const defs = new Map<string, string>();
  const kept: string[] = [];
  let inFence = false;
  for (const line of lines) {
    if (/^\s*```/.test(line)) {
      inFence = !inFence;
      kept.push(line);
      continue;
    }
    if (!inFence) {
      const m = /^\[\^([A-Za-z0-9_-]+)\]:\s*(.+)$/.exec(line);
      if (m) {
        defs.set(m[1], m[2].trim());
        continue;
      }
    }
    kept.push(line);
  }
  if (defs.size === 0) {
    return { body: source, footnotesHtml: '' };
  }
  const order: string[] = [];
  let inFence2 = false;
  const processed = kept
    .map((line) => {
      if (/^\s*```/.test(line)) {
        inFence2 = !inFence2;
        return line;
      }
      if (inFence2) return line;
      return line.replace(/\[\^([A-Za-z0-9_-]+)\]/g, (full, id: string) => {
        if (!defs.has(id)) return full;
        let idx = order.indexOf(id);
        if (idx < 0) {
          order.push(id);
          idx = order.length - 1;
        }
        return `<sup class="dsw-fn-ref" title="${escapeHtml(defs.get(id) ?? '')}">[${idx + 1}]</sup>`;
      });
    })
    .join('\n');

  if (order.length === 0) {
    return { body: source, footnotesHtml: '' };
  }
  const items = order
    .map((id, i) => `<li><span class="dsw-fn-num">[${i + 1}]</span> ${escapeHtml(defs.get(id) ?? '')}</li>`)
    .join('');
  return {
    body: processed,
    footnotesHtml: `<section class="dsw-footnotes"><ol>${items}</ol></section>`,
  };
}

const CACHE_LIMIT = 400;
const htmlCache = new Map<string, string>();

export function renderMarkdownHtml(
  source: string,
  isStreaming = false,
  ctx?: MarkdownRenderContext,
): string {
  if (!source) return '';
  const katexReady = getLoadedKatex() !== null;
  const ctxKey = `${ctx?.nodeId ?? ''}:${ctx?.sessionId ?? ''}`;
  const cacheKey = `${katexReady ? 'k1' : 'k0'}:${ctxKey}:${source}`;
  if (!isStreaming) {
    const cached = htmlCache.get(cacheKey);
    if (cached !== undefined) return cached;
  }
  const { body, footnotesHtml } = preprocessFootnotes(source);
  const prevCtx = activeRenderContext;
  activeRenderContext = ctx ?? {};
  let raw: string;
  try {
    raw = (markedInstance.parse(body, { async: false }) as string) + footnotesHtml;
  } finally {
    activeRenderContext = prevCtx;
  }
  const clean = DOMPurify.sanitize(raw, {
    USE_PROFILES: { html: true, mathMl: true, svg: true },
    ADD_TAGS: ['details', 'summary', 'mark', 'kbd', 'input'],
    ADD_ATTR: [
      'target',
      'rel',
      'open',
      'type',
      'checked',
      'disabled',
      'loading',
      'data-copy-code',
      'data-copy-table',
      'data-expand-table',
      'data-cols',
      'data-math-src',
      'data-math-display',
      'data-math-rendered',
      'data-mermaid-src',
      'data-mermaid-toggle',
      'data-mermaid-zoom',
      'data-qr-toggle',
      'data-file-path',
      'data-file-line-start',
      'data-file-line-end',
      'aria-hidden',
    ],
  });
  if (!isStreaming) {
    if (htmlCache.size >= CACHE_LIMIT) {
      const firstKey = htmlCache.keys().next().value;
      if (firstKey !== undefined) htmlCache.delete(firstKey);
    }
    htmlCache.set(cacheKey, clean);
  }
  return clean;
}
