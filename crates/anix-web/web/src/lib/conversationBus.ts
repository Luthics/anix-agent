import type { ClusterBotEntry } from '../hooks/useClusterBots';
import { type ClusterSessionEntry, parseIsoMs } from '../hooks/useClusterSessions';
import { canonicalBotOrderKey, normalizeBotOrderKey } from './botOrder';
import { normalizeBotHostNodeId } from './botViewState';
import { isSafePluginId, resolvePluginServiceUrl } from './uiSlots';
import type {
  ConversationEntryDto,
  ConversationMessageDto,
  ConversationWsEventDto,
  InstalledPluginDto,
  PluginConversationProviderSpecDto,
  SessionSnapshot,
  TimelineItem,
} from '../types';

export const DEFAULT_IM_RECENT_WINDOW_MS = 24 * 3600 * 1000;
export const DEFAULT_IM_MAX_RECENT_UNORDERED = 8;

export interface PluginConversationItem {
  /** Stable local/cluster key: `${nodeId}:conv:${pluginId}:${conversation.id}` */
  orderKey: string;
  /** Composite selection key: `${hostNodeId ?? '__local__'}:${pluginId}:${conversation.id}` */
  selectionKey: string;
  pluginId: string;
  pluginName: string;
  hostNodeId: string | null;
  nodeId: string;
  provider: PluginConversationProviderSpecDto;
  conversation: ConversationEntryDto;
}

export type UnifiedRosterEntry =
  | { type: 'bot'; orderKey: string; bot: ClusterBotEntry }
  | { type: 'plugin_conv'; orderKey: string; conv: PluginConversationItem }
  | { type: 'session'; orderKey: string; entry: ClusterSessionEntry };

function hasControlChar(s: string): boolean {
  for (let i = 0; i < s.length; i += 1) {
    const code = s.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) return true;
  }
  return false;
}

/**
 * Validate a conversation ID before interpolating it into a plugin service URL template.
 * Rejects empty IDs, slashes, backslashes, `..`, encoded traversal, whitespace, and control chars.
 */
export function isSafeConversationId(rawId: string | null | undefined): boolean {
  const clean = (rawId ?? '').trim();
  if (!clean || clean.length > 128) return false;
  if (clean === '.' || clean === '..') return false;
  if (
    hasControlChar(clean) ||
    /\s/.test(clean) ||
    clean.includes('/') ||
    clean.includes('\\') ||
    clean.includes('..')
  ) {
    return false;
  }
  const lower = clean.toLowerCase();
  if (lower.includes('%2e') || lower.includes('%2f') || lower.includes('%5c')) {
    return false;
  }
  return true;
}

/**
 * Resolve a `conversation_provider` relative path template strictly inside
 * `/api/plugins/<pluginId>/service/...`, safely encoding `{id}` and rejecting traversal or
 * cross-plugin / host-API escapes.
 */
export function resolveConversationEndpoint(
  pluginId: string,
  templatePath: string | null | undefined,
  conversationId?: string | null,
  hostNodeId?: string | null,
  query?: Record<string, string | number | null | undefined>,
): string | null {
  if (!isSafePluginId(pluginId)) return null;
  const raw = (templatePath ?? '').trim();
  if (!raw) return null;

  let substituted = raw;
  if (raw.includes('{id}')) {
    if (!isSafeConversationId(conversationId)) return null;
    const encodedId = encodeURIComponent(conversationId!.trim());
    substituted = raw.split('{id}').join(encodedId);
  }
  if (substituted.includes('{') || substituted.includes('}')) {
    return null;
  }

  const base = resolvePluginServiceUrl(pluginId, substituted, hostNodeId);
  if (!base) return null;

  if (!query) return base;
  const qs = new URLSearchParams();
  for (const [k, v] of Object.entries(query)) {
    if (v !== null && v !== undefined && String(v).trim() !== '') {
      qs.set(k, String(v));
    }
  }
  const qStr = qs.toString();
  if (!qStr) return base;
  return `${base}${base.includes('?') ? '&' : '?'}${qStr}`;
}

