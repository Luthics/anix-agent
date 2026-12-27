import { describe, expect, test } from 'bun:test';
import {
  detectBotUnreadNotificationTriggers,
  shouldFireBotUnreadNotification,
  type BotUnreadPrevState,
} from '../src/lib/botNotifications';
import type { ClusterBotEntry } from '../src/hooks/useClusterBots';

function mkBot(
  nodeId: string,
  botId: string,
  unreadCount: number,
  lastMessageId: string | null,
  preview: string | null = null,
): ClusterBotEntry {
  return {
    hostNodeId: nodeId === 'local' ? null : nodeId,
    nodeId,
    isLocal: nodeId === 'local',
    item: {
      bot: {
        id: botId,
        name: botId,
        description: '',
        instructions: '',
        enabled: true,
        export: 'private',
        binding: {
          policy: 'auto',
          session_mode: 'persistent',
          idle_sleep_secs: 300,
          muted_in_sidebar: true,
        },
        created_at: '2026-12-27T00:00:00Z',
        updated_at: '2026-12-27T00:00:00Z',
        wake_count: 1,
      },
      state: 'awake',
      worker_alive: true,
      busy: false,
      pending_inbox: 0,
      pending_requests: 0,
      open_goals_count: 0,
      scheduled_timers: 0,
      trigger_count: 0,
      memory_bytes: 0,
      unread_count: unreadCount,
      last_message_id: lastMessageId,
      last_message_at: lastMessageId ? '2026-12-27T12:00:00Z' : null,
      last_message_preview: preview,
    },
  };
}

describe('Bot unread notification rising-edge detection', () => {
  test('cold-seeds baseline without firing on initial load, then fires on new message without spamming', () => {
    const empty = new Map<string, BotUnreadPrevState>();

    // Initial load with existing unread = 2 must NOT trigger notification storm.
    const r0 = detectBotUnreadNotificationTriggers(empty, [
      mkBot('debian-dev', 'anix-agent', 2, 'bmsg_1', 'Old unread'),
      mkBot('debian-dev', 'ops', 0, null),
    ]);
    expect(r0.triggers).toHaveLength(0);

    // Same snapshot polled again must NOT re-trigger.
    const r1 = detectBotUnreadNotificationTriggers(r0.nextMap, [
      mkBot('debian-dev', 'anix-agent', 2, 'bmsg_1', 'Old unread'),
      mkBot('debian-dev', 'ops', 0, null),
    ]);
    expect(r1.triggers).toHaveLength(0);

    // New proactive message arrives on `ops` (0 -> 1) and `anix-agent` (2 -> 3): both fire once.
    const r2 = detectBotUnreadNotificationTriggers(r1.nextMap, [
      mkBot('debian-dev', 'anix-agent', 3, 'bmsg_2', 'Build green'),
      mkBot('debian-dev', 'ops', 1, 'bmsg_9', 'Disk 85%'),
    ]);
    expect(r2.triggers.map((t) => `${t.key}:${t.unreadCount}`)).toEqual([
      'debian-dev:anix-agent:3',
      'debian-dev:ops:1',
    ]);

    // Marking read (3 -> 0) must NOT fire a notification.
    const r3 = detectBotUnreadNotificationTriggers(r2.nextMap, [
      mkBot('debian-dev', 'anix-agent', 0, 'bmsg_2', 'Build green'),
      mkBot('debian-dev', 'ops', 1, 'bmsg_9', 'Disk 85%'),
    ]);
    expect(r3.triggers).toHaveLength(0);
  });

  test('suppresses notification only when actively viewing that exact Bot in a focused foreground tab', () => {
    const seed = detectBotUnreadNotificationTriggers(new Map(), [
      mkBot('debian-dev', 'anix-agent', 0, 'bmsg_1'),
    ]).nextMap;
    const { triggers } = detectBotUnreadNotificationTriggers(seed, [
      mkBot('debian-dev', 'anix-agent', 1, 'bmsg_2', 'Ready for review'),
    ]);
    expect(triggers).toHaveLength(1);
    const trig = triggers[0]!;

    // Viewing this exact bot in visible focused tab -> suppressed.
    expect(
      shouldFireBotUnreadNotification(trig, {
        isTabHidden: false,
        isWindowFocused: true,
        activeView: 'bots',
        activeBotKey: 'debian-dev:anix-agent',
      }),
    ).toBe(false);

    // Viewing another bot -> fires!
    expect(
      shouldFireBotUnreadNotification(trig, {
        isTabHidden: false,
        isWindowFocused: true,
        activeView: 'bots',
        activeBotKey: 'debian-dev:ops',
      }),
    ).toBe(true);

    // On chat view -> fires!
    expect(
      shouldFireBotUnreadNotification(trig, {
        isTabHidden: false,
        isWindowFocused: true,
        activeView: 'chat',
        activeBotKey: null,
      }),
    ).toBe(true);

    // Tab backgrounded even while sitting on that bot -> fires!
    expect(
      shouldFireBotUnreadNotification(trig, {
        isTabHidden: true,
        isWindowFocused: false,
        activeView: 'bots',
        activeBotKey: 'debian-dev:anix-agent',
      }),
    ).toBe(true);
  });
});
