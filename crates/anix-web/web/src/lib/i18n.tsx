import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react';
import {
  deleteLocalePack as apiDeleteLocalePack,
  fetchLocalePack,
  fetchLocales,
  uploadLocalePack,
} from '../api';
import { EN_MESSAGES, type MsgKey } from './locales/en';
import { readStorageString, writeStorageJson, writeStorageString } from './storage';
import type { LocalePackDto, LocaleSummaryDto } from '../types';

const PREF_LOCALE_KEY = 'anix.locale.pref.v1';
const LAST_RESOLVED_KEY = 'anix.locale.last_resolved.v1';
const CACHE_PACK_PREFIX = 'anix.locale.pack.v1.';

export type MessageVars = Record<string, string | number>;

/** Format a message string by replacing `{var}` placeholders as plain text. */
export function formatMessage(template: string, vars?: MessageVars): string {
  if (!vars) return template;
  return template.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, name: string) => {
    const val = vars[name];
    return val === undefined || val === null ? match : String(val);
  });
}

/** Validate and normalize a user-supplied locale pack JSON (either structured or bare key map). */
export function parseLocalePackJson(raw: string, fallbackCode?: string): LocalePackDto {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (err) {
    throw new Error(`Invalid JSON: ${err instanceof Error ? err.message : String(err)}`);
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new Error('Locale pack must be a JSON object');
  }
  const obj = parsed as Record<string, unknown>;
  const hasEnvelope =
    obj.messages !== undefined &&
    typeof obj.messages === 'object' &&
    obj.messages !== null &&
    !Array.isArray(obj.messages);

  const rawCode =
    (typeof obj.code === 'string' && obj.code.trim()) || (fallbackCode ?? '').trim();
  if (!rawCode || !/^[A-Za-z0-9][A-Za-z0-9_-]{0,31}$/.test(rawCode)) {
    throw new Error('Locale code must be 1..32 ASCII letters, digits, `-`, or `_` (e.g. `zh-CN`)');
  }
  if (rawCode.toLowerCase() === 'en' || rawCode.toLowerCase() === 'auto') {
    throw new Error('`en` and `auto` are built-in and cannot be overwritten');
  }

  const rawName =
    hasEnvelope && typeof obj.name === 'string' && obj.name.trim() ? obj.name.trim() : rawCode;
  const rawVersion =
    hasEnvelope && typeof obj.version === 'number' && Number.isFinite(obj.version) && obj.version > 0
      ? Math.floor(obj.version)
      : 1;
  const srcMap = (hasEnvelope ? obj.messages : obj) as Record<string, unknown>;
  const messages: Record<string, string> = {};
  for (const [k, v] of Object.entries(srcMap)) {
    const key = k.trim();
    if (!key || key.startsWith('_')) continue;
    if (typeof v === 'string') {
      messages[key] = v;
    }
  }
  if (Object.keys(messages).length === 0) {
    throw new Error('Locale pack contains no string messages');
  }
  return {
    code: rawCode,
    name: rawName.slice(0, 64),
    version: rawVersion,
    messages,
  };
}

/** Pick the best installed external locale pack for browser preferences (`navigator.languages`). */
export function resolveAutoLocale(
  browserLangs: readonly string[],
  installed: readonly Pick<LocaleSummaryDto, 'code'>[],
): string {
  if (installed.length === 0) return 'en';
  const byLower = new Map<string, string>();
  const byBase = new Map<string, string>();
  for (const item of installed) {
    const low = item.code.toLowerCase();
    byLower.set(low, item.code);
    const base = low.split(/[-_]/)[0] || low;
    if (!byBase.has(base)) byBase.set(base, item.code);
  }
  for (const lang of browserLangs) {
    const norm = lang.trim().toLowerCase().replace('_', '-');
    if (!norm) continue;
    if (norm === 'en' || norm.startsWith('en-')) return 'en';
    const exact = byLower.get(norm);
    if (exact) return exact;
    const base = norm.split('-')[0] || norm;
    const prefix = byBase.get(base);
    if (prefix) return prefix;
  }
  return 'en';
}

