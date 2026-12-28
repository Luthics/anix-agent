import { validateInternalNavigatePath, type SlotViewKind } from './uiSlots';

export type PluginFrameKind = 'host_view' | 'popover_iframe';

export interface RegisteredPluginFrame {
  frameId: string;
  pluginId: string;
  kind: PluginFrameKind;
  iframe: HTMLIFrameElement;
  /** Explicit slot permissions (e.g. `composer:send`, `microphone`, `clipboard-write`). */
  permissions?: ReadonlySet<string>;
}

export type PluginComposeMode = 'insert' | 'replace' | 'send' | 'steer';

export type PluginToastTone = 'info' | 'success' | 'warn' | 'error';

export type PluginNavigateView = Exclude<SlotViewKind, 'conversation'>;

export type ParsedPluginBridgeMessage =
  | { type: 'anix:ready' }
  | {
      type: 'anix:compose';
      text: string;
      mode: PluginComposeMode;
      mediaIds: string[];
      closePopover: boolean;
    }
  | {
      type: 'anix:navigate';
      path?: string;
      view?: PluginNavigateView;
      botId?: string | null;
      pluginId?: string | null;
      menuId?: string | null;
      subpath?: string | null;
    }
  | {
      type: 'anix:toast';
      message: string;
      tone: PluginToastTone;
    }
  | {
      type: 'anix:refresh-status';
      pluginId: string | null;
    }
  | {
      type: 'anix:event';
      name: string;
      payload: unknown;
    }
  | { type: 'anix:close' };

export interface PluginPopoverContextPayload {
  type: 'anix:context';
  view: SlotViewKind;
  nodeId: string | null;
  sessionId: string | null;
  botId: string | null;
  theme: 'dark' | 'light';
}

const VALID_VIEWS = new Set<PluginNavigateView>([
  'chat',
  'bots',
  'schedules',
  'hive',
  'workflows',
  'tasks',
  'usage',
  'plugin',
]);

// Centralized in-memory registry of live plugin iframes (replaces DOM-wide `querySelectorAll('iframe')`).
const activeFrames = new Map<string, RegisteredPluginFrame>();

export function registerPluginFrame(entry: RegisteredPluginFrame): () => void {
  activeFrames.set(entry.frameId, entry);
  return () => {
    const current = activeFrames.get(entry.frameId);
    if (current === entry) {
      activeFrames.delete(entry.frameId);
    }
  };
}

export function unregisterPluginFrame(frameId: string): void {
  activeFrames.delete(frameId);
}

export function getRegisteredPluginFrames(): RegisteredPluginFrame[] {
  return Array.from(activeFrames.values());
}

export function clearPluginFrameRegistry(): void {
  activeFrames.clear();
}

export function findRegisteredFrameByWindow(
  source: MessageEventSource | null,
): RegisteredPluginFrame | null {
  if (!source) return null;
  for (const frame of activeFrames.values()) {
    if (frame.iframe.contentWindow === source) {
      return frame;
    }
  }
  return null;
}

/**
 * Broadcast an `anix:event` message to all live registered plugin iframes (excluding optional sender).
 */
export function broadcastPluginEvent(
  name: string,
  payload?: unknown,
  opts?: { excludeFrameId?: string; targetOrigin?: string },
): number {
  const cleanName = name.trim();
  if (!cleanName || cleanName.length > 120) return 0;
  const origin =
    opts?.targetOrigin ??
    (typeof window !== 'undefined' ? window.location.origin : '*');
  let sent = 0;
  for (const frame of activeFrames.values()) {
    if (opts?.excludeFrameId && frame.frameId === opts.excludeFrameId) continue;
    const win = frame.iframe.contentWindow;
    if (!win) continue;
    try {
      win.postMessage(
        {
          type: 'anix:event',
          name: cleanName,
          payload: payload ?? null,
        },
        origin,
      );
      sent += 1;
    } catch {
      // Ignore detached frames.
    }
  }
  return sent;
}

