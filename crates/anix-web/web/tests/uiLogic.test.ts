import { describe, expect, test } from 'bun:test';
import { scoreMatch } from '../src/components/CommandPaletteModal';
import { parseSchemaFields } from '../src/components/ElicitationBanner';
import {
  computeAutoLayout,
  isMeasuredLatency,
  isPublicAdvertise,
} from '../src/components/HiveCanvas';
import { summarizePlanSteps } from '../src/components/PlanChecklist';
import { computeStreaks, niceAxisCeiling } from '../src/components/UsageDashboard';
import {
  type ClusterSessionEntry,
  isAutomatedSubsession,
  isSessionPriority,
  partitionPriorityFeed,
  sessionPriorityRank,
} from '../src/hooks/useClusterSessions';
import {
  DEFAULT_DISPLAY_PREFS,
  hiveWindowShortLabel,
  hiveWindowToMs,
  isCompactModeEnabled,
  parseDisplayPrefs,
} from '../src/hooks/useDisplayPrefs';
import {
  computeHourlyRhythm,
  computeHourlyScaleMaxSecs,
  deduplicateAttentionSpans,
  fmtDurationSecs,
  fmtLocalClockRange,
  formatHourlyAxisTick,
  sameSpanContext,
  splitSpansByLocalDay,
  summarizeAttentionSpans,
} from '../src/lib/attentionMath';
import type { AttentionSpanDto, ElicitationSummary, GlobalMeshView, SessionListItem } from '../src/types';

function sess(overrides: Partial<SessionListItem> = {}): SessionListItem {
  return {
    id: 's-1',
    title: 'Chat',
    cwd: '/tmp',
    updated_at: '2026-12-15T00:00:00Z',
    is_open: false,
    is_busy: false,
    has_unread: false,
    has_pending_approval: false,
    has_pending_elicitation: false,
    worker_count: 1,
    ...overrides,
  };
}

