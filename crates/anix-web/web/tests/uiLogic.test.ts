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
import { isSessionPriority, sessionPriorityRank } from '../src/hooks/useClusterSessions';
import {
  DEFAULT_DISPLAY_PREFS,
  hiveWindowShortLabel,
  hiveWindowToMs,
  isCompactModeEnabled,
  parseDisplayPrefs,
} from '../src/hooks/useDisplayPrefs';
import type { ElicitationSummary, GlobalMeshView, SessionListItem } from '../src/types';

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
    expect(isPublicAdvertise('49.234.221.216:39777')).toBe(true);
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
          advertise: '49.234.221.216:39777',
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
