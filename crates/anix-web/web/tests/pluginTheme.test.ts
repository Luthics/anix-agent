import { describe, expect, test } from 'bun:test';
import {
  PLUGIN_BASE_STYLESHEET,
  PLUGIN_BASE_STYLE_ID,
  PLUGIN_THEME_BINDINGS,
  applyHostColorTheme,
  buildColorThemeTemplateJson,
  injectThemeIntoPluginDocument,
  readHostPluginThemeTokens,
  resolveThemeTokensForMode,
  themeSupportsMode,
} from '../src/lib/pluginTheme';

describe('pluginTheme VS Code-like host injection', () => {
  test('readHostPluginThemeTokens maps live host vars and falls back cleanly by theme', () => {
    const darkTokens = readHostPluginThemeTokens('dark', (v) =>
      v === '--anix-alias-bg-base' ? '#101114' : '',
    );
    expect(darkTokens['--anix-bg']).toBe('#101114');
    expect(darkTokens['--anix-text']).toBe('#f9fafb');
    expect(Object.keys(darkTokens).length).toBe(PLUGIN_THEME_BINDINGS.length);

    const lightTokens = readHostPluginThemeTokens('light', () => '');
    expect(lightTokens['--anix-bg']).toBe('#ffffff');
    expect(lightTokens['--anix-text']).toBe('#0f1115');
  });

  test('base stylesheet uses zero-specificity :where() selectors only', () => {
    for (const line of PLUGIN_BASE_STYLESHEET.split('\n')) {
      const trimmed = line.trim();
      if (trimmed.endsWith('{')) {
        expect(trimmed.startsWith(':where(')).toBe(true);
      }
    }
  });

  test('injectThemeIntoPluginDocument sets theme markers, tokens, base style, and respects opt-out', () => {
    const attrs = new Map<string, string>();
    const classes = new Set<string>();
    const props = new Map<string, string>();
    const headChildren: Array<{ id: string; textContent: string }> = [];
    let optOut = false;

    const fakeDoc = {
      documentElement: {
        setAttribute: (k: string, v: string) => attrs.set(k, v),
        classList: {
          toggle: (name: string, force: boolean) => {
            if (force) classes.add(name);
            else classes.delete(name);
          },
        },
        style: {
          colorScheme: '',
          setProperty: (k: string, v: string) => props.set(k, v),
        },
      },
      head: {
        get firstChild() {
          return headChildren[0] ?? null;
        },
        insertBefore: (el: { id: string; textContent: string }) => {
          headChildren.unshift(el);
        },
      },
      querySelector: (sel: string) =>
        sel.includes('anix-theme-base') && optOut
          ? { getAttribute: () => 'none' }
          : null,
      getElementById: (id: string) => {
        const found = headChildren.find((c) => c.id === id);
        return found
          ? {
              ...found,
              remove: () => {
                const idx = headChildren.findIndex((c) => c.id === id);
                if (idx >= 0) headChildren.splice(idx, 1);
              },
            }
          : null;
      },
      createElement: () => ({ id: '', textContent: '' }),
    } as unknown as Document;

    const tokens = readHostPluginThemeTokens('dark', () => '');
    injectThemeIntoPluginDocument(fakeDoc, 'dark', tokens);
    expect(attrs.get('data-theme')).toBe('dark');
    expect(attrs.get('data-anix-theme')).toBe('dark');
    expect(classes.has('anix-dark')).toBe(true);
    expect(classes.has('anix-light')).toBe(false);
    expect(fakeDoc.documentElement.style.colorScheme).toBe('dark');
    expect(props.get('--anix-bg')).toBe('#151517');
    expect(headChildren.length).toBe(1);
    expect(headChildren[0].id).toBe(PLUGIN_BASE_STYLE_ID);

    // Calling again does not duplicate the base style tag; switching theme flips classes.
    injectThemeIntoPluginDocument(fakeDoc, 'light', readHostPluginThemeTokens('light', () => ''));
    expect(headChildren.length).toBe(1);
    expect(attrs.get('data-theme')).toBe('light');
    expect(classes.has('anix-light')).toBe(true);
    expect(classes.has('anix-dark')).toBe(false);

    // Opt-out meta removes base stylesheet while preserving theme tokens & attributes.
    optOut = true;
    injectThemeIntoPluginDocument(fakeDoc, 'dark', tokens);
    expect(headChildren.length).toBe(0);
    expect(attrs.get('data-theme')).toBe('dark');
    expect(props.get('--anix-bg')).toBe('#151517');
  });

  test('applyHostColorTheme updates host CSS vars and clears cleanly back to default', () => {
    const props = new Map<string, string>();
    const attrs = new Map<string, string>();
    const fakeHostDoc = {
      body: {
        style: {
          setProperty: (k: string, v: string) => props.set(k, v),
          removeProperty: (k: string) => props.delete(k),
        },
        setAttribute: (k: string, v: string) => attrs.set(k, v),
      },
    } as unknown as Document;

    applyHostColorTheme(
      { bg: '#1a1b26', accent: '#7aa2f7', 'bg-subtle': '#16161e' },
      'plugin:tokyo:tokyo-night',
      fakeHostDoc,
    );
    expect(attrs.get('data-anix-theme-id')).toBe('plugin:tokyo:tokyo-night');
    expect(props.get('--anix-alias-bg-base')).toBe('#1a1b26');
    expect(props.get('--anix-alias-state-business-primary')).toBe('#7aa2f7');
    expect(props.get('--anix-specific-sidebar-fill')).toBe('#16161e');

    applyHostColorTheme(null, 'default-dark', fakeHostDoc);
    expect(attrs.get('data-anix-theme-id')).toBe('default-dark');
    expect(props.size).toBe(0);

    const parsed = JSON.parse(buildColorThemeTemplateJson('both'));
    expect(parsed.base).toBe('both');
    expect(parsed.dark.bg).toBe('#151517');
    expect(parsed.light.bg).toBe('#ffffff');
    expect(parsed.common['radius-md']).toBe('12px');

    const adaptive = {
      base: 'both' as const,
      tokens: { 'radius-md': '10px', accent: '#6366f1' },
      dark_tokens: { bg: '#101114' },
      light_tokens: { bg: '#ffffff', accent: '#4f46e5' },
    };
    expect(themeSupportsMode(adaptive, 'dark')).toBe(true);
    expect(themeSupportsMode(adaptive, 'light')).toBe(true);
    expect(resolveThemeTokensForMode(adaptive, 'dark')).toEqual({
      'radius-md': '10px',
      accent: '#6366f1',
      bg: '#101114',
    });
    expect(resolveThemeTokensForMode(adaptive, 'light')).toEqual({
      'radius-md': '10px',
      accent: '#4f46e5',
      bg: '#ffffff',
    });

    const commonOnly = { base: 'common' as const, tokens: { accent: '#6366f1' } };
    expect(themeSupportsMode(commonOnly, 'dark')).toBe(true);
    expect(themeSupportsMode(commonOnly, 'light')).toBe(true);
  });
});