describe('useClusterSessions priority ordering', () => {
  test('orders approval > elicitation > unread-only > busy > idle', () => {
    const approval = sess({ has_pending_approval: true });
    const elicitation = sess({ has_pending_elicitation: true });
    const unread = sess({ has_unread: true, is_busy: false });
    const busy = sess({ is_busy: true, has_unread: true }); // busy suppresses stale unread
    const idle = sess();

    expect(isSessionPriority(approval)).toBe(true);
    expect(isSessionPriority(idle)).toBe(false);
    expect(sessionPriorityRank(approval)).toBeGreaterThan(sessionPriorityRank(elicitation));
    expect(sessionPriorityRank(elicitation)).toBeGreaterThan(sessionPriorityRank(unread));
    expect(sessionPriorityRank(unread)).toBeGreaterThan(sessionPriorityRank(busy));
    expect(sessionPriorityRank(busy)).toBeGreaterThan(sessionPriorityRank(idle));
  });

  test('partitionPriorityFeed filters automated subsessions by default while keeping approvals, pinned, and sticky active items', () => {
    const mk = (id: string, overrides: Partial<SessionListItem> = {}): ClusterSessionEntry => ({
      hostNodeId: null,
      nodeId: 'local',
      isLocal: true,
      session: sess({ id, ...overrides }),
    });

    const entries = [
      mk('s-human-unread', { has_unread: true, updated_at: '2026-12-18T10:00:00Z' }),
      mk('s-sticky-read', { has_unread: false, updated_at: '2026-12-18T09:50:00Z' }),
      mk('s-pinned-idle', { updated_at: '2026-12-18T09:00:00Z' }),
      mk('s-human-running', { is_busy: true, updated_at: '2026-12-18T10:05:00Z' }),
      mk('s-sub-unread', {
        parent_session_id: 's-pinned-idle',
        delegated_by: 'mcp:anix',
        has_unread: true,
        updated_at: '2026-12-18T10:10:00Z',
      }),
      mk('s-sub-running', {
        delegated_by: 'cli:session',
        is_busy: true,
        updated_at: '2026-12-18T10:12:00Z',
      }),
      mk('s-sub-approval', {
        parent_session_id: 's-pinned-idle',
        has_pending_approval: true,
        updated_at: '2026-12-18T10:15:00Z',
      }),
    ];

    expect(isAutomatedSubsession(entries[4].session)).toBe(true);
    expect(isAutomatedSubsession(entries[0].session)).toBe(false);

    const hidden = partitionPriorityFeed({
      entries,
      pinnedSessionSet: new Set(['local:s-pinned-idle']),
      showAutomated: false,
      activeCompositeId: 'local:s-sticky-read',
      stickyAttentionKey: 'local:s-sticky-read',
      stableOrder: new Map(),
      timeBucketLabel: () => 'Today',
    });

    // Approval subagent ALWAYS surfaces; unread/running subs are hidden; sticky read stays put.
    expect(hidden.attentionEntries.map((e) => e.session.id)).toEqual([
      's-sub-approval',
      's-human-unread',
      's-sticky-read',
    ]);
    expect(hidden.pinnedEntries.map((e) => e.session.id)).toEqual(['s-pinned-idle']);
    expect(hidden.runningEntries.map((e) => e.session.id)).toEqual(['s-human-running']);
    expect(hidden.hiddenAutomatedCount).toBe(2);
    expect(hidden.hiddenAutomatedRunningCount).toBe(1);
    expect(hidden.hiddenAutomatedUnreadCount).toBe(1);
    // Mark-all-read covers both visible and stale automated unread dots.
    expect(hidden.clearableUnreadEntries.map((e) => e.session.id)).toEqual([
      's-human-unread',
      's-sub-unread',
    ]);

    const shown = partitionPriorityFeed({
      entries,
      pinnedSessionSet: new Set(['local:s-pinned-idle']),
      showAutomated: true,
      activeCompositeId: null,
      stickyAttentionKey: null,
      stableOrder: new Map(),
      timeBucketLabel: () => 'Today',
    });
    expect(shown.hiddenAutomatedCount).toBe(0);
    expect(shown.attentionEntries.map((e) => e.session.id)).toEqual([
      's-sub-approval',
      's-sub-unread',
      's-human-unread',
    ]);
    expect(shown.runningEntries.map((e) => e.session.id)).toEqual([
      's-sub-running',
      's-human-running',
    ]);
  });
});

describe('useDisplayPrefs parsing, clamping, and migration', () => {
  test('migrates legacy expand flags to detailed mode and clamps numeric limits', () => {
    expect(parseDisplayPrefs(null)).toEqual(DEFAULT_DISPLAY_PREFS);
    expect(parseDisplayPrefs('{invalid json')).toEqual(DEFAULT_DISPLAY_PREFS);

    const migrated = parseDisplayPrefs(
      JSON.stringify({
        expandThinkingByDefault: true,
        hiveMaxAgentsPerNode: 999,
        sidebarSessionsPerFolder: -5,
        chatWidth: 'wide',
      }),
    );
    expect(migrated.transcriptMode).toBe('detailed');
    expect(migrated.hiveMaxAgentsPerNode).toBe(48);
    expect(migrated.sidebarSessionsPerFolder).toBe(DEFAULT_DISPLAY_PREFS.sidebarSessionsPerFolder);
    expect(migrated.chatWidth).toBe('wide');
    expect(isCompactModeEnabled(migrated)).toBe(false);
    expect(
      isCompactModeEnabled({
        ...migrated,
        transcriptMode: 'compact',
        compactMetrics: true,
        showDevControls: false,
      }),
    ).toBe(true);
    expect(hiveWindowToMs('6h')).toBe(6 * 3600 * 1000);
    expect(hiveWindowToMs('live')).toBe(0);
    expect(hiveWindowToMs('all')).toBeNull();
    expect(hiveWindowShortLabel('24h')).toBe('≤24h');
  });
});

