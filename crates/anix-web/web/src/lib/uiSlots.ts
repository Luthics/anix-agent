import type {
  InstalledPluginDto,
  PluginComposerActionSlotDto,
  PluginComposerFileIngestSlotDto,
  PluginComposerSlashSlotDto,
  PluginStatusBarSlotDto,
} from '../types';

export type SlotViewKind =
  | 'chat'
  | 'bots'
  | 'conversation'
  | 'schedules'
  | 'hive'
  | 'workflows'
  | 'tasks'
  | 'usage'
  | 'plugin';

export interface SlotWhenContext {
  view: SlotViewKind;
  isMobile?: boolean;
  hasSession?: boolean;
  hasBot?: boolean;
}

export interface ResolvedComposerAction {
  key: string;
  plugin: InstalledPluginDto;
  action: PluginComposerActionSlotDto;
}

export interface ResolvedComposerSlash {
  key: string;
  plugin: InstalledPluginDto;
  slash: PluginComposerSlashSlotDto;
}

export interface ResolvedStatusBarPlugin {
  plugin: InstalledPluginDto;
  slot: PluginStatusBarSlotDto;
}

export interface MatchedFileIngestPlugin {
  plugin: InstalledPluginDto;
  slot: PluginComposerFileIngestSlotDto;
  mode: 'intercept' | 'mirror';
}

const SAFE_PLUGIN_ID_RE = /^[a-z0-9][a-z0-9._-]{0,63}$/i;
const FORBIDDEN_HOST_PREFIXES = ['/api', '/plugins', '/auth', '/ws', '/nodes', '/eidren-api'];
const ALLOWED_IFRAME_FEATURES = new Set(['microphone', 'clipboard-write']);

export function isSafePluginId(pluginId: string): boolean {
  const clean = pluginId.trim();
  if (!SAFE_PLUGIN_ID_RE.test(clean)) return false;
  if (clean.includes('..') || clean.startsWith('.') || clean.endsWith('.')) return false;
  return true;
}

function hasEncodedTraversal(lower: string): boolean {
  return lower.includes('%2e') || lower.includes('%2f') || lower.includes('%5c');
}

function hasControlChar(s: string): boolean {
  for (let i = 0; i < s.length; i += 1) {
    const code = s.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) return true;
  }
  return false;
}

/**
 * Evaluate a declarative VS Code-style `when` expression against the current UI context.
 *
 * Supported tokens: `all`, `bots`, `chat`, `conversations`, `mobile`, `desktop`,
 * `session`, `bot`, or any exact view name (`schedules`, `hive`, `workflows`, `tasks`,
 * `usage`, `plugin`). Supports `!` negation, `&&`, `||`, and parentheses `(...)`.
 * Unknown tokens fail closed (`false`).
 */
export function evaluateSlotWhen(
  when: string | null | undefined,
  ctx: SlotWhenContext,
): boolean {
  const raw = (when ?? '').trim();
  if (!raw || raw.toLowerCase() === 'all') return true;

  type Tok =
    | { kind: 'or' }
    | { kind: 'and' }
    | { kind: 'not' }
    | { kind: 'lparen' }
    | { kind: 'rparen' }
    | { kind: 'ident'; value: string };

  const tokens: Tok[] = [];
  let i = 0;
  while (i < raw.length) {
    const ch = raw[i];
    if (/\s/.test(ch)) {
      i += 1;
      continue;
    }
    if (ch === '|' && raw[i + 1] === '|') {
      tokens.push({ kind: 'or' });
      i += 2;
      continue;
    }
    if (ch === '&' && raw[i + 1] === '&') {
      tokens.push({ kind: 'and' });
      i += 2;
      continue;
    }
    if (ch === '!') {
      tokens.push({ kind: 'not' });
      i += 1;
      continue;
    }
    if (ch === '(') {
      tokens.push({ kind: 'lparen' });
      i += 1;
      continue;
    }
    if (ch === ')') {
      tokens.push({ kind: 'rparen' });
      i += 1;
      continue;
    }
    if (/[a-zA-Z0-9_:-]/.test(ch)) {
      let j = i;
      while (j < raw.length && /[a-zA-Z0-9_:-]/.test(raw[j])) j += 1;
      tokens.push({ kind: 'ident', value: raw.slice(i, j).toLowerCase() });
      i = j;
      continue;
    }
    // Invalid syntax -> fail closed.
    return false;
  }

  if (tokens.length === 0) return true;

  const evalAtom = (atom: string): boolean => {
    switch (atom) {
      case 'all':
      case 'true':
        return true;
      case 'none':
      case 'false':
        return false;
      case 'bots':
        return ctx.view === 'bots';
      case 'chat':
        return ctx.view === 'chat';
      case 'conversations':
        return ctx.view === 'bots' || ctx.view === 'chat' || ctx.view === 'conversation';
      case 'conversation':
        return ctx.view === 'conversation';
      case 'mobile':
        return Boolean(ctx.isMobile);
      case 'desktop':
        return !ctx.isMobile;
      case 'session':
        return Boolean(ctx.hasSession);
      case 'bot':
        return Boolean(ctx.hasBot);
      case 'schedules':
      case 'hive':
      case 'workflows':
      case 'tasks':
      case 'usage':
      case 'plugin':
        return ctx.view === atom;
      default:
        return false;
    }
  };

  let pos = 0;
  let invalid = false;

  const parseOr = (): boolean => {
    let left = parseAnd();
    while (pos < tokens.length && tokens[pos].kind === 'or') {
      pos += 1;
      const right = parseAnd();
      left = left || right;
    }
    return left;
  };

  const parseAnd = (): boolean => {
    let left = parseUnary();
    while (pos < tokens.length && tokens[pos].kind === 'and') {
      pos += 1;
      const right = parseUnary();
      left = left && right;
    }
    return left;
  };

  const parseUnary = (): boolean => {
    if (pos < tokens.length && tokens[pos].kind === 'not') {
      pos += 1;
      return !parseUnary();
    }
    return parsePrimary();
  };

  const parsePrimary = (): boolean => {
    if (pos >= tokens.length) {
      invalid = true;
      return false;
    }
    const tok = tokens[pos];
    if (tok.kind === 'lparen') {
      pos += 1;
      const inner = parseOr();
      if (pos >= tokens.length || tokens[pos].kind !== 'rparen') {
        invalid = true;
        return false;
      }
      pos += 1;
      return inner;
    }
    if (tok.kind === 'ident') {
      pos += 1;
      return evalAtom(tok.value);
    }
    invalid = true;
    return false;
  };

  const result = parseOr();
  if (invalid || pos !== tokens.length) return false;
  return result;
}