/**
 * Resolve `conversation_provider.events_ws_path` strictly inside `/ws/plugins/<pluginId>/service/...`
 * (or `/ws/nodes/<hostNodeId>/plugins/<pluginId>/service/...` for remote nodes).
 */
export function resolveConversationWsUrl(
  pluginId: string,
  eventsWsPath: string | null | undefined,
  hostNodeId?: string | null,
  locationLike?: { protocol: string; host: string },
): string | null {
  if (!isSafePluginId(pluginId)) return null;
  const raw = (eventsWsPath ?? '').trim();
  if (!raw || raw.includes('{') || raw.includes('}')) return null;

  const validatedHttp = resolvePluginServiceUrl(pluginId, raw, null);
  if (!validatedHttp) return null;
  const marker = `/api/plugins/${encodeURIComponent(pluginId.trim())}/service`;
  if (!validatedHttp.startsWith(marker)) return null;
  const suffix = validatedHttp.slice(marker.length); // starts with `/` or empty

  const loc =
    locationLike ??
    (typeof window !== 'undefined'
      ? { protocol: window.location.protocol, host: window.location.host }
      : { protocol: 'http:', host: 'localhost' });
  const wsProto = loc.protocol === 'https:' ? 'wss:' : 'ws:';
  const pid = encodeURIComponent(pluginId.trim());
  const wsPath = hostNodeId
    ? `/ws/nodes/${encodeURIComponent(hostNodeId)}/plugins/${pid}/service${suffix}`
    : `/ws/plugins/${pid}/service${suffix}`;
  return `${wsProto}//${loc.host}${wsPath}`;
}

/**
 * Canonical cross-device roster sort key for a plugin-provided conversation.
 * Coexists cleanly with native Bot keys (`<nodeId>:<botId>`) and human session keys
 * (`<nodeId>:sess:<sessionId>`) inside `PeerStore ui_prefs/bot_order`.
 */
export function canonicalPluginConvOrderKey(
  nodeId: string,
  pluginId: string,
  conversationId: string,
): string {
  return `${nodeId}:conv:${pluginId}:${conversationId}`;
}

/**
 * Canonical cross-device roster sort key for a regular human conversation session.
 * Fully compatible with `normalizeBotOrderKey` and `PeerStore ui_prefs/bot_order`.
 */
export function canonicalSessionOrderKey(nodeId: string, sessionId: string): string {
  return `${nodeId}:sess:${sessionId}`;
}

export function isSessionOrderKey(orderKey: string): boolean {
  const sep = orderKey.indexOf(':');
  return sep > 0 && orderKey.slice(sep + 1).startsWith('sess:');
}

export function pluginConvSelectionKey(
  hostNodeId: string | null,
  pluginId: string,
  conversationId: string,
): string {
  return `${hostNodeId ?? '__local__'}:${pluginId}:${conversationId}`;
}

export interface PartitionImHumanSessionsParams {
  sessions: readonly ClusterSessionEntry[];
  customOrder: readonly string[];
  localGatewayId?: string | null;
  activeSession?: {
    hostNodeId: string | null;
    sessionId: string | null;
  } | null;
  pinnedNavIds?: ReadonlySet<string>;
  nowMs?: number;
  recentWindowMs?: number;
  maxRecentUnordered?: number;
}

function compareSessionsByUpdatedDesc(a: ClusterSessionEntry, b: ClusterSessionEntry): number {
  const diff = parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at);
  if (diff !== 0) return diff;
  return a.nodeId.localeCompare(b.nodeId) || a.session.id.localeCompare(b.session.id);
}

/**
 * Partition human conversations into:
 * - `primary`: first-class members merged directly into the main IM roster alongside Bots and
 *   plugin-provided external conversations (supports cross-type drag-to-reorder).
 * - `older`: dormant historical sessions (>24h idle & read, or beyond `maxRecentUnordered`)
 *   kept cleanly in a collapsed paginated section so ~150+ old sessions never dilute the IM list.
 *
 * Promotion rules into `primary`:
 * 1. Canonical key `<nodeId>:sess:<sessionId>` exists in `customOrder` (manually dragged -> permanent);
 * 2. Matches `activeSession` (currently open or switching);
 * 3. Active/actionable (`is_busy || has_pending_approval || has_pending_elicitation || has_unread`);
 * 4. Optional pinned nav match (`pinnedNavIds`);
 * 5. Updated within `recentWindowMs` (default 24h), capped at the newest `maxRecentUnordered` (default 8)
 *    unordered idle/read sessions.
 */
