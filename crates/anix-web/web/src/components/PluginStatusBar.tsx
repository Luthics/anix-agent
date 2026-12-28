import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Loader2, X } from 'lucide-react';
import { useI18n } from '../lib/i18n';
import { broadcastPluginEvent } from '../lib/pluginBridge';
import { renderSlotIcon } from '../lib/slotIcons';
import {
  collectStatusBarPlugins,
  resolvePluginServiceUrl,
  validateInternalNavigatePath,
  type ResolvedStatusBarPlugin,
  type SlotWhenContext,
} from '../lib/uiSlots';
import type { InstalledPluginDto, PluginStatusBarItemDto } from '../types';

export interface PluginStatusBarProps {
  installedPlugins: InstalledPluginDto[];
  slotContext: SlotWhenContext;
  activeNodeId: string | null;
  isMobile: boolean;
  refreshTick: number;
  refreshTargetPluginId?: string | null;
  onNavigatePath: (path: string) => void;
  onToast?: (text: string, kind?: 'info' | 'error' | 'success') => void;
}

interface ActiveStatusPopover {
  pluginId: string;
  item: PluginStatusBarItemDto;
}

function normalizeTone(raw?: string | null): 'neutral' | 'ok' | 'warn' | 'error' | 'accent' {
  switch ((raw ?? '').trim().toLowerCase()) {
    case 'ok':
    case 'success':
      return 'ok';
    case 'warn':
    case 'warning':
      return 'warn';
    case 'error':
    case 'danger':
      return 'error';
    case 'accent':
    case 'primary':
      return 'accent';
    default:
      return 'neutral';
  }
}

