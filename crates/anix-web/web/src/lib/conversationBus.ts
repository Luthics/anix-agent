import type { ClusterBotEntry } from '../hooks/useClusterBots';
import { canonicalBotOrderKey, normalizeBotOrderKey } from './botOrder';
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
  | { type: 'plugin_conv'; orderKey: string; conv: PluginConversationItem };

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
 * Coexists cleanly with native Bot keys (`<nodeId>:<botId>`) inside `PeerStore ui_prefs/bot_order`.
 */
export function canonicalPluginConvOrderKey(
  nodeId: string,
  pluginId: string,
  conversationId: string,
): string {
  return `${nodeId}:conv:${pluginId}:${conversationId}`;
}

export function pluginConvSelectionKey(
  hostNodeId: string | null,
  pluginId: string,
  conversationId: string,
): string {
  return `${hostNodeId ?? '__local__'}:${pluginId}:${conversationId}`;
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

/**
 * Merge native Always-On Bots and plugin-provided conversations into one unified, fixed-order
 * IM roster sharing `PeerStore ui_prefs/bot_order` drag-to-reorder persistence.
 *
 * Never re-sorts dynamically on busy/unread state changes so rows never jump under the cursor.
 */
export function mergeUnifiedConversationsRoster(
  bots: readonly ClusterBotEntry[],
  pluginConvs: readonly PluginConversationItem[],
  customOrder: readonly string[],
  localGatewayId?: string | null,
): UnifiedRosterEntry[] {
  const orderRank = new Map<string, number>();
  for (let i = 0; i < customOrder.length; i += 1) {
    const norm = normalizeBotOrderKey(customOrder[i], localGatewayId);
    if (norm && !orderRank.has(norm)) {
      orderRank.set(norm, i);
    }
  }

  const staticBots: UnifiedRosterEntry[] = bots.map((bot) => ({
    type: 'bot',
    orderKey: canonicalBotOrderKey(bot),
    bot,
  }));

  const sortedPluginConvs = [...pluginConvs].sort((a, b) => {
    const pCmp = a.pluginId.localeCompare(b.pluginId);
    if (pCmp !== 0) return pCmp;
    return a.conversation.id.localeCompare(b.conversation.id);
  });
  const staticConvs: UnifiedRosterEntry[] = sortedPluginConvs.map((conv) => ({
    type: 'plugin_conv',
    orderKey: conv.orderKey,
    conv,
  }));

  const combined: UnifiedRosterEntry[] = [...staticBots, ...staticConvs];
  if (orderRank.size === 0) return combined;

  const naturalIdx = new Map<string, number>();
  for (let i = 0; i < combined.length; i += 1) {
    naturalIdx.set(combined[i].orderKey, i);
  }

  return [...combined].sort((a, b) => {
    const ra = orderRank.get(a.orderKey);
    const rb = orderRank.get(b.orderKey);
    if (ra !== undefined && rb !== undefined) return ra - rb;
    if (ra !== undefined) return -1;
    if (rb !== undefined) return 1;
    return (naturalIdx.get(a.orderKey) ?? 0) - (naturalIdx.get(b.orderKey) ?? 0);
  });
}

/**
 * Build global canonical order keys covering offline/hidden persisted keys + all active unified
 * roster entries (native Bots + plugin conversations) before committing a drag reorder.
 */
export function buildUnifiedGlobalOrderKeys(
  persistedOrder: readonly string[],
  unifiedEntries: readonly UnifiedRosterEntry[],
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
  for (const entry of unifiedEntries) {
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
