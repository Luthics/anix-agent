import { describe, expect, test } from 'bun:test';
import { resolveComposerDelivery } from '../src/lib/composerDelivery';
import { DEFAULT_DISPLAY_PREFS, parseDisplayPrefs } from '../src/hooks/useDisplayPrefs';

describe('Bot chat default steer delivery', () => {
  test('Bot chats default to steer when busy and native steer is supported', () => {
    expect(
      resolveComposerDelivery(undefined, 'steer', {
        isBusy: true,
        isBootingAcp: false,
        supportsNativeSteer: true,
      }),
    ).toBe('steer');

    // Regular chats default to queue unless explicitly steered via shortcut.
    expect(
      resolveComposerDelivery(undefined, 'queue', {
        isBusy: true,
        isBootingAcp: false,
        supportsNativeSteer: true,
      }),
    ).toBe('queue');
    expect(
      resolveComposerDelivery('steer', 'queue', {
        isBusy: true,
        isBootingAcp: false,
        supportsNativeSteer: true,
      }),
    ).toBe('steer');
  });

  test('falls back safely to queue when idle, booting ACP, or backend lacks native steer', () => {
    expect(
      resolveComposerDelivery(undefined, 'steer', {
        isBusy: false,
        isBootingAcp: false,
        supportsNativeSteer: true,
      }),
    ).toBe('queue');

    expect(
      resolveComposerDelivery(undefined, 'steer', {
        isBusy: true,
        isBootingAcp: true,
        supportsNativeSteer: true,
      }),
    ).toBe('queue');

    expect(
      resolveComposerDelivery(undefined, 'steer', {
        isBusy: true,
        isBootingAcp: false,
        supportsNativeSteer: false,
      }),
    ).toBe('queue');
  });

  test('DisplayPrefs defaults botBusyDelivery to steer and preserves explicit queue override', () => {
    expect(DEFAULT_DISPLAY_PREFS.botBusyDelivery).toBe('steer');
    expect(parseDisplayPrefs(null).botBusyDelivery).toBe('steer');
    expect(parseDisplayPrefs(JSON.stringify({ botBusyDelivery: 'invalid' })).botBusyDelivery).toBe(
      'steer',
    );
    expect(parseDisplayPrefs(JSON.stringify({ botBusyDelivery: 'queue' })).botBusyDelivery).toBe(
      'queue',
    );
  });
});
