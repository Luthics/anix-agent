import type { SessionSnapshot, TimelineItem } from '../types';

/**
 * Predicate matching pure human ↔ Bot dialogue items in a single-track `TimelineItem[]` stream:
 * direct human `user_message`s (including mid-turn steering), first-class `bot_say` replies,
 * `bot_rollover` shift dividers, and fatal `error`-severity notices (keeping routine info/warn
 * plumbing hidden).
 */
export function isBotPureTimelineItem(item: TimelineItem): boolean {
  if (item.kind === 'bot_say' || item.kind === 'bot_rollover') return true;
  if (item.kind === 'notice' && item.severity === 'error') return true;
  if (item.kind === 'user_message') {
    const isHuman = !item.origin || item.origin.kind === 'human';
    return (
      isHuman &&
      (item.text.trim().length > 0 || (item.media?.length ?? 0) > 0 || Boolean(item.optimistic))
    );
  }
  return false;
}

export interface BotErrorSummary {
  kind: 'model_init' | 'worker_crash' | 'generic';
  compactMessage: string;
  technicalDetail: string | null;
}

const POISONED_MODEL_ERROR_MARKERS = [
  'unknown model id',
  'unknown model key',
  'failed to construct executor',
  'without an active model',
  'not available without an active model',
  'acp_poisoned_model_unrecoverable',
];

/**
 * Classify and condense a fatal Bot error notice into calm, human-scannable fields while
 * preserving the raw diagnostic message for an optional collapsible details section.
 */
export function summarizeBotErrorNotice(raw: string): BotErrorSummary {
  const trimmed = raw.trim();
  const lower = trimmed.toLowerCase();
  const isModelInit = POISONED_MODEL_ERROR_MARKERS.some((marker) => lower.includes(marker));
  const isWorkerCrash =
    !isModelInit &&
    (lower.includes('worker exited unexpectedly') ||
      lower.includes('exited with code') ||
      lower.includes('exit code'));

  let cleaned = trimmed
    .replace(/^[✗✘✖⚠!]+\s*/u, '')
    .replace(/^\[[^\]]+\]\s*/, '')
    .replace(/^provider\s+error(?:\s*\([^)]*\))?:\s*/i, '')
    .trim();

  if (!cleaned) cleaned = trimmed;
  const firstLine = cleaned.split(/\r?\n/)[0]?.trim() || cleaned;
  const compactMessage =
    firstLine.length > 160 ? `${firstLine.slice(0, 159).trimEnd()}…` : firstLine;

  return {
    kind: isModelInit ? 'model_init' : isWorkerCrash ? 'worker_crash' : 'generic',
    compactMessage,
    technicalDetail: trimmed.length > 0 && trimmed !== compactMessage ? trimmed : null,
  };
}

export interface BotWorkingState {
  showWorkingIndicator: boolean;
  workingInBackground: boolean;
}

/**
 * Derive Bot bottom working-indicator state directly from the single-track `TimelineItem[]`
 * stream and worker busy flags. Trailing error notices are skipped so retrying a human prompt
 * displays the direct working state rather than background mode.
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
  let lastNonNotice: TimelineItem | null = null;
  for (let i = list.length - 1; i >= 0; i -= 1) {
    if (list[i].kind !== 'notice') {
      lastNonNotice = list[i];
      break;
    }
  }
  const lastWasHuman = lastNonNotice?.kind === 'user_message';
  return {
    showWorkingIndicator: true,
    workingInBackground: !lastWasHuman,
  };
}
