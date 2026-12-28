import { describe, expect, test } from 'bun:test';
import {
  JUST_SENT_DRAFT_GUARD_MS,
  clearLegacyDraftsForTest,
  clearSessionDraftInCache,
  createClientMessageId,
  formatDraftPreview,
  getTabDraftClientId,
  isJustSentDraftBounce,
  makeDraftKey,
  normalizeDraftText,
  readLegacyDraft,
  reconcileRemoteDraft,
  shouldRestoreFailedSendDraft,
  writeLegacyDraft,
} from '../src/lib/draftSync';

describe('draftSync pure helpers', () => {
  test('makeDraftKey isolates sessions by node scope and rejects empty IDs', () => {
    expect(makeDraftKey(null, 's-1')).toBe('__local__:s-1');
    expect(makeDraftKey(undefined, ' s-1 ')).toBe('__local__:s-1');
    expect(makeDraftKey('worker-a', 's-1')).toBe('worker-a:s-1');
    expect(makeDraftKey('worker-a', '')).toBeNull();
    expect(makeDraftKey('worker-a', null)).toBeNull();
  });

  test('normalizeDraftText preserves significant spaces but clears whitespace-only drafts', () => {
    expect(normalizeDraftText('   \n\t  ')).toBe('');
    expect(normalizeDraftText('hello ')).toBe('hello ');
    expect(formatDraftPreview('  check\n\tthe   build  ')).toBe('check the build');
    expect(formatDraftPreview('   ')).toBeNull();
  });

  test('reconcileRemoteDraft protects live typing while accepting remote edits and session switches', () => {
    // 1. Session switch always adopts the target session's draft and resets dirty.
    expect(
      reconcileRemoteDraft({
        sessionChanged: true,
        localText: 'draft from session A',
        localDirty: true,
        lastAppliedRev: 5,
        incomingText: 'draft from session B',
        incomingRev: 1,
      }),
    ).toEqual({
      applyText: true,
      nextText: 'draft from session B',
      nextDirty: false,
      nextRev: 1,
    });

    // 2. Stale echo while user continued typing must NOT clobber local text.
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: 'hello world',
        localDirty: true,
        lastAppliedRev: 1,
        incomingText: 'hello ',
        incomingRev: 2,
      }),
    ).toEqual({
      applyText: false,
      nextText: 'hello world',
      nextDirty: true,
      nextRev: 2,
    });

    // 3. Matching server echo clears dirty without touching textarea.
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: 'hello world',
        localDirty: true,
        lastAppliedRev: 2,
        incomingText: 'hello world',
        incomingRev: 3,
      }),
    ).toEqual({
      applyText: false,
      nextText: 'hello world',
      nextDirty: false,
      nextRev: 3,
    });

    // 4. Remote client update (or daemon clear on human send) applies immediately when clean.
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: 'hello world',
        localDirty: false,
        lastAppliedRev: 3,
        incomingText: '',
        incomingRev: 4,
      }),
    ).toEqual({
      applyText: true,
      nextText: '',
      nextDirty: false,
      nextRev: 4,
    });

    // 5. Duplicate/older rev on the same session is ignored.
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: 'typing…',
        localDirty: true,
        lastAppliedRev: 4,
        incomingText: 'old',
        incomingRev: 4,
      }),
    ).toEqual({
      applyText: false,
      nextText: 'typing…',
      nextDirty: true,
      nextRev: 4,
    });
  });

  test('legacy fallback map isolates per-node drafts cleanly for pre-draft daemons', () => {
    clearLegacyDraftsForTest();
    const k1 = makeDraftKey(null, 's-1');
    const k2 = makeDraftKey('remote-node', 's-1');
    writeLegacyDraft(k1, 'local draft');
    writeLegacyDraft(k2, 'remote draft');
    expect(readLegacyDraft(k1)).toBe('local draft');
    expect(readLegacyDraft(k2)).toBe('remote draft');
    writeLegacyDraft(k1, '   ');
    expect(readLegacyDraft(k1)).toBe('');
    expect(readLegacyDraft(k2)).toBe('remote draft');
  });

  test('suppresses late onBlur DraftUpdated bounce matching just-sent text within 4s guard window', () => {
    const key = makeDraftKey('debian-dev', 's-bot-1')!;
    const t0 = 1_700_000_000_000;
    const justSent = { key, normalizedText: 'run benchmarks ', at: t0 };

    expect(
      isJustSentDraftBounce({
        draftKey: key,
        incomingText: 'run benchmarks',
        justSent,
        nowMs: t0 + 300,
      }),
    ).toBe(true);

    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: '',
        localDirty: false,
        lastAppliedRev: 2,
        incomingText: 'run benchmarks ',
        incomingRev: 3,
        draftKey: key,
        justSent,
        nowMs: t0 + 300,
      }),
    ).toEqual({
      applyText: false,
      nextText: '',
      nextDirty: false,
      nextRev: 3,
    });

    // Different draft text from another device IS applied immediately.
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: '',
        localDirty: false,
        lastAppliedRev: 3,
        incomingText: 'brand new note',
        incomingRev: 4,
        draftKey: key,
        justSent,
        nowMs: t0 + 500,
      }),
    ).toEqual({
      applyText: true,
      nextText: 'brand new note',
      nextDirty: false,
      nextRev: 4,
    });

    // After 4s guard window expires, even identical text is allowed again.
    expect(
      isJustSentDraftBounce({
        draftKey: key,
        incomingText: 'run benchmarks',
        justSent,
        nowMs: t0 + JUST_SENT_DRAFT_GUARD_MS + 1,
      }),
    ).toBe(false);
  });

  test('createClientMessageId generates unique cm_ keys and clearSessionDraftInCache clears all views', () => {
    const a = createClientMessageId();
    const b = createClientMessageId();
    expect(a.startsWith('cm_')).toBe(true);
    expect(b.startsWith('cm_')).toBe(true);
    expect(a).not.toBe(b);

    const cache = new Map<string, { snapshot: { draft_text: string }; lastSeq: number }>();
    cache.set('debian-dev:s-1', { snapshot: { draft_text: 'stale' }, lastSeq: 1 });
    cache.set('debian-dev:s-1:full', { snapshot: { draft_text: 'stale' }, lastSeq: 2 });
    cache.set('debian-dev:s-1:bot_pure', { snapshot: { draft_text: 'stale' }, lastSeq: 3 });
    cache.set('debian-dev:s-2:bot_pure', { snapshot: { draft_text: 'keep other' }, lastSeq: 4 });
    cache.set('__local__:s-1:full', { snapshot: { draft_text: 'keep local' }, lastSeq: 5 });

    const cleared = clearSessionDraftInCache(cache, 'debian-dev', 's-1');
    expect(cleared).toBe(3);
    expect(cache.get('debian-dev:s-1')?.snapshot.draft_text).toBe('');
    expect(cache.get('debian-dev:s-1:full')?.snapshot.draft_text).toBe('');
    expect(cache.get('debian-dev:s-1:bot_pure')?.snapshot.draft_text).toBe('');
    expect(cache.get('debian-dev:s-2:bot_pure')?.snapshot.draft_text).toBe('keep other');
    expect(cache.get('__local__:s-1:full')?.snapshot.draft_text).toBe('keep local');
  });

  test('regression g_2809682e47: typing A -> debounced set_draft(A) -> typing A+B -> send NEVER reverts on late A echo (during or after await), while cross-device sync still works', () => {
    const key = makeDraftKey('debian-dev', 's-bot-509')!;
    const thisTab = getTabDraftClientId();
    const otherDevice = 'tab_mobile_phone_99';
    const t0 = 1_700_000_000_000;

    // 1. Protocol self-echo isolation: even while idle/clean, a non-empty DraftUpdated echoed
    //    from THIS tab (`source_client_id === thisTab`) must NEVER overwrite the textarea!
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: 'A+B',
        localDirty: false,
        lastAppliedRev: 1,
        incomingText: 'A',
        incomingRev: 2,
        localClientId: thisTab,
        incomingSourceClientId: thisTab,
      }),
    ).toEqual({
      applyText: false,
      nextText: 'A+B',
      nextDirty: false,
      nextRev: 2,
    });

    // 2. Send-phase freeze (`sending: true`): even against an unupgraded older daemon
    //    (`incomingSourceClientId: null`), a delayed DraftUpdated("A") arriving during
    //    `await onSend("A+B")` MUST NOT revert the textarea!
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: 'A+B',
        localDirty: false,
        lastAppliedRev: 2,
        incomingText: 'A',
        incomingRev: 3,
        sending: true,
        localClientId: thisTab,
        incomingSourceClientId: null,
        draftKey: key,
        justSent: { key, normalizedText: 'A+B', recentSyncedTexts: ['A'], at: t0 },
        nowMs: t0 + 120,
      }),
    ).toEqual({
      applyText: false,
      nextText: 'A+B',
      nextDirty: false,
      nextRev: 3,
    });

    // 3. Post-send bounce guard on legacy daemon (no `source_client_id`): composer is now empty
    //    after `onSend("A+B")` succeeded, and an older debounced DraftUpdated("A") arrives 400ms later!
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: '',
        localDirty: false,
        lastAppliedRev: 3,
        incomingText: 'A',
        incomingRev: 4,
        sending: false,
        localClientId: thisTab,
        incomingSourceClientId: null,
        draftKey: key,
        justSent: { key, normalizedText: 'A+B', recentSyncedTexts: ['A'], at: t0 },
        nowMs: t0 + 400,
      }),
    ).toEqual({
      applyText: false,
      nextText: '',
      nextDirty: false,
      nextRev: 4,
    });

    // 4. Authoritative server clear (`text === ""`, `source_client_id: null`) still clears cleanly!
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: 'stale',
        localDirty: false,
        lastAppliedRev: 4,
        incomingText: '',
        incomingRev: 5,
        localClientId: thisTab,
        incomingSourceClientId: null,
      }),
    ).toEqual({
      applyText: true,
      nextText: '',
      nextDirty: false,
      nextRev: 5,
    });

    // 5. Genuine cross-device edit (`source_client_id !== thisTab`) syncs in real time!
    expect(
      reconcileRemoteDraft({
        sessionChanged: false,
        localText: '',
        localDirty: false,
        lastAppliedRev: 5,
        incomingText: 'typed from phone',
        incomingRev: 6,
        localClientId: thisTab,
        incomingSourceClientId: otherDevice,
        draftKey: key,
        justSent: { key, normalizedText: 'A+B', recentSyncedTexts: ['A'], at: t0 },
        nowMs: t0 + 600,
      }),
    ).toEqual({
      applyText: true,
      nextText: 'typed from phone',
      nextDirty: false,
      nextRev: 6,
    });
  });

  test('shouldRestoreFailedSendDraft restores losslessly only when user has not typed new text or switched sessions', () => {
    expect(
      shouldRestoreFailedSendDraft({
        sameSession: true,
        userTypedDuringSend: false,
        currentText: '',
      }),
    ).toBe(true);

    expect(
      shouldRestoreFailedSendDraft({
        sameSession: true,
        userTypedDuringSend: true,
        currentText: 'next question',
      }),
    ).toBe(false);

    expect(
      shouldRestoreFailedSendDraft({
        sameSession: false,
        userTypedDuringSend: false,
        currentText: '',
      }),
    ).toBe(false);

    expect(
      shouldRestoreFailedSendDraft({
        sameSession: true,
        userTypedDuringSend: false,
        currentText: 'already there',
      }),
    ).toBe(false);
  });
});
