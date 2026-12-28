import type { SessionSnapshot, TimelineItem } from '../types';

/**
 * Predicate matching pure human ↔ Bot dialogue items in a single-track `TimelineItem[]` stream:
 * direct human `user_message`s (including mid-turn steering), first-class `bot_say` replies,
 * and `bot_rollover` shift dividers.
 */
export function isBotPureTimelineItem(item: TimelineItem): boolean {
  if (item.kind === 'bot_say' || item.kind === 'bot_rollover') return true;
  if (item.kind === 'user_message') {
    const isHuman = !item.origin || item.origin.kind === 'human';
    return isHuman && (item.text.trim().length > 0 || (item.media?.length ?? 0) > 0);
  }
  return false;
}

export interface BotWorkingState {
  showWorkingIndicator: boolean;
  workingInBackground: boolean;
}

/**
 * Derive Bot bottom working-indicator state directly from the single-track `TimelineItem[]`
 * stream and worker busy flags.
 */
export function computeBotWorkingState(
  snapshot: SessionSnapshot | null,
  pureItems?: readonly TimelineItem[],
): BotWorkingState {
  const isBusy = Boolean(snapshot?.workers.some((w) => w.busy));
  if (!isBusy) {
    return { showWorkingIndicator: false, workingInBackground: false };
  }
  const list = pureItems ?? (snapshot?.timeline.items.filter(isBotPureTimelineItem) ?? []);
  const last = list.length > 0 ? list[list.length - 1] : null;
  const lastWasHuman = last?.kind === 'user_message';
  return {
    showWorkingIndicator: true,
    workingInBackground: !lastWasHuman,
  };
}
