/**
 * Safe `localStorage` helpers that degrade gracefully in private browsing, SSR/test runtimes,
 * and restricted embedded WebViews where `localStorage` throws on access or quota exhaustion.
 */
export function readStorageString(key: string): string | null {
  try {
    if (typeof localStorage === 'undefined') return null;
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

export function writeStorageString(key: string, value: string): void {
  try {
    if (typeof localStorage === 'undefined') return;
    localStorage.setItem(key, value);
  } catch {
    // Ignore storage quota or sandbox restrictions.
  }
}

export function readStorageJson<T>(key: string, fallback: T): T {
  const raw = readStorageString(key);
  if (!raw) return fallback;
  try {
    return JSON.parse(raw) as T;
  } catch {
    return fallback;
  }
}

export function writeStorageJson(key: string, value: unknown): void {
  try {
    writeStorageString(key, JSON.stringify(value));
  } catch {
    // Ignore non-serializable payloads.
  }
}
