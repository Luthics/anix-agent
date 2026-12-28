import type { ClusterBotEntry } from '../hooks/useClusterBots';
import { type ClusterSessionEntry, parseIsoMs } from '../hooks/useClusterSessions';
import type { SessionListItem } from '../types';

export function canonicalSessionKey(nodeId: string, sessionId: string): string {
  return `${nodeId}:${sessionId}`;
}

/**
 * Collect canonical (`<nodeId>:<sessionId>`) AND raw (`<sessionId>`) identifiers for all known
 * Bot underlying sessions from the cluster Bot roster (plus optional extra historical IDs).
 */
export function collectBotSessionIds(
  bots: readonly Pick<ClusterBotEntry, 'nodeId' | 'item'>[],
  extraSessionIds?: Iterable<string>,
): Set<string> {
  const out = new Set<string>();
  for (const entry of bots) {
    const sid = entry.item.bot.session_id?.trim();
    if (!sid) continue;
    out.add(sid);
    out.add(canonicalSessionKey(entry.nodeId, sid));
  }
  if (extraSessionIds) {
    for (const raw of extraSessionIds) {
      const t = raw.trim();
      if (t) out.add(t);
    }
  }
  return out;
}

/**
 * Determine whether a session (or `ClusterSessionEntry`) is a Bot's own underlying session.
 */
export function isBotUnderlyingSession(
  entryOrSession: ClusterSessionEntry | SessionListItem,
  botSessionIds: ReadonlySet<string>,
): boolean {
  const isEntry = 'session' in entryOrSession;
  const session = isEntry ? entryOrSession.session : entryOrSession;
  if (session.source?.trim().startsWith('bot:')) return true;
  if (session.workflow_run_id?.trim().startsWith('bot:')) return true;
  if (botSessionIds.has(session.id)) return true;
  if (isEntry && botSessionIds.has(canonicalSessionKey(entryOrSession.nodeId, session.id))) {
    return true;
  }
  return false;
}

function matchesBotIdTag(raw: string | null | undefined, botId: string): boolean {
  const trimmed = raw?.trim();
  if (!trimmed) return false;
  const prefix = `bot:${botId}`;
  return trimmed === prefix || trimmed.startsWith(`${prefix}/`);
}

/**
 * Find all delegated sub-agent / child thread sessions across the entire Hive cluster belonging
 * to a specific Bot (`botId`), sorted by `is_busy desc -> updated_at desc`.
 *
 * Matches:
 * 1. `parent_session_id` matching the Bot's current or historical underlying session IDs
 *    (from `botSessionIds` AND any historical `source/workflow_run_id === "bot:<botId>"` sessions
 *    still present in `allClusterSessions` after rollovers);
 * 2. `delegated_by === "bot:<botId>"` (or `"bot:<botId>/..."`).
 */
