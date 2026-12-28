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
  /** True when the bot is actively working on the current session. */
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
 * Fast single-pass projection for native server-filtered `TimelineView::BotPure` snapshots
 * (`snapshot.timeline.view === 'bot_pure'`). Preserves exact `TimelineItem.id` keys so virtualizer
 * rows and "Show earlier history" scroll anchoring stay 100% unified with regular chat.
 */
export function projectBotNativeTimeline(snapshot: SessionSnapshot): BotPureChatProjection {
  const entries: BotFeedEntry[] = [];
  let lastWasHuman = false;
  for (const it of snapshot.timeline.items) {
    if (it.kind === 'user_message') {
      if (!isHumanOrigin(it)) continue;
      if (!it.text.trim() && !(it.media && it.media.length > 0)) continue;
      entries.push({
        kind: 'user',
        id: it.id,
        text: it.text,
        ts: it.ts,
        sortMs: parseTsMs(it.ts),
        media: it.media,
      });
      lastWasHuman = true;
    } else if (it.kind === 'bot_say') {
      entries.push({
        kind: 'proactive',
        id: it.id,
        text: it.text,
        title: it.title,
        level: it.level,
        goalId: it.goal_id,
        ts: it.ts,
        sortMs: parseTsMs(it.ts),
      });
      lastWasHuman = false;
    } else if (it.kind === 'bot_rollover') {
      entries.push({
        kind: 'rollover',
        id: it.id,
        text: it.note ?? '',
        ts: it.ts,
        sortMs: parseTsMs(it.ts),
        previousSessionId: it.from_session_id || null,
        sessionId: snapshot.session_id,
      });
      lastWasHuman = false;
    }
  }
  const isBusy = Boolean(snapshot.workers.some((w) => w.busy));
  return {
    entries,
    hiddenBackgroundTurns: 0,
    showWorkingIndicator: isBusy,
    workingInBackground: isBusy && !lastWasHuman,
  };
}

/**
 * Unified entry point for Bot chat rendering:
 * - On upgraded nodes (`snapshot.timeline.view === 'bot_pure'`), runs a single O(N) pass over
 *   server-filtered native items (`UserMessage`, `BotSay`, `BotRollover`).
 * - On older Hive nodes lacking `view=bot_pure`, gracefully falls back to `projectBotPureChat`.
 */
export function projectBotChat(
  botMessages: readonly BotMessageDto[],
  snapshot: SessionSnapshot | null,
): BotPureChatProjection {
  if (snapshot?.timeline.view === 'bot_pure') {
    return projectBotNativeTimeline(snapshot);
  }
  return projectBotPureChat(botMessages, snapshot);
}

/**
 * Pure projection for the Bot's ultra-clean daily conversation view (Silent-by-Default · Explicit
 * `bot say` Only) — used as backward-compatible fallback for older Hive nodes without `view=bot_pure`.
 *
 * Rules:
 * 1. Preserves archived human/bot entries and subtle Roll-over dividers from `botMessages`.
 * 2. Shows ONLY explicit Bot-to-Human messages sent via `anix-agent bot say` (`kind === 'proactive'`),
 *    supporting multiple real-time messages within a single long-running turn.
 * 3. From the active underlying `SessionSnapshot`, keeps ALL direct human `user_message`s
 *    (including mid-turn steering messages steered into a background workflow turn!). Raw
 *    `assistant_message`, `reasoning`, `tool_call`, and background wakeup envelopes stay hidden.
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

  // 2. Extract ONLY direct human user prompts from the live active underlying session.
  //    Raw assistant replies stay strictly in the debug session; bots speak via `bot say`.
  const currentShiftEntries: BotFeedEntry[] = [];
  let hiddenBackgroundTurns = 0;
  let lastTurnWasHuman = false;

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
      }

      // Always extract EVERY direct human `user_message` in the turn, INCLUDING mid-turn
      // steering messages steered into an active background workflow/agent turn!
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
            if (tIdx === rawTurns.length - 1) {
              lastTurnWasHuman = true;
            }
          }
        }
      }
    }
  }

  // 3. Interleave post-rollover explicit `bot say` messages cleanly with human turns.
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
    // Stable chronological merge favoring human message on equal-second timestamps.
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
  const showWorkingIndicator = isBusy;
  const workingInBackground = showWorkingIndicator && !lastTurnWasHuman;

  return {
    entries,
    hiddenBackgroundTurns,
    showWorkingIndicator,
    workingInBackground,
  };
}
