import { describe, expect, test } from 'bun:test';
import {
  ACP_PROFILE_ARGS_HINT,
  BACKEND_DISPLAY_LABELS,
  KNOWN_ACP_PROFILE_IDS,
  formatAcpSessionTitle,
  getAcpModelOptions,
  isKnownAcpProfile,
} from '../src/lib/acpProfiles';
import {
  cleanPreviewText,
  cleanSessionTitle,
  fmtBytes,
  fmtCost,
  fmtDuration,
  fmtDurationCompact,
  fmtLatency,
  fmtRelativeTime,
  fmtRssKb,
  fmtTokens,
  fmtUptime,
  folderBaseName,
  getErrorMessage,
  shortModelLabel,
  shortPath,
  splitDelimitedList,
} from '../src/lib/format';

describe('format.ts pure formatters', () => {
  test('fmtTokens, fmtCost, and fmtBytes handle boundaries and non-finite inputs', () => {
    expect(fmtTokens(0)).toBe('0');
    expect(fmtTokens(-5)).toBe('0');
    expect(fmtTokens(999)).toBe('999');
    expect(fmtTokens(1_500)).toBe('1.5k');
    expect(fmtTokens(2_500_000)).toBe('2.50M');
    expect(fmtTokens(3_250_000_000)).toBe('3.25B');

    expect(fmtCost(0)).toBe('');
    expect(fmtCost(Number.NaN)).toBe('');
    expect(fmtCost(0.0002)).toBe('<$0.001');
    expect(fmtCost(0.0045)).toBe('$0.0045');
    expect(fmtCost(1.2346)).toBe('$1.235');

    expect(fmtBytes(512)).toBe('512 B');
    expect(fmtBytes(2048)).toBe('2.0 KB');
    expect(fmtBytes(1.5 * 1024 * 1024)).toBe('1.5 MB');
    expect(fmtBytes(1.5 * 1024 * 1024, 2)).toBe('1.50 MB');
    expect(fmtBytes(2.5 * 1024 * 1024 * 1024)).toBe('2.50 GB');
    expect(fmtBytes(Number.POSITIVE_INFINITY)).toBe('Infinity');

    expect(fmtRssKb(0)).toBe('0 B');
    expect(fmtRssKb(-10)).toBe('0 B');
    expect(fmtRssKb(null)).toBe('0 B');
    expect(fmtRssKb(Number.NaN)).toBe('0 B');
    expect(fmtRssKb(512)).toBe('512.0 KB');
    expect(fmtRssKb(2048)).toBe('2.0 MB');
  });

  test('fmtDuration, fmtLatency, fmtDurationCompact, and fmtUptime format accurately', () => {
    expect(fmtDuration(-1)).toBe('');
    expect(fmtDuration(420)).toBe('420ms');
    expect(fmtDuration(2_500)).toBe('2.5s');
    expect(fmtDuration(125_000)).toBe('2m5s');

    expect(fmtLatency(undefined)).toBe('');
    expect(fmtLatency(45.6)).toBe('46ms');
    expect(fmtLatency(1500)).toBe('1.50s');

    expect(fmtDurationCompact(800)).toBe('800ms');
    expect(fmtDurationCompact(5_200)).toBe('5.2s');
    expect(fmtDurationCompact(120_000)).toBe('2m');
    expect(fmtDurationCompact(125_000)).toBe('2m 5s');
    expect(fmtDurationCompact(3_660_000)).toBe('1h 1m');

    expect(fmtUptime(null)).toBe('-');
    expect(fmtUptime(42_000)).toBe('42s');
    expect(fmtUptime(125_000)).toBe('2m 5s');
    expect(fmtUptime(7_320_000)).toBe('2h 2m');
  });

  test('fmtRelativeTime handles invalid dates and deterministic relative intervals', () => {
    const origNow = Date.now;
    const base = Date.parse('2026-12-15T12:00:00Z');
    Date.now = () => base;
    try {
      expect(fmtRelativeTime(null)).toBe('');
      expect(fmtRelativeTime('not-a-date')).toBe('');
      expect(fmtRelativeTime('2026-12-15T11:59:30Z')).toBe('just now');
      expect(fmtRelativeTime('2026-12-15T11:45:00Z')).toBe('15m');
      expect(fmtRelativeTime('2026-12-15T09:00:00Z')).toBe('3h');
      expect(fmtRelativeTime('2026-12-10T12:00:00Z')).toBe('5d');
    } finally {
      Date.now = origNow;
    }
  });

  test('shortPath, shortModelLabel, and folderBaseName handle Unix and Windows paths', () => {
    expect(shortPath('/Users/alice/work/a/b/c')).toBe('~/…/b/c');
    expect(shortPath('/home/bob/proj')).toBe('~/proj');
    expect(shortPath('')).toBe('');

    expect(shortModelLabel('acp:agy', '')).toBe('agy');
    expect(shortModelLabel('openai', '')).toBe('default');
    expect(shortModelLabel('openai', 'openai/gpt-5.4')).toBe('gpt-5.4');

    expect(folderBaseName('/Users/alice/works/anix/')).toBe('anix');
    expect(folderBaseName('C:\\Users\\dev\\repo\\')).toBe('repo');
    expect(folderBaseName('', 'Workspace')).toBe('Workspace');
  });

  test('cleanSessionTitle strips all known ACP profiles including gemini and [sub]', () => {
    expect(cleanSessionTitle('[acp:agy] Fix auth bug')).toBe('Fix auth bug');
    expect(cleanSessionTitle('[gemini] Research prompt')).toBe('Research prompt');
    expect(cleanSessionTitle('[DSH] Bench run')).toBe('Bench run');
    expect(cleanSessionTitle('[sub] Child task')).toBe('Child task');
    expect(cleanSessionTitle('[acp:codex]   ')).toBe('New session');
    expect(cleanSessionTitle('[acp:codex]   ', 'Untitled')).toBe('Untitled');
  });

  test('cleanPreviewText strips Markdown links, images, emphasis, and noisy tables', () => {
    expect(cleanPreviewText(null)).toBeNull();
    expect(cleanPreviewText('   ')).toBeNull();
    expect(cleanPreviewText('See [docs](file:///tmp/a.md) and **bold** `code`')).toBe(
      'See docs and bold code',
    );
    expect(cleanPreviewText('![chart](img.png) summary')).toBe('chart summary');
    expect(
      cleanPreviewText('Completed audit successfully | Col A | Col B |\n| --- | --- |'),
    ).toBe('Completed audit successfully…');
    expect(cleanPreviewText('| A | B |\n| --- | --- |\n| 1 | 2 |')).toBe('A · B 1 · 2');
  });

  test('splitDelimitedList and getErrorMessage handle mixed input cleanly', () => {
    expect(splitDelimitedList(' a, b \n c , , d ')).toEqual(['a', 'b', 'c', 'd']);
    expect(getErrorMessage(new Error('boom'))).toBe('boom');
    expect(getErrorMessage('raw error')).toBe('raw error');
    expect(getErrorMessage(42, 'fallback')).toBe('fallback');
  });
});

