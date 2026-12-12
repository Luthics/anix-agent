import { describe, expect, test } from 'bun:test';
import type { ClusterSessionEntry } from '../src/hooks/useClusterSessions';
import {
  buildSidebarTree,
  MANAGED_WORKTREE_GROUP_KEY,
  partitionSubagents,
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
        workspace_mode: 'readonly',
        updated_at: '2026-12-12T18:39:40Z',
      }),
      makeEntry('w2', {
        parent_session_id: 'w1',
        delegated_by: 'mcp:anix',
        workspace_mode: 'readonly',
        updated_at: '2026-12-12T18:40:06Z',
      }),
      makeEntry('w3', {
        parent_session_id: 'w2',
        delegated_by: 'mcp:anix',
        workspace_mode: 'readonly',
        updated_at: '2026-12-12T18:40:31Z',
      }),
      makeEntry('w4', {
        parent_session_id: 'w3',
        delegated_by: 'mcp:anix',
        workspace_mode: 'readonly',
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
