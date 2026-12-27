import type { CoreNavView, SettingsNavView } from './sidebarNav';

const RECENT_DOCK_STORAGE_KEY = 'anix.recent_dock.v1';
const MAX_RECENT_DOCK_ITEMS = 8;

export type RecentDockItem =
  | {
      id: `bot:${string}`;
      kind: 'bot';
      botId: string;
      hostNodeId?: string | null;
      label: string;
      subtitle?: string;
      updatedAt: number;
    }
  | {
      id: `session:${string}`;
      kind: 'session';
      hostNodeId: string | null;
      sessionId: string;
      label: string;
      subtitle?: string;
      updatedAt: number;
    }
  | {
      id: `plugin:${string}`;
      kind: 'plugin';
      pluginId: string;
      menuId?: string | null;
      subpath?: string | null;
      label: string;
      icon?: string | null;
      subtitle?: string;
      updatedAt: number;
    }
  | {
      id: `settings:${SettingsNavView}`;
      kind: 'settings';
      section: SettingsNavView;
      label: string;
      subtitle?: string;
      updatedAt: number;
    }
  | {
      id: `core:${CoreNavView}`;
      kind: 'core';
      view: CoreNavView;
      label: string;
      subtitle?: string;
      updatedAt: number;
    };

export type RecentDockInput =
  | Omit<Extract<RecentDockItem, { kind: 'bot' }>, 'id' | 'updatedAt'>
  | Omit<Extract<RecentDockItem, { kind: 'session' }>, 'id' | 'updatedAt'>
  | Omit<Extract<RecentDockItem, { kind: 'plugin' }>, 'id' | 'updatedAt'>
  | Omit<Extract<RecentDockItem, { kind: 'settings' }>, 'id' | 'updatedAt'>
  | Omit<Extract<RecentDockItem, { kind: 'core' }>, 'id' | 'updatedAt'>;

export function makeRecentDockId(input: RecentDockInput): RecentDockItem['id'] {
  switch (input.kind) {
    case 'bot':
      return input.hostNodeId ? `bot:${input.hostNodeId}:${input.botId}` : `bot:${input.botId}`;
    case 'session':
      return `session:${input.hostNodeId ?? 'local'}:${input.sessionId}`;
    case 'plugin': {
      const parts = [input.pluginId];
      if (input.menuId) parts.push(input.menuId);
      if (input.subpath) parts.push(input.subpath);
      return `plugin:${parts.join(':')}`;
    }
    case 'settings':
      return `settings:${input.section}`;
    case 'core':
      return `core:${input.view}`;
  }
}

/** Return the pinnable top-rail nav ID if this recent item can be pinned to the primary rail. */
export function pinnableNavIdForRecent(item: RecentDockItem): string | null {
  switch (item.kind) {
    case 'bot':
      return item.hostNodeId ? `bot:${item.hostNodeId}:${item.botId}` : `bot:${item.botId}`;
    case 'settings':
      return `settings:${item.section}`;
    case 'core':
      return `core:${item.view}`;
    case 'plugin':
      return item.menuId ? `plugin:${item.pluginId}:${item.menuId}` : `plugin:${item.pluginId}`;
    case 'session':
      return null;
  }
}

export function loadRecentDockItems(): RecentDockItem[] {
  try {
    const raw = localStorage.getItem(RECENT_DOCK_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter((x): x is RecentDockItem => Boolean(x && typeof x.id === 'string' && typeof x.kind === 'string' && typeof x.label === 'string'))
      .slice(0, MAX_RECENT_DOCK_ITEMS);
  } catch {
    return [];
  }
}

export function saveRecentDockItems(items: readonly RecentDockItem[]): void {
  try {
    localStorage.setItem(
      RECENT_DOCK_STORAGE_KEY,
      JSON.stringify(items.slice(0, MAX_RECENT_DOCK_ITEMS)),
    );
  } catch {
    // ignore storage quota errors
  }
}

export function pushRecentDockItem(
  current: readonly RecentDockItem[],
  input: RecentDockInput,
  now = Date.now(),
): RecentDockItem[] {
  const cleanLabel = input.label.trim();
  if (!cleanLabel) return [...current];
  const id = makeRecentDockId(input);
  const nextItem = { ...input, id, label: cleanLabel, updatedAt: now } as RecentDockItem;
  const deduped = current.filter((item) => item.id !== id);
  return [nextItem, ...deduped].slice(0, MAX_RECENT_DOCK_ITEMS);
}

export function removeRecentDockItem(
  current: readonly RecentDockItem[],
  id: string,
): RecentDockItem[] {
  return current.filter((item) => item.id !== id);
}

/**
 * Filter out items already pinned in the upper rail or currently shown in the active overflow
 * capsule below `More`, so the same module/plugin never appears twice in the sidebar.
 */
export function selectVisibleRecentDockItems(
  items: readonly RecentDockItem[],
  pinnedNavIds: ReadonlySet<string>,
  limit = 5,
  activeOverflowNavId: string | null = null,
): RecentDockItem[] {
  const excludedNavIds = new Set<string>(pinnedNavIds);
  if (activeOverflowNavId) {
    excludedNavIds.add(activeOverflowNavId);
  }

  // Track plugins already represented in the upper rail (pinned or active overflow):
  // - `excludedRootPluginIds`: root-level `plugin:<id>` entries (covers all subpaths & menus)
  // - `excludedAnyPluginIds`: any `plugin:<id>` or `plugin:<id>:<menu>` (covers rootless items)
  const excludedRootPluginIds = new Set<string>();
  const excludedAnyPluginIds = new Set<string>();
  for (const navId of excludedNavIds) {
    if (!navId.startsWith('plugin:')) continue;
    const rest = navId.slice('plugin:'.length);
    const colon = rest.indexOf(':');
    if (colon < 0) {
      if (rest) {
        excludedRootPluginIds.add(rest);
        excludedAnyPluginIds.add(rest);
      }
    } else {
      const rootId = rest.slice(0, colon);
      if (rootId) excludedAnyPluginIds.add(rootId);
    }
  }

  const out: RecentDockItem[] = [];
  const seenPluginLabels = new Set<string>();
  for (const item of items) {
    if (item.kind !== 'session' && excludedNavIds.has(item.id)) continue;
    if (item.kind === 'plugin') {
      const pid = pinnableNavIdForRecent(item);
      if (pid && excludedNavIds.has(pid)) continue;
      if (excludedRootPluginIds.has(item.pluginId)) continue;
      if (!item.menuId && excludedAnyPluginIds.has(item.pluginId)) continue;
      // Collapse duplicate subpath entries that share the same plugin nav root & display label
      // (e.g. legacy localStorage rows from navigating subroutes of a single-menu plugin).
      const dedupKey = `${pid ?? `plugin:${item.pluginId}`}::${item.label.trim().toLowerCase()}`;
      if (seenPluginLabels.has(dedupKey)) continue;
      seenPluginLabels.add(dedupKey);
    }
    out.push(item);
    if (out.length >= limit) break;
  }
  return out;
}