describe('acpProfiles.ts helpers', () => {
  test('validates profiles, looks up host.acp_models case-insensitively, and formats titles', () => {
    for (const id of KNOWN_ACP_PROFILE_IDS) {
      expect(isKnownAcpProfile(id)).toBe(true);
      expect(isKnownAcpProfile(`  ${id.toUpperCase()}  `)).toBe(true);
      expect(BACKEND_DISPLAY_LABELS[id]).toBeTruthy();
    }
    expect(isKnownAcpProfile('unknown')).toBe(false);
    expect(isKnownAcpProfile('gemini')).toBe(false);
    expect(ACP_PROFILE_ARGS_HINT).not.toContain('gemini');
    expect(ACP_PROFILE_ARGS_HINT).toContain('dsh');

    const host = {
      acp_models: {
        AGY: [{ id: 'claude-opus', label: 'Claude Opus' }],
      },
    };
    expect(getAcpModelOptions(host, 'agy')).toEqual([
      { id: 'claude-opus', label: 'Claude Opus' },
    ]);
    expect(getAcpModelOptions(host, 'codex')).toEqual([]);

    expect(formatAcpSessionTitle('Fix bug', 'agy')).toBe('[acp:agy] Fix bug');
    expect(formatAcpSessionTitle('Fix bug', null)).toBe('Fix bug');
  });
});
