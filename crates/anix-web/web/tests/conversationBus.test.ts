import { describe, expect, test } from 'bun:test';
import type { ClusterBotEntry } from '../src/hooks/useClusterBots';
import {
  mergeNodeSessionLists,
  shouldLoadArchivedClusterSessions,
  type ClusterSessionEntry,
} from '../src/hooks/useClusterSessions';
import {
  normalizeBotOrderKey,
  parseImPinnedValue,
  reorderBotKeysWithinSubset,
  toggleImPinnedKey,
} from '../src/lib/botOrder';
import {
  canSteerQueuedItem,
  filterVisibleQueuedItems,
} from '../src/lib/composerDelivery';
import {
  applyConversationWsEvent,
  buildSyntheticConversationSnapshot,
  buildTwoSectionImRoster,
  buildUnifiedGlobalOrderKeys,
  canonicalPluginConvOrderKey,
  canonicalSessionOrderKey,
  computePluginConvBadgeTotals,
  conversationMessageToTimelineItem,
  isSafeConversationId,
  mergeConversationMessages,
  mergeUnifiedConversationsRoster,
  partitionImHumanSessions,
  pluginConvSelectionKey,
  resolveConversationEndpoint,
  resolveConversationWsUrl,
  unifiedEntryTimestampMs,
  type PluginConversationItem,
} from '../src/lib/conversationBus';
import { resolveInitialMobileNav } from '../src/lib/mobileNav';
import { formatAppRoute, parseAppRoute } from '../src/lib/router';
import { evaluateSlotWhen } from '../src/lib/uiSlots';
import type { ConversationMessageDto } from '../src/types';

function makeBot(
  nodeId: string,
  id: string,
  name = id,
  opts?: {
    lastMessageAt?: string | null;
    lastWakeAt?: string | null;
    createdAt?: string;
    unreadCount?: number;
  },
): ClusterBotEntry {
  return {
    nodeId,
    hostNodeId: nodeId === 'mb3' ? null : nodeId,
    isLocal: nodeId === 'mb3',
    item: {
      bot: {
        id,
        name,
        description: '',
        enabled: true,
        binding: { cwd: '/tmp', policy: 'auto' },
        created_at: opts?.createdAt ?? '2026-12-28T00:00:00Z',
        updated_at: '2026-12-28T12:00:00Z',
        last_wake_at: opts?.lastWakeAt ?? null,
      },
      state: 'sleeping',
      pending_requests: 0,
      unread_count: opts?.unreadCount ?? 0,
      last_message_at: opts?.lastMessageAt ?? null,
      active_goals: 0,
    },
  } as unknown as ClusterBotEntry;
}

function makePluginConv(
  nodeId: string,
  pluginId: string,
  convId: string,
  overrides: Partial<PluginConversationItem['conversation']> = {},
): PluginConversationItem {
  return {
    orderKey: canonicalPluginConvOrderKey(nodeId, pluginId, convId),
    selectionKey: pluginConvSelectionKey(null, pluginId, convId),
    pluginId,
    pluginName: 'Bridge Plugin',
    hostNodeId: null,
    nodeId,
    provider: {
      list_path: '/conversations',
      messages_path: '/conversations/{id}/messages',
      send_path: '/conversations/{id}/send',
      mark_read_path: '/conversations/{id}/read',
      events_ws_path: '/events/ws',
    },
    conversation: {
      id: convId,
      kind: 'group',
      name: `Room ${convId}`,
      unread_count: 0,
      ...overrides,
    },
  };
}

function makeSessionEntry(
  nodeId: string,
  id: string,
  updatedAt: string,
  opts?: {
    isBusy?: boolean;
    hasUnread?: boolean;
    hasApproval?: boolean;
    hasElicitation?: boolean;
    hostNodeId?: string | null;
  },
): ClusterSessionEntry {
  const hostNodeId = opts && 'hostNodeId' in opts ? opts.hostNodeId ?? null : nodeId === 'mb3' ? null : nodeId;
  return {
    nodeId,
    hostNodeId,
    isLocal: hostNodeId === null,
    session: {
      id,
      title: `Session ${id}`,
      cwd: `/work/${id}`,
      created_at: updatedAt,
      updated_at: updatedAt,
      is_busy: Boolean(opts?.isBusy),
      has_pending_approval: Boolean(opts?.hasApproval),
      has_pending_elicitation: Boolean(opts?.hasElicitation),
      has_unread: Boolean(opts?.hasUnread),
    },
  };
}