/**
 * Resolve a plugin service relative path strictly inside `/api/plugins/<pluginId>/service/...`.
 *
 * Rejects absolute URLs (`http://`, `https://`, `//`), path traversal (`..`, `.`, `%2e`, `%2f`),
 * and any host/cross-plugin path (`/api/...`, `/plugins/...`, `/auth/...`, `/ws/...`, `/nodes/...`).
 */
export function resolvePluginServiceUrl(
  pluginId: string,
  relativePath: string | null | undefined,
  hostNodeId?: string | null,
): string | null {
  if (!isSafePluginId(pluginId)) return null;
  const clean = (relativePath ?? '').trim();
  if (!clean || clean.length > 240) return null;
  if (hasControlChar(clean) || /\s/.test(clean) || clean.includes('\\') || clean.includes('#')) {
    return null;
  }
  const lower = clean.toLowerCase();
  if (
    lower.startsWith('//') ||
    lower.includes('://') ||
    lower.startsWith('http:') ||
    lower.startsWith('https:') ||
    lower.startsWith('javascript:') ||
    lower.startsWith('data:') ||
    clean.includes('..') ||
    hasEncodedTraversal(lower)
  ) {
    return null;
  }

  const qIdx = clean.indexOf('?');
  const pathPart = qIdx >= 0 ? clean.slice(0, qIdx) : clean;
  const queryPart = qIdx >= 0 ? clean.slice(qIdx) : '';
  if (pathPart.includes(':') || pathPart.includes('//')) return null;

  const normalizedPath = pathPart.startsWith('/') ? pathPart : `/${pathPart}`;
  const lowerPath = normalizedPath.toLowerCase();
  for (const forbidden of FORBIDDEN_HOST_PREFIXES) {
    if (lowerPath === forbidden || lowerPath.startsWith(`${forbidden}/`)) {
      return null;
    }
  }
  const segs = normalizedPath.split('/');
  for (const seg of segs) {
    if (seg === '.' || seg === '..') return null;
  }

  const prefix = hostNodeId ? `/api/nodes/${encodeURIComponent(hostNodeId)}` : '';
  return `${prefix}/api/plugins/${encodeURIComponent(pluginId.trim())}/service${normalizedPath}${queryPart}`;
}

/**
 * Resolve a relative plugin UI asset path strictly inside `/plugins/<pluginId>/...`.
 */
