import { describe, expect, test } from 'bun:test';
import {
  botEntryKey,
  botEntryMatches,
  filterClusterBots,
  sortClusterBots,
  type ClusterBotEntry,
} from '../src/hooks/useClusterBots';
import {
  botNavId,
  buildSidebarNavRegistry,
  resolveSidebarNav,
  sanitizeSidebarPinnedNavIds,
} from '../src/lib/sidebarNav';
import { makeRecentDockId, pinnableNavIdForRecent } from '../src/lib/recentDock';
import { buildClusterBotMentionCandidates, detectAtMention } from '../src/lib/slash';
import type { BotListItemDto, BotRuntimeState } from '../src/types';

function mkEntry(
  nodeId: string,
  botId: string,
  opts: {
    isLocal?: boolean;
    name?: string;
    state?: BotRuntimeState;
    pendingRequests?: number;
    unreadCount?: number;
    createdAt?: string;
  } = {},
): ClusterBotEntry {
  const isLocal = opts.isLocal ?? false;
  const item: BotListItemDto = {
    bot: {
      id: botId,
      name: opts.name ?? botId,
      description: '',
      instructions: '',
      enabled: (opts.state ?? 'sleeping') !== 'disabled',
      export: 'private',
      tags: [],
      approvers: [],
      allowed_members: [],
      binding: {
        policy: 'auto',
        session_mode: 'persistent',
        idle_sleep_secs: 300,
        muted_in_sidebar: true,
      },
      created_at: opts.createdAt ?? '2026-12-27T00:00:00Z',
      updated_at: '2026-12-27T00:00:00Z',
      wake_count: 0,
    },
    state: opts.state ?? 'sleeping',
    worker_alive: opts.state === 'awake' || opts.state === 'running',
    busy: opts.state === 'running',
    pending_inbox: 0,
    pending_requests: opts.pendingRequests ?? 0,
    unread_count: opts.unreadCount ?? 0,
    open_goals_count: 1,
    scheduled_timers: 0,
    trigger_count: 0,
    memory_bytes: 0,
  };
  return {
    hostNodeId: isLocal ? null : nodeId,
    nodeId,
    isLocal,
    item,
  };
}