export function buildPopoverContextMessage(ctx: {
  view: SlotViewKind;
  nodeId: string | null;
  sessionId: string | null;
  botId: string | null;
  theme: 'dark' | 'light';
}): PluginPopoverContextPayload {
  return {
    type: 'anix:context',
    view: ctx.view,
    nodeId: ctx.nodeId,
    sessionId: ctx.sessionId,
    botId: ctx.botId,
    theme: ctx.theme,
  };
}

/**
 * Authorize requested compose mode against explicit `composer:send` permission.
 * Auto-sending (`send` / `steer`) is downgraded to `insert` when the caller lacks permission.
 */
export function authorizeComposeMode(
  requested: unknown,
  allowAutoSend: boolean,
): PluginComposeMode {
  const mode = typeof requested === 'string' ? requested.trim().toLowerCase() : 'insert';
  if (mode === 'replace') return 'replace';
  if (mode === 'send' || mode === 'steer') {
    return allowAutoSend ? mode : 'insert';
  }
  return 'insert';
}

/**
 * Parse and sanitize a standard `anix:*` bridge message received from a same-origin plugin iframe.
 */
export function parsePluginBridgeMessage(
  raw: unknown,
  opts: {
    pluginId: string;
    allowAutoSend: boolean;
  },
): ParsedPluginBridgeMessage | null {
  if (!raw || typeof raw !== 'object') return null;
  const payload = raw as Record<string, unknown>;
  const type = payload.type;

  if (type === 'anix:ready') {
    return { type: 'anix:ready' };
  }

  if (type === 'anix:close') {
    return { type: 'anix:close' };
  }

  if (type === 'anix:compose') {
    const text = typeof payload.text === 'string' ? payload.text : '';
    const mediaIds = Array.isArray(payload.mediaIds)
      ? payload.mediaIds
          .filter((id): id is string => typeof id === 'string' && id.trim().length > 0)
          .slice(0, 16)
      : [];
    if (!text.trim() && mediaIds.length === 0) return null;
    const mode = authorizeComposeMode(payload.mode, opts.allowAutoSend);
    const closePopover = payload.closePopover === true;
    return {
      type: 'anix:compose',
      text,
      mode,
      mediaIds,
      closePopover,
    };
  }

  if (type === 'anix:navigate') {
    if (typeof payload.path === 'string') {
      const cleanPath = validateInternalNavigatePath(payload.path);
      if (!cleanPath) return null;
      return {
        type: 'anix:navigate',
        path: cleanPath,
      };
    }
    if (typeof payload.view === 'string' && VALID_VIEWS.has(payload.view as PluginNavigateView)) {
      const view = payload.view as PluginNavigateView;
      return {
        type: 'anix:navigate',
        view,
        botId: typeof payload.botId === 'string' ? payload.botId : null,
        pluginId:
          typeof payload.pluginId === 'string'
            ? payload.pluginId
            : view === 'plugin'
              ? opts.pluginId
              : null,
        menuId: typeof payload.menuId === 'string' ? payload.menuId : null,
        subpath: typeof payload.subpath === 'string' ? payload.subpath : null,
      };
    }
    return null;
  }

  if (type === 'anix:toast') {
    const message =
      typeof payload.message === 'string'
        ? payload.message.trim()
        : typeof payload.text === 'string'
          ? payload.text.trim()
          : '';
    if (!message) return null;
    const rawTone =
      typeof payload.tone === 'string'
        ? payload.tone
        : typeof payload.kind === 'string'
          ? payload.kind
          : 'info';
    const tone: PluginToastTone =
      rawTone === 'error' || rawTone === 'success' || rawTone === 'warn' || rawTone === 'info'
        ? rawTone
        : 'info';
    return {
      type: 'anix:toast',
      message: message.slice(0, 280),
      tone,
    };
  }

  if (type === 'anix:refresh-status') {
    const pluginId =
      typeof payload.pluginId === 'string' && payload.pluginId.trim()
        ? payload.pluginId.trim()
        : null;
    return {
      type: 'anix:refresh-status',
      pluginId,
    };
  }

  if (type === 'anix:event') {
    const name = typeof payload.name === 'string' ? payload.name.trim() : '';
    if (!name || name.length > 120) return null;
    return {
      type: 'anix:event',
      name,
      payload: payload.payload ?? null,
    };
  }

  return null;
}
