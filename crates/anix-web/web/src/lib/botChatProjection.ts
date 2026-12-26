import type {
  BotMessageDto,
  SessionSnapshot,
  TimelineItem,
  TimelineMedia,
} from '../types';

export type BotFeedEntry =
  | {
      kind: 'user';
      id: string;
      text: string;
      ts: string;
      sortMs: number;
      archived?: boolean;
      media?: TimelineMedia[];
    }
  | {
      kind: 'assistant';
      id: string;
      text: string;
      ts: string;
      sortMs: number;
      streaming?: boolean;
      archived?: boolean;
    }
  | {
      kind: 'proactive';
      id: string;
      text: string;
      title?: string | null;
      level?: string | null;
      goalId?: string | null;
      ts: string;
      sortMs: number;
    }
  | {
      kind: 'rollover';
      id: string;
      text: string;
      ts: string;
      sortMs: number;
      previousSessionId?: string | null;
      sessionId?: string | null;
    };

export interface BotPureChatProjection {
  entries: BotFeedEntry[];
  /** Number of hidden background/system turns in the active session (useful for subtle tooltip). */
  hiddenBackgroundTurns: number;
  /** True when the bot is actively working on the current session with no live streaming assistant bubble yet. */
  showWorkingIndicator: boolean;
  /** True when the active work appears to be a background wakeup rather than a direct user turn. */
  workingInBackground: boolean;
}

function parseTsMs(ts?: string | null, fallbackUnix?: number): number {
  if (ts) {
    const parsed = Date.parse(ts);
    if (Number.isFinite(parsed)) return parsed;
  }
  if (typeof fallbackUnix === 'number' && Number.isFinite(fallbackUnix)) {
    return fallbackUnix * 1000;
  }
  return 0;
}

function isHumanOrigin(item: Extract<TimelineItem, { kind: 'user_message' }>): boolean {
  return !item.origin || item.origin.kind === 'human';
}

/**
 * Pure projection for the Bot's ultra-clean daily conversation view.
 *
 * Rules:
 * 1. Preserves archived human/bot turns and subtle Roll-over dividers from `botMessages`.
 * 2. Shows explicit proactive messages sent by the Bot via `bot say` (`kind === 'proactive'`).
 * 3. From the active underlying `SessionSnapshot`, keeps ONLY direct human turns and each
 *    human turn's final (or currently streaming) `assistant_message`.
 * 4. Completely suppresses background wakeup envelopes (`workflow` / `agent` / `subagent`),
 *    intermediate `reasoning`, `tool_call`, and system `notice` clutter.
 */