describe('PlanChecklist summarizePlanSteps', () => {
  test('respects headline precedence (in_progress > allDone > failed > pending > empty)', () => {
    expect(summarizePlanSteps([]).headline).toBe('Plan');
    expect(
      summarizePlanSteps([
        { title: 'Step 1', status: 'done' },
        { title: 'Step 2', status: 'in_progress' },
        { title: 'Step 3', status: 'failed' },
      ]).headline,
    ).toBe('Step 2');

    const doneSummary = summarizePlanSteps([
      { title: 'A', status: 'done' },
      { title: 'B', status: 'skipped' },
    ]);
    expect(doneSummary.allDone).toBe(true);
    expect(doneSummary.headline).toBe('All steps completed');

    const failSummary = summarizePlanSteps([
      { title: 'A', status: 'done' },
      { title: 'B', status: 'failed' },
    ]);
    expect(failSummary.failedCount).toBe(1);
    expect(failSummary.headline).toBe('B');
  });
});

describe('ElicitationBanner parseSchemaFields', () => {
  test('sorts q1/q2/q10 numerically, pairs *_other fields, and classifies field kinds', () => {
    const summary: ElicitationSummary = {
      elicitation_id: 'el-1',
      session_id: 's-1',
      worker_id: 'main',
      mode: 'form',
      message: 'Configure deployment',
      requested_schema: {
        type: 'object',
        required: ['q1', 'q2'],
        properties: {
          q10: { type: 'boolean', title: 'Dry run?' },
          q2: {
            type: 'array',
            title: 'Targets',
            items: { enum: ['mac', 'linux'], enumNames: ['macOS', 'Linux'] },
          },
          q1: {
            type: 'string',
            title: 'Mode',
            oneOf: [
              { const: 'fast', title: 'Fast' },
              { const: 'safe', title: 'Safe' },
            ],
          },
          q1_other: { type: 'string', title: 'Other mode' },
        },
      },
    };
    const fields = parseSchemaFields(summary);
    expect(fields.map((f) => f.key)).toEqual(['q1', 'q2', 'q10']);
    expect(fields[0].kind).toBe('single');
    expect(fields[0].otherKey).toBe('q1_other');
    expect(fields[0].required).toBe(true);
    expect(fields[1].kind).toBe('multi');
    expect(fields[1].options[0]).toEqual({ value: 'mac', label: 'macOS' });
    expect(fields[2].kind).toBe('boolean');

    expect(parseSchemaFields({ ...summary, mode: 'url' })).toEqual([]);
  });
});

describe('CommandPaletteModal scoreMatch', () => {
  test('ranks exact > prefix > substring > ordered subsequence and rejects missing tokens', () => {
    const exact = scoreMatch(['hive'], 'hive', 'hive topology');
    const prefix = scoreMatch(['hiv'], 'hive', 'hive topology');
    const sub = scoreMatch(['ive'], 'hive', 'hive topology');
    const subseq = scoreMatch(['flup'], 'other', 'fleet push upgrade');
    const miss = scoreMatch(['hive', 'zzz'], 'hive', 'hive topology');

    expect(exact).toBeGreaterThan(prefix);
    expect(prefix).toBeGreaterThan(sub);
    expect(subseq).toBeGreaterThan(0);
    expect(miss).toBe(-1);
  });
});

describe('UsageDashboard pure math', () => {
  test('computeStreaks handles gaps, unsorted dates, and today/yesterday grace window', () => {
    const origNow = Date.now;
    Date.now = () => Date.parse('2026-12-15T10:00:00Z');
    try {
      expect(computeStreaks(new Set())).toEqual({ current: 0, longest: 0 });
      const active = computeStreaks(
        new Set(['2026-12-14', '2026-12-13', '2026-12-12', '2026-12-01', '2026-12-02']),
      );
      expect(active).toEqual({ current: 3, longest: 3 });

      const broken = computeStreaks(new Set(['2026-12-10', '2026-12-11', '2026-12-12']));
      expect(broken).toEqual({ current: 0, longest: 3 });
    } finally {
      Date.now = origNow;
    }
  });

  test('niceAxisCeiling rounds up to human-readable chart steps', () => {
    expect(niceAxisCeiling(0)).toBe(0);
    expect(niceAxisCeiling(12)).toBe(15);
    expect(niceAxisCeiling(180)).toBe(200);
    expect(niceAxisCeiling(4_200)).toBe(5_000);
  });
});

