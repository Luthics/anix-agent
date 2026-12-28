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

  test('excludes activeOverflowNavId and same-root/subpath plugin duplicates from Recent Dock', () => {
    let items = pushRecentDockItem([], { kind: 'plugin', pluginId: 'tech-tree', label: 'Tech Tree' }, 100);
    items = pushRecentDockItem(
      items,
      { kind: 'plugin', pluginId: 'tech-tree', subpath: '/graph/anix', label: 'Tech Tree' },
      200,
    );
    items = pushRecentDockItem(
      items,
      { kind: 'plugin', pluginId: 'eidren', menuId: 'im', subpath: '/c/general', label: '#general' },
      300,
    );
    items = pushRecentDockItem(
      items,
      { kind: 'plugin', pluginId: 'eidren', menuId: 'materials', label: 'Materials' },
      350,
    );
    items = pushRecentDockItem(items, { kind: 'core', view: 'usage', label: 'Usage' }, 400);

    // Unpinned `tech-tree` currently active under `More` (`activeOverflowNavId = 'plugin:tech-tree'`):
    // BOTH `plugin:tech-tree` and `plugin:tech-tree:/graph/anix` must be excluded!
    const whileTechTreeActive = selectVisibleRecentDockItems(
      items,
      new Set(['core:schedules', 'plugin:eidren:im']),
      5,
      'plugin:tech-tree',
    );
    expect(whileTechTreeActive.map((i) => i.id)).toEqual([
      'core:usage',
      'plugin:eidren:materials',
    ]);

    // When `plugin:tech-tree` is pinned, subpath entries must also stay excluded.
    const whileTechTreePinned = selectVisibleRecentDockItems(
      items,
      new Set(['plugin:tech-tree']),
      5,
      'core:usage',
    );
    expect(whileTechTreePinned.map((i) => i.id)).toEqual([
      'plugin:eidren:materials',
      'plugin:eidren:im:/c/general',
    ]);

    // When `tech-tree` is neither pinned nor active, legacy subpath duplicates with the same
    // plugin root & label collapse to a single most-recent entry.
    const whileInactive = selectVisibleRecentDockItems(items, new Set(), 5, null);
    const techTreeRows = whileInactive.filter(
      (i) => i.kind === 'plugin' && i.pluginId === 'tech-tree',
    );
    expect(techTreeRows).toHaveLength(1);
    expect(techTreeRows[0]!.id).toBe('plugin:tech-tree:/graph/anix');
  });
});
