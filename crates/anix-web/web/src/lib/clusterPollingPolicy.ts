/**
 * Pure polling, throttling, and compatibility-bridge policies for cluster SSE streams.
 *
 * Kept framework-free so both hooks (`useClusterBots`, `App.tsx`) and Bun unit tests
 * execute the exact same deterministic rules.
 */

export const BOTS_FALLBACK_POLL_INTERVAL_MS = 15_000;
export const BOTS_SSE_SAFETY_RECONCILE_MS = 180_000;
export const BOTS_VISIBILITY_THROTTLE_MS = 30_000;

export const LEGACY_BOT_SESSIONS_BRIDGE_THROTTLE_MS = 2_500;

export const QUESTIONS_EVENT_THROTTLE_MS = 800;
export const QUESTIONS_VISIBILITY_THROTTLE_MS = 15_000;
export const QUESTIONS_BUSY_FALLBACK_SSE_MS = 45_000;
export const QUESTIONS_BUSY_FALLBACK_LEGACY_MS = 15_000;

export const SSE_NOTIF_COMPACT_COUNT_THRESHOLD = 30;

/**
 * When `/api/cluster/events` SSE is live (`streamLive === true`), disable the 15s
 * cluster-wide `/api/bots` fan-out and keep only a 3-minute safety reconciliation.
 * Older daemons without SSE keep the 15s fallback untouched.
 */
export function resolveClusterBotsPollIntervalMs(streamLive: boolean): number {
  return streamLive ? BOTS_SSE_SAFETY_RECONCILE_MS : BOTS_FALLBACK_POLL_INTERVAL_MS;
}

/**
 * Throttle tab-focus `visibilitychange` full-cluster Bot refreshes when SSE is live
 * so rapid app switching does not fan out across every node in the mesh.
 */
export function shouldRefreshBotsOnVisibility(
  lastFullFetchAtMs: number,
  nowMs: number,
  streamLive: boolean,
): boolean {
  if (!streamLive) return true;
  if (lastFullFetchAtMs <= 0) return true;
  return nowMs - lastFullFetchAtMs >= BOTS_VISIBILITY_THROTTLE_MS;
}

export interface LegacyBotSessionsBridgeInput {
  nodeId: string;
  botsGenCapableNodes: ReadonlySet<string>;
  hasBotSession: boolean;
  prevSyncAtMs: number;
  nowMs: number;
  /** True when the incoming `node_sessions` SSE frame itself advertised `has_bots_gen: true`. */
  eventHasBotsGen?: boolean;
}

/**
 * Decide whether a `node_sessions` SSE frame should trigger the legacy `/api/bots`
 * refresh bridge. Once a node advertises `bots_gen` capability (via `cluster_init.bots_gen_nodes`,
 * `node_sessions.has_bots_gen`, or `node_bots_changed`), it is skipped from frame 0 so routine
 * session ticks never duplicate `/api/bots` traffic; older daemons remain seamlessly supported.
 */
export function shouldRunLegacyBotSessionsBridge({
  nodeId,
  botsGenCapableNodes,
  hasBotSession,
  prevSyncAtMs,
  nowMs,
  eventHasBotsGen = false,
}: LegacyBotSessionsBridgeInput): boolean {
  if (!nodeId || eventHasBotsGen || botsGenCapableNodes.has(nodeId)) return false;
  if (!hasBotSession) return false;
  return nowMs - prevSyncAtMs >= LEGACY_BOT_SESSIONS_BRIDGE_THROTTLE_MS;
}

/**
 * Periodic fallback interval for `/api/sessions/{id}/questions`:
 * - Idle sessions: `null` (zero periodic polling; event-driven only).
 * - Busy session without live SSE: `15_000ms` fallback.
 * - Busy session with live SSE: `45_000ms` low-frequency safety check.
 */
export function resolveQuestionsFallbackIntervalMs(
  isBusy: boolean,
  streamLive: boolean,
): number | null {
  if (!isBusy) return null;
  return streamLive ? QUESTIONS_BUSY_FALLBACK_SSE_MS : QUESTIONS_BUSY_FALLBACK_LEGACY_MS;
}

/**
 * Refresh `/questions` on `visibilitychange` only when at least 15s elapsed since the last fetch.
 */
export function shouldRefreshQuestionsOnVisibility(
  lastFetchAtMs: number,
  nowMs: number,
): boolean {
  if (lastFetchAtMs <= 0) return true;
  return nowMs - lastFetchAtMs >= QUESTIONS_VISIBILITY_THROTTLE_MS;
}

/**
 * Check whether a `node_sessions` cluster SSE event targets the node hosting the currently
 * viewed session (so unrelated peer chatter never refreshes the active session's questions).
 */
export function shouldRefreshQuestionsForNodeEvent(
  evtNodeId: string | null | undefined,
  activeNodeId: string | null,
  localGatewayId: string | null,
): boolean {
  if (!evtNodeId) return false;
  const targetHost = activeNodeId ?? localGatewayId;
  if (!targetHost) return true;
  return evtNodeId === targetHost;
}

/**
 * Trailing-throttle delay for event-driven `/questions` refreshes (800ms window).
 * Returns `0` when ready to fire immediately, or remaining ms to coalesce burst events.
 */
export function computeQuestionsEventDelayMs(lastRunAtMs: number, nowMs: number): number {
  if (lastRunAtMs <= 0) return 0;
  const elapsed = nowMs - lastRunAtMs;
  return elapsed >= QUESTIONS_EVENT_THROTTLE_MS ? 0 : QUESTIONS_EVENT_THROTTLE_MS - elapsed;
}

/**
 * Detect whether an SSE-delivered notification slice was compacted (truncated bodies or
 * capped item count) so the inbox drawer silently fetches full `GET /api/hive/notifications`.
 */
export function isNotificationInboxLikelyCompacted(
  notifications: readonly { body?: string | null }[],
  totalUnreadCount?: number,
): boolean {
  if (typeof totalUnreadCount === 'number' && totalUnreadCount > notifications.length) {
    return true;
  }
  if (notifications.length >= SSE_NOTIF_COMPACT_COUNT_THRESHOLD) {
    return true;
  }
  return notifications.some((n) => typeof n.body === 'string' && n.body.endsWith('…'));
}
