import type {
  AttentionIngestRequestDto,
  AttentionIngestResultDto,
  AttentionReportDto,
  AsyncQuestionDto,
  BotDetailDto,
  BotDreamRunOutcomeDto,
  BotDreamStatusDto,
  BotEnvelopeDto,
  BotGoalDto,
  BotGoalStatus,
  GoalWakeContractDto,
  BotListItemDto,
  BotMessageDto,
  BotRequestDto,
  CancelSessionTaskRequestDto,
  ClusterTasksResponseDto,
  ColorThemeDto,
  ContextBreakdownDto,
  CreateBotRequestDto,
  CreateSessionRequest,
  DiffResponse,
  ExternalSessionDto,
  GlobalMeshView,
  HiveFindResponseDto,
  HiveInviteResponse,
  HiveSendResponse,
  HiveStatusResponse,
  HostInfo,
  InstallAcpProfileResponse,
  InstalledPluginDto,
  KillRuntimeTaskRequestDto,
  LocaleListResponseDto,
  LocalePackDto,
  LocaleSummaryDto,
  MentionCandidateDto,
  MentionsListResponseDto,
  NodeUsageStatsDto,
  OutboxLevel,
  PluginsListResponseDto,
  SessionListItem,
  SessionSnapshot,
  SessionTasksResponseDto,
  StoreMutateResponseDto,
  StoreRecordsResponseDto,
  ThemesListResponseDto,
  TimelineHistoryPage,
  TimelineItem,
  TimelineView,
  TriggersListResponseDto,
  UnifiedTriggerDto,
  UpdateBotRequestDto,
  UploadedMediaDto,
  UpsertTriggerRequestDto,
  UpsertWorkflowTriggerRequestDto,
  WalTreeResponse,
  WorkflowGcResultDto,
  WorkflowRunDetailDto,
  WorkflowRunSummaryDto,
  WorkflowStepOutputDto,
  WorkflowTriggerDto,
  WorkflowsListResponseDto,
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

export function resolveMediaUrl(url: string, nodeId: string | null = activeApiNodeId): string {
  if (!url || !url.startsWith('/api/media/')) return url;
  const prefix = nodePrefix(nodeId);
  return prefix ? `${prefix}${url}` : url;
}

export interface NodeFileDirEntry {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
}

export type NodeFilePreviewDto =
  | {
      ok: true;
      kind: 'text';
      path: string;
      name: string;
      size: number;
      content: string;
      total_lines: number;
      truncated: boolean;
      lang: string;
    }
  | {
      ok: true;
      kind: 'dir';
      path: string;
      name: string;
      parent?: string | null;
      entries: NodeFileDirEntry[];
      truncated: boolean;
    }
  | {
      ok: true;
      kind: 'image';
      path: string;
      name: string;
      size: number;
      mime: string;
    }
  | {
      ok: true;
      kind: 'binary';
      path: string;
      name: string;
      size: number;
      mime: string;
    };

export function fetchNodeFilePreview(
  filePath: string,
  nodeId: string | null = activeApiNodeId,
  sessionId?: string | null,
): Promise<NodeFilePreviewDto> {
  const params = new URLSearchParams({ path: filePath });
  if (sessionId) params.set('session_id', sessionId);
  return requestJson<NodeFilePreviewDto>(
    `${nodePrefix(nodeId)}/api/file?${params.toString()}`,
  );
}

export function buildNodeFileTransferUrl(
  filePath: string,
  mode: 'raw' | 'download',
  nodeId: string | null = activeApiNodeId,
  sessionId?: string | null,
): string {
  const params = new URLSearchParams({ path: filePath });
  params.set(mode, 'true');
  if (sessionId) params.set('session_id', sessionId);
  return `${nodePrefix(nodeId)}/api/file?${params.toString()}`;
}

export class ApiError extends Error {
  status: number;
  authMode?: string;
  constructor(message: string, status: number, authMode?: string) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.authMode = authMode;
  }
}

export interface AuthStatusDto {
  auth_required: boolean;
  authenticated: boolean;
  pairing_enabled: boolean;
  principal?: import('./types').PrincipalDto | null;
  providers?: import('./types').AuthProviderDescriptorDto[];
  ui_build?: string;
}

export interface PairingChallengeDto {
  challenge_id: string;
  code: string;
  expires_at: number;
  status: 'pending' | 'approved' | 'denied' | 'expired';
}