export function findBotChildThreads(
  allClusterSessions: readonly ClusterSessionEntry[],
  botSessionIds: ReadonlySet<string>,
  botId: string,
  botHostNodeId?: string | null,
): ClusterSessionEntry[] {
  const cleanBotId = botId.trim();
  if (!cleanBotId) return [];

  // Build the exact set of underlying session IDs (current + pre-rollover shifts) for this Bot.
  const ownedSessionIds = new Set<string>();
  const ownedCanonicalKeys = new Set<string>();
  for (const raw of botSessionIds) {
    const t = raw.trim();
    if (!t) continue;
    const sep = t.indexOf(':');
    if (sep > 0) {
      const node = t.slice(0, sep);
      const sid = t.slice(sep + 1);
      if (!botHostNodeId || node === botHostNodeId) {
        ownedCanonicalKeys.add(t);
        if (sid) ownedSessionIds.add(sid);
      }
    } else {
      ownedSessionIds.add(t);
    }
  }

  for (const entry of allClusterSessions) {
    if (botHostNodeId && entry.nodeId !== botHostNodeId) continue;
    const s = entry.session;
    if (matchesBotIdTag(s.source, cleanBotId) || matchesBotIdTag(s.workflow_run_id, cleanBotId)) {
      ownedSessionIds.add(s.id);
      ownedCanonicalKeys.add(canonicalSessionKey(entry.nodeId, s.id));
    }
  }

  const out: ClusterSessionEntry[] = [];
  const seen = new Set<string>();
  for (const entry of allClusterSessions) {
    const s = entry.session;
    const ckey = canonicalSessionKey(entry.nodeId, s.id);
    if (seen.has(ckey)) continue;

    // Never list the Bot's own underlying shift sessions as delegated child threads.
    if (
      ownedCanonicalKeys.has(ckey) ||
      matchesBotIdTag(s.source, cleanBotId) ||
      matchesBotIdTag(s.workflow_run_id, cleanBotId)
    ) {
      continue;
    }

    const parentSid = s.parent_session_id?.trim() ?? '';
    const parentNode = s.parent_node?.trim() ?? '';
    const matchedParent =
      Boolean(parentSid) &&
      (parentNode
        ? ownedCanonicalKeys.has(canonicalSessionKey(parentNode, parentSid)) ||
          (!botHostNodeId && ownedSessionIds.has(parentSid)) ||
          (botHostNodeId === parentNode && ownedSessionIds.has(parentSid))
        : ownedSessionIds.has(parentSid));
    const matchedDelegator = matchesBotIdTag(s.delegated_by, cleanBotId);

    if (matchedParent || matchedDelegator) {
      seen.add(ckey);
      out.push(entry);
    }
  }

  out.sort((a, b) => {
    const ab = a.session.is_busy ? 1 : 0;
    const bb = b.session.is_busy ? 1 : 0;
    if (ab !== bb) return bb - ab;
    const timeDiff = parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at);
    if (timeDiff !== 0) return timeDiff;
    return a.nodeId.localeCompare(b.nodeId) || a.session.id.localeCompare(b.session.id);
  });
  return out;
}

/**
 * Filter cluster sessions down to strictly human-initiated temporary conversations for the
 * Pure IM sidebar's collapsible bottom section (`临时对话`):
 * - Excludes all Bot underlying sessions (current & historical shifts);
 * - Excludes all delegated child threads / subagents (including transitive children of Bots);
 * - Excludes `muted_in_sidebar` and automated workflow sessions;
 * - Sorted by most recently active (`updated_at desc`).
 */
export function filterHumanTempSessions(
  allClusterSessions: readonly ClusterSessionEntry[],
  botSessionIds: ReadonlySet<string>,
): ClusterSessionEntry[] {
  // 1. Collect all Bot underlying session IDs across all nodes so even unnamed/historical
  //    Bot shifts and their delegated children are cleanly filtered out.
  const allBotOwnedIds = new Set<string>();
  for (const raw of botSessionIds) {
    const t = raw.trim();
    if (!t) continue;
    allBotOwnedIds.add(t);
    const sep = t.indexOf(':');
    if (sep > 0) {
      const sid = t.slice(sep + 1).trim();
      if (sid) allBotOwnedIds.add(sid);
    }
  }
  for (const entry of allClusterSessions) {
    if (isBotUnderlyingSession(entry, allBotOwnedIds)) {
      allBotOwnedIds.add(entry.session.id);
      allBotOwnedIds.add(canonicalSessionKey(entry.nodeId, entry.session.id));
    }
  }

  // 2. Collect delegated/subagent sessions owned by Bots (1-hop + transitive descendants).
  const excludedIds = new Set<string>(allBotOwnedIds);
  let grew = true;
  while (grew) {
    grew = false;
    for (const entry of allClusterSessions) {
      const s = entry.session;
      const ckey = canonicalSessionKey(entry.nodeId, s.id);
      if (excludedIds.has(ckey) || excludedIds.has(s.id)) continue;
      const parentSid = s.parent_session_id?.trim() ?? '';
      const parentNode = s.parent_node?.trim() ?? '';
      const isBotChild =
        Boolean(s.delegated_by?.trim().startsWith('bot:')) ||
        (Boolean(parentSid) &&
          (excludedIds.has(parentSid) ||
            (Boolean(parentNode) && excludedIds.has(canonicalSessionKey(parentNode, parentSid)))));
      if (isBotChild) {
        excludedIds.add(s.id);
        excludedIds.add(ckey);
        grew = true;
      }
    }
  }

  const out: ClusterSessionEntry[] = [];
  for (const entry of allClusterSessions) {
    const s = entry.session;
    const ckey = canonicalSessionKey(entry.nodeId, s.id);
    if (excludedIds.has(s.id) || excludedIds.has(ckey)) continue;
    if (s.muted_in_sidebar) continue;
    if (s.source?.trim().startsWith('workflow:')) continue;
    const wfRunId = s.workflow_run_id?.trim() ?? '';
    // Keep human sessions that only received a `system:inflight_resume` daemon-restart recovery tag.
    if (wfRunId && !wfRunId.startsWith('system:')) continue;
    if (s.parent_session_id?.trim() || s.delegated_by?.trim()) continue;
    out.push(entry);
  }

  out.sort((a, b) => {
    const timeDiff = parseIsoMs(b.session.updated_at) - parseIsoMs(a.session.updated_at);
    if (timeDiff !== 0) return timeDiff;
    return a.nodeId.localeCompare(b.nodeId) || a.session.id.localeCompare(b.session.id);
  });
  return out;
}

