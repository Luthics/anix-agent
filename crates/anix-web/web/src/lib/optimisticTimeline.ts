import type {
  PromptDelivery,
  SessionSnapshot,
  TimelineItem,
  TimelinePatch,
} from '../types';

/**
 * Quiet window during which an optimistic human bubble renders identically to an authoritative
 * message (zero flicker/spinner on healthy links). Only if transport exceeds 400ms do we reveal
 * a restrained sending indicator beside the bubble.
 */
export const OPTIMISTIC_INDICATOR_DELAY_MS = 400;

/** Safety cap after which any orphaned optimistic item is discarded during snapshot resync. */
export const OPTIMISTIC_MAX_STALE_MS = 90_000;

export function isOptimisticUserMessage(
  item: TimelineItem,
): item is Extract<TimelineItem, { kind: 'user_message' }> {
  return item.kind === 'user_message' && Boolean(item.optimistic);
}

/**
 * Determine whether a human prompt will commit directly into the timeline (as opposed to being
 * deferred into `queued_prompts`), and therefore should render an immediate 0ms optimistic bubble.
 */
export function shouldInsertOptimisticUserMessage(params: {
  workerBusy: boolean;
  delivery: PromptDelivery;
  supportsNativeSteer?: boolean;
  text: string;
  mediaIds?: readonly string[];
}): boolean {
  const hasContent = params.text.trim().length > 0 || (params.mediaIds?.length ?? 0) > 0;
  if (!hasContent) return false;
  if (!params.workerBusy) return true;
  if (params.delivery === 'steer') {
    return params.supportsNativeSteer !== false;
  }
  return false;
}

/**
 * Find the highest authoritative server `seq` currently present in `items` (ignoring client-only
 * optimistic entries whose `seq` is 0).
 */
export function latestAuthoritativeSeq(
  items: readonly TimelineItem[] | undefined,
  fallbackSeq = 0,
): number {
  let maxSeq = Math.max(0, fallbackSeq);
  if (!items) return maxSeq;
  for (const it of items) {
    if (isOptimisticUserMessage(it)) continue;
    if (it.seq > maxSeq) maxSeq = it.seq;
  }
  return maxSeq;
}

export function countAuthoritativeItems(items: readonly TimelineItem[]): number {
  let n = 0;
  for (const it of items) {
    if (!isOptimisticUserMessage(it)) n += 1;
  }
  return n;
}

export function createOptimisticUserMessage(params: {
  clientMessageId: string;
  workerId?: string;
  text: string;
  steering?: boolean;
  afterServerSeq?: number;
  nowMs?: number;
}): Extract<TimelineItem, { kind: 'user_message' }> {
  const nowMs = params.nowMs ?? Date.now();
  return {
    seq: 0,
    id: params.clientMessageId,
    ts: new Date(nowMs).toISOString(),
    kind: 'user_message',
    worker_id: params.workerId || 'main',
    text: params.text,
    origin: { kind: 'human' },
    steering: Boolean(params.steering),
    media: [],
    optimistic: true,
    optimistic_sent_at: nowMs,
    optimistic_after_seq: Math.max(0, params.afterServerSeq ?? 0),
  };
}

/**
 * Append an optimistic `user_message` at the end of `items` (idempotent on `item.id`).
 * Never mutates `seq` of any existing item.
 */
export function appendOptimisticUserMessage(
  items: readonly TimelineItem[],
  optimisticItem: Extract<TimelineItem, { kind: 'user_message' }>,
): TimelineItem[] {
  if (items.some((it) => it.id === optimisticItem.id)) {
    return items as TimelineItem[];
  }
  return [...items, optimisticItem];
}

/**
 * Roll back a failed optimistic `user_message` by its `clientMessageId`.
 * Leaves authoritative items untouched even if they happen to share the same `id`.
 */
export function removeOptimisticUserMessage(
  items: readonly TimelineItem[],
  clientMessageId: string,
): TimelineItem[] {
  const idx = items.findIndex(
    (it) => isOptimisticUserMessage(it) && it.id === clientMessageId,
  );
  if (idx < 0) return items as TimelineItem[];
  return [...items.slice(0, idx), ...items.slice(idx + 1)];
}

/**
 * Strip all client-only optimistic items before writing a snapshot into the persistent LRU cache
 * so cached server snapshots and `lastSeq` cursors remain 100% authoritative.
 */
export function stripOptimisticItems(items: readonly TimelineItem[]): TimelineItem[] {
  let hasOpt = false;
  for (const it of items) {
    if (isOptimisticUserMessage(it)) {
      hasOpt = true;
      break;
    }
  }
  if (!hasOpt) return items as TimelineItem[];
  return items.filter((it) => !isOptimisticUserMessage(it));
}

export function stripOptimisticFromSnapshot(snap: SessionSnapshot): SessionSnapshot {
  const cleaned = stripOptimisticItems(snap.timeline.items);
  if (cleaned === snap.timeline.items) return snap;
  return {
    ...snap,
    timeline: {
      ...snap.timeline,
      items: cleaned,
    },
  };
}

