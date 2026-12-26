import type {
  AttentionDevice,
  AttentionKind,
  AttentionSessionRankDto,
  AttentionSpanDto,
} from '../types';

const FOCUS_BLOCK_MERGE_GAP_SECS = 60;
const CONTEXT_SWITCH_WINDOW_SECS = 1_800;

export interface LocalTimelineBlock {
  date: string;
  startSec: number;
  endSec: number;
  /** Offset in minutes from local midnight `[0, 1440)`. */
  startMin: number;
  /** End offset in minutes from local midnight `(0, 1440]`. */
  endMin: number;
  durationSecs: number;
  span: AttentionSpanDto;
}

export interface LocalDayAttention {
  date: string;
  totalSecs: number;
  desktopSecs: number;
  mobileSecs: number;
  switches: number;
  blocks: LocalTimelineBlock[];
}

export interface HourlyAttentionSlot {
  hour: number;
  totalSecs: number;
  desktopSecs: number;
  mobileSecs: number;
  byKind: Record<AttentionKind, number>;
}

export type HourlyRhythmMode = 'avg' | 'total' | 'last24h';

export interface HourlyRhythmSlot extends HourlyAttentionSlot {
  /** Un-averaged cumulative seconds for this hour across the active window (useful for hover tooltips in `avg` mode). */
  sumTotalSecs: number;
}

export interface MergedAttentionSummary {
  totalSecs: number;
  rawSecs: number;
  desktopSecs: number;
  mobileSecs: number;
  byKind: Record<AttentionKind, number>;
  contextSwitches: number;
  avgFocusSecs: number;
  longestFocusSecs: number;
  activeSessions: number;
  activeDays: number;
  hourly: HourlyAttentionSlot[];
  dailyRows: LocalDayAttention[];
  topSessions: AttentionSessionRankDto[];
  spans: AttentionSpanDto[];
}

export interface AttentionSpanContextLike {
  source?: string | null;
  client_id?: string | null;
  device: AttentionDevice;
  kind: AttentionKind;
  view: string;
  node_id?: string | null;
  session_id?: string | null;
  backend?: string | null;
}

export function sameSpanContext(
  a: AttentionSpanContextLike,
  b: AttentionSpanContextLike,
): boolean {
  return (
    (a.source ?? null) === (b.source ?? null) &&
    (a.client_id ?? null) === (b.client_id ?? null) &&
    a.device === b.device &&
    a.kind === b.kind &&
    a.view === b.view &&
    (a.node_id ?? null) === (b.node_id ?? null) &&
    (a.session_id ?? null) === (b.session_id ?? null) &&
    (a.backend ?? null) === (b.backend ?? null)
  );
}

function effectiveActivatedAt(s: AttentionSpanDto): number {
  return typeof s.activated_at === 'number' && Number.isFinite(s.activated_at)
    ? s.activated_at
    : s.start;
}

/**
 * Deduplicate overlapping spans across devices / Hive nodes via Last-Active-Wins,
 * ordering by original `activated_at` so 5-min checkpoint chunks never outrank genuinely newer
 * interactions, and guaranteeing human attention never exceeds 1.0x wall-clock time.
 */
