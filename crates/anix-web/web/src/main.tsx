import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { App } from './App';
import { I18nProvider } from './lib/i18n';
import './styles/tokens.css';
import './styles/app.css';

const UI_RELOAD_GUARD_KEY = 'anix.ui.reloadedBuild';

function isUserActivelyComposing(): boolean {
  const el = document.activeElement;
  if (el instanceof HTMLTextAreaElement || el instanceof HTMLInputElement) {
    return el.value.trim().length > 0;
  }
  const composers = document.querySelectorAll<HTMLTextAreaElement>('textarea.anix-composer-input');
  for (const ta of composers) {
    if (ta.value.trim().length > 0) return true;
  }
  return false;
}

function reloadForUiBuild(nextBuild: string): void {
  try {
    if (window.sessionStorage.getItem(UI_RELOAD_GUARD_KEY) === nextBuild) return;
    window.sessionStorage.setItem(UI_RELOAD_GUARD_KEY, nextBuild);
  } catch {
    // ignore storage errors in restricted webviews
  }
  // Hard-reload bypassing any stale mobile browser memory/bfcache entry.
  window.location.reload();
}

function currentDomUiBuild(): string | null {
  const scripts = document.querySelectorAll<HTMLScriptElement>('script[type="module"][src]');
  for (const s of scripts) {
    const src = s.getAttribute('src') || '';
    const m = src.match(/\/assets\/(index-[A-Za-z0-9_-]+\.js)/);
    if (m?.[1]) return m[1];
  }
  return null;
}

function setupAutoUiUpdater(): void {
  let bootBuild: string | null = currentDomUiBuild();
  let pendingBuild: string | null = null;
  let lastCheckAt = 0;

  // Recover immediately if a lazy-loaded Vite chunk was evicted by a newer server deploy.
  window.addEventListener('vite:preloadError', (ev) => {
    ev.preventDefault();
    reloadForUiBuild(`chunk-${Date.now()}`);
  });

  const maybeApplyPending = () => {
    if (!pendingBuild) return;
    if (!isUserActivelyComposing()) {
      reloadForUiBuild(pendingBuild);
    }
  };

  const checkForUpdate = async (force = false) => {
    const now = Date.now();
    if (!force && now - lastCheckAt < 15_000) return;
    lastCheckAt = now;
    try {
      const res = await fetch(`/api/auth/status?_t=${now}`, {
        credentials: 'same-origin',
        cache: 'no-store',
      });
      if (!res.ok) return;
      const data = (await res.json()) as { ui_build?: string };
      const remoteBuild = typeof data.ui_build === 'string' && data.ui_build ? data.ui_build : null;
      if (!remoteBuild) return;
      if (bootBuild === null) {
        bootBuild = remoteBuild;
        return;
      }
      if (remoteBuild !== bootBuild) {
        pendingBuild = remoteBuild;
        maybeApplyPending();
      }
    } catch {
      // ignore transient network errors on wake
    }
  };

  void checkForUpdate(true);
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible') {
      void checkForUpdate(false);
      maybeApplyPending();
    }
  });
  window.addEventListener('pageshow', (ev) => {
    if (ev.persisted) {
      void checkForUpdate(true);
    }
  });
  window.addEventListener('online', () => {
    void checkForUpdate(false);
  });
  window.setInterval(() => {
    if (document.visibilityState === 'visible') {
      if (pendingBuild) {
        maybeApplyPending();
      } else {
        void checkForUpdate(false);
      }
    }
  }, 60_000);
  // If an update is waiting for the user to finish typing a prompt, apply promptly once sent.
  window.setInterval(() => {
    if (pendingBuild && document.visibilityState === 'visible') {
      maybeApplyPending();
    }
  }, 3_000);
}

setupAutoUiUpdater();

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <I18nProvider>
      <App />
    </I18nProvider>
  </StrictMode>,
);
