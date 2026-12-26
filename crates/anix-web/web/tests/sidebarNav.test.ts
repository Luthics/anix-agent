import { describe, expect, test } from 'bun:test';
import {
  buildSidebarNavRegistry,
  reorderPinnedSidebarNav,
  resolveSidebarNav,
  sanitizeSidebarPinnedNavIds,
  togglePinSidebarNav,
} from '../src/lib/sidebarNav';
import { parseDisplayPrefs } from '../src/hooks/useDisplayPrefs';
import type { InstalledPluginDto } from '../src/types';

function mkPlugin(id: string, hasUi = true): InstalledPluginDto {
  return {
    id,
    name: id,
    version: '0.1.0',
    description: `${id} plugin`,
    icon: null,
    entry: hasUi ? 'ui/index.html' : null,
    has_ui: hasUi,
    has_cli: false,
    has_service: false,
    namespaces: [],
    permissions: [],
    granted_scopes: [],
  };
}

describe('sidebarNav unified registry & customization', () => {
  const plugins = [mkPlugin('board'), mkPlugin('desktop-view'), mkPlugin('cli-only', false)];

  test('registry includes all core views and only has_ui plugins', () => {
    const reg = buildSidebarNavRegistry(plugins);
    expect(reg.map((i) => i.id)).toEqual([
      'core:hive',
      'core:tasks',
      'core:workflows',
      'core:usage',
      'plugin:board',
      'plugin:desktop-view',
    ]);
  });

  test('smart default pins hive, tasks, workflows, and first UI plugin; rest go to More', () => {
    const resolved = resolveSidebarNav(plugins, null);
    expect(resolved.isCustomized).toBe(false);
    expect(resolved.pinned.map((i) => i.id)).toEqual([
      'core:hive',
      'core:tasks',
      'core:workflows',
      'plugin:board',
    ]);
    expect(resolved.overflow.map((i) => i.id)).toEqual(['core:usage', 'plugin:desktop-view']);
  });

  test('pinning and unpinning materialize user config and support empty pinned list', () => {
    const afterPin = togglePinSidebarNav(plugins, null, 'plugin:desktop-view');
    expect(afterPin).toEqual([
      'core:hive',
      'core:tasks',
      'core:workflows',
      'plugin:board',
      'plugin:desktop-view',
    ]);

    const afterUnpin = togglePinSidebarNav(plugins, afterPin, 'core:workflows');
    expect(afterUnpin).toEqual([
      'core:hive',
      'core:tasks',
      'plugin:board',
      'plugin:desktop-view',
    ]);

    const emptyResolved = resolveSidebarNav(plugins, []);
    expect(emptyResolved.isCustomized).toBe(true);
    expect(emptyResolved.pinned).toEqual([]);
    expect(emptyResolved.overflow.map((i) => i.id)).toEqual([
      'core:hive',
      'core:tasks',
      'core:workflows',
      'core:usage',
      'plugin:board',
      'plugin:desktop-view',
    ]);
  });

  test('drag-reordering moves pinned items cleanly before or after targets', () => {
    const base = ['core:hive', 'core:tasks', 'core:workflows', 'plugin:board'];
    expect(reorderPinnedSidebarNav(plugins, base, 'plugin:board', 'core:hive', 'before')).toEqual([
      'plugin:board',
      'core:hive',
      'core:tasks',
      'core:workflows',
    ]);
    expect(reorderPinnedSidebarNav(plugins, base, 'core:hive', 'core:workflows', 'after')).toEqual([
      'core:tasks',
      'core:workflows',
      'core:hive',
      'plugin:board',
    ]);
  });

  test('unavailable plugins are skipped in render but preserved across pin/unpin', () => {
    const saved = ['plugin:desktop-view', 'plugin:remote-only', 'core:hive'];
    const resolved = resolveSidebarNav(plugins, saved);
    expect(resolved.pinned.map((i) => i.id)).toEqual(['plugin:desktop-view', 'core:hive']);

    const toggled = togglePinSidebarNav(plugins, saved, 'core:usage');
    expect(toggled).toEqual(['plugin:desktop-view', 'plugin:remote-only', 'core:hive', 'core:usage']);
  });

  test('sanitizeSidebarPinnedNavIds & parseDisplayPrefs filter invalid IDs and deduplicate', () => {
    expect(sanitizeSidebarPinnedNavIds(undefined)).toBeNull();
    expect(
      sanitizeSidebarPinnedNavIds([
        'core:hive',
        'plugin:desktop-view',
        'core:hive',
        'bad:id',
        'plugin:../escape',
        123,
      ]),
    ).toEqual(['core:hive', 'plugin:desktop-view']);

    const prefs = parseDisplayPrefs(
      JSON.stringify({ sidebarPinnedNavIds: ['plugin:board', 'core:usage', 'invalid'] }),
    );
    expect(prefs.sidebarPinnedNavIds).toEqual(['plugin:board', 'core:usage']);
  });
});
