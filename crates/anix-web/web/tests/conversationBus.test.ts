import { describe, expect, test } from 'bun:test';
import type { ClusterBotEntry } from '../src/hooks/useClusterBots';
import { reorderBotKeysWithinSubset } from '../src/lib/botOrder';
import {
  applyConversationWsEvent,
  buildSyntheticConversationSnapshot,
  buildUnifiedGlobalOrderKeys,
  canonicalPluginConvOrderKey,
  computePluginConvBadgeTotals,
  conversationMessageToTimelineItem,
  isSafeConversationId,
  mergeConversationMessages,
  mergeUnifiedConversationsRoster,
  pluginConvSelectionKey,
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

describe('unified roster ordering, WS incremental merge, and routing', () => {
  test('coexists native Bot keys and plugin conversation keys in shared drag-reorder order', () => {
    const bots = [makeBot('mb3', 'alpha'), makeBot('mb3', 'beta')];
    const convs = [
      makePluginConv('mb3', 'bridge', 'team-room'),
      makePluginConv('mb3', 'bridge', 'friend-bot', { kind: 'external_bot' }),
    ];

    const initial = mergeUnifiedConversationsRoster(bots, convs, [], 'mb3');
    expect(initial.map((e) => e.orderKey)).toEqual([
      'mb3:alpha',
      'mb3:beta',
      'mb3:conv:bridge:friend-bot',
      'mb3:conv:bridge:team-room',
    ]);

    // Drag `mb3:conv:bridge:team-room` before `mb3:alpha` using shared reorder helper!
    const allKeys = buildUnifiedGlobalOrderKeys([], initial, 'mb3');
    const reorderedKeys = reorderBotKeysWithinSubset({
      allOrderedKeys: allKeys,
      visibleKeys: allKeys,
      fromKey: 'mb3:conv:bridge:team-room',
      toKey: 'mb3:alpha',
      position: 'before',
    });
    const afterDrag = mergeUnifiedConversationsRoster(bots, convs, reorderedKeys, 'mb3');
    expect(afterDrag.map((e) => e.orderKey)).toEqual([
      'mb3:conv:bridge:team-room',
      'mb3:alpha',
      'mb3:beta',
      'mb3:conv:bridge:friend-bot',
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