/**
 * Filter cluster sessions for the Directory ("By Node / Project") file-manager view:
 * - When `includeBotInternals` is `true`, returns all sessions unchanged.
 * - When `includeBotInternals` is `false` (default), hides Bot underlying sessions and
 *   all delegated sub-agent descendants of Bots so the project tree stays focused on
 *   human workspaces.
 */
export function filterDirectorySessions(
  allClusterSessions: readonly ClusterSessionEntry[],
  botSessionIds: ReadonlySet<string>,
  includeBotInternals: boolean,
): { visible: ClusterSessionEntry[]; hiddenCount: number } {
  if (includeBotInternals) {
    return { visible: [...allClusterSessions], hiddenCount: 0 };
  }
  const allBotOwnedIds = new Set<string>();
  for (const raw of botSessionIds) {
    const t = raw.trim();
    if (!t) continue;
    allBotOwnedIds.add(t);
    const sep = t.indexOf(':');
    if (sep > 0) {
      const sid = t.slice(sep + 1).trim();
      if (sid) allBotOwnedIds.add(sid);
    }
  }
  for (const entry of allClusterSessions) {
    if (isBotUnderlyingSession(entry, allBotOwnedIds)) {
      allBotOwnedIds.add(entry.session.id);
      allBotOwnedIds.add(canonicalSessionKey(entry.nodeId, entry.session.id));
    }
  }
  const hiddenIds = new Set<string>(allBotOwnedIds);
  let grew = true;
  while (grew) {
    grew = false;
    for (const entry of allClusterSessions) {
      const s = entry.session;
      const ckey = canonicalSessionKey(entry.nodeId, s.id);
      if (hiddenIds.has(ckey) || hiddenIds.has(s.id)) continue;
      const parentSid = s.parent_session_id?.trim() ?? '';
      const parentNode = s.parent_node?.trim() ?? '';
      const isBotChild =
        Boolean(s.delegated_by?.trim().startsWith('bot:')) ||
        (Boolean(parentSid) &&
          (hiddenIds.has(parentSid) ||
            (Boolean(parentNode) && hiddenIds.has(canonicalSessionKey(parentNode, parentSid)))));
      if (isBotChild) {
        hiddenIds.add(s.id);
        hiddenIds.add(ckey);
        grew = true;
      }
    }
  }
  const visible = allClusterSessions.filter((entry) => {
    const ckey = canonicalSessionKey(entry.nodeId, entry.session.id);
    return !hiddenIds.has(entry.session.id) && !hiddenIds.has(ckey);
  });
  return { visible, hiddenCount: allClusterSessions.length - visible.length };
}
