import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ArrowLeft, Puzzle, RefreshCw } from 'lucide-react';
import { useI18n } from '../lib/i18n';
import {
  sanitizePluginAttentionMessage,
  type PluginDynamicAttention,
} from '../lib/attentionTargets';
import {
  broadcastPluginEvent,
  parsePluginBridgeMessage,
  registerPluginFrame,
  type PluginComposeMode,
} from '../lib/pluginBridge';
import {
  detectHostTheme,
  injectThemeIntoPluginDocument,
  readHostPluginThemeTokens,
} from '../lib/pluginTheme';
import type {
  InstalledPluginDto,
  PluginBadgeDto,
  PluginNotifyDto,
} from '../types';

export interface PluginNavigateTarget {
  view: 'chat' | 'bots' | 'schedules' | 'hive' | 'workflows' | 'tasks' | 'usage' | 'plugin';
  botId?: string | null;
  pluginId?: string | null;
  menuId?: string | null;
  subpath?: string | null;
}

export interface PluginRecentPayload {
  pluginId: string;
  menuId?: string | null;
  subpath?: string | null;
  label: string;
  icon?: string | null;
  subtitle?: string;
}

export interface PluginCreateSessionPayload {
  nodeId?: string | null;
  cwd?: string;
  title?: string;
  acpProfile?: string;
  prompt?: string;
}

interface PluginHostViewProps {
  pluginId: string;
  menuId?: string | null;
  subpath?: string | null;
  plugin: InstalledPluginDto | null;
  activeNodeId?: string | null;
  activeSessionId?: string | null;
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  onRefreshPlugins: () => void;
  onOpenSession?: (hostNodeId: string | null, sessionId: string) => void;
  onCreateSession?: (payload: PluginCreateSessionPayload) => void;
  onComposePrompt?: (text: string, opts?: { mode?: PluginComposeMode; mediaIds?: string[] }) => void;
  onSetSubpath?: (subpath: string | null) => void;
  onBadge?: (pluginId: string, menuId: string | null, badge: PluginBadgeDto | null) => void;
  onNotify?: (pluginId: string, notify: PluginNotifyDto) => void;
  onNavigate?: (target: PluginNavigateTarget) => void;
  onNavigatePath?: (path: string) => void;
  onRefreshStatusBar?: (pluginId?: string | null) => void;
  onRecent?: (item: PluginRecentPayload) => void;
  /** Report dynamic plugin attention context from `anix:attention` postMessage. */
  onAttentionContext?: (ctx: PluginDynamicAttention | null) => void;
  /** Keep-alive activity callback invoked by passive same-origin iframe interaction listeners. */
  onPluginActivity?: (opts: { isTyping: boolean }) => void;
  onToast?: (text: string, kind?: 'info' | 'error' | 'success') => void;
}

function isEditableIframeElement(el: Element | null): boolean {
  if (!el) return false;
  const tag = el.tagName;
  if (tag === 'TEXTAREA' || tag === 'INPUT') return true;
  return (el as HTMLElement).isContentEditable === true;
}

