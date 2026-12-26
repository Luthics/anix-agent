/**
 * VS Code-style host theme injection for same-origin POSIX plugin iframes.
 *
 * Instead of exposing internal host stylesheets as a public API, the Workbench host
 * actively injects:
 * 1. Theme attributes & classes (`data-theme`, `data-anix-theme`, `anix-dark`/`anix-light`,
 *    and native `color-scheme`) directly onto the plugin iframe's `<html>` element.
 * 2. A small, stable, public set of semantic `--anix-*` CSS custom properties read dynamically
 *    from the active host theme.
 * 3. A zero-specificity (`:where(...)`) base stylesheet so plain HTML elements (`html`, `body`,
 *    `div`, text, links, inputs, scrollbars) look native immediately while Tailwind/React/custom
 *    plugin CSS overrides effortlessly (opt out via `<meta name="anix-theme-base" content="none">`).
 */

export type EffectiveTheme = 'dark' | 'light';

export const PLUGIN_BASE_STYLE_ID = 'anix-plugin-base-theme';

interface TokenBinding {
  publicVar: `--anix-${string}`;
  hostVar: string;
  fallbackDark: string;
  fallbackLight: string;
}

export const PLUGIN_THEME_BINDINGS: readonly TokenBinding[] = [
  {
    publicVar: '--anix-bg',
    hostVar: '--anix-alias-bg-base',
    fallbackDark: '#151517',
    fallbackLight: '#ffffff',
  },
  {
    publicVar: '--anix-bg-subtle',
    hostVar: '--anix-specific-sidebar-fill',
    fallbackDark: '#1b1b1c',
    fallbackLight: '#f9fafb',
  },
  {
    publicVar: '--anix-surface',
    hostVar: '--anix-alias-bg-layer-1',
    fallbackDark: '#232324',
    fallbackLight: '#ffffff',
  },
  {
    publicVar: '--anix-surface-elevated',
    hostVar: '--anix-alias-bg-layer-2',
    fallbackDark: '#2c2c2e',
    fallbackLight: '#f5f6f7',
  },
  {
    publicVar: '--anix-surface-hover',
    hostVar: '--anix-alias-interactive-bg-hover',
    fallbackDark: 'rgba(255, 255, 255, 0.08)',
    fallbackLight: 'rgba(38, 49, 72, 0.06)',
  },
  {
    publicVar: '--anix-surface-active',
    hostVar: '--anix-alias-interactive-bg-active',
    fallbackDark: 'rgba(255, 255, 255, 0.14)',
    fallbackLight: 'rgba(38, 49, 72, 0.1)',
  },
  {
    publicVar: '--anix-border',
    hostVar: '--anix-alias-border-l2',
    fallbackDark: 'rgba(255, 255, 255, 0.12)',
    fallbackLight: 'rgba(0, 0, 0, 0.1)',
  },
  {
    publicVar: '--anix-border-subtle',
    hostVar: '--anix-alias-border-l1',
    fallbackDark: 'rgba(255, 255, 255, 0.06)',
    fallbackLight: 'rgba(0, 0, 0, 0.04)',
  },
  {
    publicVar: '--anix-border-strong',
    hostVar: '--anix-alias-border-l4',
    fallbackDark: 'rgba(255, 255, 255, 0.2)',
    fallbackLight: 'rgba(0, 0, 0, 0.16)',
  },
  {
    publicVar: '--anix-text',
    hostVar: '--anix-alias-label-primary',
    fallbackDark: '#f9fafb',
    fallbackLight: '#0f1115',
  },
  {
    publicVar: '--anix-text-secondary',
    hostVar: '--anix-alias-label-secondary',
    fallbackDark: '#cfd3d6',
    fallbackLight: '#61666b',
  },
  {
    publicVar: '--anix-text-muted',
    hostVar: '--anix-alias-label-tertiary',
    fallbackDark: '#adb2b8',
    fallbackLight: '#81858c',
  },
  {
    publicVar: '--anix-accent',
    hostVar: '--anix-alias-state-business-primary',
    fallbackDark: '#7aaaff',
    fallbackLight: '#4176e6',
  },
  {
    publicVar: '--anix-accent-soft',
    hostVar: '--anix-alias-state-business-tertiary',
    fallbackDark: '#34415b',
    fallbackLight: '#e4edfd',
  },
  {
    publicVar: '--anix-success',
    hostVar: '--anix-alias-state-success-primary',
    fallbackDark: '#4ed17e',
    fallbackLight: '#22c55e',
  },
  {
    publicVar: '--anix-warn',
    hostVar: '--anix-alias-state-warn-primary',
    fallbackDark: '#f59e0b',
    fallbackLight: '#f59e0b',
  },
  {
    publicVar: '--anix-danger',
    hostVar: '--anix-alias-state-error-primary',
    fallbackDark: '#f25a5a',
    fallbackLight: '#ec1313',
  },
  {
    publicVar: '--anix-font',
    hostVar: '--anix-font-family',
    fallbackDark: "-apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif",
    fallbackLight: "-apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif",
  },
  {
    publicVar: '--anix-font-mono',
    hostVar: '--anix-font-family-code',
    fallbackDark: "ui-monospace, 'SF Mono', Menlo, Consolas, monospace",
    fallbackLight: "ui-monospace, 'SF Mono', Menlo, Consolas, monospace",
  },
  {
    publicVar: '--anix-radius-sm',
    hostVar: '--anix-radius-sm',
    fallbackDark: '8px',
    fallbackLight: '8px',
  },
  {
    publicVar: '--anix-radius-md',
    hostVar: '--anix-radius-md',
    fallbackDark: '12px',
    fallbackLight: '12px',
  },
  {
    publicVar: '--anix-radius-lg',
    hostVar: '--anix-radius-lg',
    fallbackDark: '16px',
    fallbackLight: '16px',
  },
];

