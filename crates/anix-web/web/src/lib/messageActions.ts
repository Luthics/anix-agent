import { type ClusterSessionEntry, isAutomatedSubsession } from '../hooks/useClusterSessions';
import type { WalTreeNodeDto } from '../types';

/** Format a user-highlighted snippet from the timeline as a Markdown blockquote for the composer. */
export function formatQuotedSelection(raw: string): string {
  const cleaned = raw.replace(/\r\n/g, '\n').trim();
  if (!cleaned) return '';
  const lines = cleaned.split('\n');
  const quoted = lines.map((line) => (line.trim().length > 0 ? `> ${line}` : '>')).join('\n');
  return `${quoted}\n\n`;
}

export interface WalTurnResolution {
  /** WAL node ID of the user message itself. */
  userNodeId: number;
  /** WAL node ID immediately preceding this user turn (`null` for the very first turn). */
  rewindLeafId: number | null;
  /** WAL node ID at the end of this turn (just before the next user turn, or HEAD if latest). */
  forkLeafId: number;
}

/**
 * Resolve the active-lineage WAL nodes corresponding to the Nth human user message in a native
 * Anix timeline so "Rewind & Edit" lands right before the message and "Fork from here" branches
 * at the end of that turn.
 */
export function resolveWalTurnTarget(
  nodes: WalTreeNodeDto[],
  humanUserIndex: number,
  messageText?: string,
): WalTurnResolution | null {
  const lineage = nodes
    .filter((n) => n.on_active_lineage)
    .sort((a, b) => a.depth - b.depth || a.id - b.id);
  if (lineage.length === 0) return null;

  const userIndices: number[] = [];
  for (let i = 0; i < lineage.length; i += 1) {
    if (lineage[i]!.kind.toLowerCase() === 'user') {
      userIndices.push(i);
    }
  }
  if (userIndices.length === 0) return null;

  let chosenPos: number | null = null;
  if (humanUserIndex >= 0 && humanUserIndex < userIndices.length) {
    chosenPos = userIndices[humanUserIndex]!;
  }
  if (chosenPos === null && messageText) {
    const needle = messageText.trim();
    if (needle) {
      for (const idx of userIndices) {
        const node = lineage[idx]!;
        if (node.full_text.trim() === needle || node.preview.trim() === needle) {
          chosenPos = idx;
          break;
        }
      }
    }
  }
  if (chosenPos === null) return null;

  const userNode = lineage[chosenPos]!;
  const nextUserIdx = userIndices.find((idx) => idx > chosenPos);
  const forkNode =
    nextUserIdx !== undefined ? lineage[nextUserIdx - 1]! : lineage[lineage.length - 1]!;

  return {
    userNodeId: userNode.id,
    rewindLeafId: userNode.parent_id ?? null,
    forkLeafId: forkNode.id,
  };
}

export interface SessionNotifyPrevState {
  approval: boolean;
  elicitation: boolean;
  busy: boolean;
  unread: boolean;
}

export interface DesktopNotifyTrigger {
  kind: 'approval' | 'elicitation' | 'reply';
  key: string;
  entry: ClusterSessionEntry;
  watched: boolean;
}

/**
 * Compute rising-edge desktop notifications from cluster session transitions.
 *
 * Never triggers on the first observation of a session (`prev === undefined`) so opening the
 * page or connecting a new Hive node never spams historical notifications.
 *
 * When a session is explicitly watched (`watchedKeys.has(key)`), completion alerts also fire for
 * automated/subagent sessions and regardless of whether the read flag raced ahead.
 */
export function detectDesktopNotificationTriggers(
  prevMap: Map<string, SessionNotifyPrevState>,
  entries: ClusterSessionEntry[],
  watchedKeys?: ReadonlySet<string>,
): {
  triggers: DesktopNotifyTrigger[];
  nextMap: Map<string, SessionNotifyPrevState>;
} {
  const nextMap = new Map<string, SessionNotifyPrevState>();
  const triggers: DesktopNotifyTrigger[] = [];

  for (const entry of entries) {
    const s = entry.session;
    const key = `${entry.nodeId}:${s.id}`;
    const watched = Boolean(watchedKeys?.has(key));
    const cur: SessionNotifyPrevState = {
      approval: Boolean(s.has_pending_approval),
      elicitation: Boolean(s.has_pending_elicitation),
      busy: Boolean(s.is_busy),
      unread: Boolean(s.has_unread),
    };
    nextMap.set(key, cur);

    const prev = prevMap.get(key);
    if (!prev) continue;

    if (!prev.approval && cur.approval) {
      triggers.push({ kind: 'approval', key, entry, watched });
    } else if (!prev.elicitation && cur.elicitation) {
      triggers.push({ kind: 'elicitation', key, entry, watched });
    } else if (
      prev.busy &&
      !cur.busy &&
      !cur.approval &&
      !cur.elicitation &&
      (watched || (cur.unread && !isAutomatedSubsession(s)))
    ) {
      triggers.push({ kind: 'reply', key, entry, watched });
    }
  }

  return { triggers, nextMap };
}

export interface DesktopNotifyDeliveryContext {
  globalEnabled: boolean;
  isTabHidden: boolean;
  isWindowFocused: boolean;
  activeSessionKey: string | null;
}

/**
 * Decide whether a rising-edge trigger should fire an OS browser notification right now:
 * - Explicitly watched sessions (`trig.watched`) alert whenever you aren't actively focused on
 *   that exact session (works when viewing another conversation, another tab, or another monitor).
 * - Unwatched sessions alert when global `desktopNotifications` is enabled AND the browser tab is
 *   hidden or the window has lost focus (e.g. sitting on a secondary monitor).
 */
export function shouldFireDesktopNotification(
  trig: DesktopNotifyTrigger,
  ctx: DesktopNotifyDeliveryContext,
): boolean {
  const activelyViewingThisSession =
    !ctx.isTabHidden && ctx.isWindowFocused && ctx.activeSessionKey === trig.key;
  if (activelyViewingThisSession) {
    return false;
  }
  if (trig.watched) {
    return true;
  }
  return ctx.globalEnabled && (ctx.isTabHidden || !ctx.isWindowFocused);
}
