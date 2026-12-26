import { describe, expect, test } from 'bun:test';
import type { ClusterSessionEntry } from '../src/hooks/useClusterSessions';
import {
  buildSidebarTree,
  EMPTY_PROJECT_ORDER,
  MANAGED_WORKTREE_GROUP_KEY,
  partitionSubagents,
  reorderProjects,
} from '../src/lib/sidebarTree';

function makeEntry(
  id: string,
  opts: Partial<ClusterSessionEntry['session']> & { nodeId?: string } = {},
): ClusterSessionEntry {
  const nodeId = opts.nodeId ?? 'mac-local';
  return {
    nodeId,
    hostNodeId: null,
    isLocal: true,
    session: {
      id,
      title: opts.title ?? id,
      cwd: opts.cwd ?? '/Users/wenl/Documents/ChatGPT/ai-dj',
      is_current_project: false,
      updated_at: opts.updated_at ?? '2026-12-12T18:40:00Z',
      model: 'gpt-6.3-astra',
      provider: 'acp:codex',
      acp_profile: 'codex',
      acp_session_id: null,
      parent_session_id: null,
      delegated_by: null,
      workspace_mode: null,
      worktree_branch: null,
      worktree_repo_root: null,
      turn_count: 1,
      is_open: false,
      is_busy: false,
      has_pending_approval: false,
      has_pending_elicitation: false,
      has_unread: false,
      last_preview: null,
      active_activity: null,
      ...opts,
    },
  };
}