/**
 * Zero-specificity (`:where(...)`) VS Code-like base styles injected into plugin iframes.
 * Gives plain HTML/divs native Anix theme defaults out of the box while allowing any plugin
 * stylesheet (Tailwind, React UI libraries, custom CSS) to override effortlessly.
 */
export const PLUGIN_BASE_STYLESHEET = [
  ':where(*, *::before, *::after) { box-sizing: border-box; }',
  ':where(html, body) {',
  '  margin: 0;',
  '  background: var(--anix-bg);',
  '  color: var(--anix-text);',
  '  font-family: var(--anix-font);',
  '  font-size: 13.5px;',
  '  line-height: 1.5;',
  '  -webkit-font-smoothing: antialiased;',
  '}',
  ':where(a) { color: var(--anix-accent); text-decoration: none; }',
  ':where(a:hover) { text-decoration: underline; }',
  ':where(code, pre, kbd) { font-family: var(--anix-font-mono); }',
  ':where(button, input, textarea, select) { font: inherit; color: inherit; }',
  ':where(hr) { border: 0; border-top: 1px solid var(--anix-border); }',
  ':where(::-webkit-scrollbar) { width: 8px; height: 8px; }',
  ':where(::-webkit-scrollbar-track) { background: transparent; }',
  ':where(::-webkit-scrollbar-thumb) { background: var(--anix-border-strong); border-radius: 999px; }',
].join('\n');

/** Detect active Workbench theme from host `document.body[data-anix-dark]`. */
export function detectHostTheme(doc: Document = document): EffectiveTheme {
  return doc.body?.hasAttribute('data-anix-dark') ? 'dark' : 'light';
}