export function partitionImHumanSessions({
  sessions,
  customOrder,
  localGatewayId,
  activeSession,
  pinnedNavIds,
  nowMs = Date.now(),
  recentWindowMs = DEFAULT_IM_RECENT_WINDOW_MS,
  maxRecentUnordered = DEFAULT_IM_MAX_RECENT_UNORDERED,
}: PartitionImHumanSessionsParams): {
  primary: ClusterSessionEntry[];
  older: ClusterSessionEntry[];
} {
  const orderedSet = new Set<string>();
  for (const raw of customOrder) {
    const norm = normalizeBotOrderKey(raw, localGatewayId);
    if (norm) orderedSet.add(norm);
  }

  const activeSid = activeSession?.sessionId?.trim() || null;
  const activeHost = activeSid
    ? normalizeBotHostNodeId(activeSession?.hostNodeId ?? null, localGatewayId)
    : null;

  const sorted = [...sessions].sort(compareSessionsByUpdatedDesc);
  const primary: ClusterSessionEntry[] = [];
  const older: ClusterSessionEntry[] = [];
  let recentUnorderedCount = 0;

  for (const entry of sorted) {
    const s = entry.session;
    const rawKey = canonicalSessionOrderKey(entry.nodeId, s.id);
    const normKey = normalizeBotOrderKey(rawKey, localGatewayId) ?? rawKey;

    const inCustomOrder = orderedSet.has(normKey);
    const isActive =
      Boolean(activeSid) &&
      s.id === activeSid &&
      normalizeBotHostNodeId(entry.hostNodeId, localGatewayId) === activeHost;
    const isLiveOrUnread = Boolean(
      s.is_busy || s.has_pending_approval || s.has_pending_elicitation || s.has_unread,
    );
    const isPinned = Boolean(
      pinnedNavIds &&
        (pinnedNavIds.has(normKey) ||
          pinnedNavIds.has(`session:${s.id}`) ||
          pinnedNavIds.has(`session:${entry.nodeId}:${s.id}`)),
    );

    if (inCustomOrder || isActive || isLiveOrUnread || isPinned) {
      primary.push(entry);
      continue;
    }

    const updatedMs = parseIsoMs(s.updated_at);
    const isRecent = updatedMs > 0 && nowMs - updatedMs <= recentWindowMs;
    if (isRecent && recentUnorderedCount < maxRecentUnordered) {
      recentUnorderedCount += 1;
      primary.push(entry);
      continue;
    }

    older.push(entry);
  }

  return { primary, older };
}

/**
 * Collect all installed plugins exposing a valid `ui_slots.conversation_provider`.
 */
export function collectConversationProviderPlugins(
  plugins: readonly InstalledPluginDto[],
): Array<{ plugin: InstalledPluginDto; provider: PluginConversationProviderSpecDto }> {
  const out: Array<{ plugin: InstalledPluginDto; provider: PluginConversationProviderSpecDto }> = [];
  for (const plugin of plugins) {
    const provider = plugin.ui_slots?.conversation_provider;
    if (!provider) continue;
    if (!resolveConversationEndpoint(plugin.id, provider.list_path)) continue;
    if (!resolveConversationEndpoint(plugin.id, provider.messages_path, 'probe')) continue;
    if (!resolveConversationEndpoint(plugin.id, provider.send_path, 'probe')) continue;
    out.push({ plugin, provider });
  }
  return out;
}

export interface TwoSectionImRoster {
  pinned: UnifiedRosterEntry[];
  recent: UnifiedRosterEntry[];
}

/**
 * Resolve the true last-message / activity timestamp (ms) used to sort unpinned conversations
 * in strict reverse-chronological order (never jumping solely on read/unread flips).
 *
 * - Native Bot: `last_message_at` -> fallback `bot.last_wake_at` -> `bot.created_at`.
 * - Plugin external conversation: `conversation.last_message_at`.
 * - Human session: `session.updated_at`.
 */
