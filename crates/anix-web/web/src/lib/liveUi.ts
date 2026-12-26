/**
 * Anix Live UI v1 — Streaming native Generative UI DSL parser and safe AST evaluator.
 *
 * Design principles:
 * - Zero raw HTML, zero `<iframe>`, zero `eval` / `new Function`, zero prototype access.
 * - Line-oriented, OpenUI-Lang-inspired declarative syntax inside `:::ui ... :::` blocks.
 * - Streaming-native: tolerates incomplete trailing lines/tokens, supports forward references
 *   between component bindings, and ignores `:::ui` inside fenced Markdown code blocks.
 * - Reactive local state (`$var = 100`) and derived formulas (`$total = $price * $qty`) with
 *   pure mathematical/formatting helpers and currency-safe `{expr}` string interpolation.
 */

export type MessageSegment =
  | { kind: 'markdown'; text: string }
  | { kind: 'ui'; source: string; closed: boolean; blockIndex: number };

export interface LiveUiArg {
  key?: string;
  value: LiveUiExpr;
}

export type LiveUiExpr =
  | { kind: 'null' }
  | { kind: 'bool'; value: boolean }
  | { kind: 'number'; value: number }
  | { kind: 'string'; value: string }
  | { kind: 'var'; name: string }
  | { kind: 'ref'; id: string }
  | { kind: 'call'; name: string; args: LiveUiArg[] }
  | { kind: 'array'; items: LiveUiExpr[] }
  | { kind: 'object'; entries: Array<{ key: string; value: LiveUiExpr }> }
  | { kind: 'unary'; op: '-' | '+' | '!'; expr: LiveUiExpr }
  | { kind: 'binary'; op: string; left: LiveUiExpr; right: LiveUiExpr }
  | { kind: 'ternary'; cond: LiveUiExpr; thenExpr: LiveUiExpr; elseExpr: LiveUiExpr }
  | { kind: 'index'; target: LiveUiExpr; index: LiveUiExpr }
  | { kind: 'member'; target: LiveUiExpr; prop: string };

export interface LiveUiVarDecl {
  name: string;
  expr: LiveUiExpr;
}

export interface LiveUiDocument {
  vars: Map<string, LiveUiVarDecl>;
  varOrder: string[];
  nodes: Map<string, LiveUiExpr>;
  nodeOrder: string[];
  rootIds: string[];
  incompleteTail: boolean;
  errors: string[];
}

export type LiveUiEnv = Record<string, unknown>;

const MAX_EVAL_DEPTH = 48;
const FORBIDDEN_PROPS = new Set(['__proto__', 'prototype', 'constructor']);

/**
 * Split an assistant message into alternating Markdown and `:::ui ... :::` segments.
 *
 * Ignores `:::ui` lines occurring inside fenced Markdown code blocks (``` or ~~~)
 * so code examples discussing the DSL never hijack rendering.
 */
export function splitMessageSegments(text: string): MessageSegment[] {
  if (!text || text.indexOf(':::') === -1) {
    return text ? [{ kind: 'markdown', text }] : [];
  }

  const lines = text.split('\n');
  const segments: MessageSegment[] = [];
  let mdBuf: string[] = [];
  let uiBuf: string[] = [];
  let inUi = false;
  let uiFenceLen = 3;
  let codeFenceChar: '`' | '~' | null = null;
  let codeFenceLen = 0;
  let blockIndex = 0;

  const flushMd = () => {
    if (mdBuf.length === 0) return;
    const joined = mdBuf.join('\n');
    if (joined.trim().length > 0) {
      segments.push({ kind: 'markdown', text: joined });
    }
    mdBuf = [];
  };

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const trimmed = line.trim();

    if (!inUi) {
      // Track Markdown code fences so `:::ui` inside ```markdown blocks stays literal code.
      const fenceMatch = trimmed.match(/^(`{3,}|~{3,})/);
      if (fenceMatch) {
        const ch = fenceMatch[1][0] as '`' | '~';
        const len = fenceMatch[1].length;
        if (codeFenceChar === null) {
          codeFenceChar = ch;
          codeFenceLen = len;
        } else if (codeFenceChar === ch && len >= codeFenceLen && trimmed === ch.repeat(len)) {
          codeFenceChar = null;
          codeFenceLen = 0;
        }
        mdBuf.push(line);
        continue;
      }

      if (codeFenceChar === null) {
        const uiOpen = trimmed.match(/^(:{3,})\s*ui(?:\s+.*)?$/i);
        if (uiOpen) {
          flushMd();
          inUi = true;
          uiFenceLen = uiOpen[1].length;
          uiBuf = [];
          continue;
        }
      }

      mdBuf.push(line);
    } else {
      const uiClose = trimmed.match(/^(:{3,})\s*$/);
      if (uiClose && uiClose[1].length >= uiFenceLen) {
        segments.push({
          kind: 'ui',
          source: uiBuf.join('\n'),
          closed: true,
          blockIndex: blockIndex++,
        });
        inUi = false;
        uiBuf = [];
      } else {
        uiBuf.push(line);
      }
    }
  }

  if (inUi) {
    segments.push({
      kind: 'ui',
      source: uiBuf.join('\n'),
      closed: false,
      blockIndex: blockIndex++,
    });
  } else {
    flushMd();
  }

  if (segments.length === 0 && text) {
    return [{ kind: 'markdown', text }];
  }
  return segments;
}

// ---------------------------------------------------------------------------
// Statement splitter (multi-line bracket-aware, streaming-tolerant)
// ---------------------------------------------------------------------------

interface SplitStatementsResult {
  statements: string[];
  incompleteTail: boolean;
  tailSource: string;
}

