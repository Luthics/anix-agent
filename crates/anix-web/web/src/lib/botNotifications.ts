import { botEntryKey, type ClusterBotEntry } from '../hooks/useClusterBots';

export interface BotUnreadPrevState {
  unreadCount: number;
  lastMessageId: string | null;
}

export interface BotUnreadTrigger {
  key: string;
  entry: ClusterBotEntry;
  unreadCount: number;
  lastMessageId: string | null;
}

/**
 * Cold-seeded rising-edge detector for Bot proactive unread messages.
 *
 * - First time a Bot key is observed (page load / newly discovered node), seeds the baseline
 *   without firing a notification so existing unread counts never trigger a boot storm.
 * - Fires when `unread_count > 0` AND either `unread_count` increased or a newer
 *   `last_message_id` arrived.
 */
export function detectBotUnreadNotificationTriggers(
  prevMap: ReadonlyMap<string, BotUnreadPrevState>,
  bots: readonly ClusterBotEntry[],
): {
  triggers: BotUnreadTrigger[];
  nextMap: Map<string, BotUnreadPrevState>;
} {
  const nextMap = new Map<string, BotUnreadPrevState>();
  const triggers: BotUnreadTrigger[] = [];

  for (const entry of bots) {
    const key = botEntryKey(entry.hostNodeId, entry.item.bot.id);
    const unreadCount = Math.max(0, entry.item.unread_count ?? 0);
    const lastMessageId = entry.item.last_message_id ?? null;

    nextMap.set(key, { unreadCount, lastMessageId });

    const prev = prevMap.get(key);
    if (!prev) {
      // Cold-seed baseline without alerting.
      continue;
    }
    if (unreadCount <= 0) continue;

    const unreadIncreased = unreadCount > prev.unreadCount;
    const messageAdvanced =
      lastMessageId !== null && lastMessageId !== prev.lastMessageId;

    if (unreadIncreased || messageAdvanced) {
      triggers.push({
        key,
        entry,
        unreadCount,
        lastMessageId,
      });
    }
  }

  return { triggers, nextMap };
}

export interface BotNotificationDeliveryContext {
  isTabHidden: boolean;
  isWindowFocused: boolean;
  activeView: string;
  activeBotKey: string | null;
}

/**
 * Suppresses desktop alert / chime only when the user is actively viewing that exact Bot
 * in a visible, focused foreground browser tab.
 */
export function shouldFireBotUnreadNotification(
  trigger: BotUnreadTrigger,
  ctx: BotNotificationDeliveryContext,
): boolean {
  const activelyViewingThisBot =
    !ctx.isTabHidden &&
    ctx.isWindowFocused &&
    ctx.activeView === 'bots' &&
    ctx.activeBotKey === trigger.key;
  return !activelyViewingThisBot;
}