export function deduplicateAttentionSpans(rawSpans: AttentionSpanDto[]): AttentionSpanDto[] {
  const valid = rawSpans
    .filter((s) => Number.isFinite(s.start) && Number.isFinite(s.end) && s.end > s.start)
    .map((s) => ({ ...s }));
  if (valid.length === 0) return [];

  valid.sort(
    (a, b) =>
      effectiveActivatedAt(a) - effectiveActivatedAt(b) ||
      a.start - b.start ||
      a.end - b.end ||
      (a.client_id || '').localeCompare(b.client_id || ''),
  );

  let timeline: AttentionSpanDto[] = [];
  for (const cur of valid) {
    const next: AttentionSpanDto[] = [];
    let inserted = false;
    for (const seg of timeline) {
      if (seg.end <= cur.start) {
        next.push(seg);
        continue;
      }
      if (seg.start >= cur.end) {
        if (!inserted) {
          next.push(cur);
          inserted = true;
        }
        next.push(seg);
        continue;
      }
      if (seg.start < cur.start) {
        next.push({ ...seg, end: cur.start });
      }
      if (!inserted) {
        next.push(cur);
        inserted = true;
      }
      if (seg.end > cur.end) {
        next.push({ ...seg, start: cur.end });
      }
    }
    if (!inserted) {
      next.push(cur);
    }
    timeline = next;
  }

  // Coalesce strictly contiguous spans with identical context (e.g. 5-min checkpoints)
  // without bridging non-zero gaps so `totalSecs <= rawSecs` always holds.
  const merged: AttentionSpanDto[] = [];
  for (const span of timeline) {
    if (span.end <= span.start) continue;
    const prev = merged[merged.length - 1];
    if (prev && sameSpanContext(prev, span) && span.start <= prev.end) {
      prev.end = Math.max(prev.end, span.end);
      prev.activated_at = Math.min(effectiveActivatedAt(prev), effectiveActivatedAt(span));
      if (span.session_title) prev.session_title = span.session_title;
      if (span.cwd) prev.cwd = span.cwd;
      continue;
    }
    merged.push(span);
  }
  return merged;
}

function pad2(n: number): string {
  return n < 10 ? `0${n}` : String(n);
}

/**
 * Format a Unix timestamp into local `YYYY-MM-DD` using an explicit offset in minutes
 * (`-new Date().getTimezoneOffset()`, e.g. `+480` for UTC+8) so unit tests stay deterministic.
 */
export function unixSecsToLocalDate(unixSecs: number, tzOffsetMinutes: number): string {
  const shiftedMs = (unixSecs + tzOffsetMinutes * 60) * 1000;
  const d = new Date(shiftedMs);
  return `${d.getUTCFullYear()}-${pad2(d.getUTCMonth() + 1)}-${pad2(d.getUTCDate())}`;
}

export function fmtLocalClock(unixSecs: number, tzOffsetMinutes?: number): string {
  const off = tzOffsetMinutes ?? -new Date().getTimezoneOffset();
  const shiftedMs = (unixSecs + off * 60) * 1000;
  const d = new Date(shiftedMs);
  return `${pad2(d.getUTCHours())}:${pad2(d.getUTCMinutes())}`;
}

export function fmtLocalClockRange(
  startSec: number,
  endSec: number,
  tzOffsetMinutes?: number,
): string {
  return `${fmtLocalClock(startSec, tzOffsetMinutes)} – ${fmtLocalClock(endSec, tzOffsetMinutes)}`;
}

export function fmtDurationSecs(secs: number): string {
  if (!Number.isFinite(secs) || secs <= 0) return '0m';
  const rounded = Math.round(secs);
  if (rounded < 60) return `${rounded}s`;
  const totalMins = Math.floor(rounded / 60);
  if (totalMins < 60) {
    const remSec = rounded % 60;
    return totalMins < 5 && remSec >= 15 ? `${totalMins}m ${remSec}s` : `${totalMins}m`;
  }
  const hrs = Math.floor(totalMins / 60);
  const mins = totalMins % 60;
  if (hrs >= 100) return `${hrs.toLocaleString()}h`;
  return mins > 0 ? `${hrs}h ${mins}m` : `${hrs}h`;
}

/**
 * Compute Y-axis ceiling (in seconds) for the 24h Attention Rhythm chart.
 *
 * Defaults to a fixed 60-minute (3600s) ceiling so single-day / low-activity hours are
 * visually comparable against a real 60-minute hour instead of stretching a 5-minute bar
 * to 100%. For multi-day ranges where a single hour bucket exceeds 60m, rounds up cleanly
 * in 30m (<= 3h) or 60m (> 3h) steps so mid-axis ticks stay legible.
 */
export function computeHourlyScaleMaxSecs(maxHourSecs: number): number {
  const BASE_HOUR = 3600;
  if (!Number.isFinite(maxHourSecs) || maxHourSecs <= BASE_HOUR) {
    return BASE_HOUR;
  }
  if (maxHourSecs <= 3 * BASE_HOUR) {
    return Math.ceil(maxHourSecs / 1800) * 1800;
  }
  return Math.ceil(maxHourSecs / BASE_HOUR) * BASE_HOUR;
}

