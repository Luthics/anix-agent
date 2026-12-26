import { KNOWN_ACP_PROFILE_IDS } from './acpProfiles';

const LEGACY_PROFILE_TAG_RE = new RegExp(
  `^\\[(?:${KNOWN_ACP_PROFILE_IDS.join('|')}|gemini|sub)\\]\\s*`,
  'i',
);

export function fmtTokens(n: number | undefined | null): string {
  if (!n || n <= 0) return '0';
  if (n >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(2)}B`;
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

export function fmtCost(usd: number | undefined | null): string {
  if (usd == null || !Number.isFinite(usd) || usd <= 0) return '';
  if (usd < 0.001) return `<$0.001`;
  if (usd < 0.01) return `$${usd.toFixed(4)}`;
  return `$${usd.toFixed(3)}`;
}

export function fmtDuration(ms: number | undefined | null): string {
  if (ms == null || ms < 0) return '';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const m = Math.floor(ms / 60_000);
  const s = Math.round((ms % 60_000) / 1000);
  return `${m}m${s}s`;
}

export function fmtRelativeTime(iso: string | undefined | null): string {
  if (!iso) return '';
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return '';
  const diffSec = Math.max(0, Math.floor((Date.now() - ts) / 1000));
  if (diffSec < 45) return 'just now';
  const min = Math.floor(diffSec / 60);
  if (min < 60) return `${min}m`;
  const hr = Math.floor(min / 60);
  if (hr < 24) return `${hr}h`;
  const day = Math.floor(hr / 24);
  if (day < 30) return `${day}d`;
  return new Date(ts).toLocaleDateString(undefined, { month: 'short', day: 'numeric' });
}

export function shortPath(path: string | undefined | null): string {
  if (!path) return '';
  const homeMatch = path.match(/^\/(?:Users|home)\/[^/]+(\/.*)?$/);
  const compact = homeMatch ? `~${homeMatch[1] || ''}` : path;
  const parts = compact.split('/').filter(Boolean);
  if (parts.length <= 3) return compact;
  return `${parts[0]}/…/${parts.slice(-2).join('/')}`;
}

export function shortModelLabel(provider: string | undefined | null, model: string | undefined | null): string {
  const m = (model || '').trim();
  if (!m) {
    if (provider && provider.startsWith('acp:')) return provider.slice(4);
    return 'default';
  }
  const slash = m.lastIndexOf('/');
  return slash >= 0 ? m.slice(slash + 1) : m;
}

export function folderBaseName(path: string | undefined | null, fallback = 'Workspace'): string {
  if (!path) return fallback;
  const parts = path.replace(/[\\/]+$/, '').split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || path || fallback;
}

export function fmtBytes(bytes: number, mbDecimals = 1): string {
  if (!Number.isFinite(bytes)) return String(bytes);
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(mbDecimals)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function fmtRssKb(kb: number | undefined | null): string {
  if (!kb || !Number.isFinite(kb) || kb <= 0) return '0 B';
  return fmtBytes(kb * 1024);
}

export function cleanSessionTitle(raw: string, fallback = 'New session'): string {
  return (
    raw
      .replace(/^\[acp:[^\]]+\]\s*/i, '')
      .replace(LEGACY_PROFILE_TAG_RE, '')
      .trim() || fallback
  );
}

/**
 * Defense-in-depth preview sanitizer so older remote nodes never leak raw Markdown links or
 * table pipes into sidebar / command-palette preview snippets.
 */
export function cleanPreviewText(raw?: string | null): string | null {
  if (!raw) return null;
  let text = raw
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/\*\*|__|~~|`/g, '');
  const tableStart = text.search(/\s\|\s[^|]+\s\|/);
  if (tableStart > 20) {
    text = `${text.slice(0, tableStart).trimEnd()}…`;
  } else if (text.includes('|')) {
    text = text
      .replace(/\|[-:\s|]+\|/g, ' ')
      .replace(/\s*\|\s*/g, ' · ')
      .trim()
      .replace(/^·\s*|\s*·$/g, '');
  }
  const collapsed = text.replace(/\s+/g, ' ').trim();
  return collapsed || null;
}

export function fmtLatency(ms: number | undefined | null): string {
  if (ms == null || !Number.isFinite(ms)) return '';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  return `${(ms / 1000).toFixed(2)}s`;
}

export function fmtClock(tsMs: number | undefined | null): string {
  if (!tsMs) return '';
  return new Date(tsMs).toLocaleTimeString([], { hour12: false });
}

export function fmtDurationCompact(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return String(ms);
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const sec = Math.floor(ms / 1000);
  if (sec < 60) return `${(ms / 1000).toFixed(1)}s`;
  const min = Math.floor(sec / 60);
  const remS = sec % 60;
  if (min < 60) return remS > 0 ? `${min}m ${remS}s` : `${min}m`;
  const hr = Math.floor(min / 60);
  const remM = min % 60;
  return remM > 0 ? `${hr}h ${remM}m` : `${hr}h`;
}

export function fmtUptime(ms: number | null | undefined): string {
  if (ms == null) return '-';
  const secs = Math.floor(ms / 1000);
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `${mins}m ${secs % 60}s`;
  const hrs = Math.floor(mins / 60);
  return `${hrs}h ${mins % 60}m`;
}

export function splitDelimitedList(raw: string): string[] {
  return raw
    .split(/[\n,]/)
    .map((s) => s.trim())
    .filter(Boolean);
}

export function getErrorMessage(err: unknown, fallback = 'Unknown error'): string {
  if (err instanceof Error && err.message) return err.message;
  if (typeof err === 'string' && err.trim()) return err;
  return fallback;
}
