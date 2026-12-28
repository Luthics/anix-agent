import { beforeEach, describe, expect, test } from 'bun:test';
import {
  authorizeComposeMode,
  broadcastPluginEvent,
  buildPopoverContextMessage,
  clearPluginFrameRegistry,
  findRegisteredFrameByWindow,
  getRegisteredPluginFrames,
  parsePluginBridgeMessage,
  registerPluginFrame,
} from '../src/lib/pluginBridge';

function makeMockIframe() {
  const received: Array<{ data: unknown; origin: string }> = [];
  const win = {
    postMessage(data: unknown, origin: string) {
      received.push({ data, origin });
    },
  };
  const iframe = { contentWindow: win } as unknown as HTMLIFrameElement;
  return { iframe, win, received };
}

describe('pluginBridge registry & event broadcast', () => {
  beforeEach(() => {
    clearPluginFrameRegistry();
  });

  test('registers, resolves by source window, broadcasts excluding sender, and unregisters cleanly', () => {
    const f1 = makeMockIframe();
    const f2 = makeMockIframe();

    const unreg1 = registerPluginFrame({
      frameId: 'host_view:board',
      pluginId: 'board',
      kind: 'host_view',
      iframe: f1.iframe,
    });
    const unreg2 = registerPluginFrame({
      frameId: 'popover_iframe:voice:mic',
      pluginId: 'voice',
      kind: 'popover_iframe',
      iframe: f2.iframe,
      permissions: new Set(['microphone', 'composer:send']),
    });

    expect(getRegisteredPluginFrames().length).toBe(2);
    expect(findRegisteredFrameByWindow(f2.win as unknown as MessageEventSource)?.pluginId).toBe(
      'voice',
    );

    const count = broadcastPluginEvent(
      'voice.transcribed',
      { chars: 42 },
      { excludeFrameId: 'popover_iframe:voice:mic', targetOrigin: 'http://localhost:3777' },
    );
    expect(count).toBe(1);
    expect(f1.received).toEqual([
      {
        data: { type: 'anix:event', name: 'voice.transcribed', payload: { chars: 42 } },
        origin: 'http://localhost:3777',
      },
    ]);
    expect(f2.received).toEqual([]);

    unreg2();
    expect(getRegisteredPluginFrames().map((f) => f.frameId)).toEqual(['host_view:board']);
    unreg1();
    expect(getRegisteredPluginFrames().length).toBe(0);
  });
});

describe('parsePluginBridgeMessage & authorization', () => {
  test('gates compose send/steer strictly behind composer:send permission', () => {
    expect(authorizeComposeMode('insert', false)).toBe('insert');
    expect(authorizeComposeMode('replace', false)).toBe('replace');
    expect(authorizeComposeMode('send', false)).toBe('insert');
    expect(authorizeComposeMode('steer', false)).toBe('insert');
    expect(authorizeComposeMode('send', true)).toBe('send');
    expect(authorizeComposeMode('steer', true)).toBe('steer');

    const downgraded = parsePluginBridgeMessage(
      { type: 'anix:compose', text: 'hello', mode: 'steer', closePopover: true },
      { pluginId: 'voice', allowAutoSend: false },
    );
    expect(downgraded).toEqual({
      type: 'anix:compose',
      text: 'hello',
      mode: 'insert',
      mediaIds: [],
      closePopover: true,
    });

    const permitted = parsePluginBridgeMessage(
      { type: 'anix:compose', text: 'ship it', mode: 'steer', mediaIds: ['m1'], closePopover: true },
      { pluginId: 'voice', allowAutoSend: true },
    );
    expect(permitted).toEqual({
      type: 'anix:compose',
      text: 'ship it',
      mode: 'steer',
      mediaIds: ['m1'],
      closePopover: true,
    });
  });

  test('validates anix:navigate path and rejects external or API URLs', () => {
    expect(
      parsePluginBridgeMessage(
        { type: 'anix:navigate', path: '/bots/main' },
        { pluginId: 'voice', allowAutoSend: false },
      ),
    ).toEqual({ type: 'anix:navigate', path: '/bots/main' });

    expect(
      parsePluginBridgeMessage(
        { type: 'anix:navigate', path: 'https://evil.example' },
        { pluginId: 'voice', allowAutoSend: false },
      ),
    ).toBeNull();

    expect(
      parsePluginBridgeMessage(
        { type: 'anix:navigate', path: '/api/sessions/s-1' },
        { pluginId: 'voice', allowAutoSend: false },
      ),
    ).toBeNull();

    // Legacy `{ view }` navigation remains 100% compatible.
    expect(
      parsePluginBridgeMessage(
        { type: 'anix:navigate', view: 'bots', botId: 'anix-agent' },
        { pluginId: 'eidren', allowAutoSend: false },
      ),
    ).toEqual({
      type: 'anix:navigate',
      view: 'bots',
      botId: 'anix-agent',
      pluginId: null,
      menuId: null,
      subpath: null,
    });
  });

  test('parses anix:toast (new & legacy), anix:refresh-status, anix:event, anix:close, and builds anix:context', () => {
    expect(
      parsePluginBridgeMessage(
        { type: 'anix:toast', message: 'Saved', tone: 'success' },
        { pluginId: 'p', allowAutoSend: false },
      ),
    ).toEqual({ type: 'anix:toast', message: 'Saved', tone: 'success' });

    expect(
      parsePluginBridgeMessage(
        { type: 'anix:toast', text: 'Legacy', kind: 'error' },
        { pluginId: 'p', allowAutoSend: false },
      ),
    ).toEqual({ type: 'anix:toast', message: 'Legacy', tone: 'error' });

    expect(
      parsePluginBridgeMessage(
        { type: 'anix:refresh-status', pluginId: 'voice' },
        { pluginId: 'voice', allowAutoSend: false },
      ),
    ).toEqual({ type: 'anix:refresh-status', pluginId: 'voice' });

    expect(
      parsePluginBridgeMessage(
        { type: 'anix:event', name: 'sync', payload: { ok: true } },
        { pluginId: 'voice', allowAutoSend: false },
      ),
    ).toEqual({ type: 'anix:event', name: 'sync', payload: { ok: true } });

    expect(
      parsePluginBridgeMessage({ type: 'anix:close' }, { pluginId: 'voice', allowAutoSend: false }),
    ).toEqual({ type: 'anix:close' });

    expect(
      buildPopoverContextMessage({
        view: 'bots',
        nodeId: 'debian-dev',
        sessionId: 's-123',
        botId: 'anix-agent',
        theme: 'dark',
      }),
    ).toEqual({
      type: 'anix:context',
      view: 'bots',
      nodeId: 'debian-dev',
      sessionId: 's-123',
      botId: 'anix-agent',
      theme: 'dark',
    });
  });
});