describe('buildSidebarTree', () => {
  test('flattens multi-level corrupted staircase chains into 1-level children under the root session', () => {
    const entries = [
      makeEntry('root', { title: 'ai-dj-neon', updated_at: '2026-12-12T19:00:00Z' }),
      makeEntry('w1', {
        parent_session_id: 'root',
        delegated_by: 'mcp:anix',
        workspace_mode: 'direct',
        updated_at: '2026-12-12T18:39:40Z',
      }),
      makeEntry('w2', {
        parent_session_id: 'w1',
        delegated_by: 'mcp:anix',
        workspace_mode: 'direct',
        updated_at: '2026-12-12T18:40:06Z',
      }),
      makeEntry('w3', {
        parent_session_id: 'w2',
        delegated_by: 'mcp:anix',
        workspace_mode: 'direct',
        updated_at: '2026-12-12T18:40:31Z',
      }),
      makeEntry('w4', {
        parent_session_id: 'w3',
        delegated_by: 'mcp:anix',
        workspace_mode: 'direct',
        updated_at: '2026-12-12T18:40:42Z',
        is_busy: true,
      }),
    ];

    const tree = buildSidebarTree({
      entries,
      pinnedProjects: [],
      isAllNodesScope: false,
      activeNodeId: null,
    });

    expect(tree.workspaceGroups).toHaveLength(1);
    expect(tree.workspaceGroups[0].items.map((e) => e.session.id)).toEqual(['root']);

    const flatKids = tree.childrenByRoot.get('mac-local:root') ?? [];
    // Active w4 sorts first, followed by remaining flattened siblings newest-first
    expect(flatKids.map((e) => e.session.id)).toEqual(['w4', 'w3', 'w2', 'w1']);
    expect(tree.childrenByRoot.has('mac-local:w1')).toBe(false);
    expect(tree.childrenByRoot.has('mac-local:w2')).toBe(false);
    expect(tree.childrenByRoot.has('mac-local:w3')).toBe(false);
  });

  test('groups orphan worktrees into their real repo when worktree_repo_root is present, or one Worktrees bucket otherwise', () => {
    const entries = [
      makeEntry('main-dj', {
        cwd: '/Users/wenl/Documents/ChatGPT/ai-dj',
        updated_at: '2026-12-12T19:00:00Z',
      }),
      makeEntry('orphan-with-root', {
        cwd: '/Users/wenl/.local/share/anix/worktrees/sub-aa969e2a',
        worktree_repo_root: '/Users/wenl/Documents/ChatGPT/ai-dj',
        workspace_mode: 'worktree',
        delegated_by: 'mcp:anix',
        updated_at: '2026-12-12T18:50:00Z',
      }),
      makeEntry('legacy-wt-1', {
        cwd: '/Users/wenl/.local/share/anix/worktrees/sub-b8978aef',
        workspace_mode: 'worktree',
        delegated_by: 'mcp:anix',
        updated_at: '2026-12-12T18:40:00Z',
      }),
      makeEntry('legacy-wt-2', {
        cwd: '/Users/wenl/.local/share/anix/worktrees/sub-ac2b85fc',
        workspace_mode: 'worktree',
        delegated_by: 'mcp:anix',
        updated_at: '2026-12-12T18:30:00Z',
      }),
    ];

    const tree = buildSidebarTree({
      entries,
      pinnedProjects: [],
      isAllNodesScope: true,
      activeNodeId: null,
    });

    expect(tree.workspaceGroups.map((g) => g.name)).toEqual(['ai-dj', 'Worktrees']);
    expect(tree.workspaceGroups[0].items.map((e) => e.session.id)).toEqual([
      'main-dj',
      'orphan-with-root',
    ]);
    expect(tree.workspaceGroups[1].cwd).toBe(MANAGED_WORKTREE_GROUP_KEY);
    expect(tree.workspaceGroups[1].isWorktreeFallback).toBe(true);
    expect(tree.workspaceGroups[1].items.map((e) => e.session.id)).toEqual([
      'legacy-wt-1',
      'legacy-wt-2',
    ]);
  });

  test('orders projects by max(created_at) desc by default so background activity never jumps folders', () => {
    const entries = [
      makeEntry('spark-old', {
        cwd: '/Users/wenl/works/spark',
        created_at: '2026-12-10T10:00:00Z',
        updated_at: '2026-12-14T02:00:00Z', // very recent background activity!
      }),
      makeEntry('anix-newer', {
        cwd: '/Users/wenl/works/anix',
        created_at: '2026-12-13T08:00:00Z',
        updated_at: '2026-12-13T09:00:00Z',
      }),
      makeEntry('h100-newest', {
        cwd: '/Users/wenl/works/h100',
        created_at: '2026-12-14T01:00:00Z',
        updated_at: '2026-12-14T01:05:00Z',
      }),
    ];

    const tree = buildSidebarTree({
      entries,
      pinnedProjects: [],
      isAllNodesScope: true,
      activeNodeId: null,
    });

    expect(tree.workspaceGroups.map((g) => g.name)).toEqual(['h100', 'anix', 'spark']);
  });

  test('supports manual project drag reordering across pinned and unpinned zones while floating brand-new projects', () => {
    const entries = [
      makeEntry('s-a', { cwd: '/proj/alpha', created_at: '2026-12-12T10:00:00Z' }),
      makeEntry('s-b', { cwd: '/proj/beta', created_at: '2026-12-13T10:00:00Z' }),
      makeEntry('s-c', { cwd: '/proj/gamma', created_at: '2026-12-14T10:00:00Z' }),
    ];

    // Default max(created_at) desc -> gamma, beta, alpha
    const initial = buildSidebarTree({
      entries,
      pinnedProjects: [],
      projectOrder: EMPTY_PROJECT_ORDER,
      isAllNodesScope: true,
      activeNodeId: null,
    });
    expect(initial.workspaceGroups.map((g) => g.name)).toEqual(['gamma', 'beta', 'alpha']);

    // Drag alpha before gamma -> alpha, gamma, beta
    const afterDrag = reorderProjects({
      visibleGroups: initial.workspaceGroups,
      pinnedProjects: [],
      projectOrder: EMPTY_PROJECT_ORDER,
      draggedPinKey: 'mac-local::/proj/alpha',
      targetPinKey: 'mac-local::/proj/gamma',
      position: 'before',
      nowIso: '2026-12-14T10:00:00Z',
    });
    const reordered = buildSidebarTree({
      entries,
      pinnedProjects: afterDrag.pinnedProjects,
      projectOrder: afterDrag.projectOrder,
      isAllNodesScope: true,
      activeNodeId: null,
    });
    expect(reordered.workspaceGroups.map((g) => g.name)).toEqual(['alpha', 'gamma', 'beta']);

    // Brand-new project created later floats above manually ordered unpinned projects
    const withNew = buildSidebarTree({
      entries: [
        ...entries,
        makeEntry('s-d', { cwd: '/proj/delta', created_at: '2026-12-15T00:00:00Z' }),
      ],
      pinnedProjects: afterDrag.pinnedProjects,
      projectOrder: afterDrag.projectOrder,
      isAllNodesScope: true,
      activeNodeId: null,
    });
    expect(withNew.workspaceGroups.map((g) => g.name)).toEqual(['delta', 'alpha', 'gamma', 'beta']);

    // Drag unpinned beta before pinned gamma -> auto-pins beta in front of gamma
    const withGammaPinned = buildSidebarTree({
      entries,
      pinnedProjects: ['mac-local::/proj/gamma'],
      projectOrder: afterDrag.projectOrder,
      isAllNodesScope: true,
      activeNodeId: null,
    });
    const crossZone = reorderProjects({
      visibleGroups: withGammaPinned.workspaceGroups,
      pinnedProjects: ['mac-local::/proj/gamma'],
      projectOrder: afterDrag.projectOrder,
      draggedPinKey: 'mac-local::/proj/beta',
      targetPinKey: 'mac-local::/proj/gamma',
      position: 'before',
      nowIso: '2026-12-14T11:00:00Z',
    });
    expect(crossZone.pinnedProjects).toEqual([
      'mac-local::/proj/beta',
      'mac-local::/proj/gamma',
    ]);
  });

  test('merges duplicate workspace groups differing only by trailing slash or backslash', () => {
    const entries = [
      makeEntry('s-1', { cwd: '/Users/wenl', created_at: '2026-12-10T00:00:00Z' }),
      makeEntry('s-2', { cwd: '/Users/wenl/', created_at: '2026-12-11T00:00:00Z' }),
      makeEntry('s-3', { cwd: 'D:\\luthics', created_at: '2026-12-10T00:00:00Z', nodeId: 'win-1' }),
      makeEntry('s-4', { cwd: 'D:\\luthics\\', created_at: '2026-12-11T00:00:00Z', nodeId: 'win-1' }),
    ];
    const tree = buildSidebarTree({
      entries,
      pinnedProjects: [],
      isAllNodesScope: true,
      activeNodeId: null,
    });
    expect(tree.workspaceGroups.length).toBe(2);
    expect(tree.workspaceGroups.find((g) => g.cwd === '/Users/wenl')?.items.length).toBe(2);
    expect(tree.workspaceGroups.find((g) => g.cwd === 'D:\\luthics')?.items.length).toBe(2);
  });

  test('orders sessions by latest updated_at inside each project with pinned sessions locked at the top', () => {
    const entries = [
      makeEntry('s-old-pinned', {
        cwd: '/proj/spark',
        created_at: '2026-12-10T00:00:00Z',
        updated_at: '2026-12-10T01:00:00Z',
      }),
      makeEntry('s-recent', {
        cwd: '/proj/spark',
        created_at: '2026-12-12T00:00:00Z',
        updated_at: '2026-12-14T02:00:00Z',
      }),
      makeEntry('s-mid', {
        cwd: '/proj/spark',
        created_at: '2026-12-13T00:00:00Z',
        updated_at: '2026-12-13T12:00:00Z',
      }),
      makeEntry('s-pinned-2', {
        cwd: '/proj/spark',
        created_at: '2026-12-11T00:00:00Z',
        updated_at: '2026-12-11T01:00:00Z',
      }),
    ];

    const tree = buildSidebarTree({
      entries,
      pinnedProjects: [],
      pinnedSessions: ['mac-local:s-old-pinned', 'mac-local:s-pinned-2'],
      isAllNodesScope: false,
      activeNodeId: null,
    });

    expect(tree.workspaceGroups[0].items.map((e) => e.session.id)).toEqual([
      's-old-pinned',
      's-pinned-2',
      's-recent',
      's-mid',
    ]);
  });

  test('keeps concurrent running subagents stable by sorting equal-priority children by created_at desc', () => {
    const entries = [
      makeEntry('root', { created_at: '2026-12-14T00:00:00Z', updated_at: '2026-12-14T01:00:00Z' }),
      makeEntry('sub-older', {
        parent_session_id: 'root',
        is_busy: true,
        created_at: '2026-12-14T00:01:00Z',
        updated_at: '2026-12-14T01:05:00Z', // ticked later than sub-newer
      }),
      makeEntry('sub-newer', {
        parent_session_id: 'root',
        is_busy: true,
        created_at: '2026-12-14T00:02:00Z',
        updated_at: '2026-12-14T01:04:00Z',
      }),
    ];

    const tree = buildSidebarTree({
      entries,
      pinnedProjects: [],
      isAllNodesScope: false,
      activeNodeId: null,
    });

    expect(tree.childrenByRoot.get('mac-local:root')?.map((e) => e.session.id)).toEqual([
      'sub-newer',
      'sub-older',
    ]);
  });

  test('folds muted_in_sidebar external/automated sessions out of project folders unless pinned', () => {
    const entries = [
      makeEntry('human-chat', {
        cwd: '/work/app',
        updated_at: '2026-12-15T10:00:00Z',
      }),
      makeEntry('ext-bot', {
        cwd: '/work/app',
        source: 'plugin:im',
        muted_in_sidebar: true,
        updated_at: '2026-12-15T11:00:00Z',
      }),
      makeEntry('ext-pinned', {
        cwd: '/work/app',
        source: 'webhook:ci',
        muted_in_sidebar: true,
        updated_at: '2026-12-15T09:00:00Z',
      }),
    ];

    const tree = buildSidebarTree({
      entries,
      pinnedProjects: [],
      pinnedSessions: ['mac-local:ext-pinned'],
      isAllNodesScope: false,
      activeNodeId: null,
    });

    expect(tree.workspaceGroups).toHaveLength(1);
    expect(tree.workspaceGroups[0].items.map((e) => e.session.id)).toEqual([
      'ext-pinned',
      'human-chat',
    ]);
    expect(tree.automatedEntries.map((e) => e.session.id)).toEqual(['ext-bot']);
  });
});

