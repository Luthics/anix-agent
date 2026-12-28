import { describe, expect, test } from 'bun:test';
import fixture from './fixtures/wire-contract.json';
import type { WebSessionRecordDto } from '../src/api';
import type { ClusterSessionEntry } from '../src/hooks/useClusterSessions';
import { isKnownAcpProfile, KNOWN_ACP_PROFILE_IDS } from '../src/lib/acpProfiles';
import { cleanSessionTitle } from '../src/lib/format';
import { buildSidebarTree, normalizeWorkspacePath } from '../src/lib/sidebarTree';
import { computeSlashCandidates } from '../src/lib/slash';
import { projectTimelineRows } from '../src/lib/transcriptProjection';
import type { HostInfo, ServerEvent, SessionListItem, SessionSnapshot } from '../src/types';

describe('Rust <-> TypeScript wire contract', () => {
  test('HostInfo, SessionListItem, SessionSnapshot, ServerEvent, and WebSessionRecordDto match schema', () => {
    const host = fixture.host as unknown as HostInfo;
    const sessions = fixture.sessions as unknown as SessionListItem[];
    const snapshot = fixture.snapshot as unknown as SessionSnapshot;
    const events = fixture.events as unknown as ServerEvent[];
    const webSession = fixture.web_session as unknown as WebSessionRecordDto;

    expect(host.version).toBe('0.0.18');
    expect(host.acp_models?.dsh?.[0]?.id).toBe('deepseek-flash');
    expect(host.acp_models?.dsh?.[0]?.label).toBe('DeepSeek Flash');
    expect(host.custom_commands[0]?.name).toBe('/review');

    expect(sessions).toHaveLength(2);
    expect(sessions[0]?.draft_preview).toBe('Draft follow-up');
    expect(snapshot.session_id).toBe('s-root-01');
    expect(snapshot.timeline.view).toBe('full');
    expect(snapshot.draft_text).toBe('Draft follow-up');
    expect(snapshot.draft_rev).toBe(1);
    expect(snapshot.workers[0]?.plan_steps).toHaveLength(2);
    expect(snapshot.workers[0]?.queued_prompts?.[0]?.text).toBe('Next follow-up');
    expect(snapshot.workers[0]?.queued_prompts?.[0]?.origin).toEqual({ kind: 'human' });
    const firstItem = snapshot.timeline.items[0];
    expect(firstItem?.kind === 'user_message' ? firstItem.origin : null).toEqual({
      kind: 'human',
    });

    expect(events[0]?.type).toBe('host_changed');
    expect(events[1]?.type).toBe('sessions_changed');
    expect(events[2]).toEqual({
      type: 'draft_updated',
      session_id: 's-root-01',
      text: 'Draft follow-up',
      rev: 1,
    });

    expect(webSession.session_id).toBe('ws-01');
    expect(webSession.last_used_at).toBe(1797100000);
    expect(webSession.user_agent).toContain('Macintosh');
    expect(webSession.provider).toBe('local-pairing');
    expect(webSession.principal).toEqual({ kind: 'local_owner' });
  });

  test('frontend projectors consume real serialized Rust DTOs cleanly', () => {
    const sessions = fixture.sessions as unknown as SessionListItem[];
    const snapshot = fixture.snapshot as unknown as SessionSnapshot;

    const entries: ClusterSessionEntry[] = sessions.map((session) => ({
      nodeId: 'dev-box',
      hostNodeId: null,
      isLocal: true,
      session,
    }));

    const tree = buildSidebarTree({
      entries,
      pinnedProjects: [],
      isAllNodesScope: false,
      activeNodeId: null,
    });
    expect(tree.workspaceGroups).toHaveLength(1);
    expect(tree.workspaceGroups[0]?.items.map((e) => e.session.id)).toEqual(['s-root-01']);
    expect(tree.childrenByRoot.get('dev-box:s-root-01')?.map((e) => e.session.id)).toEqual([
      's-child-01',
    ]);
    expect(cleanSessionTitle(sessions[1]!.title)).toBe('Audit routes');

    const rows = projectTimelineRows({
      items: snapshot.timeline.items,
      isBusy: false,
      mode: 'compact',
      foldedReplies: 'all',
      expandedTurnIds: new Set(),
      expandedGroupIds: new Set(),
    });
    expect(rows.length).toBeGreaterThanOrEqual(2);
  });

  test('Rust normalize_cwd_str and TS normalizeWorkspacePath agree on all edge cases', () => {
    for (const c of fixture.path_normalization_cases) {
      expect(normalizeWorkspacePath(c.raw)).toBe(c.normalized);
    }
  });

  test('single-source ACP profiles stay in sync between slash autocomplete and dispatch', () => {
    const candidates = computeSlashCandidates('/acp ', null, [], true, []) ?? [];
    const ids = new Set(candidates.map((c) => c.label));
    for (const prof of KNOWN_ACP_PROFILE_IDS) {
      expect(isKnownAcpProfile(prof)).toBe(true);
      expect(ids.has(prof)).toBe(true);
    }
    expect(isKnownAcpProfile('dsh')).toBe(true);
  });
});
