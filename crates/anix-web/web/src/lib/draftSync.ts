export const MAX_DRAFT_TEXT_CHARS = 64 * 1024;
export const MAX_DRAFT_PREVIEW_CHARS = 96;
/** Window during which a late remote `DraftUpdated` matching the just-sent prompt (or an earlier pre-send draft) is suppressed. */
export const JUST_SENT_DRAFT_GUARD_MS = 8_000;

/**
 * Decide whether an optimistically cleared composer should restore the failed message text &
 * attachments back into the input box. Never clobbers new text if the user already started
 * typing another message or switched sessions while the failed send was in flight.
 */
export function shouldRestoreFailedSendDraft(params: {
  sameSession: boolean;
  userTypedDuringSend: boolean;
  currentText: string;
}): boolean {
  return (
    params.sameSession &&
    !params.userTypedDuringSend &&
    params.currentText.trim().length === 0
  );
}

export interface JustSentDraftGuard {
  key: string;
  normalizedText: string;
  /** Earlier non-empty drafts synced from this tab prior to send (catches delayed `A` echoes when sending `A+B` against older peers). */
  recentSyncedTexts?: readonly string[];
  at: number;
}

function randomHex(byteLen: number): string {
  const bytes = new Uint8Array(byteLen);
  if (typeof crypto !== 'undefined' && typeof crypto.getRandomValues === 'function') {
    crypto.getRandomValues(bytes);
  } else {
    for (let i = 0; i < bytes.length; i += 1) {
      bytes[i] = Math.floor(Math.random() * 256);
    }
  }
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
}

/** Generate a unique client idempotency key (`cm_<random>`) reused across weak-network retries. */
export function createClientMessageId(): string {
  return `cm_${randomHex(8)}`;
}

let cachedTabDraftClientId: string | null = null;

/** Stable per-browser-tab identifier attached to `set_draft` so a tab ignores its own non-empty echoes. */
export function getTabDraftClientId(): string {
  if (!cachedTabDraftClientId) {
    cachedTabDraftClientId = `tab_${randomHex(8)}`;
  }
  return cachedTabDraftClientId;
}

/**
 * Detect whether an incoming non-empty server draft is actually a late out-of-order bounce
 * (either `textarea.onBlur` `set_draft(A+B)` OR an earlier 350ms-debounced `set_draft(A)`
 * racing HTTP `/send(A+B)`).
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
  if (!trimmedIncoming) return false;
  const now = params.nowMs ?? Date.now();
  if (now - justSent.at > JUST_SENT_DRAFT_GUARD_MS) return false;
  const trimmedSent = justSent.normalizedText.trim();
  if (trimmedSent && trimmedIncoming === trimmedSent) return true;
  if (justSent.recentSyncedTexts?.some((prev) => prev.trim() === trimmedIncoming)) {
    return true;
  }
  return false;
}

/**
 * Clear `draft_text` across all cached snapshot entries for `(nodeId, sessionId)` (covering
 * both legacy 2-tuple keys `${scope}:${sid}` and view-scoped 3-tuple keys `${scope}:${sid}:${view}`).
 */
export function clearSessionDraftInCache<
  T extends { snapshot: { draft_text?: string; draft_source_client_id?: string | null } },
>(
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
      if (
        (entry.snapshot.draft_text ?? '') !== '' ||
        entry.snapshot.draft_source_client_id != null
      ) {
        cache.set(key, {
          ...entry,
          snapshot: { ...entry.snapshot, draft_text: '', draft_source_client_id: null },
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
 * Guarantees:
 * 1. Session switches always adopt the target session's server draft.
 * 2. While a send is in flight (`sending === true`), server draft echoes NEVER overwrite local text.
 * 3. Non-empty self-echoes (`incomingSourceClientId === localClientId`) NEVER overwrite this tab's
 *    composer — only advance `lastAppliedRev` — while cross-device edits (`incomingSourceClientId
 *    !== localClientId`) and authoritative server clears (`incomingText === ''`) apply immediately.
 * 4. Dual safety net for older unupgraded daemons without `source_client_id`: suppresses both
 *    `A+B` and earlier pre-send synced `A` bounces during the post-send guard window.
 */
export function reconcileRemoteDraft(params: {
  sessionChanged: boolean;
  localText: string;
  localDirty: boolean;
  lastAppliedRev: number;
  incomingText: string;
  incomingRev: number;
  sending?: boolean;
  localClientId?: string | null;
  incomingSourceClientId?: string | null;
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
    sending = false,
    localClientId,
    incomingSourceClientId,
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
  // Freeze remote draft overwrites while an HTTP `/send` is in flight so a late debounced
  // `DraftUpdated("A")` arriving during `await onSend()` can never revert the textarea!
  if (sending) {
    return {
      applyText: false,
      nextText: localText,
      nextDirty: localDirty,
      nextRev: incomingRev,
    };
  }
  // Protocol-level self-echo isolation: never let this tab's own non-empty `set_draft` echo
  // overwrite the local textarea (authoritative empty clear `""` and cross-device edits still apply).
  if (
    localClientId &&
    incomingSourceClientId &&
    incomingSourceClientId === localClientId &&
    incomingText !== ''
  ) {
    return {
      applyText: false,
      nextText: localText,
      nextDirty: incomingText === localText ? false : localDirty,
      nextRev: incomingRev,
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
