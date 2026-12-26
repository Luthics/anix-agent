import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { pluginNavId } from '../lib/sidebarNav';
import type { InstalledPluginDto, PluginBadgeDto, PluginNotifyDto } from '../types';

export interface PluginNotifyEvent {
  seq: number;
  pluginId: string;
  notify: PluginNotifyDto;
}

interface PluginStatusResponse {
  badges?: Record<string, PluginBadgeDto>;
  menus?: Record<string, { badge?: number | PluginBadgeDto; dot?: boolean; tone?: string }>;
  badge?: number | PluginBadgeDto;
  notify?: PluginNotifyDto | null;
}

function normalizeBadge(raw: unknown): PluginBadgeDto | null {
  if (typeof raw === 'number' && Number.isFinite(raw)) {
    return raw > 0 ? { count: Math.floor(raw) } : null;
  }
  if (!raw || typeof raw !== 'object') return null;
  const obj = raw as Record<string, unknown>;
  const count =
    typeof obj.count === 'number' && Number.isFinite(obj.count) && obj.count > 0
      ? Math.floor(obj.count)
      : null;
  const dot = obj.dot === true;
  const label =
    typeof obj.label === 'string' && obj.label.trim().length > 0 ? obj.label.trim().slice(0, 16) : null;
  const tone = typeof obj.tone === 'string' && obj.tone.trim().length > 0 ? obj.tone.trim() : null;
  if (count === null && !dot && !label) return null;
  return { count, dot, tone, label };
}

function resolveStatusFetchUrl(plugin: InstalledPluginDto): string | null {
  const path = plugin.status?.path?.trim();
  if (!path || !path.startsWith('/') || path.startsWith('//')) return null;
  if (plugin.has_service && !path.startsWith('/api/') && !path.startsWith('/plugins/')) {
    return `/api/plugins/${encodeURIComponent(plugin.id)}/service${path}`;
  }
  return path;
}

function parseStatusPayload(
  plugin: InstalledPluginDto,
  data: PluginStatusResponse,
): { badges: Record<string, PluginBadgeDto>; notify: PluginNotifyDto | null } {
  const out: Record<string, PluginBadgeDto> = {};
  if (data.badges && typeof data.badges === 'object') {
    for (const [k, v] of Object.entries(data.badges)) {
      const b = normalizeBadge(v);
      if (b) out[k.trim().toLowerCase()] = b;
    }
  }
  if (data.menus && typeof data.menus === 'object') {
    for (const [menuId, entry] of Object.entries(data.menus)) {
      if (!entry || typeof entry !== 'object') continue;
      const b =
        normalizeBadge(entry.badge) ??
        normalizeBadge({ dot: entry.dot, tone: entry.tone });
      if (b) out[menuId.trim().toLowerCase()] = b;
    }
  }
  if (data.badge !== undefined) {
    const b = normalizeBadge(data.badge);
    if (b) {
      const defaultKey = plugin.menus && plugin.menus.length === 1 ? plugin.menus[0].id : '';
      out[defaultKey] = b;
    }
  }
  const notify =
    data.notify && typeof data.notify === 'object' && typeof data.notify.title === 'string'
      ? data.notify
      : null;
  return { badges: out, notify };
}

/**
 * Unified declarative background badge & notification aggregator for POSIX plugins.
 *
 * Combines zero-polling SSE push (`POST /api/plugins/{id}/events`), initial `/api/plugins` badges,
 * optional declarative `manifest.status` background polling (paused when tab is hidden), and
 * live `postMessage({ type: 'anix:badge' })` updates — eliminating any need to keep heavy iframes
 * alive in hidden DOM.
 */