export function resolvePluginAssetUrl(
  pluginId: string,
  entryPath: string | null | undefined,
  hostNodeId?: string | null,
  query?: Record<string, string | null | undefined>,
): string | null {
  if (!isSafePluginId(pluginId)) return null;
  const clean = (entryPath ?? '').trim();
  if (!clean || clean.length > 240) return null;
  if (
    hasControlChar(clean) ||
    clean.startsWith('/') ||
    clean.startsWith('//') ||
    clean.includes('\\') ||
    clean.includes('?') ||
    clean.includes('#') ||
    clean.includes('..')
  ) {
    return null;
  }
  const lower = clean.toLowerCase();
  if (
    lower.includes('://') ||
    lower.startsWith('http:') ||
    lower.startsWith('https:') ||
    lower.startsWith('javascript:') ||
    lower.startsWith('data:') ||
    hasEncodedTraversal(lower)
  ) {
    return null;
  }

  const rawSegs = clean.split('/');
  const encodedSegs: string[] = [];
  for (const seg of rawSegs) {
    if (!seg || seg === '.' || seg === '..') return null;
    encodedSegs.push(encodeURIComponent(seg));
  }
  if (encodedSegs.length === 0) return null;

  const prefix = hostNodeId ? `/api/nodes/${encodeURIComponent(hostNodeId)}` : '';
  let url = `${prefix}/plugins/${encodeURIComponent(pluginId.trim())}/${encodedSegs.join('/')}`;
  if (query) {
    const qs = new URLSearchParams();
    for (const [k, v] of Object.entries(query)) {
      if (v !== null && v !== undefined && v !== '') {
        qs.set(k, v);
      }
    }
    const qStr = qs.toString();
    if (qStr) url += `?${qStr}`;
  }
  return url;
}

/**
 * Validate a same-origin internal UI route (`/...`, no `//`, no `..`, not `/api`, `/ws`, `/auth`).
 */
