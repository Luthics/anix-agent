import { describe, expect, test } from 'bun:test';
import {
  buildIframeAllowAttr,
  collectComposerActions,
  collectComposerSlashCommands,
  collectStatusBarPlugins,
  computeComposerAcceptAttr,
  evaluateSlotWhen,
  matchFileIngestPlugin,
  partitionComposerActionsForMobile,
  resolvePluginAssetUrl,
  resolvePluginServiceUrl,
  validateInternalNavigatePath,
  type SlotWhenContext,
} from '../src/lib/uiSlots';
import type { InstalledPluginDto } from '../src/types';

function makePlugin(overrides: Partial<InstalledPluginDto>): InstalledPluginDto {
  return {
    id: 'demo',
    name: 'Demo Plugin',
    version: '1.0.0',
    description: '',
    namespaces: [],
    has_ui: false,
    ...overrides,
  };
}

describe('evaluateSlotWhen', () => {
  const botsDesktop: SlotWhenContext = { view: 'bots', isMobile: false, hasSession: true, hasBot: true };
  const chatMobile: SlotWhenContext = { view: 'chat', isMobile: true, hasSession: true, hasBot: false };
  const hiveDesktop: SlotWhenContext = { view: 'hive', isMobile: false, hasSession: false, hasBot: false };

  test('evaluates empty, all, view tokens, negation, &&, ||, and parentheses', () => {
    expect(evaluateSlotWhen(undefined, botsDesktop)).toBe(true);
    expect(evaluateSlotWhen('', hiveDesktop)).toBe(true);
    expect(evaluateSlotWhen('all', hiveDesktop)).toBe(true);
    expect(evaluateSlotWhen('bots', botsDesktop)).toBe(true);
    expect(evaluateSlotWhen('bots', chatMobile)).toBe(false);
    expect(evaluateSlotWhen('chat', chatMobile)).toBe(true);
    expect(evaluateSlotWhen('conversations', botsDesktop)).toBe(true);
    expect(evaluateSlotWhen('conversations', chatMobile)).toBe(true);
    expect(evaluateSlotWhen('conversations', hiveDesktop)).toBe(false);
    expect(evaluateSlotWhen('!bots', chatMobile)).toBe(true);
    expect(evaluateSlotWhen('!bots', botsDesktop)).toBe(false);
    expect(evaluateSlotWhen('bots || chat', chatMobile)).toBe(true);
    expect(evaluateSlotWhen('bots || chat', hiveDesktop)).toBe(false);
    expect(evaluateSlotWhen('conversations && desktop', botsDesktop)).toBe(true);
    expect(evaluateSlotWhen('conversations && desktop', chatMobile)).toBe(false);
    expect(evaluateSlotWhen('(bots || chat) && !mobile', botsDesktop)).toBe(true);
    expect(evaluateSlotWhen('(bots || chat) && !mobile', chatMobile)).toBe(false);
  });

  test('fails closed on unknown tokens or malformed expressions', () => {
    expect(evaluateSlotWhen('unknown_scope', botsDesktop)).toBe(false);
    expect(evaluateSlotWhen('bots && (chat', botsDesktop)).toBe(false);
    expect(evaluateSlotWhen('bots; alert(1)', botsDesktop)).toBe(false);
  });
});

describe('strict plugin URL containment', () => {
  test('resolvePluginServiceUrl scopes strictly to /api/plugins/<id>/service/...', () => {
    expect(resolvePluginServiceUrl('voice-kit', '/status')).toBe(
      '/api/plugins/voice-kit/service/status',
    );
    expect(resolvePluginServiceUrl('voice-kit', 'actions/run?mode=fast')).toBe(
      '/api/plugins/voice-kit/service/actions/run?mode=fast',
    );
    expect(resolvePluginServiceUrl('voice-kit', '/status', 'debian-dev')).toBe(
      '/api/nodes/debian-dev/api/plugins/voice-kit/service/status',
    );

    for (const bad of [
      '',
      'http://evil.example/x',
      'https://evil.example/x',
      '//evil.example/x',
      'javascript:alert(1)',
      '../other/service/x',
      '/a/../b',
      '/%2e%2e/secret',
      '/api/sessions/s-1/send',
      '/api/plugins/other/service/x',
      '/plugins/other/ui/index.html',
      '/auth/callback',
      '/ws/events',
      '/eidren-api/channels',
    ]) {
      expect(resolvePluginServiceUrl('voice-kit', bad)).toBeNull();
    }
    expect(resolvePluginServiceUrl('../evil', '/status')).toBeNull();
  });

  test('resolvePluginAssetUrl scopes strictly to /plugins/<id>/...', () => {
    expect(resolvePluginAssetUrl('voice-kit', 'ui/mic.html')).toBe(
      '/plugins/voice-kit/ui/mic.html',
    );
    expect(
      resolvePluginAssetUrl('voice-kit', 'ui/mic.html', 'debian-dev', { theme: 'dark', v: '1.0' }),
    ).toBe('/api/nodes/debian-dev/plugins/voice-kit/ui/mic.html?theme=dark&v=1.0');

    for (const bad of [
      '',
      '/ui/mic.html',
      '//evil.example/mic.html',
      'https://evil.example/mic.html',
      '../manifest.json',
      'ui/../../secret.html',
      'ui/%2e%2e/secret.html',
      'ui/mic.html?x=1',
    ]) {
      expect(resolvePluginAssetUrl('voice-kit', bad)).toBeNull();
    }
  });

  test('validateInternalNavigatePath accepts only safe relative app routes', () => {
    expect(validateInternalNavigatePath('/bots/main')).toBe('/bots/main');
    expect(validateInternalNavigatePath('/p/voice-kit/history')).toBe('/p/voice-kit/history');
    expect(validateInternalNavigatePath('https://evil.com')).toBeNull();
    expect(validateInternalNavigatePath('//evil.com/bots')).toBeNull();
    expect(validateInternalNavigatePath('/api/sessions/s-1')).toBeNull();
    expect(validateInternalNavigatePath('/bots/../api/host')).toBeNull();
    expect(validateInternalNavigatePath('bots/main')).toBeNull();
  });
});