function readCachedPack(code: string): LocalePackDto | null {
  if (!code || code === 'en' || code === 'auto') return null;
  const raw = readStorageString(`${CACHE_PACK_PREFIX}${code}`);
  if (!raw) return null;
  try {
    return parseLocalePackJson(raw, code);
  } catch {
    return null;
  }
}

function writeCachedPack(pack: LocalePackDto): void {
  writeStorageJson(`${CACHE_PACK_PREFIX}${pack.code}`, pack);
}

function removeCachedPack(code: string): void {
  try {
    window.localStorage.removeItem(`${CACHE_PACK_PREFIX}${code}`);
  } catch {
    // ignore restricted storage
  }
}

function readSavedLocalePref(): string {
  const saved = readStorageString(PREF_LOCALE_KEY)?.trim();
  return saved && saved.length <= 32 ? saved : 'auto';
}

function getBrowserLanguages(): readonly string[] {
  if (typeof navigator === 'undefined') return [];
  if (Array.isArray(navigator.languages) && navigator.languages.length > 0) {
    return navigator.languages;
  }
  return navigator.language ? [navigator.language] : [];
}

export interface I18nContextValue {
  /** User preference: `'auto'`, `'en'`, or an external locale code (e.g. `'zh-CN'`). */
  localePref: string;
  /** Active resolved locale code (`'en'` or loaded external pack code). */
  resolvedLocale: string;
  /** Installed external locale packs discovered on the local host. */
  availableLocales: LocaleSummaryDto[];
  /** On-disk directory reported by the server (`<config_dir>/locales`). */
  localesDir: string | null;
  loading: boolean;
  totalKeyCount: number;
  setLocalePref: (next: string) => void;
  refreshLocales: () => Promise<LocaleSummaryDto[]>;
  importLocaleJson: (raw: string, fallbackCode?: string) => Promise<LocalePackDto>;
  removeLocale: (code: string) => Promise<void>;
  buildEnglishTemplateJson: () => string;
  t: (key: MsgKey, vars?: MessageVars) => string;
}

const DEFAULT_CTX: I18nContextValue = {
  localePref: 'en',
  resolvedLocale: 'en',
  availableLocales: [],
  localesDir: null,
  loading: false,
  totalKeyCount: Object.keys(EN_MESSAGES).length,
  setLocalePref: () => {},
  refreshLocales: async () => [],
  importLocaleJson: async (raw, code) => parseLocalePackJson(raw, code),
  removeLocale: async () => {},
  buildEnglishTemplateJson: () => '',
  t: (key, vars) => formatMessage(EN_MESSAGES[key], vars),
};

const I18nContext = createContext<I18nContextValue>(DEFAULT_CTX);