export function validateInternalNavigatePath(rawPath: string | null | undefined): string | null {
  const clean = (rawPath ?? '').trim();
  if (!clean || clean.length > 240) return null;
  if (
    hasControlChar(clean) ||
    /\s/.test(clean) ||
    !clean.startsWith('/') ||
    clean.startsWith('//') ||
    clean.includes('\\') ||
    clean.includes('..')
  ) {
    return null;
  }
  const lower = clean.toLowerCase();
  if (lower.includes('://') || hasEncodedTraversal(lower)) return null;
  const pathOnly = lower.split(/[?#]/, 1)[0] ?? lower;
  if (
    pathOnly.includes('//') ||
    pathOnly === '/api' ||
    pathOnly.startsWith('/api/') ||
    pathOnly === '/ws' ||
    pathOnly.startsWith('/ws/') ||
    pathOnly === '/auth' ||
    pathOnly.startsWith('/auth/')
  ) {
    return null;
  }
  return clean;
}

/**
 * Partition composer actions for mobile: pinned actions remain on the main row, while unpinned
 * actions collapse cleanly into the mobile `+` / actions menu.
 */
export function partitionComposerActionsForMobile<
  T extends { action: Pick<PluginComposerActionSlotDto, 'mobile_pinned'> },
>(actions: readonly T[]): { pinned: T[]; overflow: T[] } {
  const pinned: T[] = [];
  const overflow: T[] = [];
  for (const item of actions) {
    if (item.action.mobile_pinned === true) {
      pinned.push(item);
    } else {
      overflow.push(item);
    }
  }
  return { pinned, overflow };
}

/**
 * Build a strictly allowlisted iframe `allow` attribute from declared slot permissions.
 * Only `microphone` and `clipboard-write` are ever forwarded.
 */
export function buildIframeAllowAttr(
  permissions: readonly string[] | null | undefined,
): string {
  if (!permissions || permissions.length === 0) return '';
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of permissions) {
    const clean = raw.trim().toLowerCase();
    if (ALLOWED_IFRAME_FEATURES.has(clean) && !seen.has(clean)) {
      seen.add(clean);
      out.push(clean);
    }
  }
  return out.join('; ');
}

export function matchesFileAcceptPattern(
  file: { name: string; type: string },
  rawPattern: string,
): boolean {
  const pat = rawPattern.trim().toLowerCase();
  if (!pat) return false;
  if (pat === '*' || pat === '*/*') return true;
  const mime = (file.type || '').trim().toLowerCase();
  const name = (file.name || '').trim().toLowerCase();
  if (pat.startsWith('.')) {
    return name.endsWith(pat);
  }
  if (pat.endsWith('/*')) {
    const prefix = pat.slice(0, -1); // includes trailing `/`
    return mime.startsWith(prefix);
  }
  return mime === pat;
}

/**
 * Deterministic first-match lookup for `ui_slots.composer_file_ingest`.
 */
export function matchFileIngestPlugin(
  plugins: readonly InstalledPluginDto[],
  file: { name: string; type: string },
  ctx: SlotWhenContext,
): MatchedFileIngestPlugin | null {
  for (const plugin of plugins) {
    const slot = plugin.ui_slots?.composer_file_ingest;
    if (!slot) continue;
    if (!evaluateSlotWhen(slot.when, ctx)) continue;
    if (!resolvePluginServiceUrl(plugin.id, slot.endpoint)) continue;
    const patterns = Array.isArray(slot.accept) && slot.accept.length > 0 ? slot.accept : ['*'];
    if (patterns.some((pat) => matchesFileAcceptPattern(file, pat))) {
      return {
        plugin,
        slot,
        mode: slot.mode === 'mirror' ? 'mirror' : 'intercept',
      };
    }
  }
  return null;
}

/**
 * Compute `<input type="file" accept="...">` for Composer:
 * - Returns `'image/*'` when no plugin declares an active `composer_file_ingest` slot.
 * - Returns `undefined` (all file types) when any active ingest plugin accepts wildcard (`*` or wildcard MIME).
 * - Otherwise merges `'image/*'` with declared MIME types and file extensions.
 */
export function computeComposerAcceptAttr(
  plugins: readonly InstalledPluginDto[],
  ctx: SlotWhenContext,
): string | undefined {
  const activeSlots: PluginComposerFileIngestSlotDto[] = [];
  for (const plugin of plugins) {
    const slot = plugin.ui_slots?.composer_file_ingest;
    if (!slot) continue;
    if (!evaluateSlotWhen(slot.when, ctx)) continue;
    if (!resolvePluginServiceUrl(plugin.id, slot.endpoint)) continue;
    activeSlots.push(slot);
  }
  if (activeSlots.length === 0) return 'image/*';

  const merged = new Set<string>(['image/*']);
  for (const slot of activeSlots) {
    const patterns = Array.isArray(slot.accept) && slot.accept.length > 0 ? slot.accept : ['*'];
    for (const raw of patterns) {
      const pat = raw.trim().toLowerCase();
      if (!pat) continue;
      if (pat === '*' || pat === '*/*') return undefined;
      merged.add(pat);
    }
  }
  return Array.from(merged).join(',');
}

/**
 * Collect all active, path-validated `composer_actions` matching `ctx`.
 */
export function collectComposerActions(
  plugins: readonly InstalledPluginDto[],
  ctx: SlotWhenContext,
): ResolvedComposerAction[] {
  const out: ResolvedComposerAction[] = [];
  for (const plugin of plugins) {
    const list = plugin.ui_slots?.composer_actions;
    if (!Array.isArray(list) || list.length === 0) continue;
    for (const action of list) {
      if (!evaluateSlotWhen(action.when, ctx)) continue;
      if (action.kind === 'post') {
        if (!resolvePluginServiceUrl(plugin.id, action.endpoint)) continue;
      } else if (action.kind === 'popover_iframe') {
        if (!resolvePluginAssetUrl(plugin.id, action.entry_path)) continue;
      } else if (action.kind === 'navigate') {
        const hasPath = Boolean(validateInternalNavigatePath(action.path));
        const hasMenu = Boolean(action.menu_id && action.menu_id.trim());
        if (!hasPath && !hasMenu) continue;
      } else {
        continue;
      }
      out.push({
        key: `${plugin.id}:${action.id}`,
        plugin,
        action,
      });
    }
  }
  return out;
}

/**
 * Collect all active, path-validated `composer_slash` commands matching `ctx`.
 */
export function collectComposerSlashCommands(
  plugins: readonly InstalledPluginDto[],
  ctx: SlotWhenContext,
): ResolvedComposerSlash[] {
  const out: ResolvedComposerSlash[] = [];
  for (const plugin of plugins) {
    const list = plugin.ui_slots?.composer_slash;
    if (!Array.isArray(list) || list.length === 0) continue;
    for (const slash of list) {
      if (!evaluateSlotWhen(slash.when, ctx)) continue;
      if (!resolvePluginServiceUrl(plugin.id, slash.endpoint)) continue;
      const cmd = slash.command.trim().toLowerCase();
      if (!cmd.startsWith('/') || cmd.length < 2) continue;
      out.push({
        key: `${plugin.id}:${cmd}`,
        plugin,
        slash: { ...slash, command: cmd },
      });
    }
  }
  return out;
}

/**
 * Collect all active, path-validated `status_bar` plugins matching `ctx`.
 */
export function collectStatusBarPlugins(
  plugins: readonly InstalledPluginDto[],
  ctx: SlotWhenContext,
): ResolvedStatusBarPlugin[] {
  const out: ResolvedStatusBarPlugin[] = [];
  for (const plugin of plugins) {
    const slot = plugin.ui_slots?.status_bar;
    if (!slot) continue;
    if (!evaluateSlotWhen(slot.when, ctx)) continue;
    if (!resolvePluginServiceUrl(plugin.id, slot.path)) continue;
    out.push({ plugin, slot });
  }
  return out;
}