describe('Cluster-wide Bot aggregation helpers', () => {
  test('disambiguates identical bot slugs hosted on different cluster nodes', () => {
    const localAssistant = mkEntry('luthicszhao-mb3', 'assistant', { isLocal: true });
    const cloudAssistant = mkEntry('cdn-01', 'assistant', { isLocal: false });

    expect(botEntryKey(localAssistant.hostNodeId, 'assistant')).toBe('local:assistant');
    expect(botEntryKey(cloudAssistant.hostNodeId, 'assistant')).toBe('cdn-01:assistant');

    expect(botEntryMatches(localAssistant, 'assistant', null)).toBe(true);
    expect(botEntryMatches(localAssistant, 'assistant', 'cdn-01')).toBe(false);
    expect(botEntryMatches(cloudAssistant, 'assistant', 'cdn-01')).toBe(true);
    expect(botEntryMatches(cloudAssistant, 'assistant', null)).toBe(false);
  });

  test('sorts strictly by static stable keys (local -> node -> created_at -> name/id) and never jumps on state/pending/unread changes', () => {
    const baseOrder = sortClusterBots([
      mkEntry('vm-0-2-centos', 'b-sleep', {
        state: 'sleeping',
        createdAt: '2026-12-20T00:00:00Z',
      }),
      mkEntry('cdn-01', 'c-newer', {
        state: 'running',
        unreadCount: 9,
        createdAt: '2026-12-26T00:00:00Z',
      }),
      mkEntry('luthicszhao-mb3', 'a-local', {
        isLocal: true,
        state: 'sleeping',
        createdAt: '2026-12-25T00:00:00Z',
      }),
      mkEntry('cdn-01', 'd-older', {
        state: 'sleeping',
        pendingRequests: 0,
        createdAt: '2026-12-21T00:00:00Z',
      }),
    ]);

    expect(baseOrder.map((e) => `${e.nodeId}/${e.item.bot.id}`)).toEqual([
      'luthicszhao-mb3/a-local',
      'cdn-01/d-older',
      'cdn-01/c-newer',
      'vm-0-2-centos/b-sleep',
    ]);

    // Flipping states, pending_requests, and unread_count must keep the EXACT same roster order.
    const mutatedOrder = sortClusterBots([
      mkEntry('vm-0-2-centos', 'b-sleep', {
        state: 'running',
        pendingRequests: 5,
        unreadCount: 12,
        createdAt: '2026-12-20T00:00:00Z',
      }),
      mkEntry('cdn-01', 'c-newer', {
        state: 'disabled',
        pendingRequests: 3,
        unreadCount: 0,
        createdAt: '2026-12-26T00:00:00Z',
      }),
      mkEntry('luthicszhao-mb3', 'a-local', {
        isLocal: true,
        state: 'awake',
        createdAt: '2026-12-25T00:00:00Z',
      }),
      mkEntry('cdn-01', 'd-older', {
        state: 'running',
        pendingRequests: 1,
        unreadCount: 4,
        createdAt: '2026-12-21T00:00:00Z',
      }),
    ]);

    expect(mutatedOrder.map((e) => `${e.nodeId}/${e.item.bot.id}`)).toEqual(
      baseOrder.map((e) => `${e.nodeId}/${e.item.bot.id}`),
    );
  });

  test('filters by node or shows all nodes when nodeFilter is null', () => {
    const all = [
      mkEntry('luthicszhao-mb3', 'local-bot', { isLocal: true }),
      mkEntry('cdn-01', 'cloud-bot'),
      mkEntry('vm-0-2-centos', 'ops-bot'),
    ];
    expect(filterClusterBots(all, null)).toHaveLength(3);
    expect(filterClusterBots(all, 'cdn-01').map((e) => e.item.bot.id)).toEqual(['cloud-bot']);
    expect(filterClusterBots(all, 'luthicszhao-mb3').map((e) => e.item.bot.id)).toEqual([
      'local-bot',
    ]);
  });

  test('supports pinning and recent-dock IDs for both local and remote bots', () => {
    const localBot = mkEntry('luthicszhao-mb3', 'helper', { isLocal: true });
    const remoteBot = mkEntry('cdn-01', 'helper', { isLocal: false });

    expect(botNavId('helper', null)).toBe('bot:helper');
    expect(botNavId('helper', 'cdn-01')).toBe('bot:cdn-01:helper');
    expect(sanitizeSidebarPinnedNavIds(['core:bots', 'bot:helper', 'bot:cdn-01:helper'])).toEqual([
      'core:bots',
      'bot:helper',
      'bot:cdn-01:helper',
    ]);

    const registry = buildSidebarNavRegistry([], [localBot, remoteBot]);
    const botNavs = registry.filter((i) => i.kind === 'bot');
    expect(botNavs).toHaveLength(2);
    expect(botNavs.map((i) => i.id)).toEqual(['bot:helper', 'bot:cdn-01:helper']);

    const resolved = resolveSidebarNav([], ['core:bots', 'bot:cdn-01:helper'], null, [
      localBot,
      remoteBot,
    ]);
    expect(resolved.pinned.map((i) => i.id)).toEqual(['core:bots', 'bot:cdn-01:helper']);
    expect(resolved.overflowBots.map((i) => i.id)).toEqual(['bot:helper']);

    const recentId = makeRecentDockId({
      kind: 'bot',
      botId: 'helper',
      hostNodeId: 'cdn-01',
      label: 'Helper',
    });
    expect(recentId).toBe('bot:cdn-01:helper');
    expect(
      pinnableNavIdForRecent({
        id: recentId,
        kind: 'bot',
        botId: 'helper',
        hostNodeId: 'cdn-01',
        label: 'Helper',
        updatedAt: 1,
      }),
    ).toBe('bot:cdn-01:helper');
  });

  test('human-first @bot mention autocomplete uses bare @id when unique and @node/id only on collision', () => {
    // Chinese text without space triggers @mention; email handles do not.
    expect(detectAtMention('问一下@主助手', '问一下@主助手'.length)).toEqual({
      start: 3,
      end: 7,
      query: '主助手',
    });
    expect(detectAtMention('user@example.com', 'user@example.com'.length)).toBeNull();

    const bots = [
      {
        key: 'debian-dev::main',
        hostNodeId: 'debian-dev',
        id: 'main',
        name: '主助手',
        description: '云端常驻个人主 Agent',
      },
      {
        key: 'debian-dev::ops',
        hostNodeId: 'debian-dev',
        id: 'ops',
        name: 'Debian 运维',
        description: '',
      },
      {
        key: 'vm-0-2-centos::ops',
        hostNodeId: 'vm-0-2-centos',
        id: 'ops',
        name: 'CentOS 运维',
        description: '',
      },
    ];

    // Unique bot ID across cluster inserts clean `@main `, matched by Chinese display name too.
    const mainHits = buildClusterBotMentionCandidates(bots, '主', 'luthics-yii', null);
    expect(mainHits).toHaveLength(1);
    expect(mainHits[0].label).toBe('@main');
    expect(mainHits[0].insertValue).toBe('@main ');
    expect(mainHits[0].badge).toBe('Bot · debian-dev');
    expect(mainHits[0].mentionKind).toBe('bot');

    // Colliding bot IDs across two nodes automatically disambiguate with `@node/id `.
    const opsHits = buildClusterBotMentionCandidates(bots, 'ops', 'luthics-yii', null);
    expect(opsHits.map((c) => c.insertValue)).toEqual(['@debian-dev/ops ', '@vm-0-2-centos/ops ']);

    // Inside `debian-dev::main`'s own chat, excludes self so Bot-to-Bot `@` highlights peers.
    const peerHits = buildClusterBotMentionCandidates(bots, '', 'luthics-yii', 'debian-dev::main');
    expect(peerHits.map((c) => c.id)).not.toContain('mention:bot:debian-dev::main');
    expect(peerHits).toHaveLength(2);
  });
});
