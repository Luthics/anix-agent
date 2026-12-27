import type { AttentionKind, InstalledPluginDto } from '../types';

export type ParsedAttentionLogicalId =
  | { kind: 'bot'; botId: string }
  | { kind: 'plugin'; pluginId: string; itemId: string | null }
  | { kind: 'session'; sessionId: string };

export interface PluginDynamicAttention {
  pluginId: string;
  menuId?: string | null;
  itemId: string | null;
  title: string | null;
  kind: AttentionKind | null;
  active: boolean | null;
}

export type AttentionViewKind =
  | 'chat'
  | 'bots'
  | 'schedules'
  | 'hive'
  | 'plugin'
  | 'workflows'
  | 'tasks'
  | 'usage'
  | 'iot';

const VALID_ATTENTION_KINDS: ReadonlySet<AttentionKind> = new Set([
  'reading',
  'composing',
  'reviewing',
  'browsing',
]);

export function parseAttentionKind(raw: unknown): AttentionKind | null {
  if (typeof raw !== 'string') return null;
  const clean = raw.trim().toLowerCase() as AttentionKind;
  return VALID_ATTENTION_KINDS.has(clean) ? clean : null;
}

/**
 * Classify a logical Attention `session_id` into first-class Bot (`bot:<id>`),
 * Plugin (`plugin:<id>[:<itemId>]`), or regular Session (`s-...`).
 */
export function parseAttentionLogicalId(rawSessionId: string): ParsedAttentionLogicalId {
  const trimmed = rawSessionId.trim();
  if (trimmed.startsWith('bot:')) {
    const botId = trimmed.slice('bot:'.length).trim();
    if (botId) {
      return { kind: 'bot', botId };
    }
  }
  if (trimmed.startsWith('plugin:')) {
    const rest = trimmed.slice('plugin:'.length).trim();
    if (rest) {
      const colon = rest.indexOf(':');
      if (colon < 0) {
        return { kind: 'plugin', pluginId: rest, itemId: null };
      }
      const pluginId = rest.slice(0, colon).trim();
      const itemId = rest.slice(colon + 1).trim();
      if (pluginId) {
        return { kind: 'plugin', pluginId, itemId: itemId || null };
      }
    }
  }
  return { kind: 'session', sessionId: trimmed };
}

/** Format the logical Attention `session_id` for a Bot (stable across session roll-overs). */
export function formatBotAttentionId(botId: string): string {
  return `bot:${botId.trim()}`;
}

/** Format a clean display title for a Bot Attention span without duplicating `Bot · `. */
export function formatBotAttentionTitle(name: string, botId: string): string {
  const clean = (name || botId).trim() || botId;
  return clean.toLowerCase().startsWith('bot ·') ? clean : `Bot · ${clean}`;
}

/** Format the logical Attention `session_id` for a Plugin (with optional sub-item context). */
export function formatPluginAttentionId(pluginId: string, itemId?: string | null): string {
  const cleanPid = pluginId.trim();
  const cleanItem = itemId?.trim();
  return cleanItem ? `plugin:${cleanPid}:${cleanItem}` : `plugin:${cleanPid}`;
}

/**
 * Sanitize an incoming `postMessage({ type: 'anix:attention', ... })` payload from a same-origin
 * plugin iframe with strict whitelisting and length bounds.
 */
export function sanitizePluginAttentionMessage(
  payload: Record<string, unknown>,
): Omit<PluginDynamicAttention, 'pluginId' | 'menuId'> {
  let itemId: string | null = null;
  if (typeof payload.itemId === 'string') {
    const cleaned = payload.itemId
      .trim()
      .replace(/[\x00-\x1f\x7f]/g, '')
      .replace(/\s+/g, '-')
      .replace(/^\/+|\/+$/g, '')
      .slice(0, 64);
    if (cleaned && !cleaned.includes('..')) {
      itemId = cleaned;
    }
  }

  let title: string | null = null;
  if (typeof payload.title === 'string') {
    const cleaned = payload.title
      .replace(/[\x00-\x1f\x7f]/g, ' ')
      .replace(/\s+/g, ' ')
      .trim()
      .slice(0, 96);
    if (cleaned) {
      title = cleaned;
    }
  }

  const kind = parseAttentionKind(payload.kind);
  const active = typeof payload.active === 'boolean' ? payload.active : null;
  return { itemId, title, kind, active };
}

/**
 * Pure priority calculation for `useAttentionTracker`:
 * - `chat` & `bots`: `reviewing` (pending approval/request/question) > `composing` (typing <=10s) > `reading`
 * - `plugin`: explicit/iframe `composing` > plugin dynamic/static `kindOverride` > `browsing`
 * - other views (`schedules`, `hive`, `workflows`, `tasks`, `usage`, `iot`): `browsing`
 */
export function computeAttentionKind(params: {
  view: AttentionViewKind;
  hasPendingAction: boolean;
  isTyping: boolean;
  kindOverride?: AttentionKind | null;
}): AttentionKind {
  const { view, hasPendingAction, isTyping, kindOverride = null } = params;
  if (view === 'chat' || view === 'bots') {
    if (hasPendingAction) return 'reviewing';
    if (isTyping) return 'composing';
    return 'reading';
  }
  if (view === 'plugin') {
    if (kindOverride === 'composing' || isTyping) return 'composing';
    return kindOverride ?? 'browsing';
  }
  return 'browsing';
}

/**
 * Resolve a plugin Attention entry (`plugin:<pluginId>[:<itemId>]`) into concrete
 * `(pluginId, menuId, subpath)` navigation arguments for `onOpenPlugin`.
 */
export function resolvePluginAttentionNavigation(
  pluginId: string,
  itemId: string | null,
  installedPlugins: readonly InstalledPluginDto[] = [],
): { pluginId: string; menuId: string | null; subpath: string | null } {
  if (!itemId) {
    return { pluginId, menuId: null, subpath: null };
  }
  const plugin = installedPlugins.find((p) => p.id === pluginId);
  const menus = Array.isArray(plugin?.menus) && plugin.menus.length > 0 ? plugin.menus : null;
  if (menus) {
    if (menus.some((m) => m.id === itemId)) {
      return { pluginId, menuId: itemId, subpath: null };
    }
    const slashIdx = itemId.indexOf('/');
    if (slashIdx > 0) {
      const maybeMenu = itemId.slice(0, slashIdx);
      const rest = itemId.slice(slashIdx + 1);
      if (menus.some((m) => m.id === maybeMenu)) {
        return { pluginId, menuId: maybeMenu, subpath: rest || null };
      }
    }
  }
  return { pluginId, menuId: null, subpath: itemId };
}
