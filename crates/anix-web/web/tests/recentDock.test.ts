import { describe, expect, test } from 'bun:test';
import {
  pinnableNavIdForRecent,
  pushRecentDockItem,
  removeRecentDockItem,
  selectVisibleRecentDockItems,
} from '../src/lib/recentDock';

describe('Lark rail Recent Dock', () => {
  test('deduplicates, preserves LRU order, and filters out already-pinned items', () => {
    let items = pushRecentDockItem([], { kind: 'bot', botId: 'materials-curator', label: 'Materials' }, 100);
    items = pushRecentDockItem(items, { kind: 'plugin', pluginId: 'eidren', menuId: 'im', subpath: '/c/general', label: '#general' }, 200);
    items = pushRecentDockItem(items, { kind: 'session', hostNodeId: null, sessionId: 's-1234', label: 'Refactor' }, 300);
    // Re-visiting bot floats it to top
    items = pushRecentDockItem(items, { kind: 'bot', botId: 'materials-curator', label: 'Materials Curator' }, 400);

    expect(items.map((i) => i.id)).toEqual([
      'bot:materials-curator',
      'session:local:s-1234',
      'plugin:eidren:im:/c/general',
    ]);
    expect(items[0].label).toBe('Materials Curator');

    // Pinning bot:materials-curator hides it from the recent dock so it doesn't duplicate the top rail
    const visible = selectVisibleRecentDockItems(items, new Set(['bot:materials-curator']), 5);
    expect(visible.map((i) => i.id)).toEqual([
      'session:local:s-1234',
      'plugin:eidren:im:/c/general',
    ]);

    // Pinnable nav ID mapping
    expect(pinnableNavIdForRecent(items[0])).toBe('bot:materials-curator');
    expect(pinnableNavIdForRecent(items[1])).toBeNull();
    expect(pinnableNavIdForRecent(items[2])).toBe('plugin:eidren:im');

    // Dismissing an item removes it cleanly
    const afterRemove = removeRecentDockItem(items, 'session:local:s-1234');
    expect(afterRemove.map((i) => i.id)).toEqual([
      'bot:materials-curator',
      'plugin:eidren:im:/c/general',
    ]);
  });
});