export function unifiedEntryTimestampMs(entry: UnifiedRosterEntry): number {
  if (entry.type === 'bot') {
    const item = entry.bot.item;
    return (
      parseIsoMs(item.last_message_at) ||
      parseIsoMs(item.bot.last_wake_at) ||
      parseIsoMs(item.bot.created_at)
    );
  }
  if (entry.type === 'plugin_conv') {
    return parseIsoMs(entry.conv.conversation.last_message_at);
  }
  return parseIsoMs(entry.entry.session.updated_at);
}

/**
 * Partition native Bots, plugin external conversations, and human sessions into the classic
 * two-section WeChat / Telegram IM layout:
 * - `pinned`: strictly follows `pinnedOrder` (`ui_prefs/im_pinned`), never jumps on activity;
 *   only this section supports drag-to-reorder.
 * - `recent`: all unpinned conversations across all 3 types sorted strictly by real
 *   last-message/activity timestamp descending, with deterministic `orderKey` tie-break.
 */
export function buildTwoSectionImRoster(
  bots: readonly ClusterBotEntry[],
  pluginConvs: readonly PluginConversationItem[],
  primarySessions: readonly ClusterSessionEntry[],
  pinnedOrder: readonly string[],
  localGatewayId?: string | null,
): TwoSectionImRoster {
  const pinnedRank = new Map<string, number>();
  for (let i = 0; i < pinnedOrder.length; i += 1) {
    const norm = normalizeBotOrderKey(pinnedOrder[i], localGatewayId);
    if (norm && !pinnedRank.has(norm)) {
      pinnedRank.set(norm, i);
    }
  }

  const allEntries: UnifiedRosterEntry[] = [];
  const seenKeys = new Set<string>();

  for (const bot of bots) {
    const raw = canonicalBotOrderKey(bot);
    const orderKey = normalizeBotOrderKey(raw, localGatewayId) ?? raw;
    if (seenKeys.has(orderKey)) continue;
    seenKeys.add(orderKey);
    allEntries.push({ type: 'bot', orderKey, bot });
  }

  for (const conv of pluginConvs) {
    const orderKey = normalizeBotOrderKey(conv.orderKey, localGatewayId) ?? conv.orderKey;
    if (seenKeys.has(orderKey)) continue;
    seenKeys.add(orderKey);
    allEntries.push({ type: 'plugin_conv', orderKey, conv });
  }

  for (const entry of primarySessions) {
    const raw = canonicalSessionOrderKey(entry.nodeId, entry.session.id);
    const orderKey = normalizeBotOrderKey(raw, localGatewayId) ?? raw;
    if (seenKeys.has(orderKey)) continue;
    seenKeys.add(orderKey);
    allEntries.push({ type: 'session', orderKey, entry });
  }

  const pinned: UnifiedRosterEntry[] = [];
  const recent: UnifiedRosterEntry[] = [];

  for (const entry of allEntries) {
    if (pinnedRank.has(entry.orderKey)) {
      pinned.push(entry);
    } else {
      recent.push(entry);
    }
  }

  pinned.sort(
    (a, b) =>
      (pinnedRank.get(a.orderKey) ?? Number.MAX_SAFE_INTEGER) -
        (pinnedRank.get(b.orderKey) ?? Number.MAX_SAFE_INTEGER) ||
      a.orderKey.localeCompare(b.orderKey),
  );

  recent.sort(
    (a, b) =>
      unifiedEntryTimestampMs(b) - unifiedEntryTimestampMs(a) ||
      a.orderKey.localeCompare(b.orderKey),
  );

  return { pinned, recent };
}

/**
 * Flat view of the two-section IM roster (`[...pinned, ...recent]`).
 */
export function mergeUnifiedConversationsRoster(
  bots: readonly ClusterBotEntry[],
  pluginConvs: readonly PluginConversationItem[],
  primarySessions: readonly ClusterSessionEntry[],
  pinnedOrder: readonly string[],
  localGatewayId?: string | null,
): UnifiedRosterEntry[] {
  const { pinned, recent } = buildTwoSectionImRoster(
    bots,
    pluginConvs,
    primarySessions,
    pinnedOrder,
    localGatewayId,
  );
  return [...pinned, ...recent];
}

