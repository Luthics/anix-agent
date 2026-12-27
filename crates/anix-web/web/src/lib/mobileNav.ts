import type { ClusterBotEntry } from '../hooks/useClusterBots';
import type { ClusterSessionEntry } from '../hooks/useClusterSessions';
import { normalizeBotHostNodeId } from './botViewState';
import type { AppRoute } from './router';
import { pluginNavId } from './sidebarNav';
import type { InstalledPluginDto, PluginBadgeDto } from '../types';

export type MobileTabId = 'bots' | 'chat' | 'plugins' | 'more';
export type MobileSurfaceMode = 'list' | 'detail';

export type AppViewKind =
  | 'chat'
  | 'bots'
  | 'schedules'
  | 'hive'
  | 'plugin'
  | 'workflows'
  | 'tasks'
  | 'usage';

/**
 * Determine initial mobile tab and two-tier surface directly from the parsed URL route:
 * - Direct Bot URL (`/bots/<id>` or `/nodes/<n>/bots/<id>`) -> `bots` tab, `detail` (Tier-2 chat)
 * - Direct Session URL (`/s/<id>` or `/nodes/<n>/s/<id>`) -> `chat` tab, `detail` (Tier-2 chat)
 * - Direct IoT URL (`/iot/<id>`) -> `chat` tab, `detail`
 * - Direct Plugin URL (`/p/<id>`) -> `plugins` tab, `detail`
 * - Direct Feature URL (`/usage`, `/schedules`, `/hive`, `/tasks`, `/workflows`) -> `more` tab, `detail`
 * - Root `/bots` -> `bots` tab, `list` (Tier-1 full-screen Bot list + bottom 4-Tab bar)
 * - Root `/` -> `chat` tab, `list` (Tier-1 full-screen Session list + bottom 4-Tab bar)
 */
export function resolveInitialMobileNav(route: AppRoute): {
  tab: MobileTabId;
  surface: MobileSurfaceMode;
} {
  switch (route.view) {
    case 'bots':
      return { tab: 'bots', surface: route.botId ? 'detail' : 'list' };
    case 'chat':
      return { tab: 'chat', surface: route.sessionId ? 'detail' : 'list' };
    case 'iot':
      return { tab: 'chat', surface: 'detail' };
    case 'plugin':
      return { tab: 'plugins', surface: 'detail' };
    case 'usage':
    case 'schedules':
    case 'hive':
    case 'tasks':
    case 'workflows':
      return { tab: 'more', surface: 'detail' };
  }
}

export function mobileTabForView(view: AppViewKind): MobileTabId {
  switch (view) {
    case 'bots':
      return 'bots';
    case 'chat':
      return 'chat';
    case 'plugin':
      return 'plugins';
    case 'usage':
    case 'schedules':
    case 'hive':
    case 'tasks':
    case 'workflows':
      return 'more';
  }
}

export function shouldShowMobileBottomTabs(
  isMobile: boolean,
  surface: MobileSurfaceMode,
): boolean {
  return isMobile && surface === 'list';
}

export interface BotBadgeTotals {
  /** Aggregate unread proactive messages + pending requests across ALL bots (Bottom Tab badge). */
  totalUnread: number;
  /** Aggregate unread + pending requests across all bots EXCEPT the currently open Bot (`← N` badge). */
  otherUnread: number;
}

export function computeBotBadgeTotals(
  bots: readonly ClusterBotEntry[],
  exclude?: {
    botId: string | null;
    hostNodeId: string | null;
    localGatewayId?: string | null;
  },
): BotBadgeTotals {
  const excludedHost = exclude
    ? normalizeBotHostNodeId(exclude.hostNodeId, exclude.localGatewayId)
    : null;
  let totalUnread = 0;
  let otherUnread = 0;
  for (const entry of bots) {
    const count = (entry.item.unread_count ?? 0) + (entry.item.pending_requests ?? 0);
    if (count <= 0) continue;
    totalUnread += count;
    const entryHost = normalizeBotHostNodeId(entry.hostNodeId, exclude?.localGatewayId);
    const isExcluded =
      Boolean(exclude?.botId) &&
      entry.item.bot.id === exclude?.botId &&
      entryHost === excludedHost;
    if (!isExcluded) {
      otherUnread += count;
    }
  }
  return { totalUnread, otherUnread };
}

export interface ChatBadgeTotals {
  totalUnread: number;
  otherUnread: number;
}

export function computeChatUnreadTotals(
  sessions: readonly ClusterSessionEntry[],
  manuallyUnreadKeys: ReadonlySet<string>,
  exclude?: {
    hostNodeId: string | null;
    sessionId: string | null;
    localGatewayId?: string | null;
  },
): ChatBadgeTotals {
  const excludedHost = exclude
    ? normalizeBotHostNodeId(exclude.hostNodeId, exclude.localGatewayId)
    : null;
  let totalUnread = 0;
  let otherUnread = 0;
  for (const e of sessions) {
    if (e.session.source?.startsWith('bot:') || e.session.muted_in_sidebar) continue;
    const key = `${e.hostNodeId ?? '__local__'}:${e.session.id}`;
    const unread = Boolean(
      e.session.has_pending_approval ||
        e.session.has_pending_elicitation ||
        e.session.has_unread ||
        manuallyUnreadKeys.has(key),
    );
    if (!unread) continue;
    totalUnread += 1;
    const entryHost = normalizeBotHostNodeId(e.hostNodeId, exclude?.localGatewayId);
    const isExcluded =
      Boolean(exclude?.sessionId) &&
      e.session.id === exclude?.sessionId &&
      entryHost === excludedHost;
    if (!isExcluded) {
      otherUnread += 1;
    }
  }
  return { totalUnread, otherUnread };
}

export interface PluginBadgeSummary {
  totalCount: number;
  hasDot: boolean;
}

export function computePluginBadgeSummary(
  installedPlugins: readonly InstalledPluginDto[],
  pluginBadges: Record<string, PluginBadgeDto>,
): PluginBadgeSummary {
  let totalCount = 0;
  let hasDot = false;
  const seen = new Set<string>();

  const inspectKey = (navId: string) => {
    if (seen.has(navId)) return;
    seen.add(navId);
    const b = pluginBadges[navId];
    if (!b) return;
    if (typeof b.count === 'number' && b.count > 0) {
      totalCount += b.count;
    } else if (b.dot || b.label) {
      hasDot = true;
    }
  };

  for (const plugin of installedPlugins) {
    inspectKey(pluginNavId(plugin.id, null));
    for (const m of plugin.menus ?? []) {
      inspectKey(pluginNavId(plugin.id, m.id));
    }
  }
  return { totalCount, hasDot };
}

export function formatMobileBackBadge(count: number): string | null {
  if (!Number.isFinite(count) || count <= 0) return null;
  return count > 99 ? '99+' : String(Math.floor(count));
}
