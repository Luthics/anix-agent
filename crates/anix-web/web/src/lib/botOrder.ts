import type { ClusterBotEntry } from '../hooks/useClusterBots';

export const BOT_ORDER_STORAGE_KEY = 'anix.bot_order.v1';
export const BOT_ORDER_STORE_NS = 'ui_prefs';
export const BOT_ORDER_STORE_KEY = 'bot_order';

export const IM_PINNED_STORAGE_KEY = 'anix.im_pinned.v1';
export const IM_PINNED_STORE_NS = 'ui_prefs';
export const IM_PINNED_STORE_KEY = 'im_pinned';

export interface PersistedBotOrderPayload {
  version: 1;
  order: string[];
  updated_at: string;
}

export interface PersistedImPinnedPayload {
  version: 1;
  pinned: string[];
  updated_at: string;
}

/**
 * Canonical cross-node identity key for persisting Bot roster ordering across devices
 * (`<canonicalHostNodeId>:<botId>`, e.g. `debian-dev:anix-agent`).
 *
 * Ensures the exact same key whether the browser connects directly to `debian-dev` or
 * views `debian-dev`'s bots via `cdn-01` / `luthicszhao-mb3`.
 */
export function canonicalBotOrderKey(
  entry: Pick<ClusterBotEntry, 'nodeId' | 'item'>,
): string {
  return `${entry.nodeId}:${entry.item.bot.id}`;
}

/**
 * Normalize a raw persisted bot order key, resolving legacy/unresolved local prefixes
 * (`local:` / `__local__:`) to the resolved `localGatewayId` when available.
 */
export function normalizeBotOrderKey(
  rawKey: unknown,
  localGatewayId?: string | null,
): string | null {
  if (typeof rawKey !== 'string') return null;
  const trimmed = rawKey.trim();
  const sep = trimmed.indexOf(':');
  if (sep <= 0 || sep >= trimmed.length - 1) return null;
  const rawNode = trimmed.slice(0, sep).trim();
  const botId = trimmed.slice(sep + 1).trim();
  if (!rawNode || !botId) return null;
  const resolvedLocal =
    localGatewayId && localGatewayId.trim() && localGatewayId !== 'local'
      ? localGatewayId.trim()
      : null;
  const node =
    (rawNode === 'local' || rawNode === '__local__') && resolvedLocal
      ? resolvedLocal
      : rawNode;
  return `${node}:${botId}`;
}

/**
 * Parse and deduplicate a persisted `ui_prefs/bot_order` value (either `{ version: 1, order: [...] }`
 * or a plain string array).
 */
export function parseBotOrderValue(
  raw: unknown,
  localGatewayId?: string | null,
): string[] {
  const arr = Array.isArray(raw)
    ? raw
    : raw && typeof raw === 'object' && Array.isArray((raw as { order?: unknown }).order)
      ? (raw as { order: unknown[] }).order
      : [];
  const seen = new Set<string>();
  const out: string[] = [];
  for (const item of arr) {
    const key = normalizeBotOrderKey(item, localGatewayId);
    if (!key || seen.has(key)) continue;
    seen.add(key);
    out.push(key);
  }
  return out;
}

export function buildBotOrderPayload(order: readonly string[]): PersistedBotOrderPayload {
  return {
    version: 1,
    order: parseBotOrderValue(order),
    updated_at: new Date().toISOString(),
  };
}