export function PluginStatusBar({
  installedPlugins,
  slotContext,
  activeNodeId,
  isMobile,
  refreshTick,
  refreshTargetPluginId = null,
  onNavigatePath,
  onToast,
}: PluginStatusBarProps) {
  const { t } = useI18n();
  const [itemsByPlugin, setItemsByPlugin] = useState<Record<string, PluginStatusBarItemDto[]>>({});
  const [activePopover, setActivePopover] = useState<ActiveStatusPopover | null>(null);
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const barRef = useRef<HTMLElement | null>(null);

  const statusPlugins = useMemo(
    () => collectStatusBarPlugins(installedPlugins, slotContext),
    [installedPlugins, slotContext],
  );

  const fetchPluginStatus = useCallback(
    async (entry: ResolvedStatusBarPlugin) => {
      const url = resolvePluginServiceUrl(entry.plugin.id, entry.slot.path, activeNodeId);
      if (!url) return;
      try {
        const res = await fetch(url, { credentials: 'same-origin' });
        if (!res.ok) return;
        const data = (await res.json()) as { items?: unknown };
        if (Array.isArray(data.items)) {
          const validItems = data.items.filter(
            (x): x is PluginStatusBarItemDto =>
              Boolean(x) &&
              typeof x === 'object' &&
              typeof (x as { id?: unknown }).id === 'string' &&
              typeof (x as { text?: unknown }).text === 'string',
          );
          setItemsByPlugin((prev) => ({ ...prev, [entry.plugin.id]: validItems }));
        }
      } catch {
        // Keep last known snapshot silently on transient network glitches.
      }
    },
    [activeNodeId],
  );

  const pollMatching = useCallback(
    async (targetPluginId?: string | null) => {
      if (statusPlugins.length === 0) return;
      const subset = targetPluginId
        ? statusPlugins.filter((p) => p.plugin.id === targetPluginId)
        : statusPlugins;
      if (subset.length === 0) return;
      await Promise.all(subset.map((entry) => fetchPluginStatus(entry)));
    },
    [fetchPluginStatus, statusPlugins],
  );

  // Drop cached items for uninstalled / inactive plugins cleanly.
  useEffect(() => {
    const activeIds = new Set(statusPlugins.map((p) => p.plugin.id));
    setItemsByPlugin((prev) => {
      let changed = false;
      const next: Record<string, PluginStatusBarItemDto[]> = {};
      for (const [pid, items] of Object.entries(prev)) {
        if (activeIds.has(pid)) {
          next[pid] = items;
        } else {
          changed = true;
        }
      }
      return changed ? next : prev;
    });
    setActivePopover((prev) => (prev && activeIds.has(prev.pluginId) ? prev : null));
  }, [statusPlugins]);

  // Event-driven refresh on mount, route/refreshTick updates, window focus, and tab visibility.
  useEffect(() => {
    if (statusPlugins.length === 0) return;
    void pollMatching(refreshTick > 0 ? refreshTargetPluginId : null);
  }, [pollMatching, statusPlugins, refreshTick, refreshTargetPluginId]);

  useEffect(() => {
    if (statusPlugins.length === 0) return;
    const onFocusOrVisible = () => {
      if (!document.hidden) {
        void pollMatching(null);
      }
    };
    window.addEventListener('focus', onFocusOrVisible);
    document.addEventListener('visibilitychange', onFocusOrVisible);

    const minIntervalSecs = Math.max(
      5,
      Math.min(...statusPlugins.map((p) => Math.max(5, p.slot.interval_secs ?? 30))),
    );
    const timer = window.setInterval(() => {
      if (!document.hidden) {
        void pollMatching(null);
      }
    }, minIntervalSecs * 1000);

    return () => {
      window.removeEventListener('focus', onFocusOrVisible);
      document.removeEventListener('visibilitychange', onFocusOrVisible);
      window.clearInterval(timer);
    };
  }, [pollMatching, statusPlugins]);

  // Close popover on outside click or Escape.
  useEffect(() => {
    if (!activePopover) return;
    const onDocDown = (e: MouseEvent) => {
      if (barRef.current && !barRef.current.contains(e.target as Node)) {
        setActivePopover(null);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setActivePopover(null);
    };
    document.addEventListener('mousedown', onDocDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('mousedown', onDocDown);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [activePopover]);

  const allItems = useMemo(() => {
    const out: Array<{ pluginId: string; item: PluginStatusBarItemDto }> = [];
    for (const entry of statusPlugins) {
      const list = itemsByPlugin[entry.plugin.id] ?? [];
      for (const item of list) {
        out.push({ pluginId: entry.plugin.id, item });
      }
    }
    return out;
  }, [statusPlugins, itemsByPlugin]);

  // Zero-footprint invariant: when no enabled plugin declares an active `status_bar` slot,
  // render NOTHING (0 DOM nodes, 0px height, zero change to the Workbench layout).
  if (statusPlugins.length === 0) {
    return null;
  }

  const leftItems = allItems.filter((x) => x.item.align === 'left');
  const rightItems = allItems.filter((x) => x.item.align !== 'left');

  const executeStatusPost = async (
    pluginId: string,
    relativeUrl: string,
    body?: Record<string, unknown>,
    broadcastEvent?: string | null,
    key?: string,
  ) => {
    const safeUrl = resolvePluginServiceUrl(pluginId, relativeUrl, activeNodeId);
    if (!safeUrl) {
      onToast?.(t('slots.unsafe_endpoint'), 'error');
      return;
    }
    if (key) setBusyKey(key);
    try {
      const res = await fetch(safeUrl, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body ?? {}),
      });
      if (!res.ok) {
        onToast?.(t('slots.action_failed'), 'error');
        return;
      }
      try {
        const data = (await res.json()) as Record<string, unknown>;
        if (typeof data.toast === 'string' && data.toast.trim()) {
          onToast?.(data.toast.trim(), 'info');
        } else if (
          data.toast &&
          typeof data.toast === 'object' &&
          typeof (data.toast as { message?: unknown }).message === 'string'
        ) {
          const toastObj = data.toast as { message: string; tone?: string };
          const kind =
            toastObj.tone === 'error'
              ? 'error'
              : toastObj.tone === 'success'
                ? 'success'
                : 'info';
          onToast?.(toastObj.message, kind);
        }
      } catch {
        // Non-JSON 2xx response is valid.
      }
      if (broadcastEvent) {
        broadcastPluginEvent(broadcastEvent, body ?? {});
      }
      await pollMatching(pluginId);
    } catch {
      onToast?.(t('slots.action_failed'), 'error');
    } finally {
      if (key) setBusyKey((prev) => (prev === key ? null : prev));
    }
  };

  const handleItemClick = (pluginId: string, item: PluginStatusBarItemDto) => {
    const act = item.action;
    if (!act) return;
    if (act.kind === 'popover') {
      setActivePopover((prev) =>
        prev && prev.pluginId === pluginId && prev.item.id === item.id
          ? null
          : { pluginId, item },
      );
      return;
    }
    setActivePopover(null);
    if (act.kind === 'navigate') {
      const cleanPath = validateInternalNavigatePath(act.path ?? act.target);
      if (cleanPath) onNavigatePath(cleanPath);
      return;
    }
    if (act.kind === 'post') {
      const rawUrl = act.url ?? act.target ?? '';
      if (rawUrl) {
        void executeStatusPost(
          pluginId,
          rawUrl,
          act.body,
          act.broadcast_event,
          `${pluginId}:${item.id}`,
        );
      }
    }
  };

  const renderCapsule = (pluginId: string, item: PluginStatusBarItemDto) => {
    const key = `${pluginId}:${item.id}`;
    const tone = normalizeTone(item.tone);
    const isOpen = activePopover?.pluginId === pluginId && activePopover?.item.id === item.id;
    const isBusy = busyKey === key;
    const interactive = Boolean(item.action);
    const badgeShown =
      item.badge !== undefined &&
      item.badge !== null &&
      item.badge !== '' &&
      item.badge !== 0;

    if (!interactive) {
      return (
        <span
          key={key}
          className={`anix-psb-item static tone-${tone}`}
          title={item.tooltip || item.text}
          data-testid={`plugin-sb-item-${item.id}`}
        >
          {item.icon && renderSlotIcon(item.icon, 11.5, 'radio')}
          <span className="anix-psb-text">{item.text}</span>
          {badgeShown && <span className="anix-psb-badge">{item.badge}</span>}
        </span>
      );
    }

    return (
      <button
        key={key}
        type="button"
        className={`anix-psb-item tone-${tone}${isOpen ? ' is-open' : ''}`}
        title={item.tooltip || item.text}
        aria-expanded={item.action?.kind === 'popover' ? isOpen : undefined}
        disabled={isBusy}
        data-testid={`plugin-sb-item-${item.id}`}
        onClick={() => handleItemClick(pluginId, item)}
      >
        {isBusy ? (
          <Loader2 size={11.5} className="anix-spin" />
        ) : (
          item.icon && renderSlotIcon(item.icon, 11.5, 'radio')
        )}
        <span className="anix-psb-text">{item.text}</span>
        {badgeShown && <span className="anix-psb-badge">{item.badge}</span>}
      </button>
    );
  };

  return (
    <footer
      ref={barRef}
      className={`anix-plugin-statusbar${isMobile ? ' is-mobile' : ''}`}
      data-testid="plugin-status-bar"
    >
      <div className="anix-psb-group left">
        {leftItems.map(({ pluginId, item }) => renderCapsule(pluginId, item))}
      </div>
      <div className="anix-psb-group right">
        {rightItems.map(({ pluginId, item }) => renderCapsule(pluginId, item))}
      </div>

      {activePopover && activePopover.item.action?.kind === 'popover' && (
        <div
          className={`anix-psb-popover align-${activePopover.item.align === 'left' ? 'left' : 'right'}`}
          role="dialog"
          aria-label={activePopover.item.action.popover_title || activePopover.item.text}
          data-testid="plugin-status-bar-popover"
        >
          <div className="anix-psb-popover-hdr">
            <span>{activePopover.item.action.popover_title || activePopover.item.text}</span>
            <button
              type="button"
              className="anix-icon-btn"
              onClick={() => setActivePopover(null)}
              aria-label={t('common.close')}
            >
              <X size={12} />
            </button>
          </div>
          <div className="anix-psb-popover-body">
            {(activePopover.item.action.popover_items ?? []).length === 0 ? (
              <div className="anix-psb-popover-empty">{t('slots.status_popover_empty')}</div>
            ) : (
              (activePopover.item.action.popover_items ?? []).map((row, idx) => (
                <button
                  key={`${row.label}:${idx}`}
                  type="button"
                  className="anix-psb-popover-row"
                  onClick={async () => {
                    const pid = activePopover.pluginId;
                    setActivePopover(null);
                    if (row.action_post?.url) {
                      await executeStatusPost(
                        pid,
                        row.action_post.url,
                        row.action_post.body,
                        row.action_post.broadcast_event,
                      );
                    }
                    if (row.action_navigate) {
                      const cleanPath = validateInternalNavigatePath(row.action_navigate);
                      if (cleanPath) onNavigatePath(cleanPath);
                    }
                  }}
                >
                  <span className="anix-psb-popover-row-main">
                    <strong>{row.label}</strong>
                    {row.detail && <small>{row.detail}</small>}
                  </span>
                  {row.badge !== undefined &&
                    row.badge !== null &&
                    row.badge !== '' &&
                    row.badge !== 0 && <span className="anix-psb-badge">{row.badge}</span>}
                </button>
              ))
            )}
          </div>
        </div>
      )}
    </footer>
  );
}
