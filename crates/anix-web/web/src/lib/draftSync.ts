export const MAX_DRAFT_TEXT_CHARS = 64 * 1024;
export const MAX_DRAFT_PREVIEW_CHARS = 96;
/** Window during which a late remote `DraftUpdated` matching the just-sent prompt is suppressed. */
export const JUST_SENT_DRAFT_GUARD_MS = 4_000;

export interface JustSentDraftGuard {
  key: string;
  normalizedText: string;
  at: number;
}

/** Generate a unique client idempotency key (`cm_<random>`) reused across weak-network retries. */
export function createClientMessageId(): string {
  const bytes = new Uint8Array(8);
  if (typeof crypto !== 'undefined' && typeof crypto.getRandomValues === 'function') {
    crypto.getRandomValues(bytes);
  } else {
    for (let i = 0; i < bytes.length; i += 1) {
      bytes[i] = Math.floor(Math.random() * 256);
    }
  }
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
  return `cm_${hex}`;
}

/**
 * Detect whether an incoming non-empty server draft is actually a late out-of-order bounce
 * (e.g. `textarea.onBlur` `set_draft` racing HTTP `/send`) of the exact message just submitted.
 */
export function isJustSentDraftBounce(params: {
  draftKey?: string | null;
  incomingText: string;
  justSent?: JustSentDraftGuard | null;
  nowMs?: number;
}): boolean {
  const { draftKey, incomingText, justSent } = params;
  if (!justSent || !draftKey || justSent.key !== draftKey) return false;
  const trimmedIncoming = incomingText.trim();
  const trimmedSent = justSent.normalizedText.trim();
  if (!trimmedIncoming || !trimmedSent) return false;
  const now = params.nowMs ?? Date.now();
  if (now - justSent.at > JUST_SENT_DRAFT_GUARD_MS) return false;
  return trimmedIncoming === trimmedSent;
}

/**
 * Clear `draft_text` across all cached snapshot entries for `(nodeId, sessionId)` (covering
 * both legacy 2-tuple keys `${scope}:${sid}` and view-scoped 3-tuple keys `${scope}:${sid}:${view}`).
 */
export function clearSessionDraftInCache<T extends { snapshot: { draft_text?: string } }>(
  cache: Map<string, T>,
  nodeId: string | null | undefined,
  sessionId: string | null | undefined,
): number {
  const baseKey = makeDraftKey(nodeId, sessionId);
  if (!baseKey) return 0;
  const prefix = `${baseKey}:`;
  let updated = 0;
  for (const [key, entry] of cache.entries()) {
    if (key === baseKey || key.startsWith(prefix)) {
      if ((entry.snapshot.draft_text ?? '') !== '') {
        cache.set(key, {
          ...entry,
          snapshot: { ...entry.snapshot, draft_text: '' },
        });
        updated += 1;
      }
    }
  }
  return updated;
}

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
  draftKey?: string | null;
  justSent?: JustSentDraftGuard | null;
  nowMs?: number;
}): DraftSyncDecision {
  const {
    sessionChanged,
    localText,
    localDirty,
    lastAppliedRev,
    incomingText,
    incomingRev,
    draftKey,
    justSent,
    nowMs,
  } = params;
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
  if (
    isJustSentDraftBounce({
      draftKey,
      incomingText,
      justSent,
      nowMs,
    })
  ) {
    return {
      applyText: false,
      nextText: localText,
      nextDirty: localDirty,
      nextRev: incomingRev,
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
