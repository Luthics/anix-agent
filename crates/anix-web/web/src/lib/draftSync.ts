export const MAX_DRAFT_TEXT_CHARS = 64 * 1024;
export const MAX_DRAFT_PREVIEW_CHARS = 96;

/** Stable composite key isolating drafts per `(node, session)` across Hive clusters. */
export function makeDraftKey(
  nodeId: string | null | undefined,
  sessionId: string | null | undefined,
): string | null {
  const sid = sessionId?.trim();
  if (!sid) return null;
  const scope = nodeId?.trim() || '__local__';
  return `${scope}:${sid}`;
}

/** Normalize draft text identically to daemon `SessionRuntime::set_draft_text`. */
export function normalizeDraftText(raw: string): string {
  if (raw.trim().length === 0) return '';
  return raw.length <= MAX_DRAFT_TEXT_CHARS ? raw : raw.slice(0, MAX_DRAFT_TEXT_CHARS);
}

/** Compact single-line sidebar preview matching daemon `SessionRuntime::draft_preview`. */
export function formatDraftPreview(raw: string): string | null {
  const collapsed = raw.trim().replace(/\s+/g, ' ');
  if (!collapsed) return null;
  if (collapsed.length <= MAX_DRAFT_PREVIEW_CHARS) return collapsed;
  return `${collapsed.slice(0, MAX_DRAFT_PREVIEW_CHARS - 1)}…`;
}

export interface DraftSyncDecision {
  applyText: boolean;
  nextText: string;
  nextDirty: boolean;
  nextRev: number;
}

/**
 * Reconcile an incoming daemon snapshot / `draft_updated` event against local composer state.
 *
 * Prevents cursor jumps and swallowed characters during high-RTT Hive links while keeping
 * multi-tab / mobile / TUI clients live-synced when idle or when daemon clears on human send.
 */
export function reconcileRemoteDraft(params: {
  sessionChanged: boolean;
  localText: string;
  localDirty: boolean;
  lastAppliedRev: number;
  incomingText: string;
  incomingRev: number;
}): DraftSyncDecision {
  const { sessionChanged, localText, localDirty, lastAppliedRev, incomingText, incomingRev } =
    params;
  if (sessionChanged) {
    return {
      applyText: true,
      nextText: incomingText,
      nextDirty: false,
      nextRev: incomingRev,
    };
  }
  if (incomingRev <= lastAppliedRev) {
    return {
      applyText: false,
      nextText: localText,
      nextDirty: localDirty,
      nextRev: lastAppliedRev,
    };
  }
  if (incomingText === localText) {
    return {
      applyText: false,
      nextText: localText,
      nextDirty: false,
      nextRev: incomingRev,
    };
  }
  if (!localDirty) {
    return {
      applyText: true,
      nextText: incomingText,
      nextDirty: false,
      nextRev: incomingRev,
    };
  }
  return {
    applyText: false,
    nextText: localText,
    nextDirty: true,
    nextRev: incomingRev,
  };
}

/**
 * In-memory per-`(node, session)` fallback map used ONLY when attached to an older Hive daemon
 * (`v0.0.20` or earlier) whose `SessionSnapshot` omits `draft_rev` and does not recognize
 * `ClientCommand::SetDraft`.
 */
const legacyDraftMap = new Map<string, string>();
const MAX_LEGACY_DRAFTS = 80;

export function readLegacyDraft(key: string | null): string {
  if (!key) return '';
  return legacyDraftMap.get(key) ?? '';
}

export function writeLegacyDraft(key: string | null, raw: string): void {
  if (!key) return;
  const normalized = normalizeDraftText(raw);
  if (!normalized) {
    legacyDraftMap.delete(key);
    return;
  }
  // Refresh LRU recency by reinserting.
  legacyDraftMap.delete(key);
  legacyDraftMap.set(key, normalized);
  while (legacyDraftMap.size > MAX_LEGACY_DRAFTS) {
    const oldest = legacyDraftMap.keys().next().value;
    if (oldest === undefined) break;
    legacyDraftMap.delete(oldest);
  }
}

export function clearLegacyDraftsForTest(): void {
  legacyDraftMap.clear();
}
