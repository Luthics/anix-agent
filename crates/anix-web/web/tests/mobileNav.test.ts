import { describe, expect, test } from 'bun:test';
import {
  computeBotBadgeTotals,
  computeChatUnreadTotals,
  computePluginBadgeSummary,
  computeSessionActionableTotals,
  countSessionUnread,
  formatMobileBackBadge,
  mobileTabForView,
  resolveInitialMobileNav,
  shouldShowMobileBottomTabs,
} from '../src/lib/mobileNav';
import { parseAppRoute } from '../src/lib/router';
import type { ClusterBotEntry } from '../src/hooks/useClusterBots';
import type { ClusterSessionEntry } from '../src/hooks/useClusterSessions';
import type { InstalledPluginDto } from '../src/types';

function makeBot(
  id: string,
  hostNodeId: string | null,
  unread: number,
  pendingReq = 0,
): ClusterBotEntry {
  return {
    nodeId: hostNodeId ?? 'luthicszhao-mb3',
    hostNodeId,
    isLocal: hostNodeId === null,
    item: {
      bot: {
        id,
        name: id,
        description: '',
        instructions: '',
        enabled: true,
        export: 'private',
        binding: { policy: 'auto', idle_sleep_secs: 300, muted_in_sidebar: true },
        session_id: `s-${id}`,
      },
      state: 'awake',
      worker_alive: true,
      busy: false,
      pending_inbox: 0,
      pending_requests: pendingReq,
      scheduled_timers: 0,
      trigger_count: 0,
      memory_bytes: 0,
      unread_count: unread,
    },
  };
}

function makeSession(
  id: string,
  hostNodeId: string | null,
  opts?: { unread?: boolean; approval?: boolean; botSource?: boolean; muted?: boolean },
): ClusterSessionEntry {
  return {
    hostNodeId,
    nodeId: hostNodeId ?? 'luthicszhao-mb3',
    isLocal: hostNodeId === null,
    session: {
      id,
      title: id,
      cwd: '/workspace',
      created_at: '2026-12-27T00:00:00Z',
      updated_at: '2026-12-27T00:00:00Z',
      is_busy: false,
      has_pending_approval: Boolean(opts?.approval),
      has_pending_elicitation: false,
      has_unread: Boolean(opts?.unread),
      source: opts?.botSource ? 'bot:helper' : undefined,
      muted_in_sidebar: Boolean(opts?.muted),
    },
  };
}

describe('mobileNav: two-tier route hydration & bottom tab visibility', () => {
  test('hydrates direct Bot and Session URLs into Tier-2 detail, and root list routes into Tier-1 conversations list', () => {
    expect(resolveInitialMobileNav(parseAppRoute('/bots'))).toEqual({
      tab: 'conversations',
      surface: 'list',
    });
    expect(resolveInitialMobileNav(parseAppRoute('/nodes/debian-dev/bots/ai-music'))).toEqual({
      tab: 'conversations',
      surface: 'detail',
    });
    expect(resolveInitialMobileNav(parseAppRoute('/'))).toEqual({
      tab: 'conversations',
      surface: 'list',
    });
    expect(resolveInitialMobileNav(parseAppRoute('/s/s-abc123'))).toEqual({
      tab: 'conversations',
      surface: 'detail',
    });
    expect(resolveInitialMobileNav(parseAppRoute('/p/board'))).toEqual({
      tab: 'plugins',
      surface: 'detail',
    });
    expect(resolveInitialMobileNav(parseAppRoute('/usage'))).toEqual({
      tab: 'more',
      surface: 'detail',
    });
    expect(resolveInitialMobileNav(parseAppRoute('/hive'))).toEqual({
      tab: 'more',
      surface: 'detail',
    });
  });

  test('shows bottom 3-tab bar ONLY on mobile Tier-1 list layer, never on desktop or Tier-2 detail', () => {
    expect(shouldShowMobileBottomTabs(true, 'list')).toBe(true);
    expect(shouldShowMobileBottomTabs(true, 'detail')).toBe(false);
    expect(shouldShowMobileBottomTabs(false, 'list')).toBe(false);
    expect(shouldShowMobileBottomTabs(false, 'detail')).toBe(false);
    expect(mobileTabForView('bots')).toBe('conversations');
    expect(mobileTabForView('chat')).toBe('conversations');
    expect(mobileTabForView('plugin')).toBe('plugins');
    expect(mobileTabForView('schedules')).toBe('more');
    expect(mobileTabForView('usage')).toBe('more');
  });
});