/**
 * Build canonical pinned keys covering offline/hidden persisted pinned keys + currently visible
 * pinned entries before committing a pinned-zone drag reorder.
 */
export function buildUnifiedGlobalOrderKeys(
  persistedPinned: readonly string[],
  pinnedEntries: readonly UnifiedRosterEntry[],
  localGatewayId?: string | null,
): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of persistedPinned) {
    const k = normalizeBotOrderKey(raw, localGatewayId);
    if (!k || seen.has(k)) continue;
    seen.add(k);
    out.push(k);
  }
  for (const entry of pinnedEntries) {
    if (seen.has(entry.orderKey)) continue;
    seen.add(entry.orderKey);
    out.push(entry.orderKey);
  }
  return out;
}

/**
 * Map a generic Conversation Bus message into a standard `TimelineItem` for direct rendering
 * inside the native `<Timeline>` component (zero parallel chat renderer).
 *
 * - `sender.is_self === true` -> `user_message` (right-aligned human bubble)
 * - `sender.is_self !== true` -> `bot_say` with first-class `sender` (left-aligned multi-party bubble)
 */
export function conversationMessageToTimelineItem(
  msg: ConversationMessageDto,
  seq: number,
): TimelineItem {
  if (msg.sender?.is_self === true) {
    return {
      seq,
      id: msg.id,
      ts: msg.ts,
      kind: 'user_message',
      worker_id: 'plugin',
      text: msg.text,
      origin: { kind: 'human' },
      steering: false,
      media: msg.media ?? [],
      sender: msg.sender,
    };
  }
  return {
    seq,
    id: msg.id,
    ts: msg.ts,
    kind: 'bot_say',
    message_id: msg.id,
    text: msg.text,
    level: 'ambient',
    sender: msg.sender,
  };
}

/**
 * Deduplicate and merge conversation messages by `id` while preserving chronological order.
 */
export function mergeConversationMessages(
  existing: readonly ConversationMessageDto[],
  incoming: readonly ConversationMessageDto[],
  prepend = false,
): ConversationMessageDto[] {
  if (incoming.length === 0) return [...existing];
  const ordered = prepend ? [...incoming, ...existing] : [...existing, ...incoming];
  const byId = new Map<string, ConversationMessageDto>();
  const keyOrder: string[] = [];
  for (const msg of ordered) {
    if (!msg || !msg.id) continue;
    if (!byId.has(msg.id)) {
      keyOrder.push(msg.id);
    }
    byId.set(msg.id, msg);
  }
  return keyOrder.map((id) => byId.get(id)!);
}

/**
 * Compute aggregate & "other conversations" unread counts across plugin-provided conversations.
 */
export function computePluginConvBadgeTotals(
  convs: readonly PluginConversationItem[],
  excludeSelectionKey?: string | null,
): { totalUnread: number; otherUnread: number } {
  let totalUnread = 0;
  let otherUnread = 0;
  for (const item of convs) {
    const c = Math.max(0, Math.floor(item.conversation.unread_count ?? 0));
    if (c <= 0) continue;
    totalUnread += c;
    if (!excludeSelectionKey || item.selectionKey !== excludeSelectionKey) {
      otherUnread += c;
    }
  }
  return { totalUnread, otherUnread };
}

export interface ConversationBusState {
  conversations: PluginConversationItem[];
  messagesByKey: Record<string, ConversationMessageDto[]>;
}

/**
 * Pure incremental reducer for incoming `events_ws_path` frames (`message_created`,
 * `conversation_updated`, `typing`). Deduplicates messages by `id` and updates unread counters
 * when the target conversation is not currently open.
 */
