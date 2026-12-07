import type {
  ContextBreakdownDto,
  CreateSessionRequest,
  DiffResponse,
  ExternalSessionDto,
  HiveSendResponse,
  HiveStatusResponse,
  HostInfo,
  SessionListItem,
  SessionSnapshot,
  UploadedMediaDto,
  WalTreeResponse,
} from './types';

function getAuthToken(): string | null {
  const params = new URLSearchParams(window.location.search);
  const queryToken = params.get('token');
  if (queryToken) {
    localStorage.setItem('anix.token', queryToken);
    return queryToken;
  }
  return localStorage.getItem('anix.token');
}

function authHeaders(extra?: Record<string, string>): Record<string, string> {
  const headers: Record<string, string> = { ...extra };
  const token = getAuthToken();
  if (token) {
    headers['Authorization'] = `Bearer ${token}`;
  }
  return headers;
}

async function requestJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    ...init,
    headers: authHeaders(init?.headers as Record<string, string> | undefined),
  });
  if (!res.ok) {
    let msg = `${res.status} ${res.statusText}`;
    try {
      const body = (await res.json()) as { error?: string };
      if (body.error) msg = body.error;
    } catch {
      const text = await res.text().catch(() => '');
      if (text) msg = text;
    }
    throw new Error(msg);
  }
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

export function buildWsUrl(): string {
  const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
  const token = getAuthToken();
  const qs = token ? `?token=${encodeURIComponent(token)}` : '';
  return `${proto}//${window.location.host}/ws${qs}`;
}

export function fetchHost(): Promise<HostInfo> {
  return requestJson<HostInfo>('/api/host');
}

export function fetchSessions(): Promise<SessionListItem[]> {
  return requestJson<SessionListItem[]>('/api/sessions');
}

export function fetchExternalSessions(): Promise<ExternalSessionDto[]> {
  return requestJson<ExternalSessionDto[]>('/api/external-sessions');
}

export function createSession(req: CreateSessionRequest): Promise<SessionSnapshot> {
  return requestJson<SessionSnapshot>('/api/sessions', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
}

export function deleteSession(sessionId: string): Promise<void> {
  return requestJson<void>(`/api/sessions/${encodeURIComponent(sessionId)}`, {
    method: 'DELETE',
  });
}

export function fetchWalTree(sessionId: string, limit = 200): Promise<WalTreeResponse> {
  return requestJson<WalTreeResponse>(
    `/api/sessions/${encodeURIComponent(sessionId)}/tree?limit=${limit}`,
  );
}

export function fetchContext(sessionId: string): Promise<ContextBreakdownDto> {
  return requestJson<ContextBreakdownDto>(
    `/api/sessions/${encodeURIComponent(sessionId)}/context`,
  );
}

export function fetchDiff(sessionId?: string): Promise<DiffResponse> {
  const qs = sessionId ? `?session_id=${encodeURIComponent(sessionId)}` : '';
  return requestJson<DiffResponse>(`/api/diff${qs}`);
}

export function fetchWorkspaceFiles(sessionId?: string, query = ''): Promise<string[]> {
  const params = new URLSearchParams();
  if (sessionId) params.set('session_id', sessionId);
  if (query) params.set('q', query);
  const qs = params.toString();
  return requestJson<string[]>(`/api/files${qs ? `?${qs}` : ''}`);
}

export async function uploadMedia(file: File): Promise<UploadedMediaDto> {
  const form = new FormData();
  form.append('file', file, file.name || 'image.png');
  return requestJson<UploadedMediaDto>('/api/media', {
    method: 'POST',
    body: form,
  });
}

export function fetchHiveStatus(): Promise<HiveStatusResponse> {
  return requestJson<HiveStatusResponse>('/api/hive/status');
}

export function sendHiveMessage(
  target: string,
  message: string,
  wait = true,
  timeoutSec = 15,
): Promise<HiveSendResponse> {
  return requestJson<HiveSendResponse>('/api/hive/send', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ target, message, wait, timeout_sec: timeoutSec }),
  });
}
