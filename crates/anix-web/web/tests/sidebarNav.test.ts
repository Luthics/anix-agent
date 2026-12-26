import { describe, expect, test } from 'bun:test';
import {
  buildSidebarNavRegistry,
  formatCtrlDigitShortcut,
  getCtrlDigitForNavId,
  reorderPinnedSidebarNav,
  resolveCtrlDigitTarget,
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

  test('registry includes all core views, has_ui plugins, and isomorphic settings views', () => {
    const reg = buildSidebarNavRegistry(plugins);
    expect(reg.map((i) => i.id)).toEqual([
      'core:bots',
      'core:schedules',
      'core:hive',
      'core:tasks',
      'core:workflows',
      'core:usage',
      'plugin:board',
      'plugin:desktop-view',
      'settings:display',
      'settings:plugins',
      'settings:providers',
      'settings:anix',
      'settings:agent',
      'settings:cluster',
      'settings:security',
    ]);
  });

  test('smart default pins bots, schedules, hive, tasks, workflows, and first UI plugin; rest go to More', () => {
    const resolved = resolveSidebarNav(plugins, null);
    expect(resolved.isCustomized).toBe(false);
    expect(resolved.pinned.map((i) => i.id)).toEqual([
      'core:bots',
      'core:schedules',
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
      'core:bots',
      'core:schedules',
      'core:hive',
      'core:tasks',
      'core:workflows',
      'plugin:board',
      'plugin:desktop-view',
    ]);

    const afterUnpin = togglePinSidebarNav(plugins, afterPin, 'core:workflows');
    expect(afterUnpin).toEqual([
      'core:bots',
      'core:schedules',
      'core:hive',
      'core:tasks',
      'plugin:board',
      'plugin:desktop-view',
    ]);

    const emptyResolved = resolveSidebarNav(plugins, []);
    expect(emptyResolved.isCustomized).toBe(true);
    expect(emptyResolved.pinned).toEqual([]);
    expect(emptyResolved.overflow.map((i) => i.id)).toEqual([
      'core:bots',
      'core:schedules',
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

  test('Ctrl+1..9 dynamically follows pinned sidebar order including plugins', () => {
    expect(resolveCtrlDigitTarget(plugins, null, 1)).toEqual({ kind: 'chat' });
    expect(resolveCtrlDigitTarget(plugins, null, 2)).toMatchObject({ id: 'core:bots' });
    expect(resolveCtrlDigitTarget(plugins, null, 3)).toMatchObject({ id: 'core:schedules' });
    expect(resolveCtrlDigitTarget(plugins, null, 4)).toMatchObject({ id: 'core:hive' });
    expect(resolveCtrlDigitTarget(plugins, null, 5)).toMatchObject({ id: 'core:tasks' });
    expect(resolveCtrlDigitTarget(plugins, null, 6)).toMatchObject({ id: 'core:workflows' });
    expect(resolveCtrlDigitTarget(plugins, null, 7)).toMatchObject({ id: 'plugin:board' });
    expect(resolveCtrlDigitTarget(plugins, null, 8)).toBeNull();

    const custom = ['plugin:desktop-view', 'core:usage', 'core:hive'];
    expect(resolveCtrlDigitTarget(plugins, custom, 1)).toEqual({ kind: 'chat' });
    expect(resolveCtrlDigitTarget(plugins, custom, 2)).toMatchObject({ id: 'plugin:desktop-view' });
    expect(resolveCtrlDigitTarget(plugins, custom, 3)).toMatchObject({ id: 'core:usage' });
    expect(resolveCtrlDigitTarget(plugins, custom, 4)).toMatchObject({ id: 'core:hive' });
    expect(resolveCtrlDigitTarget(plugins, custom, 5)).toBeNull();

    expect(getCtrlDigitForNavId(plugins, custom, 'chat')).toBe(1);
    expect(getCtrlDigitForNavId(plugins, custom, 'plugin:desktop-view')).toBe(2);
    expect(getCtrlDigitForNavId(plugins, custom, 'core:usage')).toBe(3);
    expect(getCtrlDigitForNavId(plugins, custom, 'core:tasks')).toBeNull();
    expect(formatCtrlDigitShortcut(2)).toBe('Ctrl+2');
    expect(formatCtrlDigitShortcut(null)).toBeUndefined();
  });

  test('multi-menu plugins register independent sidebar entries, default_pinned, and shortcuts', () => {
    const eidren: InstalledPluginDto = {
      id: 'eidren',
      name: 'Eidren Suite',
      version: '2.0.0',
      description: 'Enterprise suite',
      icon: 'layers',
      entry: null,
      menus: [
        {
          id: 'im',
          label: 'Team IM',
          icon: 'message-square',
          entry: 'ui/index.html',
          route: 'im',
          default_pinned: true,
        },
        {
          id: 'tickets',
          label: 'Tickets',
          icon: 'kanban',
          entry: 'ui/index.html',
          route: 'tickets',
          default_pinned: true,
        },
        {
          id: 'materials',
          label: 'Materials',
          icon: 'folder',
          entry: 'ui/index.html',
          route: 'materials',
          default_pinned: false,
        },
      ],
      has_ui: true,
      has_bin: true,
      has_service: true,
      namespaces: [],
      permissions: [],
      granted_scopes: [],
    };

    const reg = buildSidebarNavRegistry([eidren, mkPlugin('board')]);
    expect(reg.map((i) => i.id)).toEqual([
      'core:bots',
      'core:schedules',
      'core:hive',
      'core:tasks',
      'core:workflows',
      'core:usage',
      'plugin:eidren:im',
      'plugin:eidren:tickets',
      'plugin:eidren:materials',
      'plugin:board',
      'settings:display',
      'settings:plugins',
      'settings:providers',
      'settings:anix',
      'settings:agent',
      'settings:cluster',
      'settings:security',
    ]);

    const resolved = resolveSidebarNav([eidren, mkPlugin('board')], null);
    expect(resolved.pinned.map((i) => i.id)).toEqual([
      'core:bots',
      'core:schedules',
      'core:hive',
      'core:tasks',
      'core:workflows',
      'plugin:eidren:im',
      'plugin:eidren:tickets',
    ]);
    expect(resolved.overflow.map((i) => i.id)).toEqual([
      'core:usage',
      'plugin:eidren:materials',
      'plugin:board',
    ]);
    expect(sanitizeSidebarPinnedNavIds(['plugin:eidren:im', 'plugin:bad/x:y'])).toEqual([
      'plugin:eidren:im',
    ]);
    expect(resolveCtrlDigitTarget([eidren], null, 7)).toMatchObject({
      id: 'plugin:eidren:im',
      pluginId: 'eidren',
      menuId: 'im',
    });

    // Host-level default_pinned_nav folds unlisted core views cleanly into More while keeping them openable.
    const hostOverride = ['plugin:eidren:im', 'plugin:eidren:tickets', 'plugin:eidren:materials'];
    const hostedResolved = resolveSidebarNav([eidren, mkPlugin('board')], null, hostOverride);
    expect(hostedResolved.isCustomized).toBe(false);
    expect(hostedResolved.pinned.map((i) => i.id)).toEqual(hostOverride);
    expect(hostedResolved.overflow.map((i) => i.id)).toEqual([
      'core:bots',
      'core:schedules',
      'core:hive',
      'core:tasks',
      'core:workflows',
      'core:usage',
      'plugin:board',
    ]);
    expect(resolveCtrlDigitTarget([eidren], null, 2, hostOverride)).toMatchObject({
      id: 'plugin:eidren:im',
    });

    // User toggling a pin materializes from hostOverride and keeps user's choice.
    const userPinned = togglePinSidebarNav([eidren], null, 'core:bots', hostOverride);
    expect(userPinned).toEqual([...hostOverride, 'core:bots']);

    // Empty host default folds everything into More by default.
    const emptyHost = resolveSidebarNav([eidren], null, []);
    expect(emptyHost.pinned).toEqual([]);
    expect(emptyHost.overflow.map((i) => i.id)).toContain('core:bots');
    expect(emptyHost.overflowSettings.map((i) => i.id)).toContain('settings:plugins');

    // Settings items are isomorphic: can be pinned to top-left sidebar and bound to Ctrl+2..9.
    const pinnedWithSettings = togglePinSidebarNav([eidren], hostOverride, 'settings:plugins');
    expect(pinnedWithSettings).toEqual([...hostOverride, 'settings:plugins']);
    const resolvedWithSettings = resolveSidebarNav([eidren], pinnedWithSettings);
    expect(resolvedWithSettings.pinned.map((i) => i.id)).toContain('settings:plugins');
    expect(resolvedWithSettings.overflowSettings.map((i) => i.id)).not.toContain('settings:plugins');
    expect(resolveCtrlDigitTarget([eidren], pinnedWithSettings, 5)).toEqual({
      id: 'settings:plugins',
      kind: 'settings',
      section: 'plugins',
    });
  });
});