describe('conversationBus security & URL containment', () => {
  test('isSafeConversationId & resolveConversationEndpoint encode {id} and block traversal / cross-plugin escapes', () => {
    expect(isSafeConversationId('room-42')).toBe(true);
    expect(isSafeConversationId('coze:bot_1')).toBe(true);
    expect(isSafeConversationId('../secret')).toBe(false);
    expect(isSafeConversationId('a/b')).toBe(false);
    expect(isSafeConversationId('a\\b')).toBe(false);
    expect(isSafeConversationId('%2e%2e')).toBe(false);

    expect(
      resolveConversationEndpoint('friend-bridge', '/conversations/{id}/messages', 'room:1', null, {
        before: 'm_9',
        limit: 50,
      }),
    ).toBe('/api/plugins/friend-bridge/service/conversations/room%3A1/messages?before=m_9&limit=50');

    expect(
      resolveConversationEndpoint('friend-bridge', 'conversations/{id}/send', 'bot-7', 'debian-dev'),
    ).toBe('/api/nodes/debian-dev/api/plugins/friend-bridge/service/conversations/bot-7/send');

    // Rejects traversal ID, unknown template, absolute URL, and host API paths.
    expect(resolveConversationEndpoint('friend-bridge', '/conversations/{id}/send', '../other')).toBeNull();
    expect(resolveConversationEndpoint('friend-bridge', '/conversations/{other}/send', 'ok')).toBeNull();
    expect(resolveConversationEndpoint('friend-bridge', 'https://evil.com/{id}', 'ok')).toBeNull();
    expect(resolveConversationEndpoint('friend-bridge', '/api/sessions/{id}/send', 'ok')).toBeNull();
    expect(resolveConversationEndpoint('friend-bridge', '/conversations/{id}/send', null)).toBeNull();
  });

  test('resolveConversationWsUrl maps strictly under /ws/plugins/<id>/service/...', () => {
    expect(
      resolveConversationWsUrl('friend-bridge', '/events/ws', null, {
        protocol: 'http:',
        host: '127.0.0.1:3777',
      }),
    ).toBe('ws://127.0.0.1:3777/ws/plugins/friend-bridge/service/events/ws');

    expect(
      resolveConversationWsUrl('friend-bridge', 'events/ws', 'debian-dev', {
        protocol: 'https:',
        host: 'anix.example.com',
      }),
    ).toBe('wss://anix.example.com/ws/nodes/debian-dev/plugins/friend-bridge/service/events/ws');

    expect(resolveConversationWsUrl('friend-bridge', '../other/ws', null)).toBeNull();
    expect(resolveConversationWsUrl('friend-bridge', '/api/ws', null)).toBeNull();
  });
});

describe('conversationMessageToTimelineItem & multi-party mapping', () => {
  test('maps is_self=true to right-aligned user_message and is_self=false to left-aligned bot_say with sender', () => {
    const selfMsg: ConversationMessageDto = {
      id: 'm_1',
      ts: '2026-12-28T10:00:00Z',
      text: 'Hello team!',
      sender: { id: 'u_me', name: 'Luthics', kind: 'human', is_self: true },
    };
    const otherMsg: ConversationMessageDto = {
      id: 'm_2',
      ts: '2026-12-28T10:00:05Z',
      text: 'Hi from Coze Bot',
      sender: {
        id: 'ext_1',
        name: 'Friend Bot',
        kind: 'external_bot',
        is_self: false,
        avatar_text: 'FB',
        badge: 'Coze',
      },
    };

    const tSelf = conversationMessageToTimelineItem(selfMsg, 1);
    expect(tSelf.kind).toBe('user_message');
    if (tSelf.kind === 'user_message') {
      expect(tSelf.sender?.is_self).toBe(true);
      expect(tSelf.text).toBe('Hello team!');
    }

    const tOther = conversationMessageToTimelineItem(otherMsg, 2);
    expect(tOther.kind).toBe('bot_say');
    if (tOther.kind === 'bot_say') {
      expect(tOther.sender?.is_self).toBe(false);
      expect(tOther.sender?.name).toBe('Friend Bot');
      expect(tOther.sender?.badge).toBe('Coze');
    }

    const conv = makePluginConv('mb3', 'friend-bridge', 'room-1', { busy: true });
    const snap = buildSyntheticConversationSnapshot(conv, [selfMsg, otherMsg], true);
    expect(snap.timeline.items.length).toBe(2);
    expect(snap.timeline.truncated).toBe(true);
    expect(snap.workers[0].busy).toBe(true);
  });
});

