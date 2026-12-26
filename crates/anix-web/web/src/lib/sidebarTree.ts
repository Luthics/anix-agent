import {
  type ClusterSessionEntry,
  isSessionPriority,
  parseIsoMs,
  sessionPriorityRank,
} from '../hooks/useClusterSessions';
import { folderBaseName } from './format';

export const MANAGED_WORKTREE_GROUP_KEY = '__anix_worktrees__';
const MANAGED_WORKTREE_CWD_RE = /(?:^|[/\\])anix[/\\]worktrees[/\\]sub-[a-f0-9]+(?:[/\\]?)$/i;

export interface ProjectOrderState {
  /** Ordered project `pinKey`s (`${nodeId}::${cwd}`) captured from manual drag reordering. */
  order: string[];
  /** ISO timestamp when manual order was last anchored; projects created after this float above. */
  anchoredAt: string;
}

export const EMPTY_PROJECT_ORDER: ProjectOrderState = {
  order: [],
  anchoredAt: '',
};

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
  latestCreated: string;
  latestUpdated: string;
  items: ClusterSessionEntry[];
}

export interface SidebarTreeModel {
  workspaceGroups: SidebarWorkspaceGroup[];
  /** Direct 1-level flattened subagents keyed by root composite ID (`${nodeId}:${id}`). */
  childrenByRoot: Map<string, ClusterSessionEntry[]>;
  /** Root sessions marked `muted_in_sidebar` (external/bot/automation), folded separately. */
  automatedEntries: ClusterSessionEntry[];
}

export function effectiveCreatedAt(session: ClusterSessionEntry['session']): string {
  const created = session.created_at?.trim();
  return created || session.updated_at;
}

export function effectiveCreatedMs(session: ClusterSessionEntry['session']): number {
  return parseIsoMs(effectiveCreatedAt(session));
}

export function sessionCompositeId(entry: ClusterSessionEntry): string {
  return `${entry.nodeId}:${entry.session.id}`;
}

export function isManagedWorktreePath(cwd?: string | null): boolean {
  if (!cwd) return false;
  return MANAGED_WORKTREE_CWD_RE.test(cwd.trim());
}

/**
 * Strip redundant trailing `/` or `\` while preserving POSIX `/` and Windows drive roots (`C:\`).
 */