describe('HiveCanvas topology helpers', () => {
  test('isPublicAdvertise rejects RFC1918/CGNAT/loopback and accepts public IP/domains', () => {
    expect(isPublicAdvertise('10.0.0.1:19001')).toBe(false);
    expect(isPublicAdvertise('192.168.1.5:19001')).toBe(false);
    expect(isPublicAdvertise('100.64.0.3:19001')).toBe(false);
    expect(isPublicAdvertise('172.16.0.1:19001')).toBe(false);
    expect(isPublicAdvertise('172.31.255.1:19001')).toBe(false);
    expect(isPublicAdvertise('127.0.0.1:19001')).toBe(false);

    expect(isPublicAdvertise('172.32.0.1:19001')).toBe(true);
    expect(isPublicAdvertise('1.1.1.1:39777')).toBe(true);
    expect(isPublicAdvertise('anixh://relay.example.com:19001')).toBe(true);
  });

  test('isMeasuredLatency filters 500ms unprobed placeholder and computeAutoLayout places nodes', () => {
    expect(
      isMeasuredLatency({
        from: 'a',
        to: 'b',
        endpoint: 'anixh://b',
        ewma_latency_ms: 500,
        successes: 0,
        failures: 0,
        healthy: true,
      }),
    ).toBe(false);
    expect(
      isMeasuredLatency({
        from: 'a',
        to: 'b',
        endpoint: 'anixh://b',
        ewma_latency_ms: 18,
        successes: 3,
        failures: 0,
        healthy: true,
      }),
    ).toBe(true);

    const mesh: GlobalMeshView = {
      local_node_id: 'mac',
      entry: 'local',
      crawled_at_ms: 1,
      nodes: [
        { id: 'mac', kind: 'gateway', is_local: true, online: true, capabilities: [], labels: {} },
        {
          id: 'cdn-01',
          kind: 'gateway',
          is_local: false,
          online: true,
          advertise: '1.1.1.1:39777',
          capabilities: [],
          labels: {},
        },
        {
          id: 'agent-1',
          kind: 'agent',
          host_gateway: 'mac',
          is_local: false,
          online: true,
          capabilities: [],
          labels: {},
        },
      ],
      edges: [],
      recent_events: [],
    };
    const pos = computeAutoLayout(mesh, 1000, 800);
    expect(pos.mac).toBeDefined();
    expect(pos['cdn-01']).toBeDefined();
    expect(pos['agent-1']).toBeDefined();
  });
});