export async function fetchAuthStatus(): Promise<AuthStatusDto> {
  const res = await fetch('/api/auth/status', {
    credentials: 'same-origin',
    cache: 'no-store',
  });
  if (!res.ok) {
    return {
      auth_required: true,
      authenticated: false,
      pairing_enabled: true,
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

export async function logoutSession(): Promise<void> {
  await fetch('/api/auth/logout', {
    method: 'POST',
    credentials: 'same-origin',
  });
}

async function fetchWithTimeout(
  url: string,
  init?: RequestInit & { timeoutMs?: number },
): Promise<Response> {
  const timeoutMs = init?.timeoutMs ?? 25_000;
  const controller = typeof AbortController !== 'undefined' ? new AbortController() : null;
  let timedOut = false;
  let timer: ReturnType<typeof globalThis.setTimeout> | null = null;
  if (controller && timeoutMs > 0 && !init?.signal) {
    timer = globalThis.setTimeout(() => {
      timedOut = true;
      controller.abort();
    }, timeoutMs);
  }
  try {
    return await fetch(url, {
      ...init,
      signal: init?.signal ?? controller?.signal,
      credentials: 'same-origin',
    });
  } catch (err) {
    if (timedOut) {
      throw new ApiError('Request timed out (slow or unreachable network)', 408);
    }
    const msg = err instanceof Error ? err.message : 'Network error';
    throw new ApiError(msg, 0);
  } finally {
    if (timer !== null) globalThis.clearTimeout(timer);
  }
}

async function parseApiErrorResponse(res: Response): Promise<ApiError> {
  let msg = `${res.status} ${res.statusText}`;
  let authMode: string | undefined;
  const rawText = await res.text().catch(() => '');
  if (rawText) {
    try {
      const body = JSON.parse(rawText) as { error?: string; auth_mode?: string };
      msg = body.error || rawText.trim();
      authMode = body.auth_mode;
    } catch {
      msg = rawText.trim();
    }
  }
  return new ApiError(msg, res.status, authMode);
}

async function requestJson<T>(
  url: string,
  init?: RequestInit & { timeoutMs?: number },
): Promise<T> {
  const res = await fetchWithTimeout(url, init);
  if (!res.ok) {
    throw await parseApiErrorResponse(res);
  }
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

export interface WsUrlOptions {
  sessionId?: string | null;
  sinceSeq?: number;
  limitTurns?: number;
  limitItems?: number;
  slim?: boolean;
  gz?: boolean;
  view?: TimelineView;
}

export function buildWsUrl(
  nodeId: string | null = activeApiNodeId,
  opts?: WsUrlOptions,
): string {
  const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
  const path = nodeId ? `/ws/nodes/${encodeURIComponent(nodeId)}` : '/ws';
  const params = new URLSearchParams();
  if (opts?.sessionId) params.set('session_id', opts.sessionId);
  if (opts?.sinceSeq && opts.sinceSeq > 0) params.set('since_seq', String(opts.sinceSeq));
  if (opts?.limitTurns && opts.limitTurns > 0) params.set('limit_turns', String(opts.limitTurns));
  if (opts?.limitItems && opts.limitItems > 0) params.set('limit_items', String(opts.limitItems));
  if (opts?.slim) params.set('slim', '1');
  if (opts?.gz) params.set('gz', '1');
  if (opts?.view && opts.view !== 'full') params.set('view', opts.view);
  const qs = params.toString();
  return `${proto}//${window.location.host}${path}${qs ? `?${qs}` : ''}`;
}

export function fetchSessionHistory(
  sessionId: string,
  beforeId: string | undefined,
  opts: { limitTurns?: number; limitItems?: number; slim?: boolean; view?: TimelineView } = {},
  nodeId: string | null = activeApiNodeId,
): Promise<TimelineHistoryPage> {
  const params = new URLSearchParams();
  if (beforeId) params.set('before_id', beforeId);
  if (opts.limitTurns && opts.limitTurns > 0) params.set('limit_turns', String(opts.limitTurns));
  if (opts.limitItems && opts.limitItems > 0) params.set('limit_items', String(opts.limitItems));
  if (opts.slim !== undefined) params.set('slim', opts.slim ? '1' : '0');
  if (opts.view && opts.view !== 'full') params.set('view', opts.view);
  const qs = params.toString();
  return requestJson<TimelineHistoryPage>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/history${qs ? `?${qs}` : ''}`,
  );
}

export function fetchTimelineItem(
  sessionId: string,
  itemId: string,
  nodeId: string | null = activeApiNodeId,
): Promise<TimelineItem> {
  return requestJson<TimelineItem>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/items/${encodeURIComponent(itemId)}`,
  );
}

export function fetchHost(nodeId: string | null = activeApiNodeId): Promise<HostInfo> {
  return requestJson<HostInfo>(`${nodePrefix(nodeId)}/api/host`);
}

export async function installAcpProfile(
  profile: string,
  nodeId: string | null = activeApiNodeId,
): Promise<InstallAcpProfileResponse> {
  const res = await fetchWithTimeout(`${nodePrefix(nodeId)}/api/acp/install`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ profile }),
    timeoutMs: 145_000,
  });
  if (res.ok) {
    return (await res.json()) as InstallAcpProfileResponse;
  }
  if (res.status === 422) {
    const raw = await res.text().catch(() => '');
    try {
      const data = JSON.parse(raw) as InstallAcpProfileResponse;
      if (typeof data?.ok === 'boolean' && typeof data?.profile === 'string') {
        return data;
      }
    } catch {
      // fall through to generic ApiError
    }
    throw new ApiError(raw.trim() || `${res.status} ${res.statusText}`, res.status);
  }
  throw await parseApiErrorResponse(res);
}

const sessionsEtagCache = new Map<string, { etag: string; data: SessionListItem[] }>();

export function clearSessionsEtagCache(): void {
  sessionsEtagCache.clear();
}

export async function fetchSessions(
  nodeId: string | null = activeApiNodeId,
  opts?: { includeArchived?: boolean },
): Promise<SessionListItem[]> {
  const includeArchived = Boolean(opts?.includeArchived);
  const cacheKey = `${nodeId ?? '__local__'}|${includeArchived ? 'all' : 'hot'}`;
  const cached = sessionsEtagCache.get(cacheKey);
  const url = `${nodePrefix(nodeId)}/api/sessions${includeArchived ? '?include_archived=1' : ''}`;
  const headers: Record<string, string> = {};
  if (cached?.etag) {
    headers['If-None-Match'] = cached.etag;
  }

  const res = await fetchWithTimeout(url, { headers });
  if (res.status === 304 && cached) {
    return cached.data;
  }
  if (!res.ok) {
    throw await parseApiErrorResponse(res);
  }
  const data = (await res.json()) as SessionListItem[];
  const etag = res.headers.get('etag');
  if (etag) {
    sessionsEtagCache.set(cacheKey, { etag, data });
  }
  return data;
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

export function markSessionRead(
  sessionId: string,
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean; changed: boolean }> {
  return requestJson<{ ok: boolean; changed: boolean }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/read`,
    {
      method: 'POST',
    },
  );
}

export function markSessionUnread(
  sessionId: string,
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean; changed: boolean }> {
  return requestJson<{ ok: boolean; changed: boolean }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/unread`,
    {
      method: 'POST',
    },
  );
}

export function forkSession(
  sessionId: string,
  payload: { leaf_id?: number; title?: string } = {},
  nodeId: string | null = activeApiNodeId,
): Promise<SessionSnapshot> {
  return requestJson<SessionSnapshot>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/fork`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      timeoutMs: 50_000,
    },
  );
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

export function sendSessionPrompt(
  sessionId: string,
  payload: {
    text: string;
    worker_id?: string | null;
    media_ids?: string[];
    delivery?: 'queue' | 'steer';
    visual_ui?: boolean;
    client_message_id?: string;
  },
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean; deduplicated?: boolean }> {
  return requestJson<{ ok: boolean; deduplicated?: boolean }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/send`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      timeoutMs: 20_000,
    },
  );
}

export function approveSession(
  sessionId: string,
  payload: {
    approval_id: string;
    action: string;
    reason?: string;
    cmd?: string;
  },
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean; resolved_approval_id?: string; already_resolved?: boolean }> {
  return requestJson<{ ok: boolean; resolved_approval_id?: string; already_resolved?: boolean }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/approve`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      timeoutMs: 12_000,
    },
  );
}

export function resolveSessionElicitation(
  sessionId: string,
  payload: {
    elicitation_id: string;
    decision: import('./types').ElicitationDecision;
  },
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean; resolved_elicitation_id?: string; already_resolved?: boolean }> {
  return requestJson<{
    ok: boolean;
    resolved_elicitation_id?: string;
    already_resolved?: boolean;
  }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/elicitation`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      timeoutMs: 12_000,
    },
  );
}

export function steerSessionQueued(
  sessionId: string,
  workerId?: string | null,
  messageId?: string | null,
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean }> {
  const payload: { worker_id?: string; message_id?: string } = {};
  if (workerId) payload.worker_id = workerId;
  if (messageId) payload.message_id = messageId;
  return requestJson<{ ok: boolean }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/steer`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      timeoutMs: 10_000,
    },
  );
}

export function cancelSessionQueued(
  sessionId: string,
  messageId: string,
  workerId?: string | null,
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean }> {
  const payload: { message_id: string; worker_id?: string } = { message_id: messageId };
  if (workerId) payload.worker_id = workerId;
  return requestJson<{ ok: boolean }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/queue/cancel`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      timeoutMs: 10_000,
    },
  );
}

