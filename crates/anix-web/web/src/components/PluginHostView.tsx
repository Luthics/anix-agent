import { useCallback, useEffect, useRef, useState } from 'react';
import { Menu, Puzzle, RefreshCw } from 'lucide-react';
import { useI18n } from '../lib/i18n';
import type { InstalledPluginDto } from '../types';

interface PluginHostViewProps {
  pluginId: string;
  plugin: InstalledPluginDto | null;
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  onRefreshPlugins: () => void;
  onOpenSession?: (hostNodeId: string | null, sessionId: string) => void;
  onComposePrompt?: (text: string) => void;
  onToast?: (text: string, kind?: 'info' | 'error' | 'success') => void;
}

function detectEffectiveTheme(): 'dark' | 'light' {
  return document.body.hasAttribute('data-ds-dark-theme') ? 'dark' : 'light';
}

export function PluginHostView({
  pluginId,
  plugin,
  isMobile,
  onOpenMobileMenu,
  onRefreshPlugins,
  onOpenSession,
  onComposePrompt,
  onToast,
}: PluginHostViewProps) {
  const { t, resolvedLocale: locale } = useI18n();
  const iframeRef = useRef<HTMLIFrameElement | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);

  const postHostContext = useCallback(() => {
    const win = iframeRef.current?.contentWindow;
    if (!win || !plugin) return;
    win.postMessage(
      {
        type: 'anix:host-context',
        theme: detectEffectiveTheme(),
        locale,
        isMobile,
        pluginId: plugin.id,
        namespaces: plugin.namespaces,
      },
      window.location.origin,
    );
  }, [locale, isMobile, plugin]);

  // Propagate live theme toggles (`body[data-ds-dark-theme]`) and locale changes into the plugin iframe.
  useEffect(() => {
    postHostContext();
    const obs = new MutationObserver(() => postHostContext());
    obs.observe(document.body, { attributes: true, attributeFilter: ['data-ds-dark-theme'] });
    return () => obs.disconnect();
  }, [postHostContext]);

  // Safe same-origin bridge from plugin UI to Workbench host.
  useEffect(() => {
    const onMsg = (ev: MessageEvent) => {
      if (ev.origin !== window.location.origin) return;
      if (iframeRef.current && ev.source !== iframeRef.current.contentWindow) return;
      const data = ev.data;
      if (!data || typeof data !== 'object') return;
      const type = (data as { type?: unknown }).type;
      if (type === 'anix:ready') {
        postHostContext();
      } else if (type === 'anix:toast') {
        const text = typeof data.text === 'string' ? data.text : '';
        const kind =
          data.kind === 'error' || data.kind === 'success' || data.kind === 'info'
            ? data.kind
            : 'info';
        if (text) onToast?.(text, kind);
      } else if (type === 'anix:open-session' && typeof data.sessionId === 'string') {
        const nodeId = typeof data.nodeId === 'string' ? data.nodeId : null;
        onOpenSession?.(nodeId, data.sessionId);
      } else if (type === 'anix:compose' && typeof data.text === 'string') {
        if (data.text.trim()) onComposePrompt?.(data.text);
      } else if (type === 'anix:open-mobile-menu') {
        onOpenMobileMenu();
      }
    };
    window.addEventListener('message', onMsg);
    return () => window.removeEventListener('message', onMsg);
  }, [onComposePrompt, onOpenMobileMenu, onOpenSession, onToast, postHostContext]);

  if (!plugin || !plugin.has_ui || !plugin.entry) {
    return (
      <div className="anix-plugin-empty-wrap">
        {isMobile && (
          <div className="anix-plugin-mobile-bar">
            <button
              type="button"
              className="anix-icon-btn"
              onClick={onOpenMobileMenu}
              aria-label="Open menu"
            >
              <Menu size={18} />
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

  const entryPath = plugin.entry
    .split('/')
    .map((seg) => encodeURIComponent(seg))
    .join('/');
  const src = `/plugins/${encodeURIComponent(plugin.id)}/${entryPath}?v=${encodeURIComponent(plugin.version)}&r=${reloadNonce}`;

  return (
    <div className="anix-plugin-host">
      {isMobile && (
        <div className="anix-plugin-mobile-bar">
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onOpenMobileMenu}
            aria-label="Open menu"
          >
            <Menu size={18} />
          </button>
          <span className="anix-plugin-mobile-title">{plugin.name}</span>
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
        key={`${plugin.id}:${reloadNonce}`}
        className="anix-plugin-iframe"
        src={src}
        title={plugin.name}
        onLoad={postHostContext}
      />
    </div>
  );
}