export function usePluginBadges(
  installedPlugins: readonly InstalledPluginDto[],
  sseBadges: Record<string, Record<string, PluginBadgeDto>>,
  sseNotify: PluginNotifyEvent | null,
  onNotify?: (pluginId: string, notify: PluginNotifyDto) => void,
) {
  const [polledBadges, setPolledBadges] = useState<
    Record<string, Record<string, PluginBadgeDto>>
  >({});
  const [localOverrides, setLocalOverrides] = useState<
    Record<string, Record<string, PluginBadgeDto | null>>
  >({});
  const lastHandledSseSeqRef = useRef(0);
  const onNotifyRef = useRef(onNotify);
  onNotifyRef.current = onNotify;

  // Dispatch incoming SSE plugin notifications once per sequence number.
  useEffect(() => {
    if (!sseNotify || sseNotify.seq <= lastHandledSseSeqRef.current) return;
    lastHandledSseSeqRef.current = sseNotify.seq;
    onNotifyRef.current?.(sseNotify.pluginId, sseNotify.notify);
  }, [sseNotify]);

  // Declarative `manifest.status` background polling (zero timers when no plugin declares `status`).
  const statusPluginsKey = useMemo(
    () =>
      installedPlugins
        .filter((p) => Boolean(p.status?.path))
        .map((p) => `${p.id}:${p.status?.path}:${p.status?.interval_secs}:${p.has_service ? 1 : 0}`)
        .join('|'),
    [installedPlugins],
  );

  useEffect(() => {
    const targets = installedPlugins.filter((p) => Boolean(p.status?.path));
    if (targets.length === 0) {
      setPolledBadges({});
      return;
    }

    let disposed = false;
    const timers: number[] = [];

    for (const plugin of targets) {
      const url = resolveStatusFetchUrl(plugin);
      if (!url) continue;
      const intervalMs = Math.max(10_000, Math.min(300_000, (plugin.status?.interval_secs ?? 30) * 1000));

      const pollOnce = async () => {
        if (disposed || (typeof document !== 'undefined' && document.hidden)) return;
        try {
          const resp = await fetch(url, { credentials: 'same-origin' });
          if (!resp.ok || disposed) return;
          const json = (await resp.json()) as PluginStatusResponse;
          if (disposed) return;
          const { badges, notify } = parseStatusPayload(plugin, json);
          setPolledBadges((prev) => ({ ...prev, [plugin.id]: badges }));
          if (notify) {
            onNotifyRef.current?.(plugin.id, notify);
          }
        } catch {
          // Silent best-effort background status probe.
        }
      };

      void pollOnce();
      timers.push(window.setInterval(() => void pollOnce(), intervalMs));
    }

    return () => {
      disposed = true;
      for (const id of timers) window.clearInterval(id);
    };
  }, [statusPluginsKey]);

  const setLocalBadge = useCallback(
    (pluginId: string, menuId: string | null, raw: PluginBadgeDto | null) => {
      const key = (menuId || '').trim().toLowerCase();
      const norm = normalizeBadge(raw);
      setLocalOverrides((prev) => ({
        ...prev,
        [pluginId]: {
          ...(prev[pluginId] ?? {}),
          [key]: norm,
        },
      }));
    },
    [],
  );

  // Merge into flat `navId -> PluginBadgeDto` map (`plugin:<id>` or `plugin:<id>:<menuId>`).
  const badgesByNavId = useMemo(() => {
    const out: Record<string, PluginBadgeDto> = {};
    for (const plugin of installedPlugins) {
      if (!plugin.has_ui) continue;
      const mergedForPlugin: Record<string, PluginBadgeDto> = {
        ...(plugin.badges ?? {}),
        ...(polledBadges[plugin.id] ?? {}),
        ...(sseBadges[plugin.id] ?? {}),
      };
      const overrides = localOverrides[plugin.id];
      if (overrides) {
        for (const [k, v] of Object.entries(overrides)) {
          if (v === null) {
            delete mergedForPlugin[k];
          } else {
            mergedForPlugin[k] = v;
          }
        }
      }

      const menus = plugin.menus && plugin.menus.length > 0 ? plugin.menus : null;
      if (menus) {
        for (const m of menus) {
          const b = normalizeBadge(mergedForPlugin[m.id]);
          if (b) out[pluginNavId(plugin.id, m.id)] = b;
        }
      } else {
        const b = normalizeBadge(mergedForPlugin[''] ?? Object.values(mergedForPlugin)[0]);
        if (b) out[pluginNavId(plugin.id)] = b;
      }
    }
    return out;
  }, [installedPlugins, localOverrides, polledBadges, sseBadges]);

  return { badgesByNavId, setLocalBadge };
}