export function formatHourlyAxisTick(secs: number): string {
  if (!Number.isFinite(secs) || secs <= 0) return '0';
  if (Math.round(secs) === 3600) return '60m';
  return fmtDurationSecs(secs);
}

function accumulateHourlySlots(blocks: LocalTimelineBlock[]): HourlyAttentionSlot[] {
  const hourly: HourlyAttentionSlot[] = Array.from({ length: 24 }, (_, hour) => ({
    hour,
    totalSecs: 0,
    desktopSecs: 0,
    mobileSecs: 0,
    byKind: { reading: 0, composing: 0, reviewing: 0, browsing: 0 },
  }));

  for (const blk of blocks) {
    // Distribute block duration accurately across touched local clock hours `[0..23]`.
    let mCursor = blk.startMin;
    while (mCursor < blk.endMin - 1e-6) {
      const hr = Math.min(23, Math.max(0, Math.floor(mCursor / 60)));
      const hrEnd = Math.min(blk.endMin, (hr + 1) * 60);
      const secPortion = Math.max(0, (hrEnd - mCursor) * 60);
      if (secPortion > 0) {
        const slot = hourly[hr];
        slot.totalSecs += secPortion;
        if (blk.span.device === 'mobile') slot.mobileSecs += secPortion;
        else slot.desktopSecs += secPortion;
        const k: AttentionKind =
          blk.span.kind === 'composing' ||
          blk.span.kind === 'reviewing' ||
          blk.span.kind === 'browsing'
            ? blk.span.kind
            : 'reading';
        slot.byKind[k] += secPortion;
      }
      mCursor = hrEnd;
    }
  }

  return hourly;
}

/**
 * Derive the 24 hourly rhythm slots for the requested display mode:
 * - `avg`: active-day daily average (`sum / max(1, activeDays)`), naturally bounded to `<= 60m`
 * - `total`: cumulative sum across the selected time window
 * - `last24h`: rolling `[now - 24h, now]` clipped spans mapped onto local clock hours `[0..23]`
 */
export function computeHourlyRhythm(
  summary: MergedAttentionSummary,
  mode: HourlyRhythmMode,
  nowUnixSecs: number = Math.floor(Date.now() / 1000),
  tzOffsetMinutes: number = -new Date().getTimezoneOffset(),
): HourlyRhythmSlot[] {
  if (mode === 'total') {
    return summary.hourly.map((slot) => ({
      ...slot,
      byKind: { ...slot.byKind },
      sumTotalSecs: slot.totalSecs,
    }));
  }

  if (mode === 'last24h') {
    const cutoff = nowUnixSecs - 86_400;
    const clipped: AttentionSpanDto[] = [];
    for (const span of summary.spans) {
      const start = Math.max(span.start, cutoff);
      const end = Math.min(span.end, nowUnixSecs);
      if (end > start) {
        clipped.push({ ...span, start, end });
      }
    }
    const blocks = splitSpansByLocalDay(clipped, tzOffsetMinutes);
    return accumulateHourlySlots(blocks).map((slot) => ({
      ...slot,
      sumTotalSecs: slot.totalSecs,
    }));
  }

  const divisor = Math.max(1, summary.activeDays);
  return summary.hourly.map((slot) => ({
    hour: slot.hour,
    totalSecs: slot.totalSecs / divisor,
    desktopSecs: slot.desktopSecs / divisor,
    mobileSecs: slot.mobileSecs / divisor,
    byKind: {
      reading: slot.byKind.reading / divisor,
      composing: slot.byKind.composing / divisor,
      reviewing: slot.byKind.reviewing / divisor,
      browsing: slot.byKind.browsing / divisor,
    },
    sumTotalSecs: slot.totalSecs,
  }));
}

/**
 * Split spans across local midnight boundaries so every day row accurately spans `[00:00, 24:00]`
 * in the user's local timezone (even when Hive servers run in UTC).
 */