export function I18nProvider({ children }: { children: ReactNode }) {
  const [localePref, setLocalePrefState] = useState<string>(() => readSavedLocalePref());
  const [availableLocales, setAvailableLocales] = useState<LocaleSummaryDto[]>([]);
  const [localesDir, setLocalesDir] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);

  // Zero-FOUC initial pack hydration from localStorage for both explicit and last-resolved `auto`.
  const [activePack, setActivePack] = useState<LocalePackDto | null>(() => {
    const pref = readSavedLocalePref();
    if (pref === 'en') return null;
    const code = pref === 'auto' ? (readStorageString(LAST_RESOLVED_KEY)?.trim() ?? '') : pref;
    return code && code !== 'en' ? readCachedPack(code) : null;
  });

  const setLocalePref = useCallback((next: string) => {
    const clean = next.trim() || 'auto';
    setLocalePrefState(clean);
    writeStorageString(PREF_LOCALE_KEY, clean);
    if (clean === 'en') {
      setActivePack(null);
    } else if (clean !== 'auto') {
      const cached = readCachedPack(clean);
      if (cached) setActivePack(cached);
    }
  }, []);

  const refreshLocales = useCallback(async (): Promise<LocaleSummaryDto[]> => {
    try {
      const res = await fetchLocales();
      const list = Array.isArray(res.locales) ? res.locales : [];
      setAvailableLocales(list);
      setLocalesDir(res.locales_dir || null);
      return list;
    } catch {
      return [];
    }
  }, []);

  useEffect(() => {
    void refreshLocales();
  }, [refreshLocales]);

  const targetCode = useMemo(() => {
    if (localePref === 'en') return 'en';
    if (localePref === 'auto') {
      return resolveAutoLocale(getBrowserLanguages(), availableLocales);
    }
    return localePref;
  }, [localePref, availableLocales]);

  useEffect(() => {
    if (targetCode === 'en') {
      setActivePack(null);
      writeStorageString(LAST_RESOLVED_KEY, 'en');
      if (typeof document !== 'undefined') document.documentElement.lang = 'en';
      return;
    }
    if (typeof document !== 'undefined') document.documentElement.lang = targetCode;

    const cached = readCachedPack(targetCode);
    if (cached) setActivePack(cached);

    let cancelled = false;
    setLoading(true);
    fetchLocalePack(targetCode)
      .then((pack) => {
        if (cancelled) return;
        setActivePack(pack);
        writeCachedPack(pack);
        writeStorageString(LAST_RESOLVED_KEY, pack.code);
      })
      .catch(() => {
        if (cancelled) return;
        // Keep cached pack offline if available; otherwise degrade smoothly to built-in English.
        if (!cached) setActivePack(null);
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [targetCode]);

  const importLocaleJson = useCallback(
    async (raw: string, fallbackCode?: string): Promise<LocalePackDto> => {
      const pack = parseLocalePackJson(raw, fallbackCode);
      await uploadLocalePack(pack.code, pack);
      writeCachedPack(pack);
      setActivePack(pack);
      setLocalePrefState(pack.code);
      writeStorageString(PREF_LOCALE_KEY, pack.code);
      await refreshLocales();
      return pack;
    },
    [refreshLocales],
  );

  const removeLocale = useCallback(
    async (code: string): Promise<void> => {
      await apiDeleteLocalePack(code);
      removeCachedPack(code);
      if (localePref === code || activePack?.code === code) {
        setActivePack(null);
        setLocalePrefState('en');
        writeStorageString(PREF_LOCALE_KEY, 'en');
      }
      await refreshLocales();
    },
    [activePack?.code, localePref, refreshLocales],
  );

  const buildEnglishTemplateJson = useCallback(() => {
    const template: LocalePackDto = {
      code: 'en',
      name: 'English',
      version: 1,
      messages: { ...EN_MESSAGES },
    };
    return `${JSON.stringify(template, null, 2)}\n`;
  }, []);

  const resolvedLocale = activePack?.code ?? 'en';

  const t = useCallback(
    (key: MsgKey, vars?: MessageVars): string => {
      const raw = activePack?.messages?.[key] ?? EN_MESSAGES[key];
      return formatMessage(raw, vars);
    },
    [activePack],
  );

  const value = useMemo<I18nContextValue>(
    () => ({
      localePref,
      resolvedLocale,
      availableLocales,
      localesDir,
      loading,
      totalKeyCount: Object.keys(EN_MESSAGES).length,
      setLocalePref,
      refreshLocales,
      importLocaleJson,
      removeLocale,
      buildEnglishTemplateJson,
      t,
    }),
    [
      localePref,
      resolvedLocale,
      availableLocales,
      localesDir,
      loading,
      setLocalePref,
      refreshLocales,
      importLocaleJson,
      removeLocale,
      buildEnglishTemplateJson,
      t,
    ],
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}

export function useI18n(): I18nContextValue {
  return useContext(I18nContext);
}
