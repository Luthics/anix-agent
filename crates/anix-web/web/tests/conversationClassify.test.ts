import { describe, expect, test } from 'bun:test';
import {
  canonicalSessionKey,
  collectBotSessionIds,
  filterDirectorySessions,
  filterHumanConversations,
  findBotChildThreads,
  isBotUnderlyingSession,
} from '../src/lib/conversationClassify';
import type { ClusterBotEntry } from '../src/hooks/useClusterBots';
import type { ClusterSessionEntry } from '../src/hooks/useClusterSessions';

function mkSession(
  nodeId: string,
  id: string,
  opts: {
    title?: string;
    updatedAt?: string;
    isBusy?: boolean;
    source?: string | null;
    workflowRunId?: string | null;
    parentSessionId?: string | null;
    parentNode?: string | null;
    delegatedBy?: string | null;
    muted?: boolean;
    turnCount?: number;
  } = {},
): ClusterSessionEntry {
  return {
    hostNodeId: nodeId === 'luthicszhao-mb3' ? null : nodeId,
    nodeId,
    isLocal: nodeId === 'luthicszhao-mb3',
    session: {
      id,
      title: opts.title ?? id,
      cwd: '/workspace',
      updated_at: opts.updatedAt ?? '2026-12-28T10:00:00Z',
      source: opts.source ?? null,
      workflow_run_id: opts.workflowRunId ?? null,
      parent_session_id: opts.parentSessionId ?? null,
      parent_node: opts.parentNode ?? null,
      delegated_by: opts.delegatedBy ?? null,
      muted_in_sidebar: opts.muted ?? false,
      turn_count: opts.turnCount ?? 2,
      is_open: true,
      is_busy: opts.isBusy ?? false,
      has_pending_approval: false,
    },
  };
}

function mkBot(nodeId: string, botId: string, sessionId?: string | null): ClusterBotEntry {
  return {
    hostNodeId: nodeId === 'luthicszhao-mb3' ? null : nodeId,
    nodeId,
    isLocal: nodeId === 'luthicszhao-mb3',
    item: {
      bot: {
        id: botId,
        name: botId,
        description: '',
        instructions: '',
        enabled: true,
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
        session_id: sessionId ?? null,
        created_at: '2026-12-27T00:00:00Z',
        updated_at: '2026-12-28T00:00:00Z',
        wake_count: 1,
      },
      state: 'awake',
      worker_alive: true,
      busy: false,
      pending_inbox: 0,
      pending_requests: 0,
      unread_count: 0,
      open_goals_count: 0,
      scheduled_timers: 0,
      trigger_count: 0,
      memory_bytes: 0,
    },
  };
}

