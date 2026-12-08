import type {
  ContextBreakdownDto,
  CreateSessionRequest,
  DiffResponse,
  ExternalSessionDto,
  GlobalMeshView,
  HiveInviteResponse,
  HiveSendResponse,
  HiveStatusResponse,
  HostInfo,
  SessionListItem,
  SessionSnapshot,
  UploadedMediaDto,
  WalTreeResponse,
} from './types';

let activeApiNodeId: string | null = null;

export function setActiveApiNode(nodeId: string | null): void {
  activeApiNodeId = nodeId;
}

export function getActiveApiNode(): string | null {
  return activeApiNodeId;
}

function nodePrefix(nodeId: string | null = activeApiNodeId): string {
  return nodeId ? `/api/nodes/${encodeURIComponent(nodeId)}` : '';
}

export class ApiError extends Error {
  status: number;
  constructor(message: string, status: number) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
  }
}

export function getAuthToken(): string | null {
  const params = new URLSearchParams(window.location.search);
  const queryToken = params.get('token');
  if (queryToken) {
    localStorage.setItem('anix.token', queryToken);
    return queryToken;
  }
  return localStorage.getItem('anix.token');
}

export function setAuthToken(token: string): void {
  const trimmed = token.trim();
  if (trimmed) {
    localStorage.setItem('anix.token', trimmed);
  } else {
    localStorage.removeItem('anix.token');
  }
}

export interface AuthStatusDto {
  auth_required: boolean;
  authenticated: boolean;
  pairing_enabled: boolean;
  legacy_token_enabled: boolean;
}

export interface PairingChallengeDto {
  challenge_id: string;
  code: string;
  expires_at: number;
  status: 'pending' | 'approved' | 'denied' | 'expired';
}

export async function fetchAuthStatus(): Promise<AuthStatusDto> {
  const res = await fetch('/api/auth/status', { credentials: 'same-origin' });
  if (!res.ok) {
    return {
      auth_required: true,
      authenticated: false,
      pairing_enabled: true,
      legacy_token_enabled: false,
    };
  }
  return (await res.json()) as AuthStatusDto;
}

export async function startDevicePairing(): Promise<PairingChallengeDto> {
  const res = await fetch('/api/auth/pair/start', {
    method: 'POST',
    credentials: 'same-origin',
  });
  if (!res.ok) {
    throw new ApiError(`failed starting pairing (${res.status})`, res.status);
  }
  return (await res.json()) as PairingChallengeDto;
}

export async function pollDevicePairing(
  challengeId: string,
): Promise<{ status: 'pending' | 'approved' | 'denied' | 'expired' }> {
  const res = await fetch(`/api/auth/pair/poll?id=${encodeURIComponent(challengeId)}`, {
    credentials: 'same-origin',
  });
  if (!res.ok) {
    return { status: 'expired' };
  }
  return (await res.json()) as { status: 'pending' | 'approved' | 'denied' | 'expired' };
}

export async function verifyAuthToken(token: string): Promise<boolean> {
  const trimmed = token.trim();
  if (!trimmed) return false;
  try {
    const res = await fetch('/api/host', {
      credentials: 'same-origin',
      headers: { Authorization: `Bearer ${trimmed}` },
    });
    return res.ok;
  } catch {
    return false;
  }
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
    credentials: 'same-origin',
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
    throw new ApiError(msg, res.status);
  }
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

export function buildWsUrl(nodeId: string | null = activeApiNodeId): string {
  const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
  const token = getAuthToken();
  const qs = token ? `?token=${encodeURIComponent(token)}` : '';
  const path = nodeId ? `/ws/nodes/${encodeURIComponent(nodeId)}` : '/ws';
  return `${proto}//${window.location.host}${path}${qs}`;
}

export function fetchHost(nodeId: string | null = activeApiNodeId): Promise<HostInfo> {
  return requestJson<HostInfo>(`${nodePrefix(nodeId)}/api/host`);
}

export function fetchSessions(nodeId: string | null = activeApiNodeId): Promise<SessionListItem[]> {
  return requestJson<SessionListItem[]>(`${nodePrefix(nodeId)}/api/sessions`);
}

export function fetchExternalSessions(
  nodeId: string | null = activeApiNodeId,
): Promise<ExternalSessionDto[]> {
  return requestJson<ExternalSessionDto[]>(`${nodePrefix(nodeId)}/api/external-sessions`);
}

export function createSession(
  req: CreateSessionRequest,
  nodeId: string | null = activeApiNodeId,
): Promise<SessionSnapshot> {
  return requestJson<SessionSnapshot>(`${nodePrefix(nodeId)}/api/sessions`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
}

export function deleteSession(
  sessionId: string,
  nodeId: string | null = activeApiNodeId,
): Promise<void> {
  return requestJson<void>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}`,
    {
      method: 'DELETE',
    },
  );
}

export function fetchWalTree(
  sessionId: string,
  limit = 200,
  nodeId: string | null = activeApiNodeId,
): Promise<WalTreeResponse> {
  return requestJson<WalTreeResponse>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/tree?limit=${limit}`,
  );
}

export function fetchContext(
  sessionId: string,
  nodeId: string | null = activeApiNodeId,
): Promise<ContextBreakdownDto> {
  return requestJson<ContextBreakdownDto>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/context`,
  );
}

export function fetchDiff(
  sessionId?: string,
  nodeId: string | null = activeApiNodeId,
): Promise<DiffResponse> {
  const qs = sessionId ? `?session_id=${encodeURIComponent(sessionId)}` : '';
  return requestJson<DiffResponse>(`${nodePrefix(nodeId)}/api/diff${qs}`);
}

export function fetchWorkspaceFiles(
  sessionId?: string,
  query = '',
  nodeId: string | null = activeApiNodeId,
): Promise<string[]> {
  const params = new URLSearchParams();
  if (sessionId) params.set('session_id', sessionId);
  if (query) params.set('q', query);
  const qs = params.toString();
  return requestJson<string[]>(`${nodePrefix(nodeId)}/api/files${qs ? `?${qs}` : ''}`);
}

export async function uploadMedia(
  file: File,
  nodeId: string | null = activeApiNodeId,
): Promise<UploadedMediaDto> {
  const form = new FormData();
  form.append('file', file, file.name || 'image.png');
  return requestJson<UploadedMediaDto>(`${nodePrefix(nodeId)}/api/media`, {
    method: 'POST',
    body: form,
  });
}

// Local gateway Hive endpoints (always routed to the local daemon)

export function fetchHiveStatus(): Promise<HiveStatusResponse> {
  return requestJson<HiveStatusResponse>('/api/hive/status');
}

export function fetchHiveMesh(entry?: string): Promise<GlobalMeshView> {
  const qs = entry?.trim() ? `?entry=${encodeURIComponent(entry.trim())}` : '';
  return requestJson<GlobalMeshView>(`/api/hive/mesh${qs}`);
}

export function buildHiveStreamUrl(entry?: string): string {
  const params = new URLSearchParams();
  if (entry?.trim()) params.set('entry', entry.trim());
  const token = getAuthToken();
  if (token) params.set('token', token);
  const qs = params.toString();
  return `/api/hive/stream${qs ? `?${qs}` : ''}`;
}

export function fetchHiveInvite(): Promise<HiveInviteResponse> {
  return requestJson<HiveInviteResponse>('/api/hive/invite');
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
