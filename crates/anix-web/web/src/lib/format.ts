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

function parseModelTuple(raw: string): [string, string] | null {
  if (!raw.startsWith('[') || !raw.endsWith(']')) return null;
  try {
    const arr = JSON.parse(raw);
    if (
      Array.isArray(arr) &&
      arr.length >= 2 &&
      typeof arr[0] === 'string' &&
      typeof arr[arr.length - 1] === 'string'
    ) {
      return [arr[0], arr[arr.length - 1]];
    }
  } catch {
    // not a JSON tuple
  }
  return null;
}

export function formatModelOptionLabel(model: string): string {
  const m = model.trim();
  const tuple = parseModelTuple(m);
  if (tuple) return `${tuple[0]}/${tuple[1]}`;
  return m;
}

export function shortModelLabel(provider: string | undefined | null, model: string | undefined | null): string {
  const m = (model || '').trim();
  if (!m) {
    if (provider && provider.startsWith('acp:')) return provider.slice(4);
    return 'default';
  }
  const tuple = parseModelTuple(m);
  if (tuple) return tuple[1];
  const slash = m.lastIndexOf('/');
  return slash >= 0 ? m.slice(slash + 1) : m;
}

export function folderBaseName(path: string | undefined | null, fallback = 'Workspace'): string {
  if (!path) return fallback;
  const parts = path.replace(/[\\/]+$/, '').split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || path || fallback;
}

export function cleanSessionTitle(raw: string): string {
  return (
    raw
      .replace(/^\[acp:[^\]]+\]\s*/, '')
      .replace(/^\[(agy|claude|codex|dsh|sub)\]\s*/i, '')
      .trim() || 'New session'
  );
}