/** Snapshot the 22 public semantic `--anix-*` variables from the host's live computed styles. */
export function readHostPluginThemeTokens(
  theme: EffectiveTheme,
  readVar?: (name: string) => string,
): Record<string, string> {
  const getter =
    readVar ??
    ((name: string) => {
      if (typeof window === 'undefined' || !document.body) return '';
      return window.getComputedStyle(document.body).getPropertyValue(name).trim();
    });
  const tokens: Record<string, string> = {};
  for (const item of PLUGIN_THEME_BINDINGS) {
    const live = getter(item.hostVar).trim();
    tokens[item.publicVar] = live || (theme === 'dark' ? item.fallbackDark : item.fallbackLight);
  }
  return tokens;
}

/**
 * Mapping from public semantic color theme keys (used by JSON theme packs & plugins)
 * onto the host Workbench CSS custom properties on `document.body`.
 */
const HOST_THEME_CSS_TARGETS: Readonly<Record<string, readonly string[]>> = {
  bg: [
    '--anix-alias-bg-base',
    '--anix-alias-bg-canvas',
    '--anix-alias-bg-layer-0',
    '--anix-alias-bg-primary',
  ],
  'bg-subtle': ['--anix-specific-sidebar-fill'],
  surface: [
    '--anix-alias-bg-layer-1',
    '--anix-alias-bg-secondary',
    '--anix-alias-bg-surface-1',
  ],
  'surface-elevated': [
    '--anix-alias-bg-layer-2',
    '--anix-alias-bg-layer-3',
    '--anix-specific-bubble',
    '--anix-specific-input-major',
    '--anix-alias-button-elevated-fill',
    '--anix-alias-button-floating-fill',
  ],
  'surface-hover': ['--anix-alias-interactive-bg-hover'],
  'surface-active': [
    '--anix-alias-interactive-bg-active',
    '--anix-specific-sidebar-nav-item-active',
  ],
  border: ['--anix-alias-border-l2', '--anix-alias-border-primary'],
  'border-subtle': ['--anix-alias-border-l1', '--anix-alias-border-subtle'],
  'border-strong': [
    '--anix-alias-border-l3',
    '--anix-alias-border-l4',
    '--anix-elevation-stroke-color',
  ],
  text: ['--anix-alias-label-primary', '--anix-alias-label-primary-bluish'],
  'text-secondary': ['--anix-alias-label-secondary'],
  'text-muted': ['--anix-alias-label-tertiary', '--anix-alias-label-caption'],
  accent: [
    '--anix-alias-state-business-primary',
    '--anix-alias-accent-primary',
    '--anix-alias-state-info-primary',
    '--anix-alias-link',
    '--anix-alias-button-info-fill',
  ],
  'accent-soft': ['--anix-alias-state-business-tertiary'],
  success: ['--anix-alias-state-success-primary'],
  warn: ['--anix-alias-state-warn-primary', '--anix-alias-state-warning-primary'],
  danger: ['--anix-alias-state-error-primary', '--anix-alias-state-error-secondary'],
  font: ['--anix-font-family'],
  'font-mono': ['--anix-font-family-code', '--anix-font-mono'],
  'radius-sm': ['--anix-radius-sm'],
  'radius-md': ['--anix-radius-md'],
  'radius-lg': ['--anix-radius-lg'],
};

const ALL_HOST_THEME_VARS: readonly string[] = Array.from(
  new Set(Object.values(HOST_THEME_CSS_TARGETS).flat()),
);

/**
 * Apply (or clear when `tokens == null`) a VS Code-style JSON semantic color theme onto
 * `document.body` and update `data-anix-theme-id` so every open plugin iframe re-skins live.
 */
export function applyHostColorTheme(
  tokens: Record<string, string> | null,
  themeId: string,
  doc: Document = document,
): void {
  const body = doc.body;
  if (!body) return;

  for (const cssVar of ALL_HOST_THEME_VARS) {
    body.style.removeProperty(cssVar);
  }
  if (tokens) {
    for (const [rawKey, val] of Object.entries(tokens)) {
      const key = rawKey.trim().toLowerCase().replace(/^--anix-/, '');
      const targets = HOST_THEME_CSS_TARGETS[key];
      if (!targets || typeof val !== 'string' || !val.trim()) continue;
      for (const cssVar of targets) {
        body.style.setProperty(cssVar, val.trim());
      }
    }
  }
  body.setAttribute('data-anix-theme-id', themeId);
}

