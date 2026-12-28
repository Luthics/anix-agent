import { describe, expect, test } from 'bun:test';
import {
  isBotSessionBound,
  isRetryableBotDetailError,
  normalizeBotHostNodeId,
  resolveBotChatStage,
  resolveBotComposerMode,
  shouldShowMobileFullBotRoster,
} from '../src/lib/botViewState';

describe('botViewState: composer mode & no fallback flash', () => {
  test('uses legacy cold_starter ONLY when bot has no session_id', () => {
    expect(resolveBotComposerMode({ botSessionId: null, liveChatBound: false })).toBe(
      'cold_starter',
    );
    expect(resolveBotComposerMode({ botSessionId: undefined, liveChatBound: false })).toBe(
      'cold_starter',
    );
    expect(resolveBotComposerMode({ botSessionId: '   ', liveChatBound: false })).toBe(
      'cold_starter',
    );
    // Even if liveChatBound were somehow true without a session id, stay safe.
    expect(resolveBotComposerMode({ botSessionId: '', liveChatBound: true })).toBe('cold_starter');
  });

  test('never falls back to cold_starter while a warm Bot session is binding over WS', () => {
    expect(resolveBotComposerMode({ botSessionId: 's-0c097a4c52', liveChatBound: false })).toBe(
      'binding',
    );
    expect(resolveBotComposerMode({ botSessionId: 's-0c097a4c52', liveChatBound: true })).toBe(
      'live',
    );
  });
});

describe('botViewState: three-state chat stage & zero welcome flash', () => {
  test('returns binding (NEVER welcome) whenever a warm Bot has session_id and is not yet bound', () => {
    expect(
      resolveBotChatStage({
        hasSessionId: true,
        liveChatBound: false,
        hasMessages: false,
        isBusy: false,
      }),
    ).toBe('binding');
    expect(
      resolveBotChatStage({
        hasSessionId: true,
        liveChatBound: false,
        hasMessages: true,
        isBusy: true,
      }),
    ).toBe('binding');
  });

  test('returns chat when bound with messages or while busy', () => {
    expect(
      resolveBotChatStage({
        hasSessionId: true,
        liveChatBound: true,
        hasMessages: true,
        isBusy: false,
      }),
    ).toBe('chat');
    expect(
      resolveBotChatStage({
        hasSessionId: true,
        liveChatBound: true,
        hasMessages: false,
        isBusy: true,
      }),
    ).toBe('chat');
  });

  test('returns welcome ONLY for genuinely cold Bots or bound confirmed-empty idle sessions', () => {
    expect(
      resolveBotChatStage({
        hasSessionId: false,
        liveChatBound: false,
        hasMessages: false,
        isBusy: false,
      }),
    ).toBe('welcome');
    expect(
      resolveBotChatStage({
        hasSessionId: true,
        liveChatBound: true,
        hasMessages: false,
        isBusy: false,
      }),
    ).toBe('welcome');
  });
});

describe('botViewState: strict session binding guard', () => {
  test('requires matching view, bot, session_id, and normalized host node', () => {
    expect(
      isBotSessionBound({
        activeView: 'bots',
        selectedBotId: 'ai-music',
        targetSessionId: 's-bot-1',
        targetHostNodeId: 'debian-dev',
        activeNodeId: 'debian-dev',
        localGatewayId: 'luthicszhao-mb3',
        snapshotSessionId: 's-bot-1',
      }),
    ).toBe(true);

    // Local node normalization: null and localGatewayId match.
    expect(
      isBotSessionBound({
        activeView: 'bots',
        selectedBotId: 'local-bot',
        targetSessionId: 's-local-1',
        targetHostNodeId: null,
        activeNodeId: 'luthicszhao-mb3',
        localGatewayId: 'luthicszhao-mb3',
        snapshotSessionId: 's-local-1',
      }),
    ).toBe(true);

    // Still switching nodes (snapshot from another node or previous bot) => not bound.
    expect(
      isBotSessionBound({
        activeView: 'bots',
        selectedBotId: 'ai-music',
        targetSessionId: 's-bot-2',
        targetHostNodeId: 'debian-dev',
        activeNodeId: null,
        localGatewayId: 'luthicszhao-mb3',
        snapshotSessionId: 's-bot-2',
      }),
    ).toBe(false);

    // Previous Bot's snapshot still in state while switching to Bot B => not bound.
    expect(
      isBotSessionBound({
        activeView: 'bots',
        selectedBotId: 'bot-b',
        targetSessionId: 's-bot-b',
        targetHostNodeId: 'debian-dev',
        activeNodeId: 'debian-dev',
        localGatewayId: 'luthicszhao-mb3',
        snapshotSessionId: 's-bot-a',
      }),
    ).toBe(false);

    expect(normalizeBotHostNodeId('luthicszhao-mb3', 'luthicszhao-mb3')).toBeNull();
    expect(normalizeBotHostNodeId('debian-dev', 'luthicszhao-mb3')).toBe('debian-dev');
  });
});