function splitStatements(source: string): SplitStatementsResult {
  const statements: string[] = [];
  let current = '';
  let depthParen = 0;
  let depthBracket = 0;
  let depthBrace = 0;
  let quote: '"' | "'" | '`' | null = null;
  let escaped = false;
  let inLineComment = false;

  const pushCurrent = () => {
    const trimmed = current.trim();
    if (trimmed.length > 0) {
      statements.push(trimmed);
    }
    current = '';
  };

  for (let i = 0; i < source.length; i++) {
    const ch = source[i];
    const next = i + 1 < source.length ? source[i + 1] : '';

    if (inLineComment) {
      if (ch === '\n') {
        inLineComment = false;
        if (depthParen === 0 && depthBracket === 0 && depthBrace === 0) {
          pushCurrent();
        } else {
          current += '\n';
        }
      }
      continue;
    }

    if (quote !== null) {
      current += ch;
      if (escaped) {
        escaped = false;
      } else if (ch === '\\') {
        escaped = true;
      } else if (ch === quote) {
        quote = null;
      }
      continue;
    }

    // Comments outside strings: `# ...` or `// ...`
    if (ch === '#' || (ch === '/' && next === '/')) {
      inLineComment = true;
      if (ch === '/') i++;
      continue;
    }

    if (ch === '"' || ch === "'" || ch === '`') {
      quote = ch;
      current += ch;
      continue;
    }

    if (ch === '(') depthParen++;
    else if (ch === ')') depthParen = Math.max(0, depthParen - 1);
    else if (ch === '[') depthBracket++;
    else if (ch === ']') depthBracket = Math.max(0, depthBracket - 1);
    else if (ch === '{') depthBrace++;
    else if (ch === '}') depthBrace = Math.max(0, depthBrace - 1);

    if ((ch === '\n' || ch === ';') && depthParen === 0 && depthBracket === 0 && depthBrace === 0) {
      pushCurrent();
      continue;
    }

    current += ch;
  }

  const unbalanced =
    quote !== null || depthParen > 0 || depthBracket > 0 || depthBrace > 0;
  if (unbalanced) {
    return { statements, incompleteTail: true, tailSource: current.trim() };
  }
  pushCurrent();
  return { statements, incompleteTail: false, tailSource: '' };
}

interface OpenDelimFrame {
  ch: '(' | '[' | '{';
  close: ')' | ']' | '}';
  isSvgCall: boolean;
  hasSvgArg: boolean;
  lastCommaPos: number;
}

/**
 * Recover a syntactically complete partial statement from an unbalanced streaming tail when
 * it contains an in-progress `Svg(...)` call (top-level `id = Svg(\`...`, standalone `Svg(\`...`,
 * or nested inside a layout container like `root = Card(body=[Svg(\`...`).
 *
 * This lets `LiveSvg` / `parseSafeSvg` render SVG elements progressively as tokens stream instead
 * of holding the entire canvas behind a skeleton until the closing backtick and `)`.
 */
