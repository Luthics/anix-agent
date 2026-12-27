import { toClusterBotEntry, type ClusterBotEntry } from '../hooks/useClusterBots';
import type { BotListItemDto, BotRuntimeState, InstalledPluginDto, PluginMenuSpecDto } from '../types';

export type CoreNavView = 'bots' | 'schedules' | 'hive' | 'tasks' | 'workflows' | 'usage';

export type SettingsNavView =
  | 'display'
  | 'plugins'
  | 'providers'
  | 'anix'
  | 'agent'
  | 'cluster'
  | 'security';

export const CORE_NAV_VIEWS: readonly CoreNavView[] = [
  'bots',
  'schedules',
  'hive',
  'tasks',
  'workflows',
  'usage',
];

export const SETTINGS_NAV_VIEWS: readonly SettingsNavView[] = [
  'display',
  'plugins',
  'providers',
  'anix',
  'agent',
  'cluster',
  'security',
];

export const DEFAULT_CORE_PINNED_IDS: readonly string[] = [
  'core:bots',
  'core:schedules',
  'core:hive',
  'core:tasks',
  'core:workflows',
];

export type SidebarNavItem =
  | { id: `core:${CoreNavView}`; kind: 'core'; view: CoreNavView }
  | { id: `settings:${SettingsNavView}`; kind: 'settings'; section: SettingsNavView }
  | {
      id: `bot:${string}`;
      kind: 'bot';
      botId: string;
      hostNodeId: string | null;
      nodeId: string;
      isLocal: boolean;
      name: string;
      description: string;
      state: BotRuntimeState;
      pendingRequests: number;
      unreadCount: number;
    }
  | {
      id: `plugin:${string}`;
      kind: 'plugin';
      plugin: InstalledPluginDto;
      menu: PluginMenuSpecDto | null;
      pluginId: string;
      menuId: string | null;
      label: string;
      icon: string | null | undefined;
      description: string;
      defaultPinned: boolean;
    };

export interface ResolvedSidebarNav {
  pinned: SidebarNavItem[];
  /** Unpinned workspace items (`core:*` & `plugin:*`), surfaced in Settings & More. */
  overflow: SidebarNavItem[];
  /** Unpinned `settings:*` items (naturally live inside Settings' left rail). */
  overflowSettings: Extract<SidebarNavItem, { kind: 'settings' }>[];
  /** Unpinned `bot:*` items (naturally live inside the Bots roster). */
  overflowBots: Extract<SidebarNavItem, { kind: 'bot' }>[];
  isCustomized: boolean;
}

const VALID_NAV_ID_RE =
  /^(core:(bots|schedules|hive|tasks|workflows|usage)|settings:(display|plugins|providers|anix|agent|cluster|security)|bot:[A-Za-z0-9][A-Za-z0-9._-]{0,63}(:[a-z0-9][a-z0-9._-]{0,63})?|plugin:[A-Za-z0-9._-]+(:[A-Za-z0-9._-]+)?)$/;

export function botNavId(botId: string, hostNodeId?: string | null): `bot:${string}` {
  return hostNodeId ? `bot:${hostNodeId}:${botId}` : `bot:${botId}`;
}

export function pluginNavId(pluginId: string, menuId?: string | null): `plugin:${string}` {
  return menuId ? `plugin:${pluginId}:${menuId}` : `plugin:${pluginId}`;
}

/** Sanitize persisted `sidebarPinnedNavIds` from storage (`null` = smart default). */
export function sanitizeSidebarPinnedNavIds(raw: unknown): string[] | null {
  if (!Array.isArray(raw)) return null;
  const out: string[] = [];
  const seen = new Set<string>();
  for (const item of raw) {
    if (typeof item !== 'string') continue;
    const trimmed = item.trim();
    if (!VALID_NAV_ID_RE.test(trimmed) || seen.has(trimmed)) continue;
    seen.add(trimmed);
    out.push(trimmed);
  }
  return out;
}

