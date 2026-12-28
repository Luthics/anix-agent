import { describe, expect, test } from 'bun:test';
import { applyTimelinePatches } from '../src/hooks/useWorkbench';
import { isBotPureTimelineItem } from '../src/lib/botChatProjection';
import {
  appendOptimisticUserMessage,
  applyTimelinePatchesWithOptimistic,
  countAuthoritativeItems,
  createOptimisticUserMessage,
  latestAuthoritativeSeq,
  OPTIMISTIC_INDICATOR_DELAY_MS,
  reconcileSnapshotWithOptimistic,
  removeOptimisticUserMessage,
  shouldInsertOptimisticUserMessage,
  stripOptimisticFromSnapshot,
  stripOptimisticItems,
} from '../src/lib/optimisticTimeline';
import type { SessionSnapshot, TimelineItem, TimelinePatch } from '../src/types';

function makeAuthUser(seq: number, id: string, text: string): TimelineItem {
  return {
    seq,
    id,
    ts: '2026-12-28T12:00:00Z',
    kind: 'user_message',
    worker_id: 'main',
    text,
    origin: { kind: 'human' },
    steering: false,
    media: [],
  };
}

function makeAuthAssistant(seq: number, id: string, text: string): TimelineItem {
  return {
    seq,
    id,
    ts: '2026-12-28T12:00:01Z',
    kind: 'assistant_message',
    worker_id: 'main',
    text,
    streaming: false,
  };
}