export function normalizeWorkspacePath(raw: string): string {
  const s = raw.trim();
  if (!s) return '';
  let end = s.length;
  while (end > 1 && (s[end - 1] === '/' || s[end - 1] === '\\')) {
    if (end === 3 && s[1] === ':' && /[a-z]/i.test(s[0])) break;
    end -= 1;
  }
  return s.slice(0, end);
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
  const repoRoot = s.worktree_repo_root ? normalizeWorkspacePath(s.worktree_repo_root) : '';
  if (repoRoot) {
    return { cwd: repoRoot, name: folderBaseName(repoRoot), isWorktreeFallback: false };
  }
  const rawCwd = normalizeWorkspacePath(
    s.cwd || (entry.isLocal ? localFallbackCwd || '' : '') || 'Workspace',
  );
  if (isManagedWorktreePath(rawCwd)) {
    return {
      cwd: MANAGED_WORKTREE_GROUP_KEY,
      name: 'Worktrees',
      isWorktreeFallback: true,
    };
  }
  return { cwd: rawCwd || 'Workspace', name: folderBaseName(rawCwd || 'Workspace'), isWorktreeFallback: false };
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

function resolveKeyIndex(list: readonly string[], pinKey: string, legacyCwd: string): number {
  const byPin = list.indexOf(pinKey);
  if (byPin !== -1) return byPin;
  return list.indexOf(legacyCwd);
}

export interface BuildSidebarTreeOptions {
  entries: ClusterSessionEntry[];
  pinnedProjects: readonly string[];
  projectOrder?: ProjectOrderState;
  pinnedSessions?: readonly string[];
  isAllNodesScope: boolean;
  activeNodeId: string | null;
  localFallbackCwd?: string;
}

export function buildSidebarTree(options: BuildSidebarTreeOptions): SidebarTreeModel {
  const {
    entries,
    pinnedProjects,
    projectOrder = EMPTY_PROJECT_ORDER,
    pinnedSessions = [],
    isAllNodesScope,
    activeNodeId,
    localFallbackCwd,
  } = options;

  const byCompositeId = new Map<string, ClusterSessionEntry>();
  for (const entry of entries) {
    byCompositeId.set(sessionCompositeId(entry), entry);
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

  // Sort each root's flattened children: active/attention items first, then stable created_at desc
  // so concurrent running subagents never swap rows on every output tick.
  for (const list of childrenByRoot.values()) {
    list.sort((a, b) => {
      const ar = sessionPriorityRank(a.session);
      const br = sessionPriorityRank(b.session);
      if (ar !== br) return br - ar;
      return (
        effectiveCreatedMs(b.session) - effectiveCreatedMs(a.session) ||
        a.session.id.localeCompare(b.session.id)
      );
    });
  }

  const map = new Map<string, SidebarWorkspaceGroup>();
  const automatedEntries: ClusterSessionEntry[] = [];
  const pinnedProjectIndex = (pinKey: string, cwd: string) =>
    resolveKeyIndex(pinnedProjects, pinKey, cwd);
  const pinnedSessionIndex = new Map<string, number>();
  pinnedSessions.forEach((cid, idx) => {
    if (!pinnedSessionIndex.has(cid)) pinnedSessionIndex.set(cid, idx);
  });

  for (const entry of roots) {
    const s = entry.session;
    const cid = sessionCompositeId(entry);
    const isBotSession = Boolean(s.source && s.source.startsWith('bot:'));
    // Always-On Bot sessions have their own dedicated Bot workspace (never mixed into Automated).
    if (isBotSession && !pinnedSessionIndex.has(cid)) {
      continue;
    }
    if (s.muted_in_sidebar && !pinnedSessionIndex.has(cid)) {
      automatedEntries.push(entry);
      continue;
    }
    const { cwd, name, isWorktreeFallback } = resolveRootGroupDir(entry, localFallbackCwd);
    const groupKey = isAllNodesScope ? `${entry.nodeId}::${cwd}` : cwd;
    const pinKey = `${entry.nodeId}::${cwd}`;
    const createdIso = effectiveCreatedAt(s);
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
        isPinned: !isWorktreeFallback && pinnedProjectIndex(pinKey, cwd) !== -1,
        isWorktreeFallback,
        latestCreated: createdIso,
        latestUpdated: s.updated_at,
        items: [],
      };
      map.set(groupKey, grp);
    }
    if (!isWorktreeFallback && s.is_current_project && entry.hostNodeId === activeNodeId) {
      grp.isCurrent = true;
    }

    if (parseIsoMs(createdIso) > parseIsoMs(grp.latestCreated)) {
      grp.latestCreated = createdIso;
    }

    // Factor in child activity when tracking latestUpdated metadata.
    const rootKey = sessionCompositeId(entry);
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

  // Sort root sessions inside each project: pinned sessions first (in pinned order),
  // followed by unpinned sessions sorted by latest activity (`updated_at` desc).
  for (const grp of map.values()) {
    grp.items.sort((a, b) => {
      const aPin = pinnedSessionIndex.get(sessionCompositeId(a));
      const bPin = pinnedSessionIndex.get(sessionCompositeId(b));
      if (aPin !== undefined || bPin !== undefined) {
        if (aPin === undefined) return 1;
        if (bPin === undefined) return -1;
        return aPin - bPin;
      }
      return (
        parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at) ||
        effectiveCreatedMs(b.session) - effectiveCreatedMs(a.session) ||
        a.session.id.localeCompare(b.session.id)
      );
    });
  }

  const hasManualProjectOrder = projectOrder.order.length > 0;
  const manualAnchorMs = parseIsoMs(projectOrder.anchoredAt);

  const unpinnedRank = (g: SidebarWorkspaceGroup): { bucket: number; manualIdx: number } => {
    if (!hasManualProjectOrder) {
      return { bucket: 0, manualIdx: -1 };
    }
    const idx = resolveKeyIndex(projectOrder.order, g.pinKey, g.cwd);
    if (idx !== -1) {
      return { bucket: 1, manualIdx: idx };
    }
    // Newly created projects after the user's last manual sort float above manually ordered ones.
    if (manualAnchorMs > 0 && parseIsoMs(g.latestCreated) > manualAnchorMs) {
      return { bucket: 0, manualIdx: -1 };
    }
    return { bucket: 2, manualIdx: -1 };
  };

  // Sort project folders:
  // 1. Worktrees fallback bucket always last.
  // 2. Pinned projects first, ordered strictly by `pinnedProjects`.
  // 3. Unpinned projects: manual drag order (with newly-created projects floating on top),
  //    defaulting to `max(created_at)` descending so background activity never jumps folders.
  const sorted = Array.from(map.values()).sort((a, b) => {
    if (a.isWorktreeFallback !== b.isWorktreeFallback) return a.isWorktreeFallback ? 1 : -1;
    if (a.isPinned !== b.isPinned) return a.isPinned ? -1 : 1;
    if (a.isPinned && b.isPinned) {
      const ia = pinnedProjectIndex(a.pinKey, a.cwd);
      const ib = pinnedProjectIndex(b.pinKey, b.cwd);
      if (ia !== ib) return ia - ib;
      return (
        parseIsoMs(b.latestCreated) - parseIsoMs(a.latestCreated) ||
        a.groupKey.localeCompare(b.groupKey)
      );
    }
    const ra = unpinnedRank(a);
    const rb = unpinnedRank(b);
    if (ra.bucket !== rb.bucket) return ra.bucket - rb.bucket;
    if (ra.manualIdx !== rb.manualIdx) return ra.manualIdx - rb.manualIdx;
    return (
      parseIsoMs(b.latestCreated) - parseIsoMs(a.latestCreated) ||
      a.groupKey.localeCompare(b.groupKey)
    );
  });

  automatedEntries.sort((a, b) => {
    const ar = sessionPriorityRank(a.session);
    const br = sessionPriorityRank(b.session);
    if (ar !== br) return br - ar;
    return (
      parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at) ||
      effectiveCreatedMs(b.session) - effectiveCreatedMs(a.session) ||
      a.session.id.localeCompare(b.session.id)
    );
  });

  return { workspaceGroups: sorted, childrenByRoot, automatedEntries };
}