export function applyConversationWsEvent(
  state: ConversationBusState,
  pluginId: string,
  hostNodeId: string | null,
  event: ConversationWsEventDto,
  activeSelectionKey: string | null,
): ConversationBusState {
  if (!event || typeof event !== 'object') return state;

  if (event.type === 'message_created') {
    const convId = event.conversation_id;
    const msg = event.message;
    if (!convId || !msg?.id) return state;
    const selKey = pluginConvSelectionKey(hostNodeId, pluginId, convId);
    const existingList = state.messagesByKey[selKey] ?? [];
    const alreadyExists = existingList.some((m) => m.id === msg.id);
    const nextMessages = mergeConversationMessages(existingList, [msg], false);
    const isViewing = activeSelectionKey === selKey;
    const incrementUnread = !alreadyExists && !isViewing && msg.sender?.is_self !== true;
    const preview = msg.text.replace(/\s+/g, ' ').trim().slice(0, 80);

    const nextConvs = state.conversations.map((item) => {
      if (item.selectionKey !== selKey) return item;
      return {
        ...item,
        conversation: {
          ...item.conversation,
          last_preview: preview || item.conversation.last_preview,
          last_message_at: msg.ts || item.conversation.last_message_at,
          busy: msg.sender?.is_self === true ? item.conversation.busy : false,
          unread_count: incrementUnread
            ? (item.conversation.unread_count ?? 0) + 1
            : item.conversation.unread_count,
        },
      };
    });

    return {
      conversations: nextConvs,
      messagesByKey: {
        ...state.messagesByKey,
        [selKey]: nextMessages,
      },
    };
  }

  if (event.type === 'conversation_updated') {
    const updated = event.conversation;
    if (!updated?.id) return state;
    const selKey = pluginConvSelectionKey(hostNodeId, pluginId, updated.id);
    const isViewing = activeSelectionKey === selKey;
    const nextConvs = state.conversations.map((item) => {
      if (item.selectionKey !== selKey) return item;
      return {
        ...item,
        conversation: {
          ...item.conversation,
          ...updated,
          unread_count: isViewing ? 0 : (updated.unread_count ?? item.conversation.unread_count),
        },
      };
    });
    return {
      ...state,
      conversations: nextConvs,
    };
  }

  if (event.type === 'typing') {
    const selKey = pluginConvSelectionKey(hostNodeId, pluginId, event.conversation_id);
    const nextConvs = state.conversations.map((item) => {
      if (item.selectionKey !== selKey) return item;
      return {
        ...item,
        conversation: {
          ...item.conversation,
          busy: Boolean(event.busy),
        },
      };
    });
    return {
      ...state,
      conversations: nextConvs,
    };
  }

  return state;
}

/**
 * Wrap a plugin conversation and its messages into a lightweight `SessionSnapshot` so the native
 * `<Timeline>` and `<Composer>` render and submit directly without any parallel chat UI.
 */
export function buildSyntheticConversationSnapshot(
  item: PluginConversationItem,
  messages: readonly ConversationMessageDto[],
  hasMore = false,
): SessionSnapshot {
  const timelineItems = messages.map((msg, idx) => conversationMessageToTimelineItem(msg, idx + 1));
  return {
    session_id: `conv:${item.pluginId}:${item.conversation.id}`,
    title: item.conversation.name,
    cwd: '',
    policy: 'auto',
    persisted: true,
    acp_replay_pending: false,
    capabilities: {
      kind: { type: 'native_anix' },
      supports_fork: false,
      supports_rewind: false,
      supports_compact: false,
      supports_worktree_isolation: false,
      supports_wal_tree: false,
      supports_native_steer: false,
      available_models: [],
      available_commands: [],
      model_options: [],
      effort: null,
      mode: null,
    },
    focused_worker: 'plugin',
    workers: [
      {
        worker_id: 'plugin',
        provider: item.pluginId,
        model: '',
        alive: true,
        busy: Boolean(item.conversation.busy),
        compacting: false,
        receiving_reasoning: false,
        active_holds_count: 0,
        active_subagents_count: 0,
        total_turns: timelineItems.length,
        total_tools: 0,
        session_usage: {
          input_tokens: 0,
          output_tokens: 0,
          cached_tokens: 0,
        },
        active_tools: [],
        active_subagents: [],
        queued_prompts: [],
        plan_steps: [],
      },
    ],
    pending_approvals: [],
    pending_elicitations: [],
    timeline: {
      seq: timelineItems.length,
      items: timelineItems,
      total_items: timelineItems.length,
      truncated: hasMore,
      view: 'bot_pure',
    },
  };
}