export function botOrdersEqual(a: readonly string[], b: readonly string[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

export function readLocalBotOrder(localGatewayId?: string | null): string[] {
  if (typeof window === 'undefined') return [];
  try {
    const raw = window.localStorage.getItem(BOT_ORDER_STORAGE_KEY);
    if (!raw) return [];
    return parseBotOrderValue(JSON.parse(raw), localGatewayId);
  } catch {
    return [];
  }
}

export function writeLocalBotOrder(order: readonly string[]): void {
  if (typeof window === 'undefined') return;
  try {
    window.localStorage.setItem(
      BOT_ORDER_STORAGE_KEY,
      JSON.stringify(buildBotOrderPayload(order)),
    );
  } catch {
    // ignore storage quota / private mode failures
  }
}

/**
 * Parse and deduplicate a persisted `ui_prefs/im_pinned` value (`{ version: 1, pinned: [...] }`,
 * `{ order: [...] }`, or plain `string[]`) covering Bots (`<node>:<botId>`), plugin conversations
 * (`<node>:conv:<plugin>:<id>`), and human sessions (`<node>:sess:<sid>`).
 */
export function parseImPinnedValue(
  raw: unknown,
  localGatewayId?: string | null,
): string[] {
  const arr = Array.isArray(raw)
    ? raw
    : raw && typeof raw === 'object' && Array.isArray((raw as { pinned?: unknown }).pinned)
      ? (raw as { pinned: unknown[] }).pinned
      : raw && typeof raw === 'object' && Array.isArray((raw as { order?: unknown }).order)
        ? (raw as { order: unknown[] }).order
        : [];
  const seen = new Set<string>();
  const out: string[] = [];
  for (const item of arr) {
    const key = normalizeBotOrderKey(item, localGatewayId);
    if (!key || seen.has(key)) continue;
    seen.add(key);
    out.push(key);
  }
  return out;
}

export function buildImPinnedPayload(pinned: readonly string[]): PersistedImPinnedPayload {
  return {
    version: 1,
    pinned: parseImPinnedValue(pinned),
    updated_at: new Date().toISOString(),
  };
}

export function readLocalImPinned(localGatewayId?: string | null): string[] {
  if (typeof window === 'undefined') return [];
  try {
    const raw = window.localStorage.getItem(IM_PINNED_STORAGE_KEY);
    if (!raw) return [];
    return parseImPinnedValue(JSON.parse(raw), localGatewayId);
  } catch {
    return [];
  }
}

export function writeLocalImPinned(pinned: readonly string[]): void {
  if (typeof window === 'undefined') return;
  try {
    window.localStorage.setItem(
      IM_PINNED_STORAGE_KEY,
      JSON.stringify(buildImPinnedPayload(pinned)),
    );
  } catch {
    // ignore storage quota / private mode failures
  }
}

/**
 * Toggle a conversation key inside the ordered `im_pinned` list.
 * Pinning inserts the conversation at the top of the pinned zone; unpinning removes it so it
 * naturally falls back into the time-sorted recent zone.
 */
export function toggleImPinnedKey(
  currentPinned: readonly string[],
  rawKey: string,
  localGatewayId?: string | null,
): { next: string[]; pinned: boolean } {
  const normalized = parseImPinnedValue(currentPinned, localGatewayId);
  const key = normalizeBotOrderKey(rawKey, localGatewayId);
  if (!key) {
    return { next: normalized, pinned: false };
  }
  if (normalized.includes(key)) {
    return {
      next: normalized.filter((k) => k !== key),
      pinned: false,
    };
  }
  return {
    next: [key, ...normalized],
    pinned: true,
  };
}

/**
 * Build the complete canonical global key list before applying a drag reorder:
 * preserves any persisted keys from currently offline nodes while appending all
 * currently visible/online cluster bots in their active rendered order.
 */
export function buildGlobalBotOrderKeys(
  persistedOrder: readonly string[],
  sortedClusterBots: readonly Pick<ClusterBotEntry, 'nodeId' | 'item'>[],
  localGatewayId?: string | null,
): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of persistedOrder) {
    const k = normalizeBotOrderKey(raw, localGatewayId);
    if (!k || seen.has(k)) continue;
    seen.add(k);
    out.push(k);
  }
  for (const entry of sortedClusterBots) {
    const k = canonicalBotOrderKey(entry);
    if (seen.has(k)) continue;
    seen.add(k);
    out.push(k);
  }
  return out;
}

/**
 * Reorder `fromKey` relative to `toKey` strictly within the slots currently occupied by
 * `visibleKeys` inside `allOrderedKeys`.
 *
 * When the Bot roster is filtered to a single node (`rosterNodeFilter !== null`) or when some
 * Hive peers are temporarily offline, every hidden/offline Bot remains pinned in its exact
 * global slot with zero collateral movement.
 */
export function reorderBotKeysWithinSubset(params: {
  allOrderedKeys: readonly string[];
  visibleKeys: readonly string[];
  fromKey: string;
  toKey: string;
  position: 'before' | 'after';
}): string[] {
  const { fromKey, toKey, position } = params;
  const base: string[] = [];
  const seenBase = new Set<string>();
  for (const k of params.allOrderedKeys) {
    if (!k || seenBase.has(k)) continue;
    seenBase.add(k);
    base.push(k);
  }
  for (const k of params.visibleKeys) {
    if (!k || seenBase.has(k)) continue;
    seenBase.add(k);
    base.push(k);
  }

  if (!fromKey || !toKey || fromKey === toKey) {
    return base;
  }

  const visibleSet = new Set(params.visibleKeys);
  if (!visibleSet.has(fromKey) || !visibleSet.has(toKey)) {
    return base;
  }

  const visibleIndices: number[] = [];
  const visibleSlice: string[] = [];
  for (let i = 0; i < base.length; i += 1) {
    if (visibleSet.has(base[i])) {
      visibleIndices.push(i);
      visibleSlice.push(base[i]);
    }
  }

  const fromIdx = visibleSlice.indexOf(fromKey);
  if (fromIdx < 0) return base;
  visibleSlice.splice(fromIdx, 1);

  const toIdx = visibleSlice.indexOf(toKey);
  if (toIdx < 0) return base;
  const insertAt = position === 'after' ? toIdx + 1 : toIdx;
  visibleSlice.splice(insertAt, 0, fromKey);

  const next = [...base];
  for (let i = 0; i < visibleIndices.length; i += 1) {
    next[visibleIndices[i]] = visibleSlice[i];
  }
  return next;
}