export interface ReorderProjectsParams {
  visibleGroups: readonly SidebarWorkspaceGroup[];
  pinnedProjects: readonly string[];
  projectOrder: ProjectOrderState;
  draggedPinKey: string;
  targetPinKey: string;
  position: 'before' | 'after';
  nowIso?: string;
}

export interface ReorderProjectsResult {
  pinnedProjects: string[];
  projectOrder: ProjectOrderState;
}

/**
 * Reorder project folders via drag-and-drop while keeping Pinned & Unpinned zones seamless:
 * - Dragging within Pinned reorders `pinnedProjects`.
 * - Dragging within Unpinned snapshots the visible unpinned order into `projectOrder`.
 * - Dragging across the boundary auto-pins (dropped onto a pinned project) or auto-unpins
 *   (dropped onto an unpinned project) and places the folder at the exact target slot.
 */
export function reorderProjects(params: ReorderProjectsParams): ReorderProjectsResult {
  const {
    visibleGroups,
    pinnedProjects,
    projectOrder,
    draggedPinKey,
    targetPinKey,
    position,
    nowIso = new Date().toISOString(),
  } = params;

  if (draggedPinKey === targetPinKey) {
    return { pinnedProjects: [...pinnedProjects], projectOrder };
  }

  const sortable = visibleGroups.filter((g) => !g.isWorktreeFallback);
  const dragged = sortable.find((g) => g.pinKey === draggedPinKey);
  const target = sortable.find((g) => g.pinKey === targetPinKey);
  if (!dragged || !target) {
    return { pinnedProjects: [...pinnedProjects], projectOrder };
  }

  const canonicalKeyOf = (g: SidebarWorkspaceGroup) => g.pinKey;
  const matchesGroup = (k: string, g: SidebarWorkspaceGroup) => k === g.pinKey || k === g.cwd;

  // Preserve any off-scope pinned / ordered keys (e.g. from other nodes not in current filter).
  const visiblePinnedKeys = sortable.filter((g) => g.isPinned).map(canonicalKeyOf);
  const visibleUnpinnedKeys = sortable.filter((g) => !g.isPinned).map(canonicalKeyOf);
  const offScopePinned = pinnedProjects.filter((k) => !sortable.some((g) => matchesGroup(k, g)));
  const offScopeUnpinned = projectOrder.order.filter(
    (k) => !sortable.some((g) => matchesGroup(k, g)),
  );

  const nextVisiblePinned = visiblePinnedKeys.filter((k) => k !== dragged.pinKey);
  const nextVisibleUnpinned = visibleUnpinnedKeys.filter((k) => k !== dragged.pinKey);

  const insertInto = (arr: string[], anchor: string, item: string, pos: 'before' | 'after') => {
    const idx = arr.indexOf(anchor);
    if (idx === -1) {
      arr.push(item);
      return;
    }
    arr.splice(pos === 'before' ? idx : idx + 1, 0, item);
  };

  if (target.isPinned) {
    insertInto(nextVisiblePinned, target.pinKey, dragged.pinKey, position);
  } else {
    insertInto(nextVisibleUnpinned, target.pinKey, dragged.pinKey, position);
  }

  const nextPinned = [...nextVisiblePinned, ...offScopePinned];
  const nextOrder = [...nextVisibleUnpinned, ...offScopeUnpinned];

  // Anchor manual unpinned order at max(nowIso, max visible latestCreated) so existing visible
  // projects stay locked in manual order while only genuinely newer projects float on top.
  let anchorIso = nowIso;
  let anchorMs = parseIsoMs(nowIso);
  for (const g of sortable) {
    const ms = parseIsoMs(g.latestCreated);
    if (ms > anchorMs) {
      anchorMs = ms;
      anchorIso = g.latestCreated;
    }
  }

  return {
    pinnedProjects: nextPinned,
    projectOrder:
      !target.isPinned || projectOrder.order.length > 0
        ? { order: nextOrder, anchoredAt: anchorIso }
        : projectOrder,
  };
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