describe('partitionSubagents', () => {
  const sixIdle = Array.from({ length: 6 }, (_, i) =>
    makeEntry(`s-${i + 1}`, {
      parent_session_id: 'root',
      updated_at: `2026-12-12T18:0${6 - i}:00Z`,
    }),
  );

  test('collapses by default when all subagents are idle/completed', () => {
    const res = partitionSubagents({
      children: sixIdle,
      hasSearchQuery: false,
      activeNodeId: null,
      activeSessionId: 'root',
      switchingSessionId: null,
    });
    expect(res.isExpanded).toBe(false);
    expect(res.liveCount).toBe(0);
    expect(res.visibleChildren).toHaveLength(0);
    expect(res.hiddenIdleCount).toBe(6);
  });

  test('manual expand shows capped recent idle subagents with overflow count, and showAllIdle reveals all', () => {
    const capped = partitionSubagents({
      children: sixIdle,
      manualExpanded: true,
      showAllIdle: false,
      hasSearchQuery: false,
      activeNodeId: null,
      activeSessionId: 'root',
      switchingSessionId: null,
    });
    expect(capped.isExpanded).toBe(true);
    expect(capped.visibleChildren.map((c) => c.session.id)).toEqual([
      's-1',
      's-2',
      's-3',
      's-4',
    ]);
    expect(capped.hiddenIdleCount).toBe(2);

    const all = partitionSubagents({
      children: sixIdle,
      manualExpanded: true,
      showAllIdle: true,
      hasSearchQuery: false,
      activeNodeId: null,
      activeSessionId: 'root',
      switchingSessionId: null,
    });
    expect(all.visibleChildren).toHaveLength(6);
    expect(all.hiddenIdleCount).toBe(0);
  });

  test('auto-expands when a subagent is busy or selected, hiding idle tail behind completed toggle', () => {
    const mixed = [
      makeEntry('live-1', { parent_session_id: 'root', is_busy: true }),
      ...sixIdle,
    ];
    const auto = partitionSubagents({
      children: mixed,
      hasSearchQuery: false,
      activeNodeId: null,
      activeSessionId: 'root',
      switchingSessionId: null,
    });
    expect(auto.isExpanded).toBe(true);
    expect(auto.liveCount).toBe(1);
    expect(auto.visibleChildren.map((c) => c.session.id)).toEqual(['live-1']);
    expect(auto.hiddenIdleCount).toBe(6);

    const selectedIdle = partitionSubagents({
      children: sixIdle,
      hasSearchQuery: false,
      activeNodeId: null,
      activeSessionId: 's-5',
      switchingSessionId: null,
    });
    expect(selectedIdle.isExpanded).toBe(true);
    expect(selectedIdle.visibleChildren.map((c) => c.session.id)).toEqual(['s-5']);
    expect(selectedIdle.hiddenIdleCount).toBe(5);
  });

  test('search query expands and displays all matching children without capping', () => {
    const res = partitionSubagents({
      children: sixIdle,
      hasSearchQuery: true,
      activeNodeId: null,
      activeSessionId: 'root',
      switchingSessionId: null,
    });
    expect(res.isExpanded).toBe(true);
    expect(res.visibleChildren).toHaveLength(6);
    expect(res.hiddenIdleCount).toBe(0);
  });
});
