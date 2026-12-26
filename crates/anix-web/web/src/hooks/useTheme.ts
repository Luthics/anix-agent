import { useCallback, useEffect, useMemo, useState } from 'react';
import { deleteUserTheme, fetchThemes, saveUserTheme } from '../api';
import {
  applyHostColorTheme,
  buildColorThemeTemplateJson,
  resolveThemeTokensForMode,
  themeSupportsMode,
} from '../lib/pluginTheme';
import { readStorageString, writeStorageString } from '../lib/storage';
import type { ColorThemeDto } from '../types';

export type ThemePref = 'system' | 'dark' | 'light';

export const DEFAULT_DARK_THEME_ID = 'default-dark';
export const DEFAULT_LIGHT_THEME_ID = 'default-light';

const STORAGE_MODE_KEY = 'anix.theme';
const STORAGE_DARK_ID_KEY = 'anix.theme.dark';
const STORAGE_LIGHT_ID_KEY = 'anix.theme.light';

function resolveTheme(pref: ThemePref): 'dark' | 'light' {
  if (pref === 'dark' || pref === 'light') return pref;
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

export function useTheme(enabled = true) {
  const [pref, setPrefState] = useState<ThemePref>(() => {
    const saved = readStorageString(STORAGE_MODE_KEY);
    if (saved === 'dark' || saved === 'light' || saved === 'system') return saved;
    return 'system';
  });

  const [darkThemeId, setDarkThemeIdState] = useState<string>(
    () => readStorageString(STORAGE_DARK_ID_KEY) || DEFAULT_DARK_THEME_ID,
  );
  const [lightThemeId, setLightThemeIdState] = useState<string>(
    () => readStorageString(STORAGE_LIGHT_ID_KEY) || DEFAULT_LIGHT_THEME_ID,
  );

  const [availableThemes, setAvailableThemes] = useState<ColorThemeDto[]>([]);
  const [themesDir, setThemesDir] = useState<string>('');
  const [themesLoading, setThemesLoading] = useState<boolean>(false);
  const [resolved, setResolved] = useState<'dark' | 'light'>(() => resolveTheme(pref));

  const refreshThemes = useCallback(async () => {
    if (!enabled) return;
    setThemesLoading(true);
    try {
      const res = await fetchThemes();
      setAvailableThemes(res.themes ?? []);
      setThemesDir(res.themes_dir ?? '');
    } catch {
      // Older daemon without /api/themes: keep built-in default dark/light cleanly.
    } finally {
      setThemesLoading(false);
    }
  }, [enabled]);

  useEffect(() => {
    if (enabled) {
      void refreshThemes();
    }
  }, [enabled, refreshThemes]);

  // Apply base dark/light appearance mode on `<html>` + `<body>`.
  useEffect(() => {
    const apply = () => {
      const next = resolveTheme(pref);
      setResolved(next);
      document.documentElement.dataset.theme = next;
      if (next === 'dark') {
        document.body.setAttribute('data-anix-dark', '');
      } else {
        document.body.removeAttribute('data-anix-dark');
      }
    };
    apply();
    if (pref !== 'system') return;
    const mq = window.matchMedia('(prefers-color-scheme: dark)');
    mq.addEventListener('change', apply);
    return () => mq.removeEventListener('change', apply);
  }, [pref]);

  const activeTheme = useMemo(() => {
    const wantedId = resolved === 'dark' ? darkThemeId : lightThemeId;
    if (wantedId === DEFAULT_DARK_THEME_ID || wantedId === DEFAULT_LIGHT_THEME_ID) {
      return null;
    }
    return availableThemes.find((t) => t.id === wantedId && themeSupportsMode(t, resolved)) ?? null;
  }, [availableThemes, darkThemeId, lightThemeId, resolved]);

  const activeThemeId = activeTheme
    ? activeTheme.id
    : resolved === 'dark'
      ? DEFAULT_DARK_THEME_ID
      : DEFAULT_LIGHT_THEME_ID;

  // Apply semantic JSON token overrides (or clear back to built-in default) onto `document.body`.
  useEffect(() => {
    const tokens = activeTheme ? resolveThemeTokensForMode(activeTheme, resolved) : null;
    applyHostColorTheme(tokens, activeThemeId);
  }, [activeTheme, activeThemeId, resolved]);

  const setPref = useCallback((next: ThemePref) => {
    writeStorageString(STORAGE_MODE_KEY, next);
    setPrefState(next);
  }, []);

  const setDarkThemeId = useCallback((id: string) => {
    const clean = id.trim() || DEFAULT_DARK_THEME_ID;
    writeStorageString(STORAGE_DARK_ID_KEY, clean);
    setDarkThemeIdState(clean);
  }, []);

  const setLightThemeId = useCallback((id: string) => {
    const clean = id.trim() || DEFAULT_LIGHT_THEME_ID;
    writeStorageString(STORAGE_LIGHT_ID_KEY, clean);
    setLightThemeIdState(clean);
  }, []);

  const importThemeJson = useCallback(
    async (rawJson: string, fallbackSlug?: string): Promise<ColorThemeDto> => {
      let slug = (fallbackSlug || '').trim().toLowerCase().replace(/[^a-z0-9._-]+/g, '-');
      try {
        const parsed = JSON.parse(rawJson) as { id?: unknown; slug?: unknown; label?: unknown };
        const candidate =
          typeof parsed.slug === 'string'
            ? parsed.slug
            : typeof parsed.id === 'string'
              ? parsed.id
              : typeof parsed.label === 'string'
                ? parsed.label
                : '';
        if (!slug && candidate) {
          slug = candidate
            .trim()
            .toLowerCase()
            .replace(/^user:/, '')
            .replace(/[^a-z0-9._-]+/g, '-')
            .replace(/^[^a-z0-9]+|[^a-z0-9]+$/g, '');
        }
      } catch {
        // Backend validation returns a descriptive JSON parse error.
      }
      if (!slug) slug = 'custom-theme';
      slug = slug.slice(0, 32).replace(/^[^a-z0-9]+/, '') || 'custom-theme';
      const res = await saveUserTheme(slug, rawJson);
      await refreshThemes();
      if (res.theme.base === 'both' || res.theme.base === 'common') {
        setDarkThemeId(res.theme.id);
        setLightThemeId(res.theme.id);
      } else if (res.theme.base === 'dark') {
        setDarkThemeId(res.theme.id);
      } else {
        setLightThemeId(res.theme.id);
      }
      return res.theme;
    },
    [refreshThemes, setDarkThemeId, setLightThemeId],
  );

  const removeTheme = useCallback(
    async (theme: ColorThemeDto): Promise<void> => {
      await deleteUserTheme(theme.slug);
      if (darkThemeId === theme.id) {
        setDarkThemeId(DEFAULT_DARK_THEME_ID);
      }
      if (lightThemeId === theme.id) {
        setLightThemeId(DEFAULT_LIGHT_THEME_ID);
      }
      await refreshThemes();
    },
    [darkThemeId, lightThemeId, refreshThemes, setDarkThemeId, setLightThemeId],
  );

  return {
    pref,
    resolved,
    setPref,
    darkThemeId,
    lightThemeId,
    activeThemeId,
    availableThemes,
    themesDir,
    themesLoading,
    setDarkThemeId,
    setLightThemeId,
    refreshThemes,
    importThemeJson,
    removeTheme,
    buildThemeTemplateJson: buildColorThemeTemplateJson,
  };
}