export function splitSpansByLocalDay(
  spans: AttentionSpanDto[],
  tzOffsetMinutes: number = -new Date().getTimezoneOffset(),
): LocalTimelineBlock[] {
  const offsetSecs = tzOffsetMinutes * 60;
  const blocks: LocalTimelineBlock[] = [];

  for (const span of spans) {
    let cursor = span.start;
    while (cursor < span.end) {
      const localSec = cursor + offsetSecs;
      const localDayIdx = Math.floor(localSec / 86_400);
      const nextMidnightUtc = (localDayIdx + 1) * 86_400 - offsetSecs;
      const segEnd = Math.min(span.end, nextMidnightUtc);
      const segDur = segEnd - cursor;
      if (segDur > 0) {
        const dayStartUtc = localDayIdx * 86_400 - offsetSecs;
        const startMin = Math.max(0, (cursor - dayStartUtc) / 60);
        const endMin = Math.min(1440, (segEnd - dayStartUtc) / 60);
        blocks.push({
          date: unixSecsToLocalDate(cursor, tzOffsetMinutes),
          startSec: cursor,
          endSec: segEnd,
          startMin,
          endMin,
          durationSecs: segDur,
          span,
        });
      }
      cursor = segEnd;
    }
  }
  return blocks;
}

/**
 * Aggregate deduplicated attention spans into local-timezone timelines, 24h rhythm,
 * context switches, focus blocks, and top attention-consuming sessions.
 */