export function detachSession(
  sessionId: string,
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean; session_id: string; detached: boolean }> {
  return requestJson<{ ok: boolean; session_id: string; detached: boolean }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/detach`,
    {
      method: 'POST',
      timeoutMs: 10_000,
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
  const dto = await requestJson<UploadedMediaDto>(`${nodePrefix(nodeId)}/api/media`, {
    method: 'POST',
    body: form,
  });
  return { ...dto, url: resolveMediaUrl(dto.url, nodeId) };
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
  const qs = params.toString();
  return `/api/hive/stream${qs ? `?${qs}` : ''}`;
}

export function buildClusterEventsUrl(): string {
  return '/api/cluster/events';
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
    timeoutMs: Math.max(25_000, (timeoutSec + 15) * 1000),
  });
}

export interface NotificationRecordDto {
  id: string;
  created_at_ms: number;
  from_node: string;
  from_role: string;
  from_tags?: string[];
  trust: string;
  severity: string;
  level?: OutboxLevel | string;
  bot_id?: string | null;
  request_id?: string | null;
  title: string;
  body: string;
  read: boolean;
}

export interface NotificationsResponseDto {
  ok: boolean;
  unread_count: number;
  notifications: NotificationRecordDto[];
}

export function fetchHiveNotifications(): Promise<NotificationsResponseDto> {
  return requestJson<NotificationsResponseDto>('/api/hive/notifications');
}

export function ackHiveNotification(id: string): Promise<{ ok: boolean; unread_count: number }> {
  return requestJson<{ ok: boolean; unread_count: number }>(
    `/api/hive/notifications/${encodeURIComponent(id)}/ack`,
    { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}' },
  );
}

export function deleteHiveNotification(id: string): Promise<{ ok: boolean; unread_count: number }> {
  return requestJson<{ ok: boolean; unread_count: number }>(
    `/api/hive/notifications/${encodeURIComponent(id)}`,
    { method: 'DELETE' },
  );
}

// Cluster Security: Certs, PQ Invite Tickets, Revocation, Signed ACL Policy, Browser Sessions, Remote Exec

export interface IssuedCertDto {
  serial: number;
  node_id: string;
  role: string;
  tags: string[];
  key_fp: string;
  issued_at: number;
  revoked: boolean;
}

export interface AdminMemberDto {
  node_id: string;
  key_fp: string;
  added_at: number;
}

export interface HiveCertsResponseDto {
  ok: boolean;
  enrolled: boolean;
  is_ca?: boolean;
  cluster_id?: string;
  cluster_fp?: string;
  ring_epoch?: number;
  admins?: AdminMemberDto[];
  crl_rev?: number;
  revoked_nodes?: string[];
  local_cert?: {
    node_id: string;
    role: string;
    serial: number;
    tags: string[];
    key_fp: string;
  };
  issued?: IssuedCertDto[];
}

export interface CreateInviteResponseDto {
  ok: boolean;
  ticket?: string;
  join_cmd?: string;
  role?: string;
  tags?: string[];
  uses?: number;
  expires_at?: number;
  seed_addr?: string;
  error?: string;
}

export interface AclRuleDto {
  src: string[];
  dst?: string[];
  allow: string[];
  deny?: string[];
}

export interface HivePolicyResponseDto {
  ok: boolean;
  is_ca?: boolean;
  cluster_fp?: string | null;
  ring_epoch?: number;
  policy_rev: number;
  rules: AclRuleDto[];
  pushed_peers?: string[];
  failed_peers?: string[];
  error?: string;
}

export interface WebSessionRecordDto {
  session_id: string;
  label: string;
  user_agent?: string;
  created_at: number;
  expires_at: number;
  last_used_at?: number;
  principal?: import('./types').PrincipalDto;
  provider?: string;
}

export interface AuthSessionsResponseDto {
  ok: boolean;
  sessions: WebSessionRecordDto[];
}

export interface HiveExecResponseDto {
  ok: boolean;
  node_id?: string;
  exit_code?: number;
  stdout?: string;
  stderr?: string;
  timed_out?: boolean;
  duration_ms?: number;
  error?: string;
}

export function fetchHiveCerts(): Promise<HiveCertsResponseDto> {
  return requestJson<HiveCertsResponseDto>('/api/hive/certs');
}

export function createHiveInvite(req: {
  role: 'admin' | 'worker' | 'readonly';
  tags: string[];
  ttl_secs?: number;
  uses?: number;
}): Promise<CreateInviteResponseDto> {
  return requestJson<CreateInviteResponseDto>('/api/hive/invite', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
}

export function revokeHiveNode(nodeId: string): Promise<{
  ok: boolean;
  node_id?: string;
  crl_rev?: number;
  pushed_peers?: string[];
  error?: string;
}> {
  return requestJson('/api/hive/revoke', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ node_id: nodeId }),
  });
}

export function fetchHivePolicy(): Promise<HivePolicyResponseDto> {
  return requestJson<HivePolicyResponseDto>('/api/hive/policy');
}

export function applyHivePolicy(rules: AclRuleDto[]): Promise<HivePolicyResponseDto> {
  return requestJson<HivePolicyResponseDto>('/api/hive/policy', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ rules }),
  });
}

export function fetchAuthSessions(): Promise<AuthSessionsResponseDto> {
  return requestJson<AuthSessionsResponseDto>('/api/auth/sessions');
}

export function revokeAuthSession(id: string): Promise<{ ok: boolean; revoked: number }> {
  return requestJson<{ ok: boolean; revoked: number }>(
    `/api/auth/sessions/${encodeURIComponent(id)}`,
    { method: 'DELETE' },
  );
}

export function execHiveCommand(req: {
  target: string;
  cmd: string;
  cwd?: string;
  timeout_sec?: number;
}): Promise<HiveExecResponseDto> {
  const sec = req.timeout_sec ?? 60;
  return requestJson<HiveExecResponseDto>('/api/hive/exec', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
    timeoutMs: Math.max(25_000, (sec + 20) * 1000),
  });
}

// ─────────────────────────────── Node Configuration APIs ───────────────────────────────

export interface ProviderConfigViewDto {
  name: string;
  bin: string;
  base_url?: string | null;
  api_key_env?: string | null;
  has_api_key: boolean;
  api_key_hint?: string | null;
  timeout_sec?: number | null;
}

export interface AnixDefaultsViewDto {
  model?: string | null;
  shell?: string | null;
  max_turns?: number | null;
  max_tokens?: number | null;
  compact_threshold?: number | null;
}

export interface AnixCompactViewDto {
  model?: string | null;
  prompt?: string | null;
  prompt_file?: string | null;
  bin?: string | null;
}

export interface AgentFileViewDto {
  name: string;
  content: string;
  bytes: number;
}

export interface NodeSyncPolicyDto {
  auto_sync_anix: boolean;
  auto_sync_providers: boolean;
  auto_sync_agent: boolean;
  pin_local_shell: boolean;
  pinned_providers: string[];
  pinned_agents: string[];
}

export interface NodeSyncStateDto {
  policy: NodeSyncPolicyDto;
  applied_cluster_rev: number;
  applied_from_node?: string | null;
  last_sync_at?: string | null;
  last_sync_summary?: string | null;
}

export interface ConfigSnapshotSummaryDto {
  id: string;
  ts: string;
  reason: string;
  source_rev?: number | null;
}

export interface ClusterBaselineViewDto {
  rev: number;
  updated_at: string;
  source_node: string;
  anix?: {
    defaults: AnixDefaultsViewDto;
    compact: AnixCompactViewDto;
    models_toml?: string | null;
  } | null;
  providers?: ProviderConfigViewDto[] | null;
  agent?: {
    prefs: AgentPrefsViewDto;
    agents: Record<string, string>;
  } | null;
}

export interface ConfigSectionSelectionDto {
  anix: boolean;
  providers: boolean;
  agent: boolean;
}

export interface AgentPrefsViewDto {
  default_mode: 'ask' | 'auto' | 'plan';
  bang_mode: 'attach' | 'trigger' | 'silent';
  expand_details: boolean;
  auto_resume_last: boolean;
  replay_turns: number;
  max_turns?: number | null;
  always_allowed_commands: string[];
  currency?: string | null;
  status_bar?: string | null;
}

export interface HiveNodeConfigViewDto {
  config_path: string;
  exists: boolean;
  node_id: string;
  listen?: string | null;
  advertise?: string | null;
  relay?: string | null;
  direct_reachable: boolean;
  labels: Record<string, string>;
  taints: string[];
  spawner_enabled: boolean;
  spawner_max_agents: number;
}

export interface ConfigAuditEntryDto {
  ts: string;
  caller: string;
  section: string;
  summary: string;
}

export interface NodeConfigSnapshotDto {
  ok: boolean;
  config_path: string;
  defaults: AnixDefaultsViewDto;
  compact: AnixCompactViewDto;
  models_toml: string;
  providers: ProviderConfigViewDto[];
  agent: AgentPrefsViewDto;
  agents: AgentFileViewDto[];
  sync_state: NodeSyncStateDto;
  snapshots: ConfigSnapshotSummaryDto[];
  cluster_baseline?: ClusterBaselineViewDto | null;
  hive?: HiveNodeConfigViewDto | null;
  audit_recent: ConfigAuditEntryDto[];
}

export interface ProviderUpsertDto {
  name: string;
  bin: string;
  base_url?: string | null;
  api_key_env?: string | null;
  api_key?: string | null;
  clear_api_key?: boolean;
  timeout_sec?: number | null;
}

export interface ProvidersUpdateRequestDto {
  defaults?: AnixDefaultsViewDto;
  upsert?: ProviderUpsertDto[];
  delete?: string[];
}

export interface ConfigUpdateResponseDto {
  ok: boolean;
  summary: string;
  config: NodeConfigSnapshotDto;
}

export function fetchNodeConfig(nodeId: string | null): Promise<NodeConfigSnapshotDto> {
  return requestJson<NodeConfigSnapshotDto>(`${nodePrefix(nodeId)}/api/config/node`);
}

export function updateNodeAnixConfig(
  nodeId: string | null,
  req: {
    defaults?: AnixDefaultsViewDto;
    compact?: AnixCompactViewDto;
    models_toml?: string;
  },
): Promise<ConfigUpdateResponseDto> {
  return requestJson<ConfigUpdateResponseDto>(`${nodePrefix(nodeId)}/api/config/anix`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
}

export function updateNodeProviders(
  nodeId: string | null,
  req: ProvidersUpdateRequestDto,
): Promise<ConfigUpdateResponseDto> {
  return requestJson<ConfigUpdateResponseDto>(`${nodePrefix(nodeId)}/api/config/providers`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
}

export function testNodeProviders(nodeId: string | null): Promise<{
  ok: boolean;
  provider_count: number;
  model_count: number;
  known_models: string[];
  default_provider?: string | null;
  default_model?: string | null;
}> {
  return requestJson(`${nodePrefix(nodeId)}/api/config/providers/test`, {
    method: 'POST',
  });
}

export function updateNodeAgentPrefs(
  nodeId: string | null,
  req: {
    default_mode?: 'ask' | 'auto' | 'plan';
    bang_mode?: 'attach' | 'trigger' | 'silent';
    expand_details?: boolean;
    auto_resume_last?: boolean;
    replay_turns?: number;
    max_turns?: number | null;
    always_allowed_commands?: string[];
    currency?: string;
    status_bar?: string;
  },
): Promise<ConfigUpdateResponseDto> {
  return requestJson<ConfigUpdateResponseDto>(`${nodePrefix(nodeId)}/api/config/agent`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
}

export function saveNodeAgentFile(
  nodeId: string | null,
  name: string,
  content: string,
): Promise<ConfigUpdateResponseDto> {
  return requestJson<ConfigUpdateResponseDto>(
    `${nodePrefix(nodeId)}/api/config/agents/${encodeURIComponent(name)}`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ content }),
    },
  );
}

export function deleteNodeAgentFile(
  nodeId: string | null,
  name: string,
): Promise<ConfigUpdateResponseDto> {
  return requestJson<ConfigUpdateResponseDto>(
    `${nodePrefix(nodeId)}/api/config/agents/${encodeURIComponent(name)}`,
    {
      method: 'DELETE',
    },
  );
}

export function updateNodeSyncPolicy(
  nodeId: string | null,
  policy: NodeSyncPolicyDto,
): Promise<ConfigUpdateResponseDto> {
  return requestJson<ConfigUpdateResponseDto>(`${nodePrefix(nodeId)}/api/config/sync-policy`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(policy),
  });
}

export function rollbackNodeConfig(
  nodeId: string | null,
  snapshotId: string,
): Promise<ConfigUpdateResponseDto> {
  return requestJson<ConfigUpdateResponseDto>(`${nodePrefix(nodeId)}/api/config/rollback`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ snapshot_id: snapshotId }),
  });
}

export function promoteClusterBaseline(req: {
  source_node_id?: string | null;
  sections: ConfigSectionSelectionDto;
  provider_names?: string[] | null;
  require_provider_test?: boolean;
}): Promise<{
  ok: boolean;
  rev: number;
  source_node: string;
  baseline: ClusterBaselineViewDto;
  results: Array<{ node_id: string; ok: boolean; applied?: boolean; summary?: string; error?: string }>;
  config?: NodeConfigSnapshotDto | null;
}> {
  return requestJson('/api/config/cluster/promote', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
}

export function applyClusterBaselineToNode(
  nodeId: string | null,
  sections: ConfigSectionSelectionDto,
): Promise<{
  ok: boolean;
  applied: boolean;
  summary: string;
  config: NodeConfigSnapshotDto;
}> {
  return requestJson(`${nodePrefix(nodeId)}/api/config/cluster/apply`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ sections }),
  });
}

export function updateNodeHiveConfig(
  nodeId: string | null,
  req: {
    listen?: string | null;
    advertise?: string | null;
    relay?: string | null;
    direct_reachable?: boolean;
    labels?: Record<string, string>;
    taints?: string[];
    spawner_enabled?: boolean;
    spawner_max_agents?: number;
  },
): Promise<ConfigUpdateResponseDto> {
  return requestJson<ConfigUpdateResponseDto>(`${nodePrefix(nodeId)}/api/config/hive`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
}

// ─────────────────────────────── Light / IoT Node APIs (Plan C) ───────────────────────────────

export interface NodeActionUiHintDto {
  widget?: string;
  auto_refresh_ms?: number;
  confirm?: boolean;
  icon?: string;
}

export interface NodeActionSafetyDto {
  sensitivity?: string;
  side_effect?: boolean;
  requires_presence?: boolean;
  auto_query?: boolean;
  background_allowed?: boolean;
  approval?: string;
  backend?: string;
}

export interface NodeCapabilityActionDto extends NodeActionSafetyDto {
  safety?: NodeActionSafetyDto;
  name: string;
  kind: 'query' | 'action' | 'control' | string;
  description: string;
  parameters?: Record<string, unknown>;
  ui?: NodeActionUiHintDto | null;
}

export interface NodeDescribeSchemaDto {
  schema_version: number;
  node_id: string;
  kind: string;
  runtime: string;
  os: string;
  arch: string;
  supports_chat: boolean;
  supports_tool_direct?: boolean | null;
  supports_history?: boolean | null;
  supports_set_model?: boolean | null;
  model?: string | null;
  dialect?: string | null;
  models?: string[];
  labels: Record<string, string>;
  capabilities: string[];
  actions: NodeCapabilityActionDto[];
}

export interface HiveNodeDescribeResponseDto {
  ok: boolean;
  source: 'describe' | 'fallback' | string;
  latency_ms: number;
  describe_error?: string;
  schema: NodeDescribeSchemaDto;
  chat_scope?: { cluster_fp: string; caller: string } | null;
  error?: string;
}

export interface HiveNodeToolResponseDto {
  ok: boolean;
  exit_code?: number;
  latency_ms: number;
  raw?: string;
  result?: unknown;
  error?: string;
}

export interface HiveNodeChatResponseDto {
  ok: boolean;
  exit_code?: number;
  latency_ms: number;
  target?: string;
  reply?: string;
  error?: string;
}

export interface HiveNodePingResponseDto {
  ok: boolean;
  exit_code?: number;
  latency_ms: number;
  reply?: string;
  error?: string;
}

export function fetchHiveNodeDescribe(
  nodeId: string,
  force = false,
): Promise<HiveNodeDescribeResponseDto> {
  const qs = force ? '?force=true' : '';
  return requestJson<HiveNodeDescribeResponseDto>(
    `/api/hive/nodes/${encodeURIComponent(nodeId)}/describe${qs}`,
  );
}

export function invokeHiveNodeTool(
  nodeId: string,
  tool: string,
  args: Record<string, unknown> = {},
  timeoutSec = 15,
): Promise<HiveNodeToolResponseDto> {
  return requestJson<HiveNodeToolResponseDto>(
    `/api/hive/nodes/${encodeURIComponent(nodeId)}/tool`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ tool, args, timeout_sec: timeoutSec }),
      timeoutMs: Math.max(25_000, (timeoutSec + 15) * 1000),
    },
  );
}

export function sendHiveNodeChat(
  nodeId: string,
  message: string,
  targetCap?: string | null,
  timeoutSec = 60,
  signal?: AbortSignal,
): Promise<HiveNodeChatResponseDto> {
  return requestJson<HiveNodeChatResponseDto>(
    `/api/hive/nodes/${encodeURIComponent(nodeId)}/chat`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        message,
        target_cap: targetCap || null,
        timeout_sec: timeoutSec,
      }),
      timeoutMs: Math.max(25_000, (timeoutSec + 20) * 1000),
      signal,
    },
  );
}

export function pingHiveNode(nodeId: string): Promise<HiveNodePingResponseDto> {
  return requestJson<HiveNodePingResponseDto>(
    `/api/hive/nodes/${encodeURIComponent(nodeId)}/ping`,
    { method: 'POST' },
  );
}

export function fetchNodeUsageStats(
  nodeId: string | null,
  options?: { rangeDays?: number; includeExternal?: boolean },
): Promise<NodeUsageStatsDto> {
  const params = new URLSearchParams();
  if (options?.rangeDays !== undefined) {
    params.set('range_days', String(options.rangeDays));
  }
  if (options?.includeExternal !== undefined) {
    params.set('include_external', options.includeExternal ? 'true' : 'false');
  }
  const qs = params.toString();
  const url = `${nodePrefix(nodeId)}/api/usage/stats${qs ? `?${qs}` : ''}`;
  return requestJson<NodeUsageStatsDto>(url, { timeoutMs: 25_000 });
}

export async function postAttentionPulse(
  req: AttentionIngestRequestDto,
  options?: { keepalive?: boolean },
): Promise<AttentionIngestResultDto | null> {
  const body = JSON.stringify(req);
  if (options?.keepalive) {
    try {
      const res = await fetch('/api/attention/pulse', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body,
        credentials: 'same-origin',
        keepalive: true,
      });
      if (!res.ok) return null;
      return (await res.json()) as AttentionIngestResultDto;
    } catch {
      return null;
    }
  }
  return requestJson<AttentionIngestResultDto>('/api/attention/pulse', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body,
    timeoutMs: 8_000,
  });
}

export function fetchNodeAttentionReport(
  nodeId: string | null,
  options?: { rangeDays?: number; fromUnix?: number; toUnix?: number; limit?: number },
): Promise<AttentionReportDto> {
  const params = new URLSearchParams();
  if (options?.rangeDays !== undefined) {
    params.set('range_days', String(options.rangeDays));
  }
  if (options?.fromUnix !== undefined) {
    params.set('from', String(Math.floor(options.fromUnix)));
  }
  if (options?.toUnix !== undefined) {
    params.set('to', String(Math.floor(options.toUnix)));
  }
  if (options?.limit !== undefined) {
    params.set('limit', String(Math.max(0, Math.floor(options.limit))));
  }
  const qs = params.toString();
  const url = `${nodePrefix(nodeId)}/api/attention/spans${qs ? `?${qs}` : ''}`;
  return requestJson<AttentionReportDto>(url, { timeoutMs: 15_000 });
}

export function clearNodeAttentionHistory(
  nodeId: string | null = null,
): Promise<{ ok: boolean; removed_files: number }> {
  return requestJson<{ ok: boolean; removed_files: number }>(
    `${nodePrefix(nodeId)}/api/attention/spans`,
    { method: 'DELETE', timeoutMs: 10_000 },
  );
}

// ---------------------------------------------------------------------------
// External JSON Locale Packs (`/api/locales` — always served by local WebUI host)
// ---------------------------------------------------------------------------

export function fetchLocales(): Promise<LocaleListResponseDto> {
  return requestJson<LocaleListResponseDto>('/api/locales', { timeoutMs: 8_000 });
}

export function fetchLocalePack(code: string): Promise<LocalePackDto> {
  return requestJson<LocalePackDto>(`/api/locales/${encodeURIComponent(code)}`, {
    timeoutMs: 8_000,
  });
}

export function uploadLocalePack(
  code: string,
  pack: LocalePackDto,
): Promise<{ ok: boolean; locale: LocaleSummaryDto }> {
  return requestJson<{ ok: boolean; locale: LocaleSummaryDto }>(
    `/api/locales/${encodeURIComponent(code)}`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(pack),
      timeoutMs: 10_000,
    },
  );
}

export function deleteLocalePack(code: string): Promise<{ ok: boolean; removed: boolean }> {
  return requestJson<{ ok: boolean; removed: boolean }>(
    `/api/locales/${encodeURIComponent(code)}`,
    { method: 'DELETE', timeoutMs: 8_000 },
  );
}

// ---------------------------------------------------------------------------
// Durable Workflows (`/api/workflows/*`, supports cross-node `/api/nodes/:id/...`)
// ---------------------------------------------------------------------------

export function fetchWorkflows(nodeId: string | null = null): Promise<WorkflowsListResponseDto> {
  return requestJson<WorkflowsListResponseDto>(`${nodePrefix(nodeId)}/api/workflows`, {
    timeoutMs: 10_000,
  });
}

export function fetchWorkflowRuns(
  nodeId: string | null = null,
): Promise<{ runs: WorkflowRunSummaryDto[] }> {
  return requestJson<{ runs: WorkflowRunSummaryDto[] }>(
    `${nodePrefix(nodeId)}/api/workflows/runs`,
    { timeoutMs: 10_000 },
  );
}

export function fetchWorkflowRunDetail(
  runId: string,
  nodeId: string | null = null,
): Promise<WorkflowRunDetailDto> {
  return requestJson<WorkflowRunDetailDto>(
    `${nodePrefix(nodeId)}/api/workflows/runs/${encodeURIComponent(runId)}`,
    { timeoutMs: 10_000 },
  );
}

export function fetchWorkflowStepOutput(
  runId: string,
  stepId: string,
  nodeId: string | null = null,
): Promise<WorkflowStepOutputDto> {
  return requestJson<WorkflowStepOutputDto>(
    `${nodePrefix(nodeId)}/api/workflows/runs/${encodeURIComponent(runId)}/step-output?step=${encodeURIComponent(stepId)}`,
    { timeoutMs: 10_000 },
  );
}

export function runWorkflow(
  target: string,
  inputs: Record<string, string> = {},
  cwd?: string,
  nodeId: string | null = null,
): Promise<{ ok: boolean; run_id: string; name: string; status: string; runner_pid?: number }> {
  return requestJson(`${nodePrefix(nodeId)}/api/workflows/run`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ target, inputs, cwd }),
    timeoutMs: 12_000,
  });
}

export function answerWorkflowRun(
  runId: string,
  value: string,
  resume = true,
  nodeId: string | null = null,
): Promise<{ ok: boolean; run_id: string; step_id: string; answer: string; resumed: boolean }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/workflows/runs/${encodeURIComponent(runId)}/answer`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ value, resume }),
      timeoutMs: 12_000,
    },
  );
}

export function resumeWorkflowRun(
  runId: string,
  opts: { from_drift?: boolean; reload?: boolean } = {},
  nodeId: string | null = null,
): Promise<{ ok: boolean; run_id: string; status: string }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/workflows/runs/${encodeURIComponent(runId)}/resume`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(opts),
      timeoutMs: 12_000,
    },
  );
}

export function cancelWorkflowRun(
  runId: string,
  nodeId: string | null = null,
): Promise<{ ok: boolean; run_id: string; status: string }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/workflows/runs/${encodeURIComponent(runId)}/cancel`,
    {
      method: 'POST',
      timeoutMs: 10_000,
    },
  );
}

export function toggleWorkflowTrigger(
  name: string,
  enabled: boolean,
): Promise<{ ok: boolean; name: string; enabled: boolean }> {
  return requestJson('/api/workflows/triggers', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, enabled }),
    timeoutMs: 8_000,
  });
}

export function upsertWorkflowTrigger(
  name: string,
  payload: UpsertWorkflowTriggerRequestDto,
): Promise<{
  ok: boolean;
  name: string;
  trigger: WorkflowTriggerDto;
  webhook_secret?: string | null;
}> {
  return requestJson(`/api/workflows/triggers/${encodeURIComponent(name)}`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
    timeoutMs: 10_000,
  });
}

export function deleteWorkflowTrigger(
  name: string,
): Promise<{ ok: boolean; name: string; removed: boolean }> {
  return requestJson(`/api/workflows/triggers/${encodeURIComponent(name)}`, {
    method: 'DELETE',
    timeoutMs: 8_000,
  });
}

export function gcWorkflowRuns(
  opts: { keep_days?: number; keep_max?: number; dry_run?: boolean } = {},
  nodeId: string | null = null,
): Promise<WorkflowGcResultDto> {
  return requestJson<WorkflowGcResultDto>(`${nodePrefix(nodeId)}/api/workflows/gc`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(opts),
    timeoutMs: 10_000,
  });
}

export function fetchInstalledPlugins(
  nodeId: string | null = null,
): Promise<PluginsListResponseDto> {
  return requestJson<PluginsListResponseDto>(`${nodePrefix(nodeId)}/api/plugins`, {
    timeoutMs: 8_000,
  });
}

export function updatePluginPermissions(
  pluginId: string,
  scopes: string[],
): Promise<{
  ok: boolean;
  plugin_id: string;
  granted_scopes: string[];
  provides_allowed?: boolean;
  service_autostart_allowed?: boolean;
}> {
  return requestJson<{
    ok: boolean;
    plugin_id: string;
    granted_scopes: string[];
    provides_allowed?: boolean;
    service_autostart_allowed?: boolean;
  }>(`/api/plugins/${encodeURIComponent(pluginId)}/permissions`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ scopes }),
    timeoutMs: 8_000,
  });
}

export function refreshPluginProbes(): Promise<{
  ok: boolean;
  plugins_rev: number;
  provides_status: Record<string, unknown>;
}> {
  return requestJson<{
    ok: boolean;
    plugins_rev: number;
    provides_status: Record<string, unknown>;
  }>('/api/plugins/probes/refresh', {
    method: 'POST',
    timeoutMs: 12_000,
  });
}

export function findHiveCapabilities(params: {
  cap?: string;
  labels?: string[];
  limit?: number;
}): Promise<HiveFindResponseDto> {
  const qs = new URLSearchParams();
  if (params.cap) qs.set('cap', params.cap);
  for (const l of params.labels ?? []) qs.append('label', l);
  if (params.limit) qs.set('limit', String(params.limit));
  const suffix = qs.toString();
  return requestJson<HiveFindResponseDto>(`/api/hive/find${suffix ? `?${suffix}` : ''}`, {
    timeoutMs: 8_000,
  });
}

export function fetchThemes(): Promise<ThemesListResponseDto> {
  return requestJson<ThemesListResponseDto>('/api/themes', {
    timeoutMs: 8_000,
  });
}

export function saveUserTheme(
  slug: string,
  rawJson: string,
): Promise<{ ok: boolean; theme: ColorThemeDto }> {
  return requestJson<{ ok: boolean; theme: ColorThemeDto }>(
    `/api/themes/${encodeURIComponent(slug)}`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: rawJson,
      timeoutMs: 8_000,
    },
  );
}

export function deleteUserTheme(
  slug: string,
): Promise<{ ok: boolean; id: string; removed: boolean }> {
  return requestJson<{ ok: boolean; id: string; removed: boolean }>(
    `/api/themes/${encodeURIComponent(slug)}`,
    {
      method: 'DELETE',
      timeoutMs: 8_000,
    },
  );
}

export function fetchMentionCandidates(
  query: string,
  nodeId: string | null = activeApiNodeId,
): Promise<MentionCandidateDto[]> {
  const params = new URLSearchParams();
  if (query) params.set('q', query);
  const qs = params.toString();
  return requestJson<MentionsListResponseDto>(
    `${nodePrefix(nodeId)}/api/mentions${qs ? `?${qs}` : ''}`,
    {
      timeoutMs: 5_000,
    },
  ).then((res) => res.items ?? []);
}

export function fetchSessionTasks(
  sessionId: string,
  nodeId: string | null = activeApiNodeId,
): Promise<SessionTasksResponseDto> {
  return requestJson<SessionTasksResponseDto>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/tasks`,
    { timeoutMs: 8_000 },
  );
}

export function cancelSessionTask(
  sessionId: string,
  req: CancelSessionTaskRequestDto,
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean; error?: string }> {
  return requestJson<{ ok: boolean; error?: string }>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/tasks/cancel`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 8_000,
    },
  );
}

export function fetchClusterTasks(): Promise<ClusterTasksResponseDto> {
  return requestJson<ClusterTasksResponseDto>('/api/cluster/tasks', {
    timeoutMs: 12_000,
  });
}

export function killRuntimeTask(
  req: KillRuntimeTaskRequestDto,
  nodeId: string | null = null,
): Promise<{ ok: boolean; error?: string }> {
  return requestJson<{ ok: boolean; error?: string }>(
    `${nodePrefix(nodeId)}/api/runtime/tasks/kill`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 8_000,
    },
  );
}

export function fetchBots(nodeId: string | null = null): Promise<{ bots: BotListItemDto[] }> {
  return requestJson<{ bots: BotListItemDto[] }>(`${nodePrefix(nodeId)}/api/bots?summary=1`, {
    timeoutMs: 10_000,
  });
}

export function fetchBotDetail(
  id: string,
  nodeId: string | null = null,
  opts?: { includeMessages?: boolean },
): Promise<BotDetailDto> {
  const qs = opts?.includeMessages ? '' : '?include_messages=0';
  return requestJson<BotDetailDto>(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}${qs}`,
    { timeoutMs: 10_000 },
  );
}

export function createBot(
  req: CreateBotRequestDto,
  nodeId: string | null = null,
): Promise<BotListItemDto> {
  return requestJson<BotListItemDto>(`${nodePrefix(nodeId)}/api/bots`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
    timeoutMs: 10_000,
  });
}

export function updateBot(
  id: string,
  req: UpdateBotRequestDto,
  nodeId: string | null = null,
): Promise<BotListItemDto> {
  return requestJson<BotListItemDto>(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 10_000,
    },
  );
}

export function deleteBot(
  id: string,
  deleteTriggers = true,
  nodeId: string | null = null,
): Promise<{ ok: boolean; id: string; deleted: boolean }> {
  const qs = deleteTriggers ? '?delete_triggers=true' : '?delete_triggers=false';
  return requestJson<{ ok: boolean; id: string; deleted: boolean }>(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}${qs}`,
    { method: 'DELETE', timeoutMs: 10_000 },
  );
}

export function updateBotMemory(
  id: string,
  content: string,
  nodeId: string | null = null,
): Promise<{ ok: boolean; id: string; bytes: number }> {
  return requestJson<{ ok: boolean; id: string; bytes: number }>(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/memory`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ content }),
      timeoutMs: 10_000,
    },
  );
}

export function ensureBotSession(
  id: string,
  nodeId: string | null = null,
): Promise<{ ok: boolean; session_id: string; bot: BotDetailDto['bot'] }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/session`,
    {
      method: 'POST',
      timeoutMs: 12_000,
    },
  );
}

export function fetchBotGoals(
  id: string,
  openOnly = false,
  nodeId: string | null = null,
): Promise<{ bot_id: string; goals: BotGoalDto[] }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/goals?open_only=${openOnly ? 'true' : 'false'}`,
    { timeoutMs: 8_000 },
  );
}

export function createBotGoal(
  id: string,
  req: {
    title: string;
    desired_state?: string;
    status?: BotGoalStatus;
    note?: string;
    wake_contract?: GoalWakeContractDto;
  },
  nodeId: string | null = null,
): Promise<{ ok: boolean; bot_id: string; goal: BotGoalDto }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/goals`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 10_000,
    },
  );
}

export function updateBotGoal(
  id: string,
  goalId: string,
  req: {
    title?: string;
    desired_state?: string;
    status?: BotGoalStatus;
    note?: string;
    wake_contract?: GoalWakeContractDto;
    clear_wake?: boolean;
  },
  nodeId: string | null = null,
): Promise<{
  ok: boolean;
  bot_id: string;
  goal: BotGoalDto;
}> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/goals/${encodeURIComponent(goalId)}`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 10_000,
    },
  );
}

export function deleteBotGoal(
  id: string,
  goalId: string,
  nodeId: string | null = null,
): Promise<{
  ok: boolean;
  bot_id: string;
  goal_id: string;
  deleted: boolean;
}> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/goals/${encodeURIComponent(goalId)}`,
    {
      method: 'DELETE',
      timeoutMs: 10_000,
    },
  );
}

export function fetchBotMessages(
  id: string,
  limit = 200,
  nodeId: string | null = null,
): Promise<{ bot_id: string; messages: BotMessageDto[] }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/messages?limit=${limit}`,
    { timeoutMs: 8_000 },
  );
}

export function sendBotProactiveMessage(
  id: string,
  req: { text: string; title?: string; level?: string; goal_id?: string; silent?: boolean },
  nodeId: string | null = null,
): Promise<{ ok: boolean; bot_id: string; message: BotMessageDto }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/messages`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 10_000,
    },
  );
}

export function markBotRead(
  id: string,
  messageId?: string | null,
  nodeId: string | null = null,
): Promise<{ ok: boolean; bot_id: string; unread_count: number }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/read`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(messageId ? { message_id: messageId } : {}),
      timeoutMs: 8_000,
    },
  );
}

export interface RecoverBotResponse {
  ok: boolean;
  bot_id: string;
  session_id: string | null;
  recycled_mux: boolean;
  retried: boolean;
}

export function recoverBot(
  id: string,
  opts: { retryLastPrompt?: boolean } = {},
  nodeId: string | null = null,
): Promise<RecoverBotResponse> {
  return requestJson<RecoverBotResponse>(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/recover`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ retry_last_prompt: opts.retryLastPrompt ?? true }),
      timeoutMs: 20_000,
    },
  );
}

export function rolloverBotSession(
  id: string,
  note?: string,
  nodeId: string | null = null,
): Promise<{
  ok: boolean;
  bot: BotDetailDto['bot'];
  previous_session_id?: string | null;
  session_id: string;
  archived_messages: number;
}> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/rollover`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ note: note || undefined }),
      timeoutMs: 15_000,
    },
  );
}

export function fetchBotDreamStatus(
  id: string,
  nodeId: string | null = null,
): Promise<BotDreamStatusDto> {
  return requestJson<BotDreamStatusDto>(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/dream-status`,
    { timeoutMs: 10_000 },
  );
}

export function triggerBotDream(
  id: string,
  opts: {
    mode?: 'auto' | 'light' | 'deep';
    dry_run?: boolean;
    rollover?: boolean;
    force?: boolean;
  } = {},
  nodeId: string | null = null,
): Promise<BotDreamRunOutcomeDto> {
  return requestJson<BotDreamRunOutcomeDto>(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/dream`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(opts),
      timeoutMs: 195_000,
    },
  );
}

export function promoteSessionToBot(
  sessionId: string,
  req: {
    id?: string;
    name?: string;
    description?: string;
    instructions?: string;
    mute_in_sidebar?: boolean;
  } = {},
  nodeId: string | null = activeApiNodeId,
): Promise<BotListItemDto> {
  return requestJson<BotListItemDto>(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/promote-bot`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 12_000,
    },
  );
}

export function fetchSessionQuestions(
  sessionId: string,
  nodeId: string | null = activeApiNodeId,
): Promise<{ questions: AsyncQuestionDto[] }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/questions`,
    { timeoutMs: 8_000 },
  );
}

export function respondSessionQuestion(
  sessionId: string,
  questionId: string,
  req: { decision: 'answer' | 'cancel'; answer?: string; resolved_by?: string },
  nodeId: string | null = activeApiNodeId,
): Promise<{ ok: boolean; delivered: boolean; question: AsyncQuestionDto }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/sessions/${encodeURIComponent(sessionId)}/questions/${encodeURIComponent(questionId)}/respond`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 15_000,
    },
  );
}

export function wakeBot(
  id: string,
  req: { prompt: string; delay_secs?: number; fire_at_unix?: number; source?: string },
  nodeId: string | null = null,
): Promise<{
  ok: boolean;
  bot_id: string;
  event_id: string;
  scheduled: boolean;
  fire_at_unix?: number | null;
  enqueued: boolean;
}> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/wake`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 10_000,
    },
  );
}

export function fetchBotTimers(
  id: string,
  nodeId: string | null = null,
): Promise<{ bot_id: string; timers: BotEnvelopeDto[] }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/timers`,
    { timeoutMs: 8_000 },
  );
}

export function cancelBotTimer(
  id: string,
  timerId: string,
  nodeId: string | null = null,
): Promise<{ ok: boolean; cancelled: boolean }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/timers/${encodeURIComponent(timerId)}`,
    { method: 'DELETE', timeoutMs: 8_000 },
  );
}

export function fetchAllBotRequests(
  pendingOnly = true,
  nodeId: string | null = null,
): Promise<{ requests: BotRequestDto[] }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bot-requests?pending_only=${pendingOnly ? 'true' : 'false'}`,
    { timeoutMs: 8_000 },
  );
}

export function fetchBotRequests(
  id: string,
  pendingOnly = false,
  nodeId: string | null = null,
): Promise<{ bot_id: string; requests: BotRequestDto[] }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(id)}/requests?pending_only=${pendingOnly ? 'true' : 'false'}`,
    { timeoutMs: 8_000 },
  );
}

export function respondBotRequest(
  botId: string,
  reqId: string,
  req: { decision: 'answer' | 'approve' | 'reject' | 'cancel'; answer?: string; resolved_by?: string },
  nodeId: string | null = null,
): Promise<{ ok: boolean; bot_id: string; request: BotRequestDto; woken: boolean }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/bots/${encodeURIComponent(botId)}/requests/${encodeURIComponent(reqId)}/respond`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 120_000,
    },
  );
}

export function fetchTriggers(
  opts: { target?: 'bot' | 'workflow'; botId?: string } = {},
  nodeId: string | null = null,
): Promise<TriggersListResponseDto> {
  const params = new URLSearchParams();
  if (opts.target) params.set('target', opts.target);
  if (opts.botId) params.set('bot_id', opts.botId);
  const qs = params.toString();
  return requestJson<TriggersListResponseDto>(
    `${nodePrefix(nodeId)}/api/triggers${qs ? `?${qs}` : ''}`,
    { timeoutMs: 8_000 },
  );
}

export function runTriggerNow(
  name: string,
  nodeId: string | null = null,
): Promise<{ ok: boolean; target_kind: string; status: string; bot_id?: string; run_id?: string }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/triggers/${encodeURIComponent(name)}/run`,
    { method: 'POST', timeoutMs: 10_000 },
  );
}

export function upsertTrigger(
  name: string,
  req: UpsertTriggerRequestDto,
  nodeId: string | null = null,
): Promise<{
  ok: boolean;
  name: string;
  trigger: UnifiedTriggerDto;
  webhook_secret?: string | null;
}> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/triggers/${encodeURIComponent(name)}`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
      timeoutMs: 10_000,
    },
  );
}

export function toggleTrigger(
  name: string,
  enabled: boolean,
  nodeId: string | null = null,
): Promise<{ ok: boolean; name: string; enabled: boolean }> {
  return requestJson(`${nodePrefix(nodeId)}/api/triggers/toggle`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ name, enabled }),
    timeoutMs: 8_000,
  });
}

export function deleteTrigger(
  name: string,
  nodeId: string | null = null,
): Promise<{ ok: boolean; name: string; removed: boolean }> {
  return requestJson(
    `${nodePrefix(nodeId)}/api/triggers/${encodeURIComponent(name)}`,
    { method: 'DELETE', timeoutMs: 8_000 },
  );
}

export function fetchStoreRecords(
  ns: string,
  opts: { prefix?: string; includeDeleted?: boolean } = {},
  nodeId: string | null = null,
): Promise<StoreRecordsResponseDto> {
  const params = new URLSearchParams();
  if (opts.prefix) params.set('prefix', opts.prefix);
  if (opts.includeDeleted) params.set('include_deleted', '1');
  const qs = params.toString();
  return requestJson<StoreRecordsResponseDto>(
    `${nodePrefix(nodeId)}/api/store/ns/${encodeURIComponent(ns)}${qs ? `?${qs}` : ''}`,
    { timeoutMs: 8_000 },
  );
}

export function putStoreRecord(
  ns: string,
  key: string,
  value: unknown,
  nodeId: string | null = null,
): Promise<StoreMutateResponseDto> {
  const encodedKey = key
    .split('/')
    .map((seg) => encodeURIComponent(seg))
    .join('/');
  return requestJson<StoreMutateResponseDto>(
    `${nodePrefix(nodeId)}/api/store/ns/${encodeURIComponent(ns)}/${encodedKey}`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ value }),
      timeoutMs: 8_000,
    },
  );
}

export type { InstalledPluginDto, MentionCandidateDto };