export function projectBotPureChat(
  botMessages: readonly BotMessageDto[],
  snapshot: SessionSnapshot | null,
): BotPureChatProjection {
  const entries: BotFeedEntry[] = [];
  let lastRolloverIdx = -1;
  for (let i = botMessages.length - 1; i >= 0; i--) {
    if (botMessages[i].kind === 'rollover') {
      lastRolloverIdx = i;
      break;
    }
  }

  // 1. Everything up to and including the latest Roll-over marker stays in exact archive order.
  const preRollover = lastRolloverIdx >= 0 ? botMessages.slice(0, lastRolloverIdx + 1) : [];
  const postRollover = lastRolloverIdx >= 0 ? botMessages.slice(lastRolloverIdx + 1) : botMessages;

  for (const m of preRollover) {
    const sortMs = parseTsMs(m.ts, m.created_at_unix);
    if (m.kind === 'archive_user') {
      entries.push({
        kind: 'user',
        id: m.id,
        text: m.text,
        ts: m.ts,
        sortMs,
        archived: true,
      });
    } else if (m.kind === 'archive_assistant') {
      entries.push({
        kind: 'assistant',
        id: m.id,
        text: m.text,
        ts: m.ts,
        sortMs,
        archived: true,
      });
    } else if (m.kind === 'proactive') {
      entries.push({
        kind: 'proactive',
        id: m.id,
        text: m.text,
        title: m.title,
        level: m.level,
        goalId: m.goal_id,
        ts: m.ts,
        sortMs,
      });
    } else if (m.kind === 'rollover') {
      entries.push({
        kind: 'rollover',
        id: m.id,
        text: m.text,
        ts: m.ts,
        sortMs,
        previousSessionId: m.previous_session_id,
        sessionId: m.session_id,
      });
    }
  }

  // 2. Extract pure direct-human dialogue from the live active underlying session.
  const currentShiftEntries: BotFeedEntry[] = [];
  let hiddenBackgroundTurns = 0;
  let lastTurnWasHuman = false;
  let hasActiveStreamingReply = false;

  if (snapshot && snapshot.timeline.items.length > 0) {
    const items = snapshot.timeline.items;
    const rawTurns: TimelineItem[][] = [];
    let current: TimelineItem[] = [];
    for (const item of items) {
      if (item.kind === 'user_message' && !item.steering && current.length > 0) {
        rawTurns.push(current);
        current = [item];
      } else {
        current.push(item);
      }
    }
    if (current.length > 0) rawTurns.push(current);

    for (let tIdx = 0; tIdx < rawTurns.length; tIdx++) {
      const turn = rawTurns[tIdx];
      const lead = turn[0];
      const isDirectHumanTurn =
        lead.kind === 'user_message' ? isHumanOrigin(lead) : false;

      if (tIdx === rawTurns.length - 1) {
        lastTurnWasHuman = isDirectHumanTurn;
      }

      if (!isDirectHumanTurn) {
        hiddenBackgroundTurns += 1;
        continue;
      }

      // Emit direct human message(s) in this turn (including steering follow-ups from human).
      let finalAssistant: Extract<TimelineItem, { kind: 'assistant_message' }> | null = null;
      for (const it of turn) {
        if (it.kind === 'user_message' && isHumanOrigin(it)) {
          if (it.text.trim() || (it.media && it.media.length > 0)) {
            currentShiftEntries.push({
              kind: 'user',
              id: `live:${it.id}`,
              text: it.text,
              ts: it.ts,
              sortMs: parseTsMs(it.ts),
              media: it.media,
            });
          }
        } else if (it.kind === 'assistant_message') {
          if (it.text.trim().length > 0 || it.streaming) {
            finalAssistant = it;
          }
        }
      }

      if (finalAssistant && finalAssistant.text.trim().length > 0) {
        if (finalAssistant.streaming) {
          hasActiveStreamingReply = true;
        }
        currentShiftEntries.push({
          kind: 'assistant',
          id: `live:${finalAssistant.id}`,
          text: finalAssistant.text,
          ts: finalAssistant.ts,
          sortMs: parseTsMs(finalAssistant.ts),
          streaming: Boolean(finalAssistant.streaming),
        });
      }
    }
  }

  // 3. Interleave post-rollover explicit proactive messages (`bot say`) cleanly with current shift.
  const postProactive: BotFeedEntry[] = [];
  for (const m of postRollover) {
    if (m.kind !== 'proactive') continue;
    postProactive.push({
      kind: 'proactive',
      id: m.id,
      text: m.text,
      title: m.title,
      level: m.level,
      goalId: m.goal_id,
      ts: m.ts,
      sortMs: parseTsMs(m.ts, m.created_at_unix),
    });
  }

  if (postProactive.length === 0) {
    entries.push(...currentShiftEntries);
  } else if (currentShiftEntries.length === 0) {
    entries.push(...postProactive);
  } else {
    // Stable chronological merge preserving relative order within each stream.
    let i = 0;
    let j = 0;
    while (i < currentShiftEntries.length && j < postProactive.length) {
      if (currentShiftEntries[i].sortMs <= postProactive[j].sortMs) {
        entries.push(currentShiftEntries[i++]);
      } else {
        entries.push(postProactive[j++]);
      }
    }
    while (i < currentShiftEntries.length) entries.push(currentShiftEntries[i++]);
    while (j < postProactive.length) entries.push(postProactive[j++]);
  }

  const isBusy = Boolean(snapshot?.workers.some((w) => w.busy));
  const showWorkingIndicator = isBusy && !hasActiveStreamingReply;
  const workingInBackground = showWorkingIndicator && !lastTurnWasHuman;

  return {
    entries,
    hiddenBackgroundTurns,
    showWorkingIndicator,
    workingInBackground,
  };
}
