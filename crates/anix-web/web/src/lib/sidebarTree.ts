import {
  type ClusterSessionEntry,
  isSessionPriority,
  parseIsoMs,
  sessionPriorityRank,
} from '../hooks/useClusterSessions';
import { folderBaseName } from './format';

export const MANAGED_WORKTREE_GROUP_KEY = '__anix_worktrees__';
const MANAGED_WORKTREE_CWD_RE = /(?:^|[/\\])anix[/\\]worktrees[/\\]sub-[a-f0-9]+(?:[/\\]?)$/i;

export interface SidebarWorkspaceGroup {
  groupKey: string;
  pinKey: string;
  cwd: string;
  name: string;
  nodeId: string;
  hostNodeId: string | null;
  isLocalNode: boolean;
  isCurrent: boolean;
  isPinned: boolean;
  isWorktreeFallback: boolean;
  latestUpdated: string;
  items: ClusterSessionEntry[];
}

export interface SidebarTreeModel {
  workspaceGroups: SidebarWorkspaceGroup[];
  /** Direct 1-level flattened subagents keyed by root composite ID (`${nodeId}:${id}`). */
  childrenByRoot: Map<string, ClusterSessionEntry[]>;
}

export function isManagedWorktreePath(cwd?: string | null): boolean {
  if (!cwd) return false;
  return MANAGED_WORKTREE_CWD_RE.test(cwd.trim());
}

/**
 * Resolve the project directory used to bucket a root session in the sidebar:
 * - Managed worktrees with `worktree_repo_root` group under their real source repository.
 * - Legacy orphan worktrees (from pre-upgrade daemons without `worktree_repo_root`) collapse
 *   into one clean `Worktrees` bucket instead of spawning dozens of `sub-xxxxxxxx` folders.
 */
export function resolveRootGroupDir(
  entry: ClusterSessionEntry,
  localFallbackCwd?: string,
): { cwd: string; name: string; isWorktreeFallback: boolean } {
  const s = entry.session;
  const repoRoot = s.worktree_repo_root?.trim();
  if (repoRoot) {
    return { cwd: repoRoot, name: folderBaseName(repoRoot), isWorktreeFallback: false };
  }
  const rawCwd = s.cwd || (entry.isLocal ? localFallbackCwd : undefined) || 'Workspace';
  if (isManagedWorktreePath(rawCwd)) {
    return {
      cwd: MANAGED_WORKTREE_GROUP_KEY,
      name: 'Worktrees',
      isWorktreeFallback: true,
    };
  }
  return { cwd: rawCwd, name: folderBaseName(rawCwd), isWorktreeFallback: false };
}

/**
 * Walk `parent_session_id` upward (cycle-guarded) to find the top-most existing root ancestor
 * within the same node. This strictly caps subagent indentation to 1 level and automatically
 * heals historical staircase chains (e.g. `W4 -> W3 -> W2 -> W1 -> root`).
 */
export function resolveTopRootCompositeId(
  entry: ClusterSessionEntry,
  byCompositeId: ReadonlyMap<string, ClusterSessionEntry>,
): string | null {
  const selfKey = `${entry.nodeId}:${entry.session.id}`;
  let pid = entry.session.parent_session_id?.trim() || null;
  if (!pid) return null;

  const visited = new Set<string>([selfKey]);
  let topExistingKey: string | null = null;

  for (let hop = 0; hop < 16 && pid; hop++) {
    const candidateKey = `${entry.nodeId}:${pid}`;
    if (visited.has(candidateKey)) break;
    visited.add(candidateKey);
    const parentEntry = byCompositeId.get(candidateKey);
    if (!parentEntry) break;
    topExistingKey = candidateKey;
    pid = parentEntry.session.parent_session_id?.trim() || null;
  }

  return topExistingKey;
}

export function isChildAttentionOrSelected(
  entry: ClusterSessionEntry,
  activeNodeId: string | null,
  activeSessionId: string | null,
  switchingSessionId: string | null,
): boolean {
  if (isSessionPriority(entry.session)) return true;
  if (entry.hostNodeId !== activeNodeId) return false;
  return entry.session.id === activeSessionId || entry.session.id === switchingSessionId;
}

export interface BuildSidebarTreeOptions {
  entries: ClusterSessionEntry[];
  pinnedProjects: readonly string[];
  isAllNodesScope: boolean;
  activeNodeId: string | null;
  localFallbackCwd?: string;
}