/** Return true when `theme` can be applied in the given `dark` or `light` mode. */
export function themeSupportsMode(
  theme: { base: 'dark' | 'light' | 'both' | 'common' },
  mode: EffectiveTheme,
): boolean {
  return theme.base === mode || theme.base === 'both' || theme.base === 'common';
}

/** Resolve the effective semantic token map for `theme` in `mode` (`common + dark|light`). */
export function resolveThemeTokensForMode(
  theme: {
    base: 'dark' | 'light' | 'both' | 'common';
    tokens: Record<string, string>;
    dark_tokens?: Record<string, string>;
    light_tokens?: Record<string, string>;
  },
  mode: EffectiveTheme,
): Record<string, string> {
  if (theme.base === 'both') {
    const modeTokens = mode === 'dark' ? theme.dark_tokens : theme.light_tokens;
    return {
      ...(theme.tokens ?? {}),
      ...(modeTokens ?? {}),
    };
  }
  return theme.tokens ?? {};
}

/** Generate a starter JSON theme template (`both` adaptive dark+light, or single-mode). */
export function buildColorThemeTemplateJson(base: EffectiveTheme | 'both' = 'both'): string {
  if (base === 'both') {
    const common: Record<string, string> = {};
    const dark: Record<string, string> = {};
    const light: Record<string, string> = {};
    for (const item of PLUGIN_THEME_BINDINGS) {
      const shortKey = item.publicVar.replace(/^--anix-/, '');
      if (item.fallbackDark === item.fallbackLight) {
        common[shortKey] = item.fallbackDark;
      } else {
        dark[shortKey] = item.fallbackDark;
        light[shortKey] = item.fallbackLight;
      }
    }
    return JSON.stringify(
      {
        label: 'My Adaptive Theme',
        base: 'both',
        common,
        dark,
        light,
      },
      null,
      2,
    );
  }
  const tokens: Record<string, string> = {};
  for (const item of PLUGIN_THEME_BINDINGS) {
    const shortKey = item.publicVar.replace(/^--anix-/, '');
    tokens[shortKey] = base === 'dark' ? item.fallbackDark : item.fallbackLight;
  }
  return JSON.stringify(
    {
      label: base === 'dark' ? 'My Dark Theme' : 'My Light Theme',
      base,
      tokens,
    },
    null,
    2,
  );
}

/**
 * Inject theme markers, `--anix-*` semantic variables, and the zero-specificity base stylesheet
 * directly into a same-origin plugin iframe document.
 */
export function injectThemeIntoPluginDocument(
  doc: Document,
  theme: EffectiveTheme,
  tokens: Record<string, string>,
): void {
  const root = doc.documentElement;
  if (!root) return;

  root.setAttribute('data-theme', theme);
  root.setAttribute('data-anix-theme', theme);
  root.classList.toggle('anix-dark', theme === 'dark');
  root.classList.toggle('anix-light', theme === 'light');
  root.style.colorScheme = theme;

  for (const [key, val] of Object.entries(tokens)) {
    root.style.setProperty(key, val);
  }

  const optOutMeta = doc.querySelector('meta[name="anix-theme-base"]');
  const optOut = optOutMeta?.getAttribute('content')?.trim().toLowerCase() === 'none';
  const existing = doc.getElementById(PLUGIN_BASE_STYLE_ID);
  if (optOut) {
    existing?.remove();
    return;
  }
  if (!existing && doc.head) {
    const style = doc.createElement('style');
    style.id = PLUGIN_BASE_STYLE_ID;
    style.textContent = PLUGIN_BASE_STYLESHEET;
    doc.head.insertBefore(style, doc.head.firstChild);
  }
}
