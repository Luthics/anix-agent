import { describe, expect, test } from 'bun:test';
import { summarizeAttentionSpans } from '../src/lib/attentionMath';
import {
  computeAttentionKind,
  formatBotAttentionId,
  formatBotAttentionTitle,
  formatPluginAttentionId,
  parseAttentionLogicalId,
  resolvePluginAttentionNavigation,
  sanitizePluginAttentionMessage,
} from '../src/lib/attentionTargets';
import type { AttentionSpanDto, InstalledPluginDto } from '../src/types';

describe('Attention logical IDs, Bot/Plugin classification & navigation', () => {
  test('parseAttentionLogicalId classifies bot, plugin (with/without itemId), and regular sessions', () => {
    expect(parseAttentionLogicalId('bot:anix-agent')).toEqual({
      kind: 'bot',
      botId: 'anix-agent',
    });
    expect(parseAttentionLogicalId('plugin:tech-tree')).toEqual({
      kind: 'plugin',
      pluginId: 'tech-tree',
      itemId: null,
    });
    expect(parseAttentionLogicalId('plugin:board:eidren')).toEqual({
      kind: 'plugin',
      pluginId: 'board',
      itemId: 'eidren',
    });
    expect(parseAttentionLogicalId('plugin:eidren:im/c/general')).toEqual({
      kind: 'plugin',
      pluginId: 'eidren',
      itemId: 'im/c/general',
    });
    expect(parseAttentionLogicalId('s-0c097a4c52')).toEqual({
      kind: 'session',
      sessionId: 's-0c097a4c52',
    });

    expect(formatBotAttentionId('ops')).toBe('bot:ops');
    expect(formatBotAttentionTitle('Anix Agent', 'anix-agent')).toBe('Bot · Anix Agent');
    expect(formatBotAttentionTitle('Bot · Anix Agent', 'anix-agent')).toBe('Bot · Anix Agent');
    expect(formatPluginAttentionId('board', 'eidren')).toBe('plugin:board:eidren');
    expect(formatPluginAttentionId('board', null)).toBe('plugin:board');
  });

  test('computeAttentionKind enforces priority for chat/bots and declarative/dynamic plugins', () => {
    // Bots & Chats share identical reviewing > composing > reading priority.
    expect(
      computeAttentionKind({ view: 'bots', hasPendingAction: true, isTyping: true }),
    ).toBe('reviewing');
    expect(
      computeAttentionKind({ view: 'bots', hasPendingAction: false, isTyping: true }),
    ).toBe('composing');
    expect(
      computeAttentionKind({ view: 'bots', hasPendingAction: false, isTyping: false }),
    ).toBe('reading');
    expect(
      computeAttentionKind({ view: 'chat', hasPendingAction: false, isTyping: false }),
    ).toBe('reading');

    // Plugins honor iframe typing / composing > dynamic or static kindOverride > browsing fallback.
    expect(
      computeAttentionKind({
        view: 'plugin',
        hasPendingAction: false,
        isTyping: false,
        kindOverride: 'reading',
      }),
    ).toBe('reading');
    expect(
      computeAttentionKind({
        view: 'plugin',
        hasPendingAction: false,
        isTyping: true,
        kindOverride: 'reading',
      }),
    ).toBe('composing');
    expect(
      computeAttentionKind({
        view: 'plugin',
        hasPendingAction: false,
        isTyping: false,
        kindOverride: null,
      }),
    ).toBe('browsing');

    // Non-indexed built-in views remain browsing.
    expect(
      computeAttentionKind({ view: 'schedules', hasPendingAction: false, isTyping: false }),
    ).toBe('browsing');
  });

  test('sanitizePluginAttentionMessage enforces strict whitelist, length bounds, and traversal safety', () => {
    expect(
      sanitizePluginAttentionMessage({
        itemId: '  /eidren/  ',
        title: 'Board · #eidren\n\tnotes',
        kind: 'Reading',
        active: true,
      }),
    ).toEqual({
      itemId: 'eidren',
      title: 'Board · #eidren notes',
      kind: 'reading',
      active: true,
    });

    // Rejects path traversal and unknown kind values cleanly.
    expect(
      sanitizePluginAttentionMessage({
        itemId: '../escape',
        title: 'A'.repeat(150),
        kind: 'gaming',
        active: 'yes',
      }),
    ).toEqual({
      itemId: null,
      title: 'A'.repeat(96),
      kind: null,
      active: null,
    });
  });

  test('resolvePluginAttentionNavigation routes single-entry subpaths and multi-menu plugins accurately', () => {
    const plugins: InstalledPluginDto[] = [
      {
        id: 'board',
        name: 'Agent Board',
        version: '0.0.1',
        description: '',
        entry: 'ui/index.html',
        namespaces: ['board'],
        has_ui: true,
      },
      {
        id: 'eidren',
        name: 'Eidren',
        version: '1.0.0',
        description: '',
        menus: [
          { id: 'im', label: 'Team IM', entry: 'ui/index.html' },
          { id: 'tickets', label: 'Tickets', entry: 'ui/index.html' },
        ],
        namespaces: [],
        has_ui: true,
      },
    ];

    expect(resolvePluginAttentionNavigation('board', 'eidren', plugins)).toEqual({
      pluginId: 'board',
      menuId: null,
      subpath: 'eidren',
    });
    expect(resolvePluginAttentionNavigation('eidren', 'tickets', plugins)).toEqual({
      pluginId: 'eidren',
      menuId: 'tickets',
      subpath: null,
    });
    expect(resolvePluginAttentionNavigation('eidren', 'im/c/general', plugins)).toEqual({
      pluginId: 'eidren',
      menuId: 'im',
      subpath: 'c/general',
    });
  });

  test('summarizeAttentionSpans aggregates Bot logical IDs across rollovers and Plugin items into topSessions', () => {
    const spans: AttentionSpanDto[] = [
      {
        start: 1_700_000_000,
        end: 1_700_000_180,
        source: 'webui',
        client_id: 'web-1',
        device: 'desktop',
        kind: 'reading',
        view: 'bots',
        node_id: 'debian-dev',
        session_id: 'bot:anix-agent',
        session_title: 'Bot · Anix Agent',
        backend: 'codex',
      },
      {
        start: 1_700_000_300,
        end: 1_700_000_420,
        source: 'webui',
        client_id: 'web-1',
        device: 'desktop',
        kind: 'composing',
        view: 'bots',
        node_id: 'debian-dev',
        session_id: 'bot:anix-agent',
        session_title: 'Bot · Anix Agent',
        backend: 'codex',
      },
      {
        start: 1_700_000_500,
        end: 1_700_000_740,
        source: 'webui',
        client_id: 'web-1',
        device: 'desktop',
        kind: 'reading',
        view: 'plugin',
        node_id: null,
        session_id: 'plugin:tech-tree:anix',
        session_title: 'Tech Tree · Anix',
        backend: 'plugin',
      },
    ];

    const summary = summarizeAttentionSpans(spans, 480);
    expect(summary.totalSecs).toBe(540);
    expect(summary.activeSessions).toBe(2);
    expect(summary.topSessions.map((s) => `${s.session_id}:${s.total_secs}`)).toEqual([
      'bot:anix-agent:300',
      'plugin:tech-tree:anix:240',
    ]);
    expect(summary.topSessions[0]!.visits).toBe(2);
    expect(summary.topSessions[0]!.reading_secs).toBe(180);
    expect(summary.topSessions[0]!.composing_secs).toBe(120);
    expect(summary.topSessions[1]!.title).toBe('Tech Tree · Anix');
  });
});