export function buildSidebarTree(options: BuildSidebarTreeOptions): SidebarTreeModel {
  const { entries, pinnedProjects, isAllNodesScope, activeNodeId, localFallbackCwd } = options;

  const byCompositeId = new Map<string, ClusterSessionEntry>();
  for (const entry of entries) {
    byCompositeId.set(`${entry.nodeId}:${entry.session.id}`, entry);
  }

  const childrenByRoot = new Map<string, ClusterSessionEntry[]>();
  const roots: ClusterSessionEntry[] = [];

  for (const entry of entries) {
    const rootKey = resolveTopRootCompositeId(entry, byCompositeId);
    if (rootKey) {
      const list = childrenByRoot.get(rootKey);
      if (list) list.push(entry);
      else childrenByRoot.set(rootKey, [entry]);
    } else {
      roots.push(entry);
    }
  }

  // Sort each root's flattened children: active/attention items first, then newest first.
  for (const list of childrenByRoot.values()) {
    list.sort((a, b) => {
      const ar = sessionPriorityRank(a.session);
      const br = sessionPriorityRank(b.session);
      if (ar !== br) return br - ar;
      return (
        parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at) ||
        a.session.id.localeCompare(b.session.id)
      );
    });
  }

  const map = new Map<string, SidebarWorkspaceGroup>();
  const pinnedSet = new Set(pinnedProjects);

  for (const entry of roots) {
    const s = entry.session;
    const { cwd, name, isWorktreeFallback } = resolveRootGroupDir(entry, localFallbackCwd);
    const groupKey = isAllNodesScope ? `${entry.nodeId}::${cwd}` : cwd;
    const pinKey = `${entry.nodeId}::${cwd}`;
    let grp = map.get(groupKey);
    if (!grp) {
      grp = {
        groupKey,
        pinKey,
        cwd,
        name,
        nodeId: entry.nodeId,
        hostNodeId: entry.hostNodeId,
        isLocalNode: entry.isLocal,
        isCurrent: !isWorktreeFallback && s.is_current_project && entry.hostNodeId === activeNodeId,
        isPinned: !isWorktreeFallback && (pinnedSet.has(pinKey) || pinnedSet.has(cwd)),
        isWorktreeFallback,
        latestUpdated: s.updated_at,
        items: [],
      };
      map.set(groupKey, grp);
    }
    if (!isWorktreeFallback && s.is_current_project && entry.hostNodeId === activeNodeId) {
      grp.isCurrent = true;
    }

    // Factor in child activity when computing folder recency so active subagents keep their folder fresh.
    const rootKey = `${entry.nodeId}:${s.id}`;
    let freshestMs = parseIsoMs(s.updated_at);
    let freshestIso = s.updated_at;
    for (const child of childrenByRoot.get(rootKey) ?? []) {
      const cms = parseIsoMs(child.session.updated_at);
      if (cms > freshestMs) {
        freshestMs = cms;
        freshestIso = child.session.updated_at;
      }
    }
    if (freshestMs > parseIsoMs(grp.latestUpdated)) {
      grp.latestUpdated = freshestIso;
    }
    grp.items.push(entry);
  }

  const sorted = Array.from(map.values()).sort((a, b) => {
    if (a.isWorktreeFallback !== b.isWorktreeFallback) return a.isWorktreeFallback ? 1 : -1;
    if (a.isPinned !== b.isPinned) return a.isPinned ? -1 : 1;
    if (isAllNodesScope) {
      return (
        parseIsoMs(b.latestUpdated) - parseIsoMs(a.latestUpdated) ||
        a.groupKey.localeCompare(b.groupKey)
      );
    }
    if (a.isCurrent !== b.isCurrent) return a.isCurrent ? -1 : 1;
    return a.name.localeCompare(b.name) || a.groupKey.localeCompare(b.groupKey);
  });

  return { workspaceGroups: sorted, childrenByRoot };
}

export interface PartitionedSubagents {
  /** Expanded by default when live/attention/selected children exist or search is active, unless manually overridden. */
  isExpanded: boolean;
  liveCount: number;
  visibleChildren: ClusterSessionEntry[];
  hiddenIdleCount: number;
}

export function partitionSubagents(params: {
  children: readonly ClusterSessionEntry[];
  manualExpanded?: boolean;
  showAllIdle?: boolean;
  hasSearchQuery: boolean;
  activeNodeId: string | null;
  activeSessionId: string | null;
  switchingSessionId: string | null;
  idleCapWhenAutoExpanded?: number;
  idleCapWhenManuallyExpanded?: number;
}): PartitionedSubagents {
  const {
    children,
    manualExpanded,
    showAllIdle = false,
    hasSearchQuery,
    activeNodeId,
    activeSessionId,
    switchingSessionId,
    idleCapWhenAutoExpanded = 0,
    idleCapWhenManuallyExpanded = 4,
  } = params;

  if (children.length === 0) {
    return { isExpanded: false, liveCount: 0, visibleChildren: [], hiddenIdleCount: 0 };
  }

  const liveOrSelected: ClusterSessionEntry[] = [];
  const idle: ClusterSessionEntry[] = [];
  let liveCount = 0;

  for (const child of children) {
    if (isSessionPriority(child.session)) liveCount++;
    if (isChildAttentionOrSelected(child, activeNodeId, activeSessionId, switchingSessionId)) {
      liveOrSelected.push(child);
    } else {
      idle.push(child);
    }
  }

  const autoExpanded = hasSearchQuery || liveOrSelected.length > 0;
  const isExpanded = manualExpanded !== undefined ? manualExpanded : autoExpanded;

  if (!isExpanded) {
    return {
      isExpanded: false,
      liveCount,
      visibleChildren: [],
      hiddenIdleCount: idle.length,
    };
  }

  if (hasSearchQuery || showAllIdle) {
    return {
      isExpanded: true,
      liveCount,
      visibleChildren: [...liveOrSelected, ...idle],
      hiddenIdleCount: 0,
    };
  }

  const idleCap =
    manualExpanded === true ? idleCapWhenManuallyExpanded : idleCapWhenAutoExpanded;
  const visibleIdle = idleCap > 0 ? idle.slice(0, idleCap) : [];
  return {
    isExpanded: true,
    liveCount,
    visibleChildren: [...liveOrSelected, ...visibleIdle],
    hiddenIdleCount: Math.max(0, idle.length - visibleIdle.length),
  };
}