describe('two-section classic IM ordering (pinned-only drag + time-sorted recent), lazy archive, and composer queue', () => {
  test('pins all 3 types cleanly, keeps pinned zone fixed & reorderable, and sorts unpinned strictly by real timestamp desc', () => {
    const bots = [
      makeBot('mb3', 'alpha', 'Alpha', {
        lastMessageAt: '2026-12-28T08:00:00Z',
        unreadCount: 5, // unread must NOT jump over newer unpinned items!
      }),
      makeBot('mb3', 'beta', 'Beta', {
        lastMessageAt: null,
        lastWakeAt: '2026-12-28T10:30:00Z',
      }),
      makeBot('mb3', 'gamma', 'Gamma', {
        lastMessageAt: null,
        lastWakeAt: null,
        createdAt: '2026-12-28T06:00:00Z',
      }),
    ];
    const convs = [
      makePluginConv('mb3', 'bridge', 'team-room', {
        last_message_at: '2026-12-28T11:30:00Z',
      }),
      makePluginConv('mb3', 'bridge', 'friend-bot', {
        kind: 'external_bot',
        last_message_at: '2026-12-28T09:30:00Z',
      }),
    ];
    const sessions = [
      makeSessionEntry('mb3', 's-older-recent', '2026-12-28T07:00:00Z'),
      makeSessionEntry('debian-dev', 's-newer-recent', '2026-12-28T11:00:00Z'),
    ];

    expect(canonicalSessionOrderKey('mb3', 's-1')).toBe('mb3:sess:s-1');
    expect(normalizeBotOrderKey('local:sess:s-1', 'mb3')).toBe('mb3:sess:s-1');

    // Unpinned default: strictly reverse-chronological across Bot + Plugin Conv + Human Session
    const initial = buildTwoSectionImRoster(bots, convs, sessions, [], 'mb3');
    expect(initial.pinned).toEqual([]);
    expect(initial.recent.map((e) => e.orderKey)).toEqual([
      'mb3:conv:bridge:team-room',     // 11:30
      'debian-dev:sess:s-newer-recent', // 11:00
      'mb3:beta',                       // 10:30 (last_wake_at fallback)
      'mb3:conv:bridge:friend-bot',     // 09:30
      'mb3:alpha',                      // 08:00 (unread=5 does NOT jump!)
      'mb3:sess:s-older-recent',        // 07:00
      'mb3:gamma',                      // 06:00 (created_at fallback)
    ]);
    expect(unifiedEntryTimestampMs(initial.recent[2])).toBe(Date.parse('2026-12-28T10:30:00Z'));

    // One-click pin across all 3 conversation types (Bot, Plugin Conv, Human Session)
    let pinned: string[] = [];
    const p1 = toggleImPinnedKey(pinned, 'mb3:gamma', 'mb3');
    expect(p1.pinned).toBe(true);
    pinned = p1.next;
    const p2 = toggleImPinnedKey(pinned, 'local:sess:s-older-recent', 'mb3');
    expect(p2.pinned).toBe(true);
    pinned = p2.next;
    const p3 = toggleImPinnedKey(pinned, 'mb3:conv:bridge:friend-bot', 'mb3');
    expect(p3.pinned).toBe(true);
    pinned = p3.next;
    expect(parseImPinnedValue({ version: 1, pinned }, 'mb3')).toEqual([
      'mb3:conv:bridge:friend-bot',
      'mb3:sess:s-older-recent',
      'mb3:gamma',
    ]);

    const afterPin = buildTwoSectionImRoster(bots, convs, sessions, pinned, 'mb3');
    expect(afterPin.pinned.map((e) => e.orderKey)).toEqual([
      'mb3:conv:bridge:friend-bot',
      'mb3:sess:s-older-recent',
      'mb3:gamma',
    ]);
    expect(afterPin.recent.map((e) => e.orderKey)).toEqual([
      'mb3:conv:bridge:team-room',
      'debian-dev:sess:s-newer-recent',
      'mb3:beta',
      'mb3:alpha',
    ]);

    // Pinned-zone drag reorder preserves offline/hidden pinned slots (`offline-node:bot-z`)
    const withOffline = ['offline-node:bot-z', ...pinned];
    const allPinnedKeys = buildUnifiedGlobalOrderKeys(withOffline, afterPin.pinned, 'mb3');
    const reorderedPinned = reorderBotKeysWithinSubset({
      allOrderedKeys: allPinnedKeys,
      visibleKeys: afterPin.pinned.map((e) => e.orderKey),
      fromKey: 'mb3:gamma',
      toKey: 'mb3:conv:bridge:friend-bot',
      position: 'before',
    });
    expect(reorderedPinned).toEqual([
      'offline-node:bot-z',
      'mb3:gamma',
      'mb3:conv:bridge:friend-bot',
      'mb3:sess:s-older-recent',
    ]);

    const afterDrag = buildTwoSectionImRoster(bots, convs, sessions, reorderedPinned, 'mb3');
    expect(afterDrag.pinned.map((e) => e.orderKey)).toEqual([
      'mb3:gamma',
      'mb3:conv:bridge:friend-bot',
      'mb3:sess:s-older-recent',
    ]);

    // Unpinning `mb3:sess:s-older-recent` drops it back into the recent zone at its true timestamp slot (07:00)
    const unpinned = toggleImPinnedKey(reorderedPinned, 'mb3:sess:s-older-recent', 'mb3');
    expect(unpinned.pinned).toBe(false);
    const afterUnpin = buildTwoSectionImRoster(bots, convs, sessions, unpinned.next, 'mb3');
    expect(afterUnpin.pinned.map((e) => e.orderKey)).toEqual([
      'mb3:gamma',
      'mb3:conv:bridge:friend-bot',
    ]);
    expect(afterUnpin.recent.map((e) => e.orderKey)).toEqual([
      'mb3:conv:bridge:team-room',
      'debian-dev:sess:s-newer-recent',
      'mb3:beta',
      'mb3:alpha',
      'mb3:sess:s-older-recent',
    ]);

    // Flat helper matches `[...pinned, ...recent]`
    expect(
      mergeUnifiedConversationsRoster(bots, convs, sessions, unpinned.next, 'mb3').map((e) => e.orderKey),
    ).toEqual([
      ...afterUnpin.pinned.map((e) => e.orderKey),
      ...afterUnpin.recent.map((e) => e.orderKey),
    ]);
  });

  test('lazy archived session gating & hot-wins merge never trigger in pure IM mode', () => {
    expect(
      shouldLoadArchivedClusterSessions({
        authRequired: false,
        conversationsListMode: 'im',
        commandPaletteOpen: false,
      }),
    ).toBe(false);
    expect(
      shouldLoadArchivedClusterSessions({
        authRequired: false,
        conversationsListMode: 'directory',
        commandPaletteOpen: false,
      }),
    ).toBe(true);
    expect(
      shouldLoadArchivedClusterSessions({
        authRequired: false,
        conversationsListMode: 'im',
        commandPaletteOpen: true,
      }),
    ).toBe(true);
    expect(
      shouldLoadArchivedClusterSessions({
        authRequired: true,
        conversationsListMode: 'directory',
        commandPaletteOpen: true,
      }),
    ).toBe(false);

    const hot = [
      {
        id: 's-1',
        title: 'Live Title',
        cwd: '/work',
        created_at: '2026-12-28T00:00:00Z',
        updated_at: '2026-12-28T12:00:00Z',
        is_busy: true,
      },
    ];
    const archived = [
      {
        id: 's-1',
        title: 'Stale Archived Title',
        cwd: '/work',
        created_at: '2026-12-28T00:00:00Z',
        updated_at: '2026-12-28T11:00:00Z',
        is_busy: false,
      },
      {
        id: 's-ancient',
        title: 'Ancient Session',
        cwd: '/old',
        created_at: '2026-01-01T00:00:00Z',
        updated_at: '2026-01-01T00:00:00Z',
        is_busy: false,
      },
    ];
    const merged = mergeNodeSessionLists(hot, archived);
    expect(merged.map((s) => s.id)).toEqual(['s-1', 's-ancient']);
    expect(merged[0].title).toBe('Live Title');
    expect(merged[0].is_busy).toBe(true);
  });

  test('Composer queue drawer hides non-human items in Bot pure view and keeps manual steer enabled in Process view', () => {
    const queued = [
      { id: 'q-human', text: 'human follow-up', origin: { kind: 'human' as const } },
      { id: 'q-agent', text: '[Agent] peer reply', origin: { kind: 'agent' as const, from_node: 'debian-dev', from_session: 's-1', intent: 'reply' } },
      { id: 'q-wf', text: '[Workflow] step done', origin: { kind: 'workflow' as const, workflow_run_id: 'wf-1', step_key: 'build' } },
      { id: 'q-blank', text: '   ', origin: { kind: 'human' as const } },
    ];

    // Bot pure chat (`hideNonHumanQueuedItems=true`): only human queued items surface
    expect(filterVisibleQueuedItems(queued, true).map((q) => q.id)).toEqual(['q-human']);
    // Bot pure chat with only internal agent/workflow items -> empty (drawer unmounted!)
    expect(filterVisibleQueuedItems(queued.slice(1, 3), true)).toEqual([]);
    // Process view (`hideNonHumanQueuedItems=false`): all non-empty items visible
    expect(filterVisibleQueuedItems(queued, false).map((q) => q.id)).toEqual([
      'q-human',
      'q-agent',
      'q-wf',
    ]);

    // Manual steer button stays enabled even when `hideBusyDeliverySwitch=true` (no longer gated!)
    expect(
      canSteerQueuedItem({
        supportsNativeSteer: true,
        isBusy: true,
        isBootingAcp: false,
        hasSteerHandler: true,
      }),
    ).toBe(true);
    expect(
      canSteerQueuedItem({
        supportsNativeSteer: true,
        isBusy: false,
        isBootingAcp: false,
        hasSteerHandler: true,
      }),
    ).toBe(false);
    expect(
      canSteerQueuedItem({
        supportsNativeSteer: true,
        isBusy: true,
        isBootingAcp: true,
        hasSteerHandler: true,
      }),
    ).toBe(false);
  });

  test('partitionImHumanSessions enforces promotion rules & 24h / maxRecentUnordered=8 anti-dilution cap', () => {
    const nowMs = Date.parse('2026-12-28T12:00:00Z');
    const sessions: ClusterSessionEntry[] = [
      // Dormant old sessions (>24h) that MUST be promoted by Rules 1-3:
      makeSessionEntry('mb3', 's-dragged-old', '2026-12-01T00:00:00Z'),
      makeSessionEntry('debian-dev', 's-active-old', '2026-12-02T00:00:00Z'),
      makeSessionEntry('mb3', 's-busy-old', '2026-12-03T00:00:00Z', { isBusy: true }),
      makeSessionEntry('mb3', 's-approval-old', '2026-12-04T00:00:00Z', { hasApproval: true }),
      makeSessionEntry('mb3', 's-elicitation-old', '2026-12-05T00:00:00Z', { hasElicitation: true }),
      makeSessionEntry('mb3', 's-unread-old', '2026-12-06T00:00:00Z', { hasUnread: true }),
      // Dormant idle/read sessions (>24h) -> MUST go into `older`
      makeSessionEntry('mb3', 's-dormant-1', '2026-12-20T00:00:00Z'),
      makeSessionEntry('mb3', 's-dormant-2', '2026-12-27T11:59:59Z'), // 24h + 1s old
      // 11 idle/read recent sessions within 24h -> only newest 8 enter `primary`, oldest 3 spill to `older`
      ...Array.from({ length: 11 }, (_, i) =>
        makeSessionEntry(
          'mb3',
          `s-recent-${String(i + 1).padStart(2, '0')}`,
          new Date(nowMs - (i + 1) * 3600 * 1000).toISOString(),
        ),
      ),
    ];

    const { primary, older } = partitionImHumanSessions({
      sessions,
      customOrder: ['local:sess:s-dragged-old'],
      localGatewayId: 'mb3',
      activeSession: { hostNodeId: 'debian-dev', sessionId: 's-active-old' },
      nowMs,
    });

    const primaryIds = new Set(primary.map((e) => e.session.id));
    const olderIds = older.map((e) => e.session.id);

    // Rules 1-3 all promoted despite >24h old
    expect(primaryIds.has('s-dragged-old')).toBe(true);
    expect(primaryIds.has('s-active-old')).toBe(true);
    expect(primaryIds.has('s-busy-old')).toBe(true);
    expect(primaryIds.has('s-approval-old')).toBe(true);
    expect(primaryIds.has('s-elicitation-old')).toBe(true);
    expect(primaryIds.has('s-unread-old')).toBe(true);

    // Newest 8 unordered recent sessions promoted; 9..11 + >24h dormant sessions stay in `older` sorted desc
    for (let i = 1; i <= 8; i += 1) {
      expect(primaryIds.has(`s-recent-${String(i).padStart(2, '0')}`)).toBe(true);
    }
    expect(primary.length).toBe(6 + 8);
    expect(olderIds).toEqual([
      's-recent-09',
      's-recent-10',
      's-recent-11',
      's-dormant-2',
      's-dormant-1',
    ]);
  });

  test('applyConversationWsEvent deduplicates messages, updates unreads, and handles typing', () => {
    const c1 = makePluginConv('mb3', 'bridge', 'room-1', { unread_count: 1 });
    const c2 = makePluginConv('mb3', 'bridge', 'bot-1', { unread_count: 2 });
    let state = {
      conversations: [c1, c2],
      messagesByKey: {
        [c1.selectionKey]: [
          {
            id: 'm1',
            ts: '2026-12-28T10:00:00Z',
            text: 'initial',
            sender: { id: 'a', name: 'Alice', is_self: false },
          },
        ],
      },
    };

    // Duplicate message_created must NOT double-append or double-increment unread.
    state = applyConversationWsEvent(
      state,
      'bridge',
      null,
      {
        type: 'message_created',
        conversation_id: 'room-1',
        message: state.messagesByKey[c1.selectionKey][0],
      },
      null,
    );
    expect(state.messagesByKey[c1.selectionKey].length).toBe(1);
    expect(state.conversations[0].conversation.unread_count).toBe(1);

    // New message while NOT viewing increments unread & updates preview.
    state = applyConversationWsEvent(
      state,
      'bridge',
      null,
      {
        type: 'message_created',
        conversation_id: 'room-1',
        message: {
          id: 'm2',
          ts: '2026-12-28T10:01:00Z',
          text: 'fresh reply',
          sender: { id: 'b', name: 'Bob', is_self: false },
        },
      },
      c2.selectionKey,
    );
    expect(state.messagesByKey[c1.selectionKey].length).toBe(2);
    expect(state.conversations[0].conversation.unread_count).toBe(2);
    expect(state.conversations[0].conversation.last_preview).toBe('fresh reply');

    // Typing event sets busy cleanly.
    state = applyConversationWsEvent(
      state,
      'bridge',
      null,
      { type: 'typing', conversation_id: 'bot-1', busy: true },
      c2.selectionKey,
    );
    expect(state.conversations[1].conversation.busy).toBe(true);

    // Prepend pagination deduplicates cleanly.
    const merged = mergeConversationMessages(
      state.messagesByKey[c1.selectionKey],
      [
        {
          id: 'm0',
          ts: '2026-12-28T09:59:00Z',
          text: 'older',
          sender: { id: 'a', name: 'Alice', is_self: false },
        },
        state.messagesByKey[c1.selectionKey][0],
      ],
      true,
    );
    expect(merged.map((m) => m.id)).toEqual(['m0', 'm1', 'm2']);

    // Unread badge totals exclude active conversation for back pill.
    const totals = computePluginConvBadgeTotals(state.conversations, c2.selectionKey);
    expect(totals).toEqual({ totalUnread: 4, otherUnread: 2 });
  });

  test('URL router, mobile two-tier nav, and ui_slots when="conversations" support plugin conversations', () => {
    const rLocal = parseAppRoute('/conversations/friend-bridge/room-1');
    expect(rLocal).toEqual({
      view: 'conversation',
      nodeId: null,
      pluginId: 'friend-bridge',
      conversationId: 'room-1',
    });
    expect(formatAppRoute(rLocal)).toBe('/conversations/friend-bridge/room-1');
    expect(resolveInitialMobileNav(rLocal)).toEqual({ tab: 'conversations', surface: 'detail' });

    const rRemote = parseAppRoute('/nodes/debian-dev/conversations/friend-bridge/bot%3A1');
    expect(rRemote).toEqual({
      view: 'conversation',
      nodeId: 'debian-dev',
      pluginId: 'friend-bridge',
      conversationId: 'bot:1',
    });
    expect(formatAppRoute(rRemote)).toBe('/nodes/debian-dev/conversations/friend-bridge/bot%3A1');

    expect(evaluateSlotWhen('conversations', { view: 'conversation' })).toBe(true);
    expect(evaluateSlotWhen('bots', { view: 'conversation' })).toBe(false);
  });
});