describe('botViewState: mobile roster -> chat flash elimination', () => {
  test('never flashes full roster on render #1 of a direct Bot URL before detail effect runs', () => {
    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        hasMatchingDetail: false,
        selectedBotId: 'ai-music',
        detailFailedForCurrent: false,
        botsLoading: false,
        visibleBotsCount: 5,
      }),
    ).toBe(false);
  });

  test('never flashes full roster while switching from Bot A to Bot B on mobile', () => {
    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        hasMatchingDetail: false,
        selectedBotId: 'anix-agent',
        detailFailedForCurrent: false,
        botsLoading: false,
        visibleBotsCount: 10,
      }),
    ).toBe(false);
  });

  test('NEVER hijacks mobile Tier-2 chat back to legacy full roster when fetchBotDetail fails', () => {
    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        mobileMode: 'detail',
        hideRoster: false,
        hasMatchingDetail: false,
        selectedBotId: 'ai-music',
        detailFailedForCurrent: true,
        botsLoading: false,
        visibleBotsCount: 3,
      }),
    ).toBe(false);

    // Even without explicit mobileMode, a selected Bot whose detail failed must NEVER lock into full roster.
    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        hasMatchingDetail: false,
        selectedBotId: 'deleted-bot',
        detailFailedForCurrent: true,
        botsLoading: false,
        visibleBotsCount: 3,
      }),
    ).toBe(false);

    // Explicit `mobileMode: 'list'` shows full roster ONLY when `hideRoster` is false.
    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        mobileMode: 'list',
        hideRoster: false,
        hasMatchingDetail: false,
        selectedBotId: null,
        detailFailedForCurrent: false,
        botsLoading: false,
        visibleBotsCount: 3,
      }),
    ).toBe(true);
    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        mobileMode: 'list',
        hideRoster: true,
        hasMatchingDetail: false,
        selectedBotId: null,
        detailFailedForCurrent: false,
        botsLoading: false,
        visibleBotsCount: 3,
      }),
    ).toBe(false);
  });

  test('isRetryableBotDetailError classifies network/5xx/408/429 as retryable and 400/404 as non-retryable', () => {
    expect(isRetryableBotDetailError(new Error('Failed to fetch'))).toBe(true);
    expect(isRetryableBotDetailError({ status: 0 })).toBe(true);
    expect(isRetryableBotDetailError({ status: 408 })).toBe(true);
    expect(isRetryableBotDetailError({ status: 429 })).toBe(true);
    expect(isRetryableBotDetailError({ status: 502 })).toBe(true);
    expect(isRetryableBotDetailError({ status: 504 })).toBe(true);
    expect(isRetryableBotDetailError({ status: 404 })).toBe(false);
    expect(isRetryableBotDetailError({ status: 403 })).toBe(false);
  });

  test('never flashes full roster on /bots while bots are loading or about to auto-select Bot #1', () => {
    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        hasMatchingDetail: false,
        selectedBotId: null,
        detailFailedForCurrent: false,
        botsLoading: true,
        visibleBotsCount: 0,
      }),
    ).toBe(false);

    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        hasMatchingDetail: false,
        selectedBotId: null,
        detailFailedForCurrent: false,
        botsLoading: false,
        visibleBotsCount: 4,
      }),
    ).toBe(false);
  });

  test('shows full roster on mobile only when loaded with 0 bots (empty CTA), never on desktop', () => {
    expect(
      shouldShowMobileFullBotRoster({
        isMobile: true,
        hasMatchingDetail: false,
        selectedBotId: null,
        detailFailedForCurrent: false,
        botsLoading: false,
        visibleBotsCount: 0,
      }),
    ).toBe(true);

    expect(
      shouldShowMobileFullBotRoster({
        isMobile: false,
        hasMatchingDetail: false,
        selectedBotId: null,
        detailFailedForCurrent: false,
        botsLoading: false,
        visibleBotsCount: 0,
      }),
    ).toBe(false);
  });
});
