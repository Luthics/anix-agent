import { describe, expect, test } from 'bun:test';
import type { ClusterSessionEntry } from '../src/hooks/useClusterSessions';
import {
  detectDesktopNotificationTriggers,
  formatQuotedSelection,
  resolveWalTurnTarget,
  type SessionNotifyPrevState,
} from '../src/lib/messageActions';
import type { SessionListItem, WalTreeNodeDto } from '../src/types';

function mkWalNode(
  id: number,
  parent_id: number | null,
  kind: string,
  depth: number,
  text: string,
  on_active_lineage = true,
): WalTreeNodeDto {
  return {
    id,
    parent_id,
    kind,
    ts: '2026-12-18T00:00:00Z',
    preview: text,
    full_text: text,
    depth,
    lane: 0,
    prefix: '',
    on_active_lineage,
    is_head: false,
    is_branch_point: false,
  };
}

function mkEntry(id: string, patch: Partial<SessionListItem> = {}): ClusterSessionEntry {
  return {
    nodeId: 'local-node',
    hostNodeId: null,
    isLocal: true,
    session: {
      id,
      title: `Session ${id}`,
      cwd: '/repo',
      is_current_project: true,
      updated_at: '2026-12-18T00:00:00Z',
      turn_count: 1,
      is_open: true,
      is_busy: false,
      has_pending_approval: false,
      has_pending_elicitation: false,
      has_unread: false,
      ...patch,
    },
  };
}

describe('messageActions pure helpers', () => {
  test('formatQuotedSelection wraps multiline text in clean Markdown blockquotes', () => {
    expect(formatQuotedSelection('   ')).toBe('');
    expect(formatQuotedSelection('Error: ECONNREFUSED\n\nline 2\r\n')).toBe(
      '> Error: ECONNREFUSED\n>\n> line 2\n\n',
    );
  });

  test('resolveWalTurnTarget computes pre-turn rewind parent and end-of-turn fork leaf', () => {
    const nodes: WalTreeNodeDto[] = [
      mkWalNode(1, null, 'user', 0, 'first question'),
      mkWalNode(2, 1, 'assistant', 1, 'first answer'),
      mkWalNode(3, 2, 'user', 2, 'second question'),
      mkWalNode(4, 3, 'tool', 3, 'cargo test'),
      mkWalNode(5, 4, 'assistant', 4, 'second answer'),
      // Off-lineage sibling branch should be ignored.
      mkWalNode(99, 2, 'user', 2, 'abandoned branch', false),
    ];

    expect(resolveWalTurnTarget(nodes, 0)).toEqual({
      userNodeId: 1,
      rewindLeafId: null,
      forkLeafId: 2,
    });
    expect(resolveWalTurnTarget(nodes, 1)).toEqual({
      userNodeId: 3,
      rewindLeafId: 2,
      forkLeafId: 5,
    });
  });

  test('detectDesktopNotificationTriggers fires only on rising edges and never on cold seed', () => {
    const empty = new Map<string, SessionNotifyPrevState>();
    const seed = detectDesktopNotificationTriggers(empty, [
      mkEntry('s-1', { has_pending_approval: true }),
      mkEntry('s-2', { is_busy: true }),
      mkEntry('s-3', { is_busy: false }),
      mkEntry('s-sub', { is_busy: true, delegated_by: 'mcp:anix' }),
    ]);
    expect(seed.triggers).toHaveLength(0);

    // s-1 stays pending (no duplicate), s-2 finishes busy -> idle + unread (triggers reply),
    // s-3 enters elicitation (triggers elicitation), s-sub finishes -> suppressed (automated).
    const step2 = detectDesktopNotificationTriggers(seed.nextMap, [
      mkEntry('s-1', { has_pending_approval: true }),
      mkEntry('s-2', { is_busy: false, has_unread: true, last_preview: 'Done!' }),
      mkEntry('s-3', { has_pending_elicitation: true }),
      mkEntry('s-sub', { is_busy: false, has_unread: true, delegated_by: 'mcp:anix' }),
    ]);
    expect(step2.triggers.map((t) => `${t.kind}:${t.entry.session.id}`)).toEqual([
      'reply:s-2',
      'elicitation:s-3',
    ]);
  });
});