describe('AttentionPanel pure math', () => {
  const mkSpan = (overrides: Partial<AttentionSpanDto> = {}): AttentionSpanDto => ({
    start: 1_797_400_000,
    end: 1_797_400_120,
    source: 'webui',
    client_id: 'desk-1',
    device: 'desktop',
    kind: 'reading',
    view: 'chat',
    node_id: null,
    session_id: 's1',
    session_title: 'Session 1',
    cwd: '/tmp/proj',
    backend: 'anix',
    ...overrides,
  });

  test('deduplicateAttentionSpans enforces 1.0x ceiling via Last-Active-Wins', () => {
    const t0 = 1_797_400_000;
    const deduped = deduplicateAttentionSpans([
      mkSpan({ start: t0, end: t0 + 180, client_id: 'desk-1', device: 'desktop', session_id: 's1' }),
      mkSpan({
        start: t0 + 60,
        end: t0 + 120,
        client_id: 'mob-1',
        device: 'mobile',
        kind: 'reviewing',
        session_id: 's2',
      }),
    ]);
    expect(deduped.length).toBe(3);
    const total = deduped.reduce((acc, s) => acc + (s.end - s.start), 0);
    expect(total).toBe(180);
    expect(deduped[0]).toMatchObject({ start: t0, end: t0 + 60, device: 'desktop' });
    expect(deduped[1]).toMatchObject({ start: t0 + 60, end: t0 + 120, device: 'mobile' });
    expect(deduped[2]).toMatchObject({ start: t0 + 120, end: t0 + 180, device: 'desktop' });
  });

  test('deduplicateAttentionSpans respects activated_at across checkpoints and never inflates gaps', () => {
    const t0 = 1_797_400_000;
    // Desktop started at t0 and emitted a 5-min checkpoint chunk [300..400] with activated_at=t0.
    // Mobile genuinely activated later at t0+250..t0+350 -> mobile must own [250..350].
    const deduped = deduplicateAttentionSpans([
      mkSpan({ start: t0, end: t0 + 300, activated_at: t0, client_id: 'desk-1', device: 'desktop', session_id: 's1' }),
      mkSpan({ start: t0 + 300, end: t0 + 400, activated_at: t0, client_id: 'desk-1', device: 'desktop', session_id: 's1' }),
      mkSpan({ start: t0 + 250, end: t0 + 350, activated_at: t0 + 250, client_id: 'mob-1', device: 'mobile', session_id: 's2' }),
    ]);
    const mobSecs = deduped
      .filter((s) => s.device === 'mobile')
      .reduce((a, s) => a + (s.end - s.start), 0);
    const deskSecs = deduped
      .filter((s) => s.device === 'desktop')
      .reduce((a, s) => a + (s.end - s.start), 0);
    expect(mobSecs).toBe(100);
    expect(deskSecs).toBe(300);

    // A 2s gap between same-context spans must not be bridged into fake extra seconds.
    const gapped = summarizeAttentionSpans(
      [
        mkSpan({ start: t0, end: t0 + 20 }),
        mkSpan({ start: t0 + 22, end: t0 + 42 }),
      ],
      480,
    );
    expect(gapped.rawSecs).toBe(40);
    expect(gapped.totalSecs).toBe(40);
  });

  test('splitSpansByLocalDay accurately splits across local midnight (UTC+8)', () => {
    // 2026-12-16 15:45:00Z == 2026-12-16 23:45:00 UTC+8
    // 2026-12-16 16:20:00Z == 2026-12-17 00:20:00 UTC+8
    const start = Math.floor(Date.parse('2026-12-16T15:45:00Z') / 1000);
    const end = Math.floor(Date.parse('2026-12-16T16:20:00Z') / 1000);
    const blocks = splitSpansByLocalDay([mkSpan({ start, end, device: 'mobile' })], 480);
    expect(blocks.length).toBe(2);
    expect(blocks[0].date).toBe('2026-12-16');
    expect(blocks[0].startMin).toBe(23 * 60 + 45);
    expect(blocks[0].endMin).toBe(24 * 60);
    expect(blocks[0].durationSecs).toBe(15 * 60);

    expect(blocks[1].date).toBe('2026-12-17');
    expect(blocks[1].startMin).toBe(0);
    expect(blocks[1].endMin).toBe(20);
    expect(blocks[1].durationSecs).toBe(20 * 60);

    expect(fmtLocalClockRange(start, end, 480)).toBe('23:45 – 00:20');
  });

  test('summarizeAttentionSpans computes hourly rhythm, switches, and focus blocks', () => {
    // 2026-12-16 21:00..21:10 UTC+8 reading s1 (desktop), 21:10..21:15 composing s1 (desktop),
    // then 21:15..21:25 reviewing s2 (mobile).
    const t0 = Math.floor(Date.parse('2026-12-16T13:00:00Z') / 1000); // 21:00 UTC+8
    const summary = summarizeAttentionSpans(
      [
        mkSpan({ start: t0, end: t0 + 600, device: 'desktop', kind: 'reading', session_id: 's1' }),
        mkSpan({
          start: t0 + 600,
          end: t0 + 900,
          device: 'desktop',
          kind: 'composing',
          session_id: 's1',
        }),
        mkSpan({
          start: t0 + 900,
          end: t0 + 1500,
          device: 'mobile',
          kind: 'reviewing',
          session_id: 's2',
          session_title: 'Approve PR',
        }),
      ],
      480,
    );
    expect(summary.totalSecs).toBe(1500);
    expect(summary.desktopSecs).toBe(900);
    expect(summary.mobileSecs).toBe(600);
    expect(summary.byKind.reading).toBe(600);
    expect(summary.byKind.composing).toBe(300);
    expect(summary.byKind.reviewing).toBe(600);
    expect(summary.contextSwitches).toBe(1);
    expect(summary.longestFocusSecs).toBe(900); // s1 reading + composing merged
    expect(summary.hourly[21].totalSecs).toBe(1500);
    expect(summary.topSessions[0].session_id).toBe('s1');
    expect(fmtDurationSecs(1500)).toBe('25m');
    expect(fmtDurationSecs(5400)).toBe('1h 30m');
    expect(
      sameSpanContext(
        { device: 'desktop', kind: 'reading', view: 'chat', node_id: null, session_id: 's1', backend: 'native' },
        { device: 'desktop', kind: 'reading', view: 'chat', session_id: 's1', backend: 'native' },
      ),
    ).toBe(true);
    expect(
      sameSpanContext(
        { device: 'desktop', kind: 'reading', view: 'chat', session_id: 's1' },
        { device: 'desktop', kind: 'composing', view: 'chat', session_id: 's1' },
      ),
    ).toBe(false);
  });

  test('computeHourlyScaleMaxSecs defaults to 60m and scales up cleanly for multi-day totals', () => {
    expect(computeHourlyScaleMaxSecs(0)).toBe(3600);
    expect(computeHourlyScaleMaxSecs(300)).toBe(3600);
    expect(computeHourlyScaleMaxSecs(3600)).toBe(3600);
    expect(computeHourlyScaleMaxSecs(4200)).toBe(5400);
    expect(computeHourlyScaleMaxSecs(12000)).toBe(14400);

    expect(formatHourlyAxisTick(0)).toBe('0');
    expect(formatHourlyAxisTick(1800)).toBe('30m');
    expect(formatHourlyAxisTick(3600)).toBe('60m');
    expect(formatHourlyAxisTick(5400)).toBe('1h 30m');
  });

  test('computeHourlyRhythm derives active-day avg, cumulative total, and rolling 24h cleanly', () => {
    const day1Start = Date.UTC(2026, 11, 17, 13, 0, 0) / 1000; // 21:00 UTC+8
    const day2Start = Date.UTC(2026, 11, 18, 13, 0, 0) / 1000; // 21:00 UTC+8
    const summary = summarizeAttentionSpans(
      [
        {
          start: day1Start,
          end: day1Start + 1800, // 30m desktop reading
          device: 'desktop',
          kind: 'reading',
          view: 'workbench',
          session_id: 's1',
        },
        {
          start: day2Start,
          end: day2Start + 3000, // 50m mobile reviewing
          device: 'mobile',
          kind: 'reviewing',
          view: 'workbench',
          session_id: 's1',
        },
      ],
      480,
    );
    expect(summary.activeDays).toBe(2);

    const avg = computeHourlyRhythm(summary, 'avg', day2Start + 3600, 480);
    expect(avg[21].totalSecs).toBe(2400); // (1800 + 3000) / 2 = 40m/day
    expect(avg[21].sumTotalSecs).toBe(4800); // 80m cumulative
    expect(avg[21].desktopSecs).toBe(900);
    expect(avg[21].mobileSecs).toBe(1500);
    expect(computeHourlyScaleMaxSecs(avg[21].totalSecs)).toBe(3600);

    const total = computeHourlyRhythm(summary, 'total', day2Start + 3600, 480);
    expect(total[21].totalSecs).toBe(4800);
    expect(computeHourlyScaleMaxSecs(total[21].totalSecs)).toBe(5400);

    // At day2Start + 3600 (day2 22:00 UTC+8), rolling 24h starts at day1 22:00 UTC+8 (excludes day1 21:00-21:30).
    const last24h = computeHourlyRhythm(summary, 'last24h', day2Start + 3600, 480);
    expect(last24h[21].totalSecs).toBe(3000);
    expect(last24h[21].desktopSecs).toBe(0);
    expect(last24h[21].mobileSecs).toBe(3000);
  });
});
