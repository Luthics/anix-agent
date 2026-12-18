import { describe, expect, test } from 'bun:test';
import {
  clearLegacyDraftsForTest,
  formatDraftPreview,
  makeDraftKey,
  normalizeDraftText,
  readLegacyDraft,
  reconcileRemoteDraft,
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
});