function tryRecoverStreamingSvgTail(tailSource: string): string | null {
  const trimmed = tailSource.trim();
  if (!trimmed || !/\bsvg\s*\(/i.test(trimmed)) return null;

  const openDelims: OpenDelimFrame[] = [];
  let quote: '"' | "'" | '`' | null = null;
  let quoteStart = -1;
  let escaped = false;
  let inLineComment = false;
  let identBuf = '';
  let lastIdent = '';

  let lastCompletedSvgEnd = -1;
  let lastCompletedSvgClosers = '';

  for (let i = 0; i < trimmed.length; i++) {
    const ch = trimmed[i];
    const next = i + 1 < trimmed.length ? trimmed[i + 1] : '';

    if (inLineComment) {
      if (ch === '\n') inLineComment = false;
      continue;
    }

    if (quote !== null) {
      if (escaped) {
        escaped = false;
      } else if (ch === '\\') {
        escaped = true;
      } else if (ch === quote) {
        const content = trimmed.slice(quoteStart + 1, i);
        const top = openDelims[openDelims.length - 1];
        if (top && top.isSvgCall && /<svg\b/i.test(content)) {
          top.hasSvgArg = true;
        }
        quote = null;
        quoteStart = -1;
      }
      continue;
    }

    if (ch === '#' || (ch === '/' && next === '/')) {
      inLineComment = true;
      if (ch === '/') i++;
      identBuf = '';
      continue;
    }

    if (/[A-Za-z0-9_$]/.test(ch)) {
      identBuf += ch;
      continue;
    }

    if (identBuf.length > 0) {
      lastIdent = identBuf;
      identBuf = '';
    }

    if (ch === '"' || ch === "'" || ch === '`') {
      quote = ch;
      quoteStart = i;
      escaped = false;
      continue;
    }

    if (ch === '(' || ch === '[' || ch === '{') {
      const close: ')' | ']' | '}' = ch === '(' ? ')' : ch === '[' ? ']' : '}';
      const isSvgCall = ch === '(' && lastIdent.toLowerCase() === 'svg';
      openDelims.push({
        ch,
        close,
        isSvgCall,
        hasSvgArg: false,
        lastCommaPos: -1,
      });
      lastIdent = '';
      continue;
    }

    if (ch === ')' || ch === ']' || ch === '}') {
      const top = openDelims[openDelims.length - 1];
      if (top && top.close === ch) {
        openDelims.pop();
        if (top.isSvgCall && top.hasSvgArg) {
          lastCompletedSvgEnd = i + 1;
          lastCompletedSvgClosers = openDelims
            .slice()
            .reverse()
            .map((f) => f.close)
            .join('');
        }
      }
      lastIdent = '';
      continue;
    }

    if (ch === ',') {
      const top = openDelims[openDelims.length - 1];
      if (top && top.isSvgCall) {
        top.lastCommaPos = i;
      }
      lastIdent = '';
      continue;
    }

    if (!/\s/.test(ch)) {
      lastIdent = '';
    }
  }

  const closersFrom = (frames: OpenDelimFrame[]) =>
    frames
      .slice()
      .reverse()
      .map((f) => f.close)
      .join('');

  // Case 1: Actively streaming inside the SVG string argument of an open `Svg(...)` call.
  const topFrame = openDelims[openDelims.length - 1];
  if (quote !== null && topFrame && topFrame.isSvgCall) {
    const partialStr = trimmed.slice(quoteStart + 1);
    if (/<svg\b/i.test(partialStr)) {
      const safePrefix = escaped ? trimmed.slice(0, -1) : trimmed;
      return safePrefix + quote + closersFrom(openDelims);
    }
  }

  // Case 2a: The `<svg>` string already closed inside an open `Svg(...)` call and trailing
  // options (e.g. `, bg="dots", maxWidth=460`) are still streaming — avoid flashing to skeleton.
  for (let k = openDelims.length - 1; k >= 0; k--) {
    const frame = openDelims[k];
    if (frame.isSvgCall && frame.hasSvgArg) {
      const cut = frame.lastCommaPos >= 0 ? trimmed.slice(0, frame.lastCommaPos) : trimmed;
      return cut + closersFrom(openDelims.slice(0, k + 1));
    }
  }

  // Case 2b: A nested `Svg(...)` completed inside a larger wrapper statement (e.g. `Card(body=[...`)
  // while subsequent sibling elements are still streaming.
  if (lastCompletedSvgEnd > 0) {
    return trimmed.slice(0, lastCompletedSvgEnd) + lastCompletedSvgClosers;
  }

  return null;
}

// ---------------------------------------------------------------------------
// Tokenizer & Recursive-Descent Parser
// ---------------------------------------------------------------------------

type TokenKind =
  | 'ident'
  | 'var'
  | 'number'
  | 'string'
  | 'op'
  | 'punct'
  | 'eof';

interface Token {
  kind: TokenKind;
  value: string;
  pos: number;
}

const TWO_CHAR_OPS = new Set(['==', '!=', '<=', '>=', '&&', '||', '**']);
const ONE_CHAR_OPS = new Set(['+', '-', '*', '/', '%', '^', '<', '>', '!', '=', '?']);
const PUNCT_CHARS = new Set(['(', ')', '[', ']', '{', '}', ',', ':', '.']);

function tokenize(input: string): Token[] {
  const tokens: Token[] = [];
  let i = 0;
  const n = input.length;

  while (i < n) {
    const ch = input[i];
    if (ch === ' ' || ch === '\t' || ch === '\r' || ch === '\n') {
      i++;
      continue;
    }

    // String literal
    if (ch === '"' || ch === "'" || ch === '`') {
      const q = ch;
      const start = i;
      i++;
      let out = '';
      let closed = false;
      while (i < n) {
        const c = input[i];
        if (c === '\\' && i + 1 < n) {
          const esc = input[i + 1];
          if (esc === 'n') out += '\n';
          else if (esc === 't') out += '\t';
          else if (esc === 'r') out += '\r';
          else if (esc === '{' || esc === '}') out += '\\' + esc;
          else out += esc;
          i += 2;
          continue;
        }
        if (c === q) {
          closed = true;
          i++;
          break;
        }
        out += c;
        i++;
      }
      if (!closed) {
        throw new Error(`Unterminated string at ${start}`);
      }
      tokens.push({ kind: 'string', value: out, pos: start });
      continue;
    }

    // Variable: $ident
    if (ch === '$' && i + 1 < n && /[A-Za-z_]/.test(input[i + 1])) {
      const start = i;
      i++;
      while (i < n && /[A-Za-z0-9_]/.test(input[i])) i++;
      tokens.push({ kind: 'var', value: input.slice(start + 1, i), pos: start });
      continue;
    }

    // Number literal (supports underscores like 100_000 and decimals)
    if (/[0-9]/.test(ch) || (ch === '.' && i + 1 < n && /[0-9]/.test(input[i + 1]))) {
      const start = i;
      let hasDot = ch === '.';
      i++;
      while (i < n) {
        const c = input[i];
        if (/[0-9_]/.test(c)) {
          i++;
        } else if (c === '.' && !hasDot) {
          hasDot = true;
          i++;
        } else {
          break;
        }
      }
      // Scientific notation e.g. 1e6
      if (i < n && (input[i] === 'e' || input[i] === 'E')) {
        let j = i + 1;
        if (j < n && (input[j] === '+' || input[j] === '-')) j++;
        if (j < n && /[0-9]/.test(input[j])) {
          i = j + 1;
          while (i < n && /[0-9]/.test(input[i])) i++;
        }
      }
      tokens.push({
        kind: 'number',
        value: input.slice(start, i).replace(/_/g, ''),
        pos: start,
      });
      continue;
    }

    // Identifier (allow hyphens inside component/prop names only when not minus? Keep standard A-Za-z0-9_)
    if (/[A-Za-z_]/.test(ch)) {
      const start = i;
      i++;
      while (i < n && /[A-Za-z0-9_]/.test(input[i])) i++;
      tokens.push({ kind: 'ident', value: input.slice(start, i), pos: start });
      continue;
    }

    // Two-character operators
    if (i + 1 < n && TWO_CHAR_OPS.has(input.slice(i, i + 2))) {
      tokens.push({ kind: 'op', value: input.slice(i, i + 2), pos: i });
      i += 2;
      continue;
    }

    if (ONE_CHAR_OPS.has(ch)) {
      tokens.push({ kind: 'op', value: ch, pos: i });
      i++;
      continue;
    }

    if (PUNCT_CHARS.has(ch)) {
      tokens.push({ kind: 'punct', value: ch, pos: i });
      i++;
      continue;
    }

    throw new Error(`Unexpected character '${ch}' at ${i}`);
  }

  tokens.push({ kind: 'eof', value: '', pos: n });
  return tokens;
}

class Parser {
  private pos = 0;

  constructor(private readonly tokens: Token[]) {}

  private peek(offset = 0): Token {
    const idx = this.pos + offset;
    return idx < this.tokens.length ? this.tokens[idx] : this.tokens[this.tokens.length - 1];
  }

  private next(): Token {
    const tok = this.peek();
    if (this.pos < this.tokens.length - 1) this.pos++;
    return tok;
  }

  private match(kind: TokenKind, value?: string): boolean {
    const t = this.peek();
    if (t.kind !== kind) return false;
    if (value !== undefined && t.value !== value) return false;
    this.next();
    return true;
  }

  private expect(kind: TokenKind, value?: string): Token {
    const t = this.peek();
    if (t.kind !== kind || (value !== undefined && t.value !== value)) {
      throw new Error(`Expected ${value ?? kind}, got '${t.value || t.kind}'`);
    }
    return this.next();
  }

  parseExpression(): LiveUiExpr {
    const expr = this.parseTernary();
    if (this.peek().kind !== 'eof') {
      throw new Error(`Unexpected token '${this.peek().value}'`);
    }
    return expr;
  }

  private parseTernary(): LiveUiExpr {
    const cond = this.parseOr();
    if (this.match('op', '?')) {
      const thenExpr = this.parseTernary();
      this.expect('punct', ':');
      const elseExpr = this.parseTernary();
      return { kind: 'ternary', cond, thenExpr, elseExpr };
    }
    return cond;
  }

  private parseOr(): LiveUiExpr {
    let left = this.parseAnd();
    while (this.match('op', '||')) {
      const right = this.parseAnd();
      left = { kind: 'binary', op: '||', left, right };
    }
    return left;
  }

  private parseAnd(): LiveUiExpr {
    let left = this.parseEquality();
    while (this.match('op', '&&')) {
      const right = this.parseEquality();
      left = { kind: 'binary', op: '&&', left, right };
    }
    return left;
  }

  private parseEquality(): LiveUiExpr {
    let left = this.parseComparison();
    while (true) {
      const t = this.peek();
      if (t.kind === 'op' && (t.value === '==' || t.value === '!=')) {
        this.next();
        const right = this.parseComparison();
        left = { kind: 'binary', op: t.value, left, right };
      } else {
        break;
      }
    }
    return left;
  }

  private parseComparison(): LiveUiExpr {
    let left = this.parseAdditive();
    while (true) {
      const t = this.peek();
      if (
        t.kind === 'op' &&
        (t.value === '<' || t.value === '<=' || t.value === '>' || t.value === '>=')
      ) {
        this.next();
        const right = this.parseAdditive();
        left = { kind: 'binary', op: t.value, left, right };
      } else {
        break;
      }
    }
    return left;
  }

  private parseAdditive(): LiveUiExpr {
    let left = this.parseMultiplicative();
    while (true) {
      const t = this.peek();
      if (t.kind === 'op' && (t.value === '+' || t.value === '-')) {
        this.next();
        const right = this.parseMultiplicative();
        left = { kind: 'binary', op: t.value, left, right };
      } else {
        break;
      }
    }
    return left;
  }

  private parseMultiplicative(): LiveUiExpr {
    let left = this.parsePower();
    while (true) {
      const t = this.peek();
      if (t.kind === 'op' && (t.value === '*' || t.value === '/' || t.value === '%')) {
        this.next();
        const right = this.parsePower();
        left = { kind: 'binary', op: t.value, left, right };
      } else {
        break;
      }
    }
    return left;
  }

  private parsePower(): LiveUiExpr {
    const base = this.parseUnary();
    const t = this.peek();
    if (t.kind === 'op' && (t.value === '^' || t.value === '**')) {
      this.next();
      const exp = this.parsePower();
      return { kind: 'binary', op: '^', left: base, right: exp };
    }
    return base;
  }

  private parseUnary(): LiveUiExpr {
    const t = this.peek();
    if (t.kind === 'op' && (t.value === '-' || t.value === '+' || t.value === '!')) {
      this.next();
      return {
        kind: 'unary',
        op: t.value as '-' | '+' | '!',
        expr: this.parseUnary(),
      };
    }
    return this.parsePostfix();
  }

  private parsePostfix(): LiveUiExpr {
    let expr = this.parsePrimary();
    while (true) {
      if (this.match('punct', '[')) {
        const index = this.parseTernary();
        this.expect('punct', ']');
        expr = { kind: 'index', target: expr, index };
      } else if (this.match('punct', '.')) {
        const prop = this.expect('ident').value;
        expr = { kind: 'member', target: expr, prop };
      } else {
        break;
      }
    }
    return expr;
  }

  private parsePrimary(): LiveUiExpr {
    const t = this.peek();

    if (t.kind === 'number') {
      this.next();
      const num = Number(t.value);
      return { kind: 'number', value: Number.isFinite(num) ? num : 0 };
    }

    if (t.kind === 'string') {
      this.next();
      return { kind: 'string', value: t.value };
    }

    if (t.kind === 'var') {
      this.next();
      return { kind: 'var', name: t.value };
    }

    if (t.kind === 'ident') {
      this.next();
      if (t.value === 'true') return { kind: 'bool', value: true };
      if (t.value === 'false') return { kind: 'bool', value: false };
      if (t.value === 'null' || t.value === 'none') return { kind: 'null' };

      if (this.match('punct', '(')) {
        const args = this.parseCallArgs();
        return { kind: 'call', name: t.value, args };
      }
      return { kind: 'ref', id: t.value };
    }

    if (this.match('punct', '(')) {
      const inner = this.parseTernary();
      this.expect('punct', ')');
      return inner;
    }

    if (this.match('punct', '[')) {
      const items: LiveUiExpr[] = [];
      if (!this.match('punct', ']')) {
        while (true) {
          if (this.peek().kind === 'punct' && this.peek().value === ']') {
            this.next();
            break;
          }
          items.push(this.parseTernary());
          if (!this.match('punct', ',')) {
            this.expect('punct', ']');
            break;
          }
        }
      }
      return { kind: 'array', items };
    }

    if (this.match('punct', '{')) {
      const entries: Array<{ key: string; value: LiveUiExpr }> = [];
      if (!this.match('punct', '}')) {
        while (true) {
          if (this.peek().kind === 'punct' && this.peek().value === '}') {
            this.next();
            break;
          }
          const keyTok = this.peek();
          let key: string;
          if (keyTok.kind === 'ident' || keyTok.kind === 'string') {
            this.next();
            key = keyTok.value;
          } else {
            throw new Error(`Expected object key, got '${keyTok.value}'`);
          }
          if (!this.match('punct', ':')) {
            this.expect('op', '=');
          }
          const value = this.parseTernary();
          entries.push({ key, value });
          if (!this.match('punct', ',')) {
            this.expect('punct', '}');
            break;
          }
        }
      }
      return { kind: 'object', entries };
    }

    throw new Error(`Unexpected token '${t.value || t.kind}'`);
  }

  private parseCallArgs(): LiveUiArg[] {
    const args: LiveUiArg[] = [];
    if (this.match('punct', ')')) return args;
    while (true) {
      if (this.peek().kind === 'punct' && this.peek().value === ')') {
        this.next();
        break;
      }
      // Named argument `key = expr` (ensure it's `=` and not `==`)
      if (
        this.peek().kind === 'ident' &&
        this.peek(1).kind === 'op' &&
        this.peek(1).value === '='
      ) {
        const key = this.next().value;
        this.next(); // consume '='
        const value = this.parseTernary();
        args.push({ key, value });
      } else {
        const value = this.parseTernary();
        args.push({ value });
      }
      if (!this.match('punct', ',')) {
        this.expect('punct', ')');
        break;
      }
    }
    return args;
  }
}

export function parseExpression(source: string): LiveUiExpr {
  const tokens = tokenize(source);
  return new Parser(tokens).parseExpression();
}

function collectReferencedIds(expr: LiveUiExpr, out: Set<string>): void {
  switch (expr.kind) {
    case 'ref':
      out.add(expr.id);
      return;
    case 'call':
      for (const a of expr.args) collectReferencedIds(a.value, out);
      return;
    case 'array':
      for (const it of expr.items) collectReferencedIds(it, out);
      return;
    case 'object':
      for (const e of expr.entries) collectReferencedIds(e.value, out);
      return;
    case 'unary':
      collectReferencedIds(expr.expr, out);
      return;
    case 'binary':
      collectReferencedIds(expr.left, out);
      collectReferencedIds(expr.right, out);
      return;
    case 'ternary':
      collectReferencedIds(expr.cond, out);
      collectReferencedIds(expr.thenExpr, out);
      collectReferencedIds(expr.elseExpr, out);
      return;
    case 'index':
      collectReferencedIds(expr.target, out);
      collectReferencedIds(expr.index, out);
      return;
    case 'member':
      collectReferencedIds(expr.target, out);
      return;
    default:
      return;
  }
}

/**
 * Parse a `:::ui` block body into a Live UI document.
 *
 * Resilient to partial streaming lines and individual malformed statements:
 * valid statements continue rendering while broken lines are isolated in `errors`.
 */
export function parseLiveUi(source: string, isStreaming = false): LiveUiDocument {
  const vars = new Map<string, LiveUiVarDecl>();
  const varOrder: string[] = [];
  const nodes = new Map<string, LiveUiExpr>();
  const nodeOrder: string[] = [];
  const errors: string[] = [];

  const split = splitStatements(source);
  let incompleteTail = split.incompleteTail;
  const statements = split.statements.slice();
  if (isStreaming && split.incompleteTail && split.tailSource) {
    const recoveredSvg = tryRecoverStreamingSvgTail(split.tailSource);
    if (recoveredSvg) {
      statements.push(recoveredSvg);
    }
  }
  let syntheticIdx = 0;

  for (let i = 0; i < statements.length; i++) {
    const stmt = statements[i];
    const isLast = i === statements.length - 1;
    try {
      const tokens = tokenize(stmt);
      // Assignment: `$var = expr` or `id = expr`
      if (
        (tokens[0]?.kind === 'var' || tokens[0]?.kind === 'ident') &&
        tokens[1]?.kind === 'op' &&
        tokens[1]?.value === '='
      ) {
        const lhs = tokens[0];
        const rhsTokens = tokens.slice(2);
        if (rhsTokens.length <= 1) {
          if (isStreaming && isLast) {
            incompleteTail = true;
            continue;
          }
          throw new Error(`Missing right-hand side for '${lhs.value}'`);
        }
        const expr = new Parser(rhsTokens).parseExpression();
        if (lhs.kind === 'var') {
          if (!vars.has(lhs.value)) varOrder.push(lhs.value);
          vars.set(lhs.value, { name: lhs.value, expr });
        } else {
          if (!nodes.has(lhs.value)) nodeOrder.push(lhs.value);
          nodes.set(lhs.value, expr);
        }
      } else {
        // Standalone component expression without explicit `root =`
        const expr = new Parser(tokens).parseExpression();
        if (expr.kind === 'call') {
          const id = `__expr_${syntheticIdx++}`;
          nodeOrder.push(id);
          nodes.set(id, expr);
        } else if (isStreaming && isLast) {
          incompleteTail = true;
        }
      }
    } catch (err) {
      if (isStreaming && isLast) {
        incompleteTail = true;
      } else {
        errors.push(err instanceof Error ? err.message : String(err));
      }
    }
  }

  let rootIds: string[] = [];
  if (nodes.has('root')) {
    rootIds = ['root'];
  } else if (nodeOrder.length > 0) {
    const referenced = new Set<string>();
    for (const expr of nodes.values()) {
      collectReferencedIds(expr, referenced);
    }
    const unreferenced = nodeOrder.filter((id) => !referenced.has(id));
    rootIds = unreferenced.length > 0 ? unreferenced : [nodeOrder[0]];
  }

  return { vars, varOrder, nodes, nodeOrder, rootIds, incompleteTail, errors };
}

// ---------------------------------------------------------------------------
// Safe Pure Expression Evaluator & String Interpolation
// ---------------------------------------------------------------------------

function toNum(v: unknown): number {
  if (typeof v === 'number') return Number.isFinite(v) ? v : 0;
  if (typeof v === 'boolean') return v ? 1 : 0;
  if (typeof v === 'string') {
    const cleaned = v.replace(/,/g, '').trim();
    if (!cleaned) return 0;
    const n = Number(cleaned);
    return Number.isFinite(n) ? n : 0;
  }
  return 0;
}

function flattenNumbers(args: unknown[]): number[] {
  const out: number[] = [];
  for (const a of args) {
    if (Array.isArray(a)) {
      for (const item of a) out.push(toNum(item));
    } else if (a !== null && a !== undefined) {
      out.push(toNum(a));
    }
  }
  return out;
}

function formatNumber(val: unknown, digits?: unknown): string {
  const num = toNum(val);
  if (!Number.isFinite(num)) return '0';
  if (digits !== undefined && digits !== null) {
    const d = Math.max(0, Math.min(8, Math.round(toNum(digits))));
    return num.toLocaleString('en-US', {
      minimumFractionDigits: d,
      maximumFractionDigits: d,
    });
  }
  const hasFrac = Math.abs(num - Math.trunc(num)) > 1e-9;
  return num.toLocaleString('en-US', {
    minimumFractionDigits: 0,
    maximumFractionDigits: hasFrac ? 2 : 0,
  });
}

function callPureFunc(name: string, args: unknown[]): unknown {
  switch (name.toLowerCase()) {
    case 'round': {
      const n = toNum(args[0]);
      const d = args.length > 1 ? Math.max(0, Math.min(8, Math.round(toNum(args[1])))) : 0;
      const factor = Math.pow(10, d);
      const res = Math.round((n + Number.EPSILON) * factor) / factor;
      return Number.isFinite(res) ? res : 0;
    }
    case 'floor':
      return Math.floor(toNum(args[0]));
    case 'ceil':
      return Math.ceil(toNum(args[0]));
    case 'abs':
      return Math.abs(toNum(args[0]));
    case 'min': {
      const nums = flattenNumbers(args);
      return nums.length > 0 ? Math.min(...nums) : 0;
    }
    case 'max': {
      const nums = flattenNumbers(args);
      return nums.length > 0 ? Math.max(...nums) : 0;
    }
    case 'clamp': {
      const v = toNum(args[0]);
      const lo = toNum(args[1]);
      const hi = toNum(args[2]);
      return Math.min(Math.max(v, Math.min(lo, hi)), Math.max(lo, hi));
    }
    case 'pow': {
      const res = Math.pow(toNum(args[0]), toNum(args[1]));
      return Number.isFinite(res) ? res : 0;
    }
    case 'sqrt': {
      const v = toNum(args[0]);
      return v < 0 ? 0 : Math.sqrt(v);
    }
    case 'log': {
      const v = toNum(args[0]);
      return v <= 0 ? 0 : Math.log(v);
    }
    case 'exp': {
      const res = Math.exp(toNum(args[0]));
      return Number.isFinite(res) ? res : 0;
    }
    case 'sum': {
      return flattenNumbers(args).reduce((a, b) => a + b, 0);
    }
    case 'avg': {
      const nums = flattenNumbers(args);
      return nums.length > 0 ? nums.reduce((a, b) => a + b, 0) / nums.length : 0;
    }
    case 'count':
    case 'len': {
      const target = args[0];
      if (Array.isArray(target) || typeof target === 'string') return target.length;
      if (target && typeof target === 'object') return Object.keys(target).length;
      return 0;
    }
    case 'fmt':
    case 'format':
      return formatNumber(args[0], args[1]);
    case 'pct': {
      const part = toNum(args[0]);
      if (args.length === 1) {
        const val = Math.abs(part) <= 1 ? part * 100 : part;
        return `${formatNumber(val, 1)}%`;
      }
      const total = toNum(args[1]);
      const digits = args.length > 2 ? args[2] : 1;
      if (total === 0) return '0%';
      return `${formatNumber((part / total) * 100, digits)}%`;
    }
    case 'if':
      return args[0] ? args[1] : args[2];
    case 'str':
      return args[0] === null || args[0] === undefined ? '' : String(args[0]);
    case 'num':
      return toNum(args[0]);
    case 'upper':
      return String(args[0] ?? '').toUpperCase();
    case 'lower':
      return String(args[0] ?? '').toLowerCase();
    case 'join': {
      const arr = Array.isArray(args[0]) ? args[0] : [];
      const sep = args.length > 1 ? String(args[1] ?? '') : ', ';
      return arr.map((v) => String(v ?? '')).join(sep);
    }
    // Trigonometry & geometry helpers for parametric Scene diagrams
    case 'pi':
      return Math.PI;
    case 'rad':
      return (toNum(args[0]) * Math.PI) / 180;
    case 'deg':
      return (toNum(args[0]) * 180) / Math.PI;
    case 'sin':
      return Math.sin(toNum(args[0]));
    case 'cos':
      return Math.cos(toNum(args[0]));
    case 'tan': {
      const res = Math.tan(toNum(args[0]));
      return Number.isFinite(res) ? Math.max(-1e6, Math.min(1e6, res)) : 0;
    }
    case 'sind':
      return Math.sin((toNum(args[0]) * Math.PI) / 180);
    case 'cosd':
      return Math.cos((toNum(args[0]) * Math.PI) / 180);
    case 'tand': {
      const res = Math.tan((toNum(args[0]) * Math.PI) / 180);
      return Number.isFinite(res) ? Math.max(-1e6, Math.min(1e6, res)) : 0;
    }
    case 'asin':
      return Math.asin(Math.max(-1, Math.min(1, toNum(args[0]))));
    case 'acos':
      return Math.acos(Math.max(-1, Math.min(1, toNum(args[0]))));
    case 'atan':
      return Math.atan(toNum(args[0]));
    case 'atan2':
      return Math.atan2(toNum(args[0]), toNum(args[1]));
    case 'hypot':
      return Math.hypot(toNum(args[0]), toNum(args[1]));
    case 'lerp': {
      const a = toNum(args[0]);
      const b = toNum(args[1]);
      const t = toNum(args[2]);
      return a + (b - a) * t;
    }
    case 'sign':
      return Math.sign(toNum(args[0]));
    case 'range': {
      const MAX_ITEMS = 120;
      let start = 0;
      let end = 0;
      let step = 1;
      if (args.length === 1) {
        end = Math.trunc(toNum(args[0]));
      } else if (args.length >= 2) {
        start = toNum(args[0]);
        end = toNum(args[1]);
        if (args.length >= 3) step = toNum(args[2]);
      }
      if (step === 0) return [];
      const out: number[] = [];
      if (step > 0) {
        for (let v = start; v < end && out.length < MAX_ITEMS; v += step) {
          out.push(Number(v.toFixed(8)));
        }
      } else {
        for (let v = start; v > end && out.length < MAX_ITEMS; v += step) {
          out.push(Number(v.toFixed(8)));
        }
      }
      return out;
    }
    default:
      return undefined;
  }
}

export function interpolateString(template: string, env: LiveUiEnv, depth = 0): string {
  if (!template.includes('{') || depth > MAX_EVAL_DEPTH) return template;

  let out = '';
  let i = 0;
  const n = template.length;

  while (i < n) {
    // Escaped braces `\{` or `\}`
    if (template[i] === '\\' && i + 1 < n && (template[i + 1] === '{' || template[i + 1] === '}')) {
      out += template[i + 1];
      i += 2;
      continue;
    }

    // Check for `{...}` (also detecting JS-style `${ident}` where ident has no `$` prefix)
    if (template[i] === '{') {
      let braceDepth = 1;
      let j = i + 1;
      let innerQuote: '"' | "'" | null = null;
      while (j < n && braceDepth > 0) {
        const c = template[j];
        if (innerQuote) {
          if (c === '\\') {
            j += 2;
            continue;
          }
          if (c === innerQuote) innerQuote = null;
        } else {
          if (c === '"' || c === "'") innerQuote = c;
          else if (c === '{') braceDepth++;
          else if (c === '}') braceDepth--;
        }
        j++;
      }
      if (braceDepth === 0) {
        const inner = template.slice(i + 1, j - 1).trim();
        if (inner.length > 0) {
          try {
            const ast = parseExpression(inner);
            // If immediately preceded by `$` and inner is a bare ident matching a `$var`
            // (JS template habit like "Total: ${total}"), consume the preceding `$`.
            if (
              ast.kind === 'ref' &&
              out.endsWith('$') &&
              Object.prototype.hasOwnProperty.call(env, ast.id)
            ) {
              out = out.slice(0, -1);
              const val = env[ast.id];
              out += val === null || val === undefined ? '' : String(val);
              i = j;
              continue;
            }
            const val = evalExpr(ast, env, depth + 1);
            if (val !== undefined) {
              out += val === null ? '' : String(val);
              i = j;
              continue;
            }
          } catch {
            // Not a valid expression — preserve literal `{...}` verbatim.
          }
        }
      }
    }

    out += template[i];
    i++;
  }

  return out;
}

/**
 * Safely evaluate a parsed Live UI AST expression against `env`.
 * Never uses `eval` / `Function` and never traverses prototype properties.
 */
export function evalExpr(expr: LiveUiExpr, env: LiveUiEnv, depth = 0): unknown {
  if (depth > MAX_EVAL_DEPTH) return undefined;

  switch (expr.kind) {
    case 'null':
      return null;
    case 'bool':
      return expr.value;
    case 'number':
      return expr.value;
    case 'string':
      return interpolateString(expr.value, env, depth + 1);
    case 'var':
      return Object.prototype.hasOwnProperty.call(env, expr.name) ? env[expr.name] : undefined;
    case 'ref':
      if (expr.id === 'PI') return Math.PI;
      if (expr.id === 'E') return Math.E;
      // Unresolved identifier in scalar expression context: return undefined (component renderer resolves refs via doc.nodes).
      return undefined;
    case 'array':
      return expr.items.map((it) => evalExpr(it, env, depth + 1));
    case 'object': {
      const obj: Record<string, unknown> = Object.create(null);
      for (const entry of expr.entries) {
        if (FORBIDDEN_PROPS.has(entry.key)) continue;
        obj[entry.key] = evalExpr(entry.value, env, depth + 1);
      }
      return obj;
    }
    case 'unary': {
      const v = evalExpr(expr.expr, env, depth + 1);
      if (expr.op === '-') return -toNum(v);
      if (expr.op === '+') return toNum(v);
      return !v;
    }
    case 'binary': {
      if (expr.op === '&&') {
        const l = evalExpr(expr.left, env, depth + 1);
        return l ? evalExpr(expr.right, env, depth + 1) : l;
      }
      if (expr.op === '||') {
        const l = evalExpr(expr.left, env, depth + 1);
        return l ? l : evalExpr(expr.right, env, depth + 1);
      }
      const l = evalExpr(expr.left, env, depth + 1);
      const r = evalExpr(expr.right, env, depth + 1);
      switch (expr.op) {
        case '+':
          if (typeof l === 'string' || typeof r === 'string') {
            return String(l ?? '') + String(r ?? '');
          }
          return toNum(l) + toNum(r);
        case '-':
          return toNum(l) - toNum(r);
        case '*':
          return toNum(l) * toNum(r);
        case '/': {
          const denom = toNum(r);
          if (denom === 0) return 0;
          const res = toNum(l) / denom;
          return Number.isFinite(res) ? res : 0;
        }
        case '%': {
          const denom = toNum(r);
          if (denom === 0) return 0;
          return toNum(l) % denom;
        }
        case '^':
        case '**': {
          const res = Math.pow(toNum(l), toNum(r));
          return Number.isFinite(res) ? res : 0;
        }
        case '==':
          return l === r || (typeof l === 'number' && typeof r === 'number' && l === r);
        case '!=':
          return l !== r;
        case '<':
          return toNum(l) < toNum(r);
        case '<=':
          return toNum(l) <= toNum(r);
        case '>':
          return toNum(l) > toNum(r);
        case '>=':
          return toNum(l) >= toNum(r);
        default:
          return undefined;
      }
    }
    case 'ternary': {
      const cond = evalExpr(expr.cond, env, depth + 1);
      return evalExpr(cond ? expr.thenExpr : expr.elseExpr, env, depth + 1);
    }
    case 'index': {
      const target = evalExpr(expr.target, env, depth + 1);
      const idx = evalExpr(expr.index, env, depth + 1);
      if (Array.isArray(target)) {
        const i = Math.trunc(toNum(idx));
        return i >= 0 && i < target.length ? target[i] : undefined;
      }
      if (target && typeof target === 'object') {
        const key = String(idx ?? '');
        if (FORBIDDEN_PROPS.has(key)) return undefined;
        return Object.prototype.hasOwnProperty.call(target, key)
          ? (target as Record<string, unknown>)[key]
          : undefined;
      }
      return undefined;
    }
    case 'member': {
      if (FORBIDDEN_PROPS.has(expr.prop)) return undefined;
      const target = evalExpr(expr.target, env, depth + 1);
      if (Array.isArray(target) || typeof target === 'string') {
        if (expr.prop === 'length') return target.length;
        return undefined;
      }
      if (target && typeof target === 'object') {
        return Object.prototype.hasOwnProperty.call(target, expr.prop)
          ? (target as Record<string, unknown>)[expr.prop]
          : undefined;
      }
      return undefined;
    }
    case 'call': {
      const evaluatedArgs = expr.args.map((a) => evalExpr(a.value, env, depth + 1));
      return callPureFunc(expr.name, evaluatedArgs);
    }
  }
}

/**
 * Evaluate all `$var` declarations in `doc` with user interactive overrides applied.
 * Runs two passes so forward-referenced derived formulas resolve deterministically.
 */
export function evaluateDocumentVars(
  doc: LiveUiDocument,
  userOverrides: LiveUiEnv,
): LiveUiEnv {
  const env: LiveUiEnv = Object.create(null);

  // Seed user overrides first so derived formulas immediately react to interactive controls.
  for (const key of Object.keys(userOverrides)) {
    if (!FORBIDDEN_PROPS.has(key)) {
      env[key] = userOverrides[key];
    }
  }

  for (let pass = 0; pass < 2; pass++) {
    for (const name of doc.varOrder) {
      if (FORBIDDEN_PROPS.has(name)) continue;
      if (Object.prototype.hasOwnProperty.call(userOverrides, name)) {
        env[name] = userOverrides[name];
        continue;
      }
      const decl = doc.vars.get(name);
      if (!decl) continue;
      const val = evalExpr(decl.expr, env, 0);
      if (val !== undefined) {
        env[name] = val;
      }
    }
  }

  return env;
}

/**
 * Extract the bound `$var` name from a raw AST expression (supports `$foo`, `"$foo"`, or `"foo"`).
 */
export function extractBoundVarName(expr: LiveUiExpr | undefined): string | null {
  if (!expr) return null;
  if (expr.kind === 'var') return FORBIDDEN_PROPS.has(expr.name) ? null : expr.name;
  if (expr.kind === 'string') {
    const cleaned = expr.value.trim().replace(/^\$/, '');
    if (/^[A-Za-z_][A-Za-z0-9_]*$/.test(cleaned) && !FORBIDDEN_PROPS.has(cleaned)) {
      return cleaned;
    }
  }
  if (expr.kind === 'ref' && !FORBIDDEN_PROPS.has(expr.id)) {
    return expr.id;
  }
  return null;
}

const SAFE_SVG_PATH_RE = /^[0-9eE.+\-,\sMmLlHhVvCcSsQqTtAaZz]+$/;
const SAFE_CSS_COLOR_RE =
  /^(#[0-9a-fA-F]{3,8}|rgba?\(\s*[0-9.%\s,/]+\)|hsla?\(\s*[0-9.%\s,/degturnrad]+\))$/;

/** Validate an SVG `path` `d` string contains only vector geometry commands & numbers. */
export function isSafeSvgPath(d: string): boolean {
  const trimmed = d.trim();
  return trimmed.length > 0 && trimmed.length <= 4096 && SAFE_SVG_PATH_RE.test(trimmed);
}

/** Validate a literal CSS color string (hex/rgb/rgba/hsl/hsla) without `url()` or injections. */
export function isSafeCssColor(color: string): boolean {
  const trimmed = color.trim();
  return trimmed.length > 0 && trimmed.length <= 64 && SAFE_CSS_COLOR_RE.test(trimmed);
}

export interface ParsedCallArgs {
  positional: LiveUiExpr[];
  named: Map<string, LiveUiExpr>;
}

export function splitCallArgs(args: LiveUiArg[]): ParsedCallArgs {
  const positional: LiveUiExpr[] = [];
  const named = new Map<string, LiveUiExpr>();
  for (const a of args) {
    if (a.key) {
      named.set(a.key.toLowerCase(), a.value);
    } else {
      positional.push(a.value);
    }
  }
  if (positional.length === 1 && positional[0].kind === 'object' && named.size === 0) {
    for (const entry of positional[0].entries) {
      named.set(entry.key.toLowerCase(), entry.value);
    }
  }
  return { positional, named };
}

export function pickArg(
  parsed: ParsedCallArgs,
  keys: string[],
  posIndex?: number,
): LiveUiExpr | undefined {
  for (const k of keys) {
    const found = parsed.named.get(k.toLowerCase());
    if (found) return found;
  }
  if (posIndex !== undefined && posIndex < parsed.positional.length) {
    return parsed.positional[posIndex];
  }
  return undefined;
}

export function extractChildExprs(expr: LiveUiExpr | undefined): LiveUiExpr[] {
  if (!expr) return [];
  if (expr.kind === 'array') return expr.items;
  return [expr];
}

export function asNum(v: unknown, fallback: number): number {
  if (typeof v === 'number' && Number.isFinite(v)) return v;
  if (typeof v === 'string') {
    const n = Number(v.replace(/,/g, '').trim());
    if (Number.isFinite(n)) return n;
  }
  return fallback;
}

export function asStr(v: unknown, fallback = ''): string {
  if (v === null || v === undefined) return fallback;
  return String(v);
}

export function asBool(v: unknown, fallback = false): boolean {
  if (typeof v === 'boolean') return v;
  if (typeof v === 'number') return v !== 0;
  if (typeof v === 'string') {
    const s = v.trim().toLowerCase();
    if (s === 'true' || s === 'yes' || s === '1') return true;
    if (s === 'false' || s === 'no' || s === '0') return false;
  }
  return fallback;
}
