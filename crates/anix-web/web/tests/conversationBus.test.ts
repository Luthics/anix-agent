import { describe, expect, test } from 'bun:test';
import type { ClusterBotEntry } from '../src/hooks/useClusterBots';
import type { ClusterSessionEntry } from '../src/hooks/useClusterSessions';
import { normalizeBotOrderKey, reorderBotKeysWithinSubset } from '../src/lib/botOrder';
import {
  applyConversationWsEvent,
  buildSyntheticConversationSnapshot,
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
  pruneTrailingAutoSessionOrderKeys,
  resolveConversationEndpoint,
  resolveConversationWsUrl,
  type PluginConversationItem,
} from '../src/lib/conversationBus';
import { resolveInitialMobileNav } from '../src/lib/mobileNav';
import { formatAppRoute, parseAppRoute } from '../src/lib/router';
import { evaluateSlotWhen } from '../src/lib/uiSlots';
import type { ConversationMessageDto } from '../src/types';

function makeBot(nodeId: string, id: string, name = id): ClusterBotEntry {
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
        created_at: '2026-12-28T00:00:00Z',
        updated_at: '2026-12-28T00:00:00Z',
      },
      state: 'sleeping',
      pending_requests: 0,
      unread_count: 0,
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

describe('unified roster ordering, anti-dilution partitioning, WS incremental merge, and routing', () => {
  test('coexists Bots, plugin conversations, and human sessions in shared cross-type drag-reorder order', () => {
    const bots = [makeBot('mb3', 'alpha'), makeBot('mb3', 'beta')];
    const convs = [
      makePluginConv('mb3', 'bridge', 'team-room'),
      makePluginConv('mb3', 'bridge', 'friend-bot', { kind: 'external_bot' }),
    ];
    const sessions = [
      makeSessionEntry('mb3', 's-older-recent', '2026-12-28T09:00:00Z'),
      makeSessionEntry('debian-dev', 's-newer-recent', '2026-12-28T11:00:00Z'),
    ];

    expect(canonicalSessionOrderKey('mb3', 's-1')).toBe('mb3:sess:s-1');
    expect(normalizeBotOrderKey('local:sess:s-1', 'mb3')).toBe('mb3:sess:s-1');

    // Default order: staticBots -> staticPluginConvs -> primarySessions (updated_at desc)
    const initial = mergeUnifiedConversationsRoster(bots, convs, sessions, [], 'mb3');
    expect(initial.map((e) => e.orderKey)).toEqual([
      'mb3:alpha',
      'mb3:beta',
      'mb3:conv:bridge:friend-bot',
      'mb3:conv:bridge:team-room',
      'debian-dev:sess:s-newer-recent',
      'mb3:sess:s-older-recent',
    ]);

    // Drag a human session (`debian-dev:sess:s-newer-recent`) to the very top above Bots!
    const allKeys = buildUnifiedGlobalOrderKeys(['offline-node:bot-z'], initial, 'mb3');
    const rawReordered = reorderBotKeysWithinSubset({
      allOrderedKeys: allKeys,
      visibleKeys: initial.map((e) => e.orderKey),
      fromKey: 'debian-dev:sess:s-newer-recent',
      toKey: 'mb3:alpha',
      position: 'before',
    });
    const pruned = pruneTrailingAutoSessionOrderKeys(
      rawReordered,
      ['offline-node:bot-z'],
      'debian-dev:sess:s-newer-recent',
      'mb3',
    );
    // Offline key preserved, dragged session kept at top, untouched trailing recent session NOT locked forever!
    expect(pruned).toContain('offline-node:bot-z');
    expect(pruned).toContain('debian-dev:sess:s-newer-recent');
    expect(pruned).not.toContain('mb3:sess:s-older-recent');

    const afterDrag = mergeUnifiedConversationsRoster(bots, convs, sessions, pruned, 'mb3');
    expect(afterDrag.map((e) => e.orderKey)).toEqual([
      'debian-dev:sess:s-newer-recent',
      'mb3:alpha',
      'mb3:beta',
      'mb3:conv:bridge:friend-bot',
      'mb3:conv:bridge:team-room',
      'mb3:sess:s-older-recent',
    ]);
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