describe('mobileNav: unread badge totals for bottom tabs and Tier-2 back pill', () => {
  test('computes totalUnread and otherUnread excluding the currently open Bot', () => {
    const bots = [
      makeBot('anix-agent', 'debian-dev', 2, 1), // 3
      makeBot('ai-music', 'debian-dev', 4, 0), // 4
      makeBot('local-bot', null, 1, 0), // 1
    ];
    const totals = computeBotBadgeTotals(bots, {
      botId: 'ai-music',
      hostNodeId: 'debian-dev',
      localGatewayId: 'luthicszhao-mb3',
    });
    expect(totals).toEqual({ totalUnread: 8, otherUnread: 4 });

    // Local gateway normalization matches local null hostNodeId
    const localOpen = computeBotBadgeTotals(bots, {
      botId: 'local-bot',
      hostNodeId: 'luthicszhao-mb3',
      localGatewayId: 'luthicszhao-mb3',
    });
    expect(localOpen).toEqual({ totalUnread: 8, otherUnread: 7 });
  });

  test('computes regular chat unread totals excluding bot/muted sessions and active session', () => {
    const sessions = [
      makeSession('s-1', null, { unread: true }),
      makeSession('s-2', 'debian-dev', { approval: true }),
      makeSession('s-3', null, {}),
      makeSession('s-bot', 'debian-dev', { unread: true, botSource: true }),
      makeSession('s-muted', null, { unread: true, muted: true }),
    ];
    const manual = new Set(['__local__:s-3']);
    const totals = computeChatUnreadTotals(sessions, manual, {
      hostNodeId: null,
      sessionId: 's-1',
      localGatewayId: 'luthicszhao-mb3',
    });
    expect(totals).toEqual({ totalUnread: 3, otherUnread: 2 });
  });

  test('aggregates plugin badge counts and dot indicators and formats back badges safely', () => {
    const plugins: InstalledPluginDto[] = [
      {
        id: 'eidren',
        name: 'Eidren',
        version: '1.0.0',
        description: 'Team hub',
        namespaces: [],
        menus: [
          { id: 'im', label: 'IM', entry: 'im.html' },
          { id: 'tickets', label: 'Tickets', entry: 'tickets.html' },
        ],
      },
      {
        id: 'board',
        name: 'Board',
        version: '1.0.0',
        description: 'Agent board',
        namespaces: [],
        entry: 'index.html',
      },
    ];
    expect(
      computePluginBadgeSummary(plugins, {
        'plugin:eidren:im': { count: 3, tone: 'danger' },
        'plugin:board': { dot: true, tone: 'info' },
      }),
    ).toEqual({ totalCount: 3, hasDot: true });

    expect(formatMobileBackBadge(0)).toBeNull();
    expect(formatMobileBackBadge(-2)).toBeNull();
    expect(formatMobileBackBadge(3)).toBe('3');
    expect(formatMobileBackBadge(120)).toBe('99+');
  });

  test('countSessionUnread counts unread/actionable sessions and excludes active session', () => {
    const sessions = [
      makeSession('t-1', null, { unread: true }),
      makeSession('t-2', 'debian-dev', { approval: true }),
      makeSession('t-3', null, {}),
    ];
    expect(countSessionUnread(sessions)).toBe(2);
    expect(
      countSessionUnread(sessions, {
        hostNodeId: null,
        sessionId: 't-1',
        localGatewayId: 'luthicszhao-mb3',
      }),
    ).toBe(1);
    expect(
      countSessionUnread(sessions, {
        hostNodeId: 'luthicszhao-mb3',
        sessionId: 't-1',
        localGatewayId: 'luthicszhao-mb3',
      }),
    ).toBe(1);
  });

  test('computeSessionActionableTotals counts only pending approval/elicitation (never plain stale has_unread)', () => {
    const sessions = [
      makeSession('s-unread-only', null, { unread: true }),
      makeSession('s-approval', 'debian-dev', { approval: true }),
      makeSession('s-idle', null, {}),
    ];
    expect(computeSessionActionableTotals(sessions)).toEqual({
      totalActionable: 1,
      otherActionable: 1,
    });
    expect(
      computeSessionActionableTotals(sessions, {
        hostNodeId: 'debian-dev',
        sessionId: 's-approval',
        localGatewayId: 'luthicszhao-mb3',
      }),
    ).toEqual({
      totalActionable: 1,
      otherActionable: 0,
    });
  });
});