describe('mobile action partitioning, iframe allowlist, and file ingest matching', () => {
  test('partitionComposerActionsForMobile separates pinned vs overflow', () => {
    const items = [
      { id: 'a', action: { mobile_pinned: true } },
      { id: 'b', action: { mobile_pinned: false } },
      { id: 'c', action: {} },
      { id: 'd', action: { mobile_pinned: true } },
    ];
    const { pinned, overflow } = partitionComposerActionsForMobile(items);
    expect(pinned.map((x) => x.id)).toEqual(['a', 'd']);
    expect(overflow.map((x) => x.id)).toEqual(['b', 'c']);
  });

  test('buildIframeAllowAttr enforces strict microphone & clipboard-write allowlist', () => {
    expect(buildIframeAllowAttr([])).toBe('');
    expect(buildIframeAllowAttr(['microphone', 'composer:send', 'camera', 'geolocation'])).toBe(
      'microphone',
    );
    expect(buildIframeAllowAttr(['clipboard-write', 'microphone', 'MICROPHONE'])).toBe(
      'clipboard-write; microphone',
    );
  });

  test('matchFileIngestPlugin supports *, image/*, .ext, intercept vs mirror, and when scope', () => {
    const ctx: SlotWhenContext = { view: 'bots', isMobile: false, hasSession: true, hasBot: true };
    const pPdf = makePlugin({
      id: 'doc-ingest',
      ui_slots: {
        composer_file_ingest: {
          endpoint: '/ingest/pdf',
          accept: ['.pdf', 'application/pdf'],
          mode: 'intercept',
          when: 'conversations',
        },
      },
    });
    const pAll = makePlugin({
      id: 'all-ingest',
      ui_slots: {
        composer_file_ingest: {
          endpoint: '/ingest/any',
          accept: ['*'],
          mode: 'mirror',
          when: 'bots',
        },
      },
    });

    const mPdf = matchFileIngestPlugin([pPdf, pAll], { name: 'spec.pdf', type: 'application/pdf' }, ctx);
    expect(mPdf?.plugin.id).toBe('doc-ingest');
    expect(mPdf?.mode).toBe('intercept');

    const mPng = matchFileIngestPlugin([pPdf, pAll], { name: 'shot.png', type: 'image/png' }, ctx);
    expect(mPng?.plugin.id).toBe('all-ingest');
    expect(mPng?.mode).toBe('mirror');

    // In `chat` view, `all-ingest` (`when: bots`) does not match.
    const mPngChat = matchFileIngestPlugin(
      [pPdf, pAll],
      { name: 'shot.png', type: 'image/png' },
      { view: 'chat' },
    );
    expect(mPngChat).toBeNull();

    // `computeComposerAcceptAttr` preserves `image/*` with no plugins, widens to undefined with `*`.
    expect(computeComposerAcceptAttr([], ctx)).toBe('image/*');
    expect(computeComposerAcceptAttr([pPdf], ctx)).toBe('image/*,.pdf,application/pdf');
    expect(computeComposerAcceptAttr([pPdf, pAll], ctx)).toBeUndefined();
  });

  test('collectors filter out unsafe paths and respect when clauses', () => {
    const ctx: SlotWhenContext = { view: 'bots' };
    const plug = makePlugin({
      id: 'kit',
      ui_slots: {
        composer_actions: [
          { id: 'ok', label: 'OK', kind: 'post', endpoint: '/ok', when: 'bots' },
          { id: 'bad', label: 'Bad', kind: 'post', endpoint: '/api/sessions/x', when: 'bots' },
          { id: 'wrong-view', label: 'ChatOnly', kind: 'post', endpoint: '/c', when: 'chat' },
        ],
        composer_slash: [
          { command: '/note', description: 'Note', endpoint: '/slash/note', when: 'conversations' },
          { command: '/evil', description: 'Evil', endpoint: 'https://evil.com/s' },
        ],
        status_bar: { path: '/status', interval_secs: 15, when: 'all' },
      },
    });
    expect(collectComposerActions([plug], ctx).map((a) => a.action.id)).toEqual(['ok']);
    expect(collectComposerSlashCommands([plug], ctx).map((s) => s.slash.command)).toEqual(['/note']);
    expect(collectStatusBarPlugins([plug], ctx).map((s) => s.plugin.id)).toEqual(['kit']);
    expect(collectStatusBarPlugins([makePlugin({ id: 'plain' })], ctx)).toEqual([]);
  });
});
