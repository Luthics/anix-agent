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

/**
 * Decide whether mobile Bots view should display the full-screen Bot roster landing page.
 *
 * Eliminates the mobile Roster -> Chat flash:
 * - When a Bot is already selected (e.g. direct URL `/bots/<id>` or switched from bottom sheet),
 *   keep the chat shell mounted immediately on render #1 (even before `useEffect` sets loading)
 *   and only fall back to the full roster if loading that Bot explicitly failed.
 * - When no Bot is selected yet, stay in the chat shell while the roster is still loading or
 *   when `visibleBotsCount > 0` (auto-select effect is about to pick the first Bot immediately);
 *   show the full roster landing view only for a genuine empty state (0 bots).
 */
export function shouldShowMobileFullBotRoster(params: {
  isMobile: boolean;
  hasMatchingDetail: boolean;
  selectedBotId: string | null;
  detailFailedForCurrent: boolean;
  botsLoading: boolean;
  visibleBotsCount: number;
}): boolean {
  if (!params.isMobile || params.hasMatchingDetail) return false;
  if (params.selectedBotId) {
    return params.detailFailedForCurrent;
  }
  return !params.botsLoading && params.visibleBotsCount === 0;
}