/** Build the unified catalog of navigable core views, bots, installed UI plugins & settings. */
export function buildSidebarNavRegistry(
  installedPlugins: readonly InstalledPluginDto[],
  bots: readonly (BotListItemDto | ClusterBotEntry)[] = [],
): SidebarNavItem[] {
  const coreItems: SidebarNavItem[] = CORE_NAV_VIEWS.map((view) => ({
    id: `core:${view}` as const,
    kind: 'core',
    view,
  }));
  const seenIds = new Set<string>();
  const pluginItems: SidebarNavItem[] = [];
  for (const plugin of installedPlugins) {
    if (!plugin.has_ui) continue;
    const menus = Array.isArray(plugin.menus) && plugin.menus.length > 0 ? plugin.menus : null;
    if (menus) {
      for (const menu of menus) {
        const navId = pluginNavId(plugin.id, menu.id);
        if (seenIds.has(navId)) continue;
        seenIds.add(navId);
        pluginItems.push({
          id: navId,
          kind: 'plugin',
          plugin,
          menu,
          pluginId: plugin.id,
          menuId: menu.id,
          label: menu.label || menu.id,
          icon: menu.icon ?? plugin.icon,
          description: menu.description || plugin.description,
          defaultPinned: Boolean(menu.default_pinned),
        });
      }
    } else {
      const navId = pluginNavId(plugin.id);
      if (seenIds.has(navId)) continue;
      seenIds.add(navId);
      pluginItems.push({
        id: navId,
        kind: 'plugin',
        plugin,
        menu: null,
        pluginId: plugin.id,
        menuId: null,
        label: plugin.name,
        icon: plugin.icon,
        description: plugin.description,
        defaultPinned: Boolean(plugin.default_pinned),
      });
    }
  }
  const botItems: SidebarNavItem[] = bots.map((raw) => {
    const entry = toClusterBotEntry(raw);
    const b = entry.item;
    return {
      id: botNavId(b.bot.id, entry.hostNodeId),
      kind: 'bot',
      botId: b.bot.id,
      hostNodeId: entry.hostNodeId,
      nodeId: entry.nodeId,
      isLocal: entry.isLocal,
      name: b.bot.name || b.bot.id,
      description: b.bot.description || '',
      state: b.state,
      pendingRequests: b.pending_requests ?? 0,
      unreadCount: b.unread_count ?? 0,
    };
  });
  const settingsItems: SidebarNavItem[] = SETTINGS_NAV_VIEWS.map((section) => ({
    id: `settings:${section}` as const,
    kind: 'settings',
    section,
  }));
  return [...coreItems, ...pluginItems, ...botItems, ...settingsItems];
}

/** Compute the default pinned IDs when the user has not customized their sidebar yet. */
export function computeDefaultPinnedNavIds(
  installedPlugins: readonly InstalledPluginDto[],
  hostDefaultPinnedNav?: readonly string[] | null,
): string[] {
  if (Array.isArray(hostDefaultPinnedNav)) {
    return sanitizeSidebarPinnedNavIds(hostDefaultPinnedNav) ?? [];
  }
  const pluginItems = buildSidebarNavRegistry(installedPlugins).filter(
    (item): item is Extract<SidebarNavItem, { kind: 'plugin' }> => item.kind === 'plugin',
  );
  const explicit = pluginItems.filter((item) => item.defaultPinned).slice(0, 5);
  if (explicit.length > 0) {
    return [...DEFAULT_CORE_PINNED_IDS, ...explicit.map((item) => item.id)];
  }
  const firstUiItem = pluginItems[0];
  return firstUiItem
    ? [...DEFAULT_CORE_PINNED_IDS, firstUiItem.id]
    : [...DEFAULT_CORE_PINNED_IDS];
}

/** Partition the unified registry into user-ordered pinned items + overflow (`More`) items. */
export function resolveSidebarNav(
  installedPlugins: readonly InstalledPluginDto[],
  savedPinnedIds: readonly string[] | null,
  hostDefaultPinnedNav?: readonly string[] | null,
  bots: readonly (BotListItemDto | ClusterBotEntry)[] = [],
): ResolvedSidebarNav {
  const catalog = buildSidebarNavRegistry(installedPlugins, bots);
  const byId = new Map<string, SidebarNavItem>();
  for (const item of catalog) {
    byId.set(item.id, item);
  }

  const isCustomized = savedPinnedIds !== null;
  const targetIds =
    savedPinnedIds !== null
      ? savedPinnedIds
      : computeDefaultPinnedNavIds(installedPlugins, hostDefaultPinnedNav);

  const pinned: SidebarNavItem[] = [];
  const pinnedSet = new Set<string>();
  for (const id of targetIds) {
    if (pinnedSet.has(id)) continue;
    const item = byId.get(id);
    if (!item) continue;
    pinnedSet.add(id);
    pinned.push(item);
  }

  const overflow = catalog.filter(
    (item) => item.kind !== 'settings' && item.kind !== 'bot' && !pinnedSet.has(item.id),
  );
  const overflowSettings = catalog.filter(
    (item): item is Extract<SidebarNavItem, { kind: 'settings' }> =>
      item.kind === 'settings' && !pinnedSet.has(item.id),
  );
  const overflowBots = catalog.filter(
    (item): item is Extract<SidebarNavItem, { kind: 'bot' }> =>
      item.kind === 'bot' && !pinnedSet.has(item.id),
  );
  return { pinned, overflow, overflowSettings, overflowBots, isCustomized };
}

