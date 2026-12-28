export type BotComposerMode = 'live' | 'binding' | 'cold_starter';

export type BotChatStage = 'chat' | 'binding' | 'welcome';

/**
 * Determine which main stage surface to render for the active Bot:
 * - `chat`: WebSocket snapshot is bound and has pure chat items or is actively busy.
 * - `binding`: Bot already has a persisted `session_id` and is awaiting WS snapshot binding.
 *   Never render `.anix-bots-welcome-wrap` here; keep `liveComposerSlot` docked at the bottom!
 * - `welcome`: ONLY when the Bot is genuinely cold (`!hasSessionId`) OR already bound and
 *   confirmed idle with zero pure chat messages.
 */
export function resolveBotChatStage(params: {
  hasSessionId: boolean;
  liveChatBound: boolean;
  hasMessages: boolean;
  isBusy: boolean;
}): BotChatStage {
  if (params.liveChatBound && (params.hasMessages || params.isBusy)) {
    return 'chat';
  }
  if (params.hasSessionId && !params.liveChatBound) {
    return 'binding';
  }
  return 'welcome';
}

/**
 * Normalize a host node identifier so local host references (`null`, `undefined`, `""`, or
 * `localGatewayId`) compare equal to `null`.
 */
export function normalizeBotHostNodeId(
  nodeId: string | null | undefined,
  localGatewayId?: string | null,
): string | null {
  const trimmed = nodeId?.trim() ?? '';
  if (!trimmed) return null;
  if (localGatewayId && trimmed === localGatewayId) return null;
  return trimmed;
}

/**
 * Determine which composer surface to mount for the active Bot:
 * - `cold_starter`: ONLY for genuinely cold Bots that have never created a session (`!botSessionId`).
 * - `binding`: Bot already has a `session_id`, waiting for cross-node WebSocket snapshot to bind.
 *   Never fall back to the legacy single-line `anix-bot-fallback-composer` in this state!
 * - `live`: Bot's underlying session snapshot is bound and ready to send.
 */
export function resolveBotComposerMode(params: {
  botSessionId?: string | null;
  liveChatBound: boolean;
}): BotComposerMode {
  const hasSession = Boolean(params.botSessionId && params.botSessionId.trim().length > 0);
  if (!hasSession) return 'cold_starter';
  return params.liveChatBound ? 'live' : 'binding';
}

/**
 * Verify that the live WebSocket `SessionSnapshot` is genuinely bound to the currently selected
 * Bot's target session on the matching host node (preventing 1-frame stale snapshot bleed when
 * switching between Bots or nodes).
 */
export function isBotSessionBound(params: {
  activeView: string;
  selectedBotId: string | null;
  targetSessionId: string | null;
  targetHostNodeId: string | null;
  activeNodeId: string | null;
  localGatewayId?: string | null;
  snapshotSessionId: string | null | undefined;
}): boolean {
  if (params.activeView !== 'bots') return false;
  if (!params.selectedBotId || !params.targetSessionId) return false;
  if (!params.snapshotSessionId || params.snapshotSessionId !== params.targetSessionId) {
    return false;
  }
  const expectedHost = normalizeBotHostNodeId(params.targetHostNodeId, params.localGatewayId);
  const currentHost = normalizeBotHostNodeId(params.activeNodeId, params.localGatewayId);
  return expectedHost === currentHost;
}

export const BOT_DETAIL_RETRY_DELAYS_MS = [600, 1200] as const;

/**
 * Determine whether a `fetchBotDetail` failure is transient and worth silent automatic retry
 * (network drops, timeouts, 429 rate limits, or 5xx proxy/gateway hiccups).
 */
export function isRetryableBotDetailError(err: unknown): boolean {
  if (!err || typeof err !== 'object') return true;
  const status = (err as { status?: unknown }).status;
  if (typeof status !== 'number') return true;
  return status === 0 || status === 408 || status === 429 || status >= 500;
}

/**
 * Decide whether mobile Bots view should display the full-screen Bot roster landing page.
 *
 * Guarantees zero deadlock on mobile Tier-2 (`mobileMode === 'detail'`):
 * - When `hideRoster` is true OR `mobileMode === 'detail'`, NEVER hijack the screen back to
 *   the legacy full-screen `mobile-full` Bot list (even if `fetchBotDetail` fails on weak
 *   networks — the chat header with `←` back + inline retry banner stays mounted!).
 * - When `mobileMode === 'list'` on mobile (and roster not hidden), render full-screen list.
 * - Legacy fallback when `mobileMode` is omitted: stay in chat shell whenever a Bot is selected
 *   (never deadlock-hijack on `detailFailedForCurrent`); only show full roster on a genuine
 *   empty state (0 bots and not loading).
 */
export function shouldShowMobileFullBotRoster(params: {
  isMobile: boolean;
  mobileMode?: 'list' | 'detail';
  hideRoster?: boolean;
  hasMatchingDetail: boolean;
  selectedBotId: string | null;
  detailFailedForCurrent: boolean;
  botsLoading: boolean;
  visibleBotsCount: number;
}): boolean {
  if (!params.isMobile || params.hideRoster) return false;
  if (params.mobileMode === 'detail') return false;
  if (params.mobileMode === 'list') return true;
  if (params.hasMatchingDetail || params.selectedBotId) return false;
  return !params.botsLoading && params.visibleBotsCount === 0;
}