function isHumanAuthoritativeUserMessage(
  item: TimelineItem,
): item is Extract<TimelineItem, { kind: 'user_message' }> {
  return (
    item.kind === 'user_message' &&
    !item.optimistic &&
    (!item.origin || item.origin.kind === 'human')
  );
}

function optimisticMatchesAuthoritative(
  opt: Extract<TimelineItem, { kind: 'user_message' }>,
  auth: Extract<TimelineItem, { kind: 'user_message' }>,
  requireNewerSeq: boolean,
): boolean {
  if (auth.id === opt.id) return true;
  if (requireNewerSeq) {
    const afterSeq = opt.optimistic_after_seq ?? 0;
    if (auth.seq > 0 && afterSeq > 0 && auth.seq <= afterSeq) {
      return false;
    }
  }
  const optText = opt.text.trim();
  const authText = auth.text.trim();
  if (optText.length > 0 && optText === authText) {
    return true;
  }
  // Media-only prompt (empty text) sent optimistically matches an incoming media-only human message.
  if (optText.length === 0 && authText.length === 0 && (auth.media?.length ?? 0) > 0) {
    return true;
  }
  return false;
}

/**
 * Apply incoming authoritative `TimelinePatch`es while seamlessly replacing matching client-only
 * optimistic `user_message` bubbles in-place (zero duplicates, zero reordering flicker).
 */
export function applyTimelinePatchesWithOptimistic(
  prevItems: readonly TimelineItem[],
  patches: readonly TimelinePatch[],
  applyRawPatches: (items: TimelineItem[], patches: TimelinePatch[]) => TimelineItem[],
): TimelineItem[] {
  if (patches.length === 0) return prevItems as TimelineItem[];
  if (patches.some((p) => p.op === 'reset')) {
    return applyRawPatches([...prevItems], [...patches]);
  }
  const hasOptimistic = prevItems.some(isOptimisticUserMessage);
  if (!hasOptimistic) {
    return applyRawPatches([...prevItems], [...patches]);
  }

  let next: TimelineItem[] = [...prevItems];
  for (const patch of patches) {
    if (patch.op === 'append' && isHumanAuthoritativeUserMessage(patch.item)) {
      // Exact ID match takes priority; otherwise match first FIFO optimistic bubble with same text.
      let matchIdx = next.findIndex(
        (it) => isOptimisticUserMessage(it) && it.id === patch.item.id,
      );
      if (matchIdx < 0) {
        matchIdx = next.findIndex(
          (it) =>
            isOptimisticUserMessage(it) &&
            optimisticMatchesAuthoritative(it, patch.item as Extract<TimelineItem, { kind: 'user_message' }>, false),
        );
      }
      if (matchIdx >= 0) {
        next[matchIdx] = patch.item;
        continue;
      }
    }
    next = applyRawPatches(next, [patch]);
  }
  return next;
}

/**
 * Reconcile a full server `snapshot` against any still-in-flight optimistic bubbles from `prevItems`.
 *
 * - If the authoritative `incomingItems` already contains the confirmed message (matching by `id`
 *   or by text with `seq > optimistic_after_seq`), the optimistic placeholder is dropped cleanly
 *   so strictly 1 authoritative bubble remains.
 * - Unconfirmed optimistic bubbles (e.g. while HTTP fallback or WS reconnect is still settling)
 *   stay pinned at the tail in original FIFO order until confirmed or rolled back.
 * - Consumes each authoritative item at most once so rapid duplicate sends (e.g. two `"ok"`s)
 *   never prematurely drop the second unconfirmed bubble.
 */
export function reconcileSnapshotWithOptimistic(
  prevItems: readonly TimelineItem[] | undefined,
  incomingItems: readonly TimelineItem[],
  nowMs = Date.now(),
): TimelineItem[] {
  if (!prevItems || prevItems.length === 0) return incomingItems as TimelineItem[];
  const pendingOpts = prevItems.filter(
    (it): it is Extract<TimelineItem, { kind: 'user_message' }> =>
      isOptimisticUserMessage(it) &&
      nowMs - (it.optimistic_sent_at ?? nowMs) < OPTIMISTIC_MAX_STALE_MS,
  );
  if (pendingOpts.length === 0) return incomingItems as TimelineItem[];

  const consumedAuthIndices = new Set<number>();
  const stillPending: TimelineItem[] = [];

  for (const opt of pendingOpts) {
    // 1. Prefer exact `client_message_id` match anywhere in incoming snapshot.
    let foundIdx = incomingItems.findIndex(
      (it, idx) =>
        !consumedAuthIndices.has(idx) &&
        isHumanAuthoritativeUserMessage(it) &&
        it.id === opt.id,
    );
    // 2. Fallback to text match strictly AFTER the seq present when `opt` was sent.
    if (foundIdx < 0) {
      foundIdx = incomingItems.findIndex(
        (it, idx) =>
          !consumedAuthIndices.has(idx) &&
          isHumanAuthoritativeUserMessage(it) &&
          optimisticMatchesAuthoritative(opt, it, true),
      );
    }
    if (foundIdx >= 0) {
      consumedAuthIndices.add(foundIdx);
    } else {
      stillPending.push(opt);
    }
  }

  if (stillPending.length === 0) return incomingItems as TimelineItem[];
  return [...incomingItems, ...stillPending];
}