describe('optimisticTimeline: 0ms bubbles, in-place authoritative replacement, and rollback', () => {
  test('gating inserts optimistic bubbles for idle and steer sends, skips queued busy turns', () => {
    expect(OPTIMISTIC_INDICATOR_DELAY_MS).toBe(400);
    expect(
      shouldInsertOptimisticUserMessage({
        workerBusy: false,
        delivery: 'queue',
        text: 'hello',
      }),
    ).toBe(true);
    expect(
      shouldInsertOptimisticUserMessage({
        workerBusy: true,
        delivery: 'steer',
        supportsNativeSteer: true,
        text: 'mid-turn steer',
      }),
    ).toBe(true);
    // Busy + queue goes into the queue drawer, never an optimistic timeline bubble.
    expect(
      shouldInsertOptimisticUserMessage({
        workerBusy: true,
        delivery: 'queue',
        text: 'queued follow-up',
      }),
    ).toBe(false);
    // Busy + steer when backend lacks native steer falls back to queue.
    expect(
      shouldInsertOptimisticUserMessage({
        workerBusy: true,
        delivery: 'steer',
        supportsNativeSteer: false,
        text: 'fallback queued',
      }),
    ).toBe(false);
    // Empty text without media never inserts.
    expect(
      shouldInsertOptimisticUserMessage({
        workerBusy: false,
        delivery: 'queue',
        text: '   ',
        mediaIds: [],
      }),
    ).toBe(false);
    // Media-only send still inserts and stays visible in `bot_pure`.
    expect(
      shouldInsertOptimisticUserMessage({
        workerBusy: false,
        delivery: 'steer',
        text: '',
        mediaIds: ['m_1'],
      }),
    ).toBe(true);
    const mediaOpt = createOptimisticUserMessage({
      clientMessageId: 'cm_media_1',
      text: '',
      afterServerSeq: 4,
    });
    expect(isBotPureTimelineItem(mediaOpt)).toBe(true);
  });

  test('in-place authoritative replacement by exact id or text produces zero duplicates and preserves seq integrity', () => {
    const initial: TimelineItem[] = [
      makeAuthUser(1, 'u-1', 'first'),
      makeAuthAssistant(2, 'a-1', 'reply 1'),
    ];
    expect(latestAuthoritativeSeq(initial)).toBe(2);

    // 0ms optimistic append (idempotent on repeated id, does not bump authoritative seq/count)
    const opt = createOptimisticUserMessage({
      clientMessageId: 'cm_01',
      text: 'instant bubble',
      steering: true,
      afterServerSeq: latestAuthoritativeSeq(initial),
      nowMs: 1_700_000_000_000,
    });
    const withOpt = appendOptimisticUserMessage(initial, opt);
    expect(withOpt.length).toBe(3);
    expect(appendOptimisticUserMessage(withOpt, opt)).toBe(withOpt);
    expect(latestAuthoritativeSeq(withOpt)).toBe(2);
    expect(countAuthoritativeItems(withOpt)).toBe(2);

    // Server confirms via `TimelinePatches` with server-assigned id `u-3` matching text -> replaced IN-PLACE!
    const patches: TimelinePatch[] = [
      { op: 'append', item: makeAuthUser(3, 'u-3', 'instant bubble') },
    ];
    const replaced = applyTimelinePatchesWithOptimistic(withOpt, patches, applyTimelinePatches);
    expect(replaced.length).toBe(3);
    expect(replaced[2].id).toBe('u-3');
    expect(replaced[2].seq).toBe(3);
    expect(replaced[2].kind === 'user_message' && replaced[2].optimistic).toBeFalsy();
    expect(countAuthoritativeItems(replaced)).toBe(3);

    // Exact `client_message_id` match also replaces cleanly in-place
    const optById = createOptimisticUserMessage({
      clientMessageId: 'cm_exact_id',
      text: 'exact id msg',
      afterServerSeq: 3,
    });
    const withOpt2 = appendOptimisticUserMessage(replaced, optById);
    const replaced2 = applyTimelinePatchesWithOptimistic(
      withOpt2,
      [{ op: 'append', item: makeAuthUser(4, 'cm_exact_id', 'exact id msg') }],
      applyTimelinePatches,
    );
    expect(replaced2.length).toBe(4);
    expect(replaced2[3].seq).toBe(4);
    expect(replaced2[3].kind === 'user_message' && replaced2[3].optimistic).toBeFalsy();
  });

  test('rapid consecutive sends preserve exact FIFO order across partial patch confirmation and snapshot resync', () => {
    const history: TimelineItem[] = [
      makeAuthUser(1, 'u-old-ok', 'ok'),
      makeAuthAssistant(2, 'a-old', 'noted'),
    ];
    const optA = createOptimisticUserMessage({
      clientMessageId: 'cm_a',
      text: 'ok',
      afterServerSeq: 2,
      nowMs: 1000,
    });
    const optB = createOptimisticUserMessage({
      clientMessageId: 'cm_b',
      text: 'ok',
      afterServerSeq: 2,
      nowMs: 1010,
    });

    const withTwo = appendOptimisticUserMessage(
      appendOptimisticUserMessage(history, optA),
      optB,
    );
    expect(withTwo.map((i) => i.id)).toEqual(['u-old-ok', 'a-old', 'cm_a', 'cm_b']);

    // Snapshot resync arrives BEFORE either new `"ok"` reached server:
    // MUST NOT falsely match historical `u-old-ok` (seq=1 <= afterServerSeq=2)!
    const resyncBeforeConfirm = reconcileSnapshotWithOptimistic(withTwo, history, 1200);
    expect(resyncBeforeConfirm.map((i) => i.id)).toEqual(['u-old-ok', 'a-old', 'cm_a', 'cm_b']);

    // First `"ok"` confirms on server (`seq=3`), second is still in flight ->
    // strictly 1 new authoritative `"ok"` + 1 remaining optimistic `cm_b` in FIFO order!
    const snapshotAfterFirst = [...history, makeAuthUser(3, 'u-new-a', 'ok')];
    const resyncAfterFirst = reconcileSnapshotWithOptimistic(
      withTwo,
      snapshotAfterFirst,
      1500,
    );
    expect(resyncAfterFirst.map((i) => i.id)).toEqual(['u-old-ok', 'a-old', 'u-new-a', 'cm_b']);

    // Patch confirms second `"ok"` (`seq=4`) -> exact FIFO order, 0 duplicates!
    const finalItems = applyTimelinePatchesWithOptimistic(
      resyncAfterFirst,
      [{ op: 'append', item: makeAuthUser(4, 'u-new-b', 'ok') }],
      applyTimelinePatches,
    );
    expect(finalItems.map((i) => i.id)).toEqual(['u-old-ok', 'a-old', 'u-new-a', 'u-new-b']);
    expect(finalItems.every((i) => !(i.kind === 'user_message' && i.optimistic))).toBe(true);
  });

  test('failure rollback removes only the failed optimistic bubble and cache stripping never leaks optimistic items', () => {
    const auth = makeAuthUser(5, 'u-5', 'persisted');
    const opt1 = createOptimisticUserMessage({
      clientMessageId: 'cm_fail_1',
      text: 'will fail',
      afterServerSeq: 5,
    });
    const opt2 = createOptimisticUserMessage({
      clientMessageId: 'cm_ok_2',
      text: 'still sending',
      afterServerSeq: 5,
    });
    const items = appendOptimisticUserMessage(
      appendOptimisticUserMessage([auth], opt1),
      opt2,
    );

    const afterRollback = removeOptimisticUserMessage(items, 'cm_fail_1');
    expect(afterRollback.map((i) => i.id)).toEqual(['u-5', 'cm_ok_2']);
    // Attempting to remove an authoritative item by id is a safe no-op.
    expect(removeOptimisticUserMessage(afterRollback, 'u-5')).toBe(afterRollback);

    // Stripping before snapshot LRU cache guarantees cached snapshot stays 100% authoritative.
    expect(stripOptimisticItems(afterRollback).map((i) => i.id)).toEqual(['u-5']);
    const fakeSnap = {
      session_id: 's-1',
      timeline: { seq: 5, items: afterRollback, truncated: false, total_items: 1 },
    } as unknown as SessionSnapshot;
    const cachedSnap = stripOptimisticFromSnapshot(fakeSnap);
    expect(cachedSnap.timeline.seq).toBe(5);
    expect(cachedSnap.timeline.items.map((i) => i.id)).toEqual(['u-5']);
  });
});