export function summarizeAttentionSpans(
  rawSpans: AttentionSpanDto[],
  tzOffsetMinutes: number = -new Date().getTimezoneOffset(),
): MergedAttentionSummary {
  const rawSecs = rawSpans.reduce((acc, s) => acc + Math.max(0, s.end - s.start), 0);
  const spans = deduplicateAttentionSpans(rawSpans);

  let totalSecs = 0;
  let desktopSecs = 0;
  let mobileSecs = 0;
  const byKind: Record<AttentionKind, number> = {
    reading: 0,
    composing: 0,
    reviewing: 0,
    browsing: 0,
  };

  let contextSwitches = 0;
  const focusBlocks: number[] = [];
  let curBlock: {
    sessionId: string | null;
    nodeId: string | null;
    end: number;
    dur: number;
  } | null = null;
  let lastChatSession: { sessionId: string; nodeId: string | null; end: number } | null = null;
  let lastVisitKey: { sessionId: string; nodeId: string | null; end: number } | null = null;

  const sessionMap = new Map<string, AttentionSessionRankDto>();

  for (const span of spans) {
    const dur = Math.max(0, span.end - span.start);
    if (dur <= 0) continue;

    totalSecs += dur;
    const device: AttentionDevice = span.device === 'mobile' ? 'mobile' : 'desktop';
    if (device === 'mobile') mobileSecs += dur;
    else desktopSecs += dur;

    const kind: AttentionKind =
      span.kind === 'composing' || span.kind === 'reviewing' || span.kind === 'browsing'
        ? span.kind
        : 'reading';
    byKind[kind] += dur;

    const sid = span.session_id?.trim() || null;
    const nid = span.node_id?.trim() || null;

    if (sid) {
      if (
        lastChatSession &&
        (lastChatSession.sessionId !== sid || lastChatSession.nodeId !== nid) &&
        span.start - lastChatSession.end <= CONTEXT_SWITCH_WINDOW_SECS
      ) {
        contextSwitches += 1;
      }
      lastChatSession = { sessionId: sid, nodeId: nid, end: span.end };

      const isNewVisit =
        !lastVisitKey ||
        lastVisitKey.sessionId !== sid ||
        lastVisitKey.nodeId !== nid ||
        span.start - lastVisitKey.end > FOCUS_BLOCK_MERGE_GAP_SECS;
      lastVisitKey = { sessionId: sid, nodeId: nid, end: span.end };

      const key = `${nid ?? '__local__'}::${sid}`;
      let entry = sessionMap.get(key);
      if (!entry) {
        entry = {
          session_id: sid,
          node_id: nid,
          title: span.session_title?.trim() || sid,
          cwd: span.cwd ?? null,
          backend: span.backend ?? null,
          total_secs: 0,
          reading_secs: 0,
          composing_secs: 0,
          reviewing_secs: 0,
          desktop_secs: 0,
          mobile_secs: 0,
          visits: 0,
          first_seen: span.start,
          last_seen: span.end,
        };
        sessionMap.set(key, entry);
      }
      if (span.session_title?.trim()) entry.title = span.session_title.trim();
      if (span.cwd) entry.cwd = span.cwd;
      if (span.backend) entry.backend = span.backend;
      entry.total_secs += dur;
      if (kind === 'reading') entry.reading_secs += dur;
      else if (kind === 'composing') entry.composing_secs += dur;
      else if (kind === 'reviewing') entry.reviewing_secs += dur;
      if (device === 'mobile') entry.mobile_secs += dur;
      else entry.desktop_secs += dur;
      if (isNewVisit) entry.visits += 1;
      entry.first_seen = Math.min(entry.first_seen, span.start);
      entry.last_seen = Math.max(entry.last_seen, span.end);
    }

    if (
      curBlock &&
      curBlock.sessionId === sid &&
      curBlock.nodeId === nid &&
      span.start - curBlock.end <= FOCUS_BLOCK_MERGE_GAP_SECS
    ) {
      curBlock.end = span.end;
      curBlock.dur += dur;
    } else {
      if (curBlock) focusBlocks.push(curBlock.dur);
      curBlock = { sessionId: sid, nodeId: nid, end: span.end, dur };
    }
  }
  if (curBlock) focusBlocks.push(curBlock.dur);

  const longestFocusSecs = focusBlocks.reduce((m, v) => Math.max(m, v), 0);
  const avgFocusSecs =
    focusBlocks.length > 0
      ? Math.round(focusBlocks.reduce((a, b) => a + b, 0) / focusBlocks.length)
      : 0;

  // Build 24h local distribution & per-local-day timeline tracks.
  const blocks = splitSpansByLocalDay(spans, tzOffsetMinutes);
  const hourly = accumulateHourlySlots(blocks);
  const dayMap = new Map<string, LocalDayAttention>();

  for (const blk of blocks) {
    let day = dayMap.get(blk.date);
    if (!day) {
      day = {
        date: blk.date,
        totalSecs: 0,
        desktopSecs: 0,
        mobileSecs: 0,
        switches: 0,
        blocks: [],
      };
      dayMap.set(blk.date, day);
    }
    day.totalSecs += blk.durationSecs;
    if (blk.span.device === 'mobile') day.mobileSecs += blk.durationSecs;
    else day.desktopSecs += blk.durationSecs;
    day.blocks.push(blk);
  }

  // Count per-day session switches.
  for (const day of dayMap.values()) {
    let prevSid: string | null = null;
    let prevNode: string | null = null;
    let prevEnd = 0;
    for (const blk of day.blocks) {
      const sid = blk.span.session_id?.trim() || null;
      const nid = blk.span.node_id?.trim() || null;
      if (!sid) continue;
      if (
        prevSid &&
        (prevSid !== sid || prevNode !== nid) &&
        blk.startSec - prevEnd <= CONTEXT_SWITCH_WINDOW_SECS
      ) {
        day.switches += 1;
      }
      prevSid = sid;
      prevNode = nid;
      prevEnd = blk.endSec;
    }
  }

  const dailyRows = Array.from(dayMap.values()).sort((a, b) => b.date.localeCompare(a.date));
  const topSessions = Array.from(sessionMap.values())
    .sort((a, b) => b.total_secs - a.total_secs)
    .slice(0, 25);

  return {
    totalSecs,
    rawSecs,
    desktopSecs,
    mobileSecs,
    byKind,
    contextSwitches,
    avgFocusSecs,
    longestFocusSecs,
    activeSessions: sessionMap.size,
    activeDays: dailyRows.length,
    hourly,
    dailyRows,
    topSessions,
    spans,
  };
}