/**
 * Pin or unpin an item while preserving any currently-unavailable plugin IDs
 * stored in `savedPinnedIds` (e.g. plugins installed on another node).
 */
export function togglePinSidebarNav(
  installedPlugins: readonly InstalledPluginDto[],
  savedPinnedIds: readonly string[] | null,
  targetId: string,
  hostDefaultPinnedNav?: readonly string[] | null,
): string[] {
  const base =
    savedPinnedIds !== null
      ? [...savedPinnedIds]
      : computeDefaultPinnedNavIds(installedPlugins, hostDefaultPinnedNav);
  if (base.includes(targetId)) {
    return base.filter((id) => id !== targetId);
  }
  return [...base, targetId];
}

/** Reorder two pinned nav items via drag-and-drop (`before` or `after` targetId). */
export function reorderPinnedSidebarNav(
  installedPlugins: readonly InstalledPluginDto[],
  savedPinnedIds: readonly string[] | null,
  dragId: string,
  targetId: string,
  position: 'before' | 'after',
  hostDefaultPinnedNav?: readonly string[] | null,
): string[] {
  const base =
    savedPinnedIds !== null
      ? [...savedPinnedIds]
      : computeDefaultPinnedNavIds(installedPlugins, hostDefaultPinnedNav);
  if (dragId === targetId || !base.includes(dragId) || !base.includes(targetId)) {
    return base;
  }
  const withoutDrag = base.filter((id) => id !== dragId);
  const targetIdx = withoutDrag.indexOf(targetId);
  if (targetIdx < 0) return base;
  const insertIdx = position === 'after' ? targetIdx + 1 : targetIdx;
  withoutDrag.splice(insertIdx, 0, dragId);
  return withoutDrag;
}

export type NavShortcutTarget = { kind: 'chat' } | SidebarNavItem;

/**
 * Resolve `Ctrl + 1..9` dynamically against the sidebar's active pinned order:
 * - `Ctrl+1` always jumps to Chat Workbench
 * - `Ctrl+2..9` jump to pinned top-left nav items (core views & plugins) in user order
 */
export function resolveCtrlDigitTarget(
  installedPlugins: readonly InstalledPluginDto[],
  savedPinnedIds: readonly string[] | null,
  digit: number,
  hostDefaultPinnedNav?: readonly string[] | null,
  bots: readonly (BotListItemDto | ClusterBotEntry)[] = [],
): NavShortcutTarget | null {
  if (!Number.isInteger(digit) || digit < 1 || digit > 9) return null;
  if (digit === 1) return { kind: 'chat' };
  const resolved = resolveSidebarNav(installedPlugins, savedPinnedIds, hostDefaultPinnedNav, bots);
  return resolved.pinned[digit - 2] ?? null;
}

/** Return the active `Ctrl + N` digit (`1..9`) for `'chat'` or a pinned nav ID, else `null`. */
export function getCtrlDigitForNavId(
  installedPlugins: readonly InstalledPluginDto[],
  savedPinnedIds: readonly string[] | null,
  navId: 'chat' | string,
  hostDefaultPinnedNav?: readonly string[] | null,
  bots: readonly (BotListItemDto | ClusterBotEntry)[] = [],
): number | null {
  if (navId === 'chat') return 1;
  const resolved = resolveSidebarNav(installedPlugins, savedPinnedIds, hostDefaultPinnedNav, bots);
  const idx = resolved.pinned.findIndex((item) => item.id === navId);
  return idx >= 0 && idx < 8 ? idx + 2 : null;
}

export function formatCtrlDigitShortcut(digit: number | null): string | undefined {
  return digit !== null && digit >= 1 && digit <= 9 ? `Ctrl+${digit}` : undefined;
}