export function PluginHostView({
  pluginId,
  menuId = null,
  subpath = null,
  plugin,
  activeNodeId = null,
  activeSessionId = null,
  isMobile,
  onOpenMobileMenu,
  onRefreshPlugins,
  onOpenSession,
  onCreateSession,
  onComposePrompt,
  onSetSubpath,
  onBadge,
  onNotify,
  onNavigate,
  onNavigatePath,
  onRefreshStatusBar,
  onRecent,
  onAttentionContext,
  onPluginActivity,
  onToast,
}: PluginHostViewProps) {
  const { t, resolvedLocale: locale } = useI18n();
  const iframeRef = useRef<HTMLIFrameElement | null>(null);
  const iframeActivityCleanupRef = useRef<(() => void) | null>(null);
  const onPluginActivityRef = useRef(onPluginActivity);
  onPluginActivityRef.current = onPluginActivity;
  const [reloadNonce, setReloadNonce] = useState(0);

  const resolvedView = useMemo(() => {
    if (!plugin || !plugin.has_ui) return null;
    const menus = Array.isArray(plugin.menus) && plugin.menus.length > 0 ? plugin.menus : null;
    if (menus) {
      const activeMenu = (menuId ? menus.find((m) => m.id === menuId) : null) ?? menus[0];
      return {
        entry: activeMenu.entry,
        menuId: activeMenu.id,
        menuRoute: activeMenu.route ?? activeMenu.id,
        title: activeMenu.label || plugin.name,
        effectiveSubpath: subpath ?? null,
      };
    }
    if (!plugin.entry) return null;
    // For single-entry plugins, allow `/p/<pluginId>/<rest...>` deep links.
    const combinedSubpath =
      menuId && subpath ? `${menuId}/${subpath}` : menuId || subpath || null;
    return {
      entry: plugin.entry,
      menuId: null,
      menuRoute: null,
      title: plugin.name,
      effectiveSubpath: combinedSubpath,
    };
  }, [plugin, menuId, subpath]);

  // Freeze initial menu/subpath/theme per iframe instance so in-SPA menu switches and live
  // dark/light theme toggles push over DOM injection + `postMessage` without mutating `iframe.src`
  // or busting browser HTTP caches.
  const iframeKey = resolvedView
    ? `${plugin?.id ?? pluginId}:${resolvedView.entry}:${reloadNonce}`
    : `${pluginId}:empty`;
  const initialQueryRef = useRef<{
    key: string;
    menuId: string | null;
    subpath: string | null;
    theme: 'dark' | 'light';
  }>({
    key: '',
    menuId: null,
    subpath: null,
    theme: 'dark',
  });
  if (initialQueryRef.current.key !== iframeKey) {
    initialQueryRef.current = {
      key: iframeKey,
      menuId: resolvedView?.menuId ?? null,
      subpath: resolvedView?.effectiveSubpath ?? null,
      theme: detectHostTheme(),
    };
  }

  const postHostContext = useCallback(() => {
    const iframe = iframeRef.current;
    const win = iframe?.contentWindow;
    if (!win || !plugin || !resolvedView) return;
    const theme = detectHostTheme();
    const themeTokens = readHostPluginThemeTokens(theme);
    try {
      const doc = iframe?.contentDocument;
      if (doc && doc.documentElement) {
        injectThemeIntoPluginDocument(doc, theme, themeTokens);
      }
    } catch {
      // Ignore cross-origin frame access errors if any.
    }
    win.postMessage(
      {
        type: 'anix:host-context',
        theme,
        themeTokens,
        locale,
        isMobile,
        pluginId: plugin.id,
        menuId: resolvedView.menuId,
        menuRoute: resolvedView.menuRoute,
        subpath: resolvedView.effectiveSubpath,
        namespaces: plugin.namespaces,
        activeNodeId,
        activeSessionId,
      },
      window.location.origin,
    );
  }, [activeNodeId, activeSessionId, isMobile, locale, plugin, resolvedView]);

  // Clear stale dynamic plugin attention whenever switching plugin/menu or unmounting.
  useEffect(() => {
    onAttentionContext?.(null);
    return () => {
      onAttentionContext?.(null);
      iframeActivityCleanupRef.current?.();
      iframeActivityCleanupRef.current = null;
    };
  }, [pluginId, menuId, onAttentionContext]);

  // Attach passive interaction keep-alive listeners to the same-origin plugin iframe document
  // so focused reading/scrolling/typing inside any plugin never triggers the 75s idle timeout.
  const bindIframeActivityListeners = useCallback(() => {
    iframeActivityCleanupRef.current?.();
    iframeActivityCleanupRef.current = null;

    const iframe = iframeRef.current;
    if (!iframe) return;
    let doc: Document | null = null;
    try {
      doc = iframe.contentDocument;
    } catch {
      return;
    }
    if (!doc) return;

    let lastPingMs = 0;
    const PING_THROTTLE_MS = 1_500;
    const ping = (isTyping: boolean, force = false) => {
      const now = Date.now();
      if (!force && !isTyping && now - lastPingMs < PING_THROTTLE_MS) return;
      lastPingMs = now;
      onPluginActivityRef.current?.({ isTyping });
    };

    const onPointer = () => ping(false);
    const onScrollOrWheel = () => ping(false);
    const onKeydown = () => {
      const typing = isEditableIframeElement(doc?.activeElement ?? null);
      ping(typing, typing);
    };

    try {
      doc.addEventListener('pointerdown', onPointer, { passive: true });
      doc.addEventListener('touchstart', onPointer, { passive: true });
      doc.addEventListener('wheel', onScrollOrWheel, { passive: true });
      doc.addEventListener('scroll', onScrollOrWheel, { passive: true, capture: true });
      doc.addEventListener('keydown', onKeydown, { passive: true });
      iframeActivityCleanupRef.current = () => {
        try {
          doc?.removeEventListener('pointerdown', onPointer);
          doc?.removeEventListener('touchstart', onPointer);
          doc?.removeEventListener('wheel', onScrollOrWheel);
          doc?.removeEventListener('scroll', onScrollOrWheel, true);
          doc?.removeEventListener('keydown', onKeydown);
        } catch {
          // Ignore detached iframe document errors.
        }
      };
    } catch {
      // Ignore cross-origin or detached document errors.
    }
  }, []);

  const handleIframeLoad = useCallback(() => {
    postHostContext();
    bindIframeActivityListeners();
  }, [postHostContext, bindIframeActivityListeners]);
  // Propagate live theme toggles (`body[data-anix-dark]` & `data-anix-theme-id`), locale, and route/menu changes.
  useEffect(() => {
    postHostContext();
    const obs = new MutationObserver(() => postHostContext());
    obs.observe(document.body, {
      attributes: true,
      attributeFilter: ['data-anix-dark', 'data-anix-theme-id'],
    });
    return () => obs.disconnect();
  }, [postHostContext]);

  // Register live iframe in centralized pluginBridge registry (zero DOM scanning).
  const frameId = `host_view:${iframeKey}`;
  useEffect(() => {
    const el = iframeRef.current;
    if (!el || !plugin) return;
    return registerPluginFrame({
      frameId,
      pluginId: plugin.id,
      kind: 'host_view',
      iframe: el,
    });
  }, [frameId, plugin]);

  // Safe same-origin bridge from plugin UI to Workbench host.
  useEffect(() => {
    const onMsg = (ev: MessageEvent) => {
      if (ev.origin !== window.location.origin) return;
      if (iframeRef.current && ev.source !== iframeRef.current.contentWindow) return;
      const data = ev.data;
      if (!data || typeof data !== 'object') return;
      const payload = data as Record<string, unknown>;
      const type = payload.type;

      const parsed = parsePluginBridgeMessage(payload, {
        pluginId: plugin?.id ?? pluginId,
        allowAutoSend: false,
      });
      if (parsed) {
        if (parsed.type === 'anix:ready') {
          postHostContext();
          return;
        }
        if (parsed.type === 'anix:toast') {
          const kind =
            parsed.tone === 'error'
              ? 'error'
              : parsed.tone === 'success'
                ? 'success'
                : 'info';
          onToast?.(parsed.message, kind);
          return;
        }
        if (parsed.type === 'anix:compose') {
          onComposePrompt?.(parsed.text, {
            mode: parsed.mode,
            mediaIds: parsed.mediaIds,
          });
          return;
        }
        if (parsed.type === 'anix:refresh-status') {
          onRefreshStatusBar?.(parsed.pluginId);
          return;
        }
        if (parsed.type === 'anix:event') {
          broadcastPluginEvent(parsed.name, parsed.payload, { excludeFrameId: frameId });
          return;
        }
        if (parsed.type === 'anix:navigate') {
          if (parsed.path) {
            onNavigatePath?.(parsed.path);
          } else if (parsed.view) {
            onNavigate?.({
              view: parsed.view,
              botId: parsed.botId ?? null,
              pluginId: parsed.pluginId ?? null,
              menuId: parsed.menuId ?? null,
              subpath: parsed.subpath ?? null,
            });
          }
          return;
        }
      }

      if (type === 'anix:open-session' && typeof payload.sessionId === 'string') {
        const nodeId = typeof payload.nodeId === 'string' ? payload.nodeId : null;
        onOpenSession?.(nodeId, payload.sessionId);
      } else if (type === 'anix:create-session') {
        onCreateSession?.({
          nodeId: typeof payload.nodeId === 'string' ? payload.nodeId : null,
          cwd: typeof payload.cwd === 'string' ? payload.cwd : undefined,
          title: typeof payload.title === 'string' ? payload.title : undefined,
          acpProfile: typeof payload.acpProfile === 'string' ? payload.acpProfile : undefined,
          prompt: typeof payload.prompt === 'string' ? payload.prompt : undefined,
        });
      } else if (type === 'anix:open-mobile-menu') {
        onOpenMobileMenu();
      } else if (type === 'anix:set-path') {
        const rawSub = typeof payload.subpath === 'string' ? payload.subpath.trim() : '';
        const cleanSub = rawSub.replace(/^\/+/, '');
        if (!cleanSub.includes('..')) {
          onSetSubpath?.(cleanSub || null);
        }
      } else if (type === 'anix:badge' && plugin) {
        const targetMenuId =
          typeof payload.menuId === 'string'
            ? payload.menuId
            : (resolvedView?.menuId ?? null);
        const count =
          typeof payload.count === 'number' && Number.isFinite(payload.count)
            ? Math.max(0, Math.floor(payload.count))
            : null;
        const dot = payload.dot === true;
        const label = typeof payload.label === 'string' ? payload.label : null;
        const tone = typeof payload.tone === 'string' ? payload.tone : null;
        const active = (count !== null && count > 0) || dot || Boolean(label?.trim());
        onBadge?.(plugin.id, targetMenuId, active ? { count, dot, tone, label } : null);
      } else if (type === 'anix:notify' && plugin && typeof payload.title === 'string') {
        const title = payload.title.trim();
        if (title) {
          onNotify?.(plugin.id, {
            plugin_id: plugin.id,
            title,
            body: typeof payload.body === 'string' ? payload.body : null,
            menu_id:
              typeof payload.menuId === 'string'
                ? payload.menuId
                : typeof payload.menu_id === 'string'
                  ? payload.menu_id
                  : (resolvedView?.menuId ?? null),
            subpath: typeof payload.subpath === 'string' ? payload.subpath : null,
            tone: typeof payload.tone === 'string' ? payload.tone : null,
          });
        }
      } else if (type === 'anix:recent' && plugin && typeof payload.label === 'string') {
        const label = payload.label.trim();
        if (label) {
          onRecent?.({
            pluginId: plugin.id,
            menuId:
              typeof payload.menuId === 'string'
                ? payload.menuId
                : typeof payload.menu_id === 'string'
                  ? payload.menu_id
                  : (resolvedView?.menuId ?? null),
            subpath: typeof payload.subpath === 'string' ? payload.subpath : null,
            label,
            icon: typeof payload.icon === 'string' ? payload.icon : (plugin.icon ?? null),
            subtitle: typeof payload.subtitle === 'string' ? payload.subtitle : undefined,
          });
        }
      } else if (type === 'anix:attention' && plugin) {
        const sanitized = sanitizePluginAttentionMessage(payload);
        onAttentionContext?.({
          pluginId: plugin.id,
          menuId: resolvedView?.menuId ?? null,
          ...sanitized,
        });
      }
    };
    window.addEventListener('message', onMsg);
    return () => window.removeEventListener('message', onMsg);
  }, [
    frameId,
    onAttentionContext,
    onBadge,
    onComposePrompt,
    onCreateSession,
    onNavigate,
    onNavigatePath,
    onNotify,
    onOpenMobileMenu,
    onOpenSession,
    onRecent,
    onRefreshStatusBar,
    onSetSubpath,
    onToast,
    plugin,
    pluginId,
    postHostContext,
    resolvedView?.menuId,
  ]);

  if (!plugin || !resolvedView) {
    return (
      <div className="anix-plugin-empty-wrap">
        {isMobile && (
          <div className="anix-plugin-mobile-bar">
            <button
              type="button"
              className="anix-mobile-back-btn"
              onClick={onOpenMobileMenu}
              aria-label={t('mobile.back')}
            >
              <ArrowLeft size={18} />
              <span>{t('mobile.back')}</span>
            </button>
            <span className="anix-plugin-mobile-title">{pluginId}</span>
          </div>
        )}
        <div className="anix-plugin-empty-card">
          <div className="anix-plugin-empty-icon">
            <Puzzle size={22} />
          </div>
          <h3>{t('plugins.not_found', { id: pluginId })}</h3>
          <p>{t('plugins.not_found_desc', { id: pluginId })}</p>
          <button type="button" className="anix-plugin-reload-btn" onClick={onRefreshPlugins}>
            <RefreshCw size={13} />
            <span>{t('plugins.reload')}</span>
          </button>
        </div>
      </div>
    );
  }

  const entryPath = resolvedView.entry
    .split('/')
    .map((seg) => encodeURIComponent(seg))
    .join('/');
  const qs = new URLSearchParams();
  qs.set('v', plugin.version);
  if (reloadNonce > 0) {
    qs.set('r', String(reloadNonce));
  }
  qs.set('theme', initialQueryRef.current.theme);
  if (initialQueryRef.current.menuId) {
    qs.set('menu', initialQueryRef.current.menuId);
  }
  if (initialQueryRef.current.subpath) {
    qs.set('subpath', initialQueryRef.current.subpath);
  }
  const src = `/plugins/${encodeURIComponent(plugin.id)}/${entryPath}?${qs.toString()}`;

  return (
    <div className="anix-plugin-host">
      {isMobile && (
        <div className="anix-plugin-mobile-bar">
          <button
            type="button"
            className="anix-mobile-back-btn"
            onClick={onOpenMobileMenu}
            aria-label={t('mobile.back')}
          >
            <ArrowLeft size={18} />
            <span>{t('mobile.back')}</span>
          </button>
          <span className="anix-plugin-mobile-title">{resolvedView.title}</span>
          <button
            type="button"
            className="anix-icon-btn"
            title={t('plugins.reload')}
            onClick={() => setReloadNonce((n) => n + 1)}
          >
            <RefreshCw size={14} />
          </button>
        </div>
      )}
      <iframe
        ref={iframeRef}
        key={iframeKey}
        className="anix-plugin-iframe"
        src={src}
        title={resolvedView.title}
        onLoad={handleIframeLoad}
      />
    </div>
  );
}