describe('conversationClassify: Bot underlying sessions, child threads, and temp chats', () => {
  const bots = [
    mkBot('debian-dev', 'anix-agent', 's-bot-curr'),
    mkBot('debian-dev', 'eidren', 's-eidren-1'),
  ];
  const botSessionIds = collectBotSessionIds(bots);

  test('isBotUnderlyingSession matches source, workflow_run_id, and known botSessionIds', () => {
    expect(
      isBotUnderlyingSession(mkSession('debian-dev', 's-bot-curr'), botSessionIds),
    ).toBe(true);
    expect(
      isBotUnderlyingSession(
        mkSession('debian-dev', 's-bot-old', { source: 'bot:anix-agent' }),
        botSessionIds,
      ),
    ).toBe(true);
    expect(
      isBotUnderlyingSession(
        mkSession('debian-dev', 's-bot-wf', { workflowRunId: 'bot:anix-agent' }),
        botSessionIds,
      ),
    ).toBe(true);
    expect(
      isBotUnderlyingSession(mkSession('luthicszhao-mb3', 's-human-1'), botSessionIds),
    ).toBe(false);
    expect(canonicalSessionKey('debian-dev', 's-bot-curr')).toBe('debian-dev:s-bot-curr');
  });

  test('findBotChildThreads discovers cross-node delegates across current & rolled-over shifts and sorts busy-first', () => {
    const all: ClusterSessionEntry[] = [
      // Bot's own current and rolled-over underlying sessions (must NOT appear as child threads)
      mkSession('debian-dev', 's-bot-curr', { source: 'bot:anix-agent', isBusy: true }),
      mkSession('debian-dev', 's-bot-prev', { workflowRunId: 'bot:anix-agent' }),
      // Cross-node delegated child spawned from current shift (idle, newer)
      mkSession('luthicszhao-mb3', 's-child-idle-new', {
        parentSessionId: 's-bot-curr',
        parentNode: 'debian-dev',
        updatedAt: '2026-12-28T12:00:00Z',
        isBusy: false,
      }),
      // Cross-node delegated child spawned from pre-rollover shift (busy -> MUST rank #1!)
      mkSession('luthicszhao-mb3', 's-child-busy-old', {
        parentSessionId: 's-bot-prev',
        parentNode: 'debian-dev',
        updatedAt: '2026-12-28T09:00:00Z',
        isBusy: true,
      }),
      // Direct `delegated_by: "bot:anix-agent"` child (idle, older)
      mkSession('cdn-01', 's-child-by-tag', {
        delegatedBy: 'bot:anix-agent',
        updatedAt: '2026-12-28T11:00:00Z',
        isBusy: false,
      }),
      // Unrelated bot's child and human session
      mkSession('debian-dev', 's-other-child', {
        parentSessionId: 's-eidren-1',
        parentNode: 'debian-dev',
        isBusy: true,
      }),
      mkSession('luthicszhao-mb3', 's-human-temp', { updatedAt: '2026-12-28T13:00:00Z' }),
    ];

    const children = findBotChildThreads(
      all,
      new Set(['debian-dev:s-bot-curr']),
      'anix-agent',
      'debian-dev',
    );
    expect(children.map((c) => c.session.id)).toEqual([
      's-child-busy-old',
      's-child-idle-new',
      's-child-by-tag',
    ]);
  });

  test('filterHumanConversations strips bot underlying sessions, bot delegates, transitive subagents, workflows, and muted entries', () => {
    const all: ClusterSessionEntry[] = [
      mkSession('debian-dev', 's-bot-curr', { updatedAt: '2026-12-28T13:00:00Z' }),
      mkSession('debian-dev', 's-bot-old', {
        source: 'bot:anix-agent',
        updatedAt: '2026-12-28T12:50:00Z',
      }),
      mkSession('luthicszhao-mb3', 's-bot-delegate', {
        parentSessionId: 's-bot-curr',
        parentNode: 'debian-dev',
        updatedAt: '2026-12-28T12:40:00Z',
      }),
      mkSession('luthicszhao-mb3', 's-grandchild', {
        parentSessionId: 's-bot-delegate',
        updatedAt: '2026-12-28T12:35:00Z',
      }),
      mkSession('debian-dev', 's-wave-wf', {
        workflowRunId: 'wf_wave_01',
        source: 'workflow:nightly',
        updatedAt: '2026-12-28T12:30:00Z',
      }),
      mkSession('luthicszhao-mb3', 's-muted-ext', {
        muted: true,
        updatedAt: '2026-12-28T12:25:00Z',
      }),
      mkSession('luthicszhao-mb3', 's-human-older', {
        title: 'Debug GPU kernel',
        workflowRunId: 'system:inflight_resume',
        updatedAt: '2026-12-28T10:00:00Z',
      }),
      mkSession('luthics-yii', 's-human-newer', {
        title: 'Quick curl check',
        updatedAt: '2026-12-28T12:10:00Z',
      }),
    ];

    const humanConvs = filterHumanConversations(all, botSessionIds);
    expect(humanConvs.map((e) => e.session.id)).toEqual(['s-human-newer', 's-human-older']);
  });

  test('filterDirectorySessions hides Bot underlying & delegated descendants by default and restores them when toggled ON', () => {
    const all: ClusterSessionEntry[] = [
      mkSession('debian-dev', 's-bot-curr'),
      mkSession('luthicszhao-mb3', 's-bot-delegate', {
        parentSessionId: 's-bot-curr',
        parentNode: 'debian-dev',
      }),
      mkSession('luthicszhao-mb3', 's-human-root'),
      mkSession('luthicszhao-mb3', 's-human-sub', { parentSessionId: 's-human-root' }),
    ];

    const defaultOff = filterDirectorySessions(all, botSessionIds, false);
    expect(defaultOff.hiddenCount).toBe(2);
    expect(defaultOff.visible.map((e) => e.session.id)).toEqual(['s-human-root', 's-human-sub']);

    const toggledOn = filterDirectorySessions(all, botSessionIds, true);
    expect(toggledOn.hiddenCount).toBe(0);
    expect(toggledOn.visible.map((e) => e.session.id)).toEqual([
      's-bot-curr',
      's-bot-delegate',
      's-human-root',
      's-human-sub',
    ]);
  });
});
