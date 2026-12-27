import { useCallback, useEffect, useState } from 'react';
import { sanitizeSidebarPinnedNavIds } from '../lib/sidebarNav';
import { readStorageString, writeStorageJson } from '../lib/storage';

export type HiveActiveWindow = '1h' | '6h' | '24h' | '7d' | 'all' | 'live';
export type ChatWidthPreset = 'default' | 'wide' | 'full';
export type TranscriptMode = 'compact' | 'standard' | 'detailed';
export type FoldedRepliesMode = 'all' | 'final';
export type SendKeyMode = 'mod_enter' | 'enter';
export type BotBusyDeliveryMode = 'steer' | 'queue';

export interface DisplayPrefs {
  /** Time window for showing agents on the Hive honeycomb canvas (`24h` default). Busy / pending / unread agents are always shown. */
  hiveActiveWindow: HiveActiveWindow;
  /** Show every matching agent orbiting a node without `+X` overflow collapse (default: `true`). */
  hiveShowAllAgents: boolean;
  /** Per-node cap used only when `hiveShowAllAgents` is `false`. */
  hiveMaxAgentsPerNode: number;

  /** Default visible sessions per project folder in sidebar (`0` = show all). */
  sidebarSessionsPerFolder: number;
  /** Show muted node host label on workspace headers in All-Nodes view. */
  sidebarShowNodeTag: boolean;
  /** Show runtime chip (`agy` / `codex`) on session rows. */
  sidebarShowAcpChip: boolean;
  /** Show last-active relative timestamps on session rows. */
  sidebarShowTimestamps: boolean;
  /** Ordered list of pinned top-left workspace nav IDs (`core:*` / `plugin:*`); `null` uses smart default. */
  sidebarPinnedNavIds: string[] | null;

  /** Conversation body font size in px (`13` compact / `14` default / `15` comfortable). */
  contentFontSize: 13 | 14 | 15;
  /** Code block font size in px (`11` / `12` / `13`). */
  codeFontSize: 11 | 12 | 13;
  /** Conversation reading width (`default` 748px / `wide` 960px / `full`). */
  chatWidth: ChatWidthPreset;
  /** Transcript presentation density (`compact` results-focused / `standard` key details / `detailed` flat steps). */
  transcriptMode: TranscriptMode;
  /** Which assistant replies remain visible outside folded completed turns (`all` vs `final`). */
  foldedReplies: FoldedRepliesMode;
  /** Condense per-message token/model tags and bottom composer telemetry pills. */
  compactMetrics: boolean;
  /** Show developer inspector chrome (WAL Tree, Git Diff, Telemetry rail buttons). */
  showDevControls: boolean;
  /** Expand reasoning/thinking cards by default (used in Detailed mode and expanded groups). */
  expandThinkingByDefault: boolean;
  /** Expand tool execution cards by default (used in Detailed mode and expanded groups). */
  expandToolsByDefault: boolean;
  /** Record local WebUI reading & attention spans (desktop + mobile/PWA) for Usage -> Attention. */
  trackAttention: boolean;
  /** Composer submit shortcut (`mod_enter` = ⌘/Ctrl+Enter, `enter` = Enter / Shift+Enter newline). */
  sendKeyMode: SendKeyMode;
  /** Default delivery mode when messaging a busy Bot (`steer` guides immediately; `queue` waits for turn end). */
  botBusyDelivery: BotBusyDeliveryMode;
  /** Trigger browser desktop notifications when the tab is hidden or window unfocused. */
  desktopNotifications: boolean;
  /** Play a soft synthesized chime alongside browser desktop notifications. */
  desktopNotifySound: boolean;
  /** Enable Anix Live UI (`:::ui` native interactive widgets) auto-injection on human root sessions. */
  visualUi: boolean;
}

export const DEFAULT_DISPLAY_PREFS: DisplayPrefs = {
  hiveActiveWindow: '24h',
  hiveShowAllAgents: true,
  hiveMaxAgentsPerNode: 12,
  sidebarSessionsPerFolder: 5,
  sidebarShowNodeTag: true,
  sidebarShowAcpChip: true,
  sidebarShowTimestamps: true,
  sidebarPinnedNavIds: null,
  contentFontSize: 14,
  codeFontSize: 12,
  chatWidth: 'default',
  transcriptMode: 'standard',
  foldedReplies: 'all',
  compactMetrics: false,
  showDevControls: true,
  expandThinkingByDefault: false,
  expandToolsByDefault: false,
  trackAttention: true,
  sendKeyMode: 'mod_enter',
  botBusyDelivery: 'steer',
  desktopNotifications: false,
  desktopNotifySound: true,
  visualUi: true,
};

export const COMPACT_MODE_PATCH: Partial<DisplayPrefs> = {
  transcriptMode: 'compact',
  compactMetrics: true,
  showDevControls: false,
};

export const STANDARD_MODE_PATCH: Partial<DisplayPrefs> = {
  transcriptMode: 'standard',
  compactMetrics: false,
  showDevControls: true,
};

export function isCompactModeEnabled(prefs: DisplayPrefs): boolean {
  return prefs.transcriptMode === 'compact' && prefs.compactMetrics && !prefs.showDevControls;
}

const STORAGE_KEY = 'anix.display.prefs.v1';

export function hiveWindowToMs(win: HiveActiveWindow): number | null {
  switch (win) {
    case '1h':
      return 60 * 60 * 1000;
    case '6h':
      return 6 * 60 * 60 * 1000;
    case '24h':
      return 24 * 60 * 60 * 1000;
    case '7d':
      return 7 * 24 * 60 * 60 * 1000;
    case 'live':
      return 0;
    case 'all':
      return null;
  }
}

export function hiveWindowShortLabel(win: HiveActiveWindow): string {
  switch (win) {
    case '1h':
      return '≤1h';
    case '6h':
      return '≤6h';
    case '24h':
      return '≤24h';
    case '7d':
      return '≤7d';
    case 'live':
      return 'Live';
    case 'all':
      return 'All';
  }
}

export function parseDisplayPrefs(raw: string | null): DisplayPrefs {
  try {
    if (!raw) return DEFAULT_DISPLAY_PREFS;
    const parsed = JSON.parse(raw) as Partial<DisplayPrefs>;
    if (!parsed || typeof parsed !== 'object') return DEFAULT_DISPLAY_PREFS;
    const validWindows: HiveActiveWindow[] = ['1h', '6h', '24h', '7d', 'all', 'live'];
    const validWidths: ChatWidthPreset[] = ['default', 'wide', 'full'];
    const validTranscriptModes: TranscriptMode[] = ['compact', 'standard', 'detailed'];
    const validFoldedReplies: FoldedRepliesMode[] = ['all', 'final'];
    const validSendKeys: SendKeyMode[] = ['mod_enter', 'enter'];
    const validBotDeliveries: BotBusyDeliveryMode[] = ['steer', 'queue'];
    const validFontSizes = [13, 14, 15] as const;
    const validCodeSizes = [11, 12, 13] as const;
    const expandThinkingByDefault =
      typeof parsed.expandThinkingByDefault === 'boolean'
        ? parsed.expandThinkingByDefault
        : DEFAULT_DISPLAY_PREFS.expandThinkingByDefault;
    const expandToolsByDefault =
      typeof parsed.expandToolsByDefault === 'boolean'
        ? parsed.expandToolsByDefault
        : DEFAULT_DISPLAY_PREFS.expandToolsByDefault;
    const fallbackTranscriptMode: TranscriptMode =
      expandThinkingByDefault || expandToolsByDefault
        ? 'detailed'
        : DEFAULT_DISPLAY_PREFS.transcriptMode;

    return {
      hiveActiveWindow: validWindows.includes(parsed.hiveActiveWindow as HiveActiveWindow)
        ? (parsed.hiveActiveWindow as HiveActiveWindow)
        : DEFAULT_DISPLAY_PREFS.hiveActiveWindow,
      hiveShowAllAgents:
        typeof parsed.hiveShowAllAgents === 'boolean'
          ? parsed.hiveShowAllAgents
          : DEFAULT_DISPLAY_PREFS.hiveShowAllAgents,
      hiveMaxAgentsPerNode:
        typeof parsed.hiveMaxAgentsPerNode === 'number' && parsed.hiveMaxAgentsPerNode >= 3
          ? Math.min(48, Math.round(parsed.hiveMaxAgentsPerNode))
          : DEFAULT_DISPLAY_PREFS.hiveMaxAgentsPerNode,
      sidebarSessionsPerFolder:
        typeof parsed.sidebarSessionsPerFolder === 'number' && parsed.sidebarSessionsPerFolder >= 0
          ? Math.min(50, Math.round(parsed.sidebarSessionsPerFolder))
          : DEFAULT_DISPLAY_PREFS.sidebarSessionsPerFolder,
      sidebarShowNodeTag:
        typeof parsed.sidebarShowNodeTag === 'boolean'
          ? parsed.sidebarShowNodeTag
          : DEFAULT_DISPLAY_PREFS.sidebarShowNodeTag,
      sidebarShowAcpChip:
        typeof parsed.sidebarShowAcpChip === 'boolean'
          ? parsed.sidebarShowAcpChip
          : DEFAULT_DISPLAY_PREFS.sidebarShowAcpChip,
      sidebarShowTimestamps:
        typeof parsed.sidebarShowTimestamps === 'boolean'
          ? parsed.sidebarShowTimestamps
          : DEFAULT_DISPLAY_PREFS.sidebarShowTimestamps,
      sidebarPinnedNavIds: sanitizeSidebarPinnedNavIds(parsed.sidebarPinnedNavIds),
      contentFontSize: validFontSizes.includes(parsed.contentFontSize as 13 | 14 | 15)
        ? (parsed.contentFontSize as 13 | 14 | 15)
        : DEFAULT_DISPLAY_PREFS.contentFontSize,
      codeFontSize: validCodeSizes.includes(parsed.codeFontSize as 11 | 12 | 13)
        ? (parsed.codeFontSize as 11 | 12 | 13)
        : DEFAULT_DISPLAY_PREFS.codeFontSize,
      chatWidth: validWidths.includes(parsed.chatWidth as ChatWidthPreset)
        ? (parsed.chatWidth as ChatWidthPreset)
        : DEFAULT_DISPLAY_PREFS.chatWidth,
      transcriptMode: validTranscriptModes.includes(parsed.transcriptMode as TranscriptMode)
        ? (parsed.transcriptMode as TranscriptMode)
        : fallbackTranscriptMode,
      foldedReplies: validFoldedReplies.includes(parsed.foldedReplies as FoldedRepliesMode)
        ? (parsed.foldedReplies as FoldedRepliesMode)
        : DEFAULT_DISPLAY_PREFS.foldedReplies,
      compactMetrics:
        typeof parsed.compactMetrics === 'boolean'
          ? parsed.compactMetrics
          : DEFAULT_DISPLAY_PREFS.compactMetrics,
      showDevControls:
        typeof parsed.showDevControls === 'boolean'
          ? parsed.showDevControls
          : DEFAULT_DISPLAY_PREFS.showDevControls,
      expandThinkingByDefault,
      expandToolsByDefault,
      trackAttention:
        typeof parsed.trackAttention === 'boolean'
          ? parsed.trackAttention
          : DEFAULT_DISPLAY_PREFS.trackAttention,
      sendKeyMode: validSendKeys.includes(parsed.sendKeyMode as SendKeyMode)
        ? (parsed.sendKeyMode as SendKeyMode)
        : DEFAULT_DISPLAY_PREFS.sendKeyMode,
      botBusyDelivery: validBotDeliveries.includes(parsed.botBusyDelivery as BotBusyDeliveryMode)
        ? (parsed.botBusyDelivery as BotBusyDeliveryMode)
        : DEFAULT_DISPLAY_PREFS.botBusyDelivery,
      desktopNotifications:
        typeof parsed.desktopNotifications === 'boolean'
          ? parsed.desktopNotifications
          : DEFAULT_DISPLAY_PREFS.desktopNotifications,
      desktopNotifySound:
        typeof parsed.desktopNotifySound === 'boolean'
          ? parsed.desktopNotifySound
          : DEFAULT_DISPLAY_PREFS.desktopNotifySound,
      visualUi:
        typeof parsed.visualUi === 'boolean'
          ? parsed.visualUi
          : DEFAULT_DISPLAY_PREFS.visualUi,
    };
  } catch {
    return DEFAULT_DISPLAY_PREFS;
  }
}

function loadPrefs(): DisplayPrefs {
  return parseDisplayPrefs(readStorageString(STORAGE_KEY));
}

export function useDisplayPrefs() {
  const [prefs, setPrefs] = useState<DisplayPrefs>(() => loadPrefs());

  useEffect(() => {
    writeStorageJson(STORAGE_KEY, prefs);
    const root = document.documentElement;
    root.style.setProperty('--anix-content-font-size', `${prefs.contentFontSize}px`);
    root.style.setProperty('--anix-content-font-size-secondary', `${prefs.contentFontSize - 1}px`);
    root.style.setProperty('--anix-code-font-size', `${prefs.codeFontSize}px`);
    const widthVal =
      prefs.chatWidth === 'full' ? '100%' : prefs.chatWidth === 'wide' ? '960px' : '748px';
    const composerWidthVal =
      prefs.chatWidth === 'full' ? '100%' : prefs.chatWidth === 'wide' ? '976px' : '764px';
    root.style.setProperty('--anix-chat-content-width', widthVal);
    root.style.setProperty('--anix-composer-card-max-width', composerWidthVal);
  }, [prefs]);

  const updatePrefs = useCallback((patch: Partial<DisplayPrefs>) => {
    setPrefs((prev) => ({ ...prev, ...patch }));
  }, []);

  const resetPrefs = useCallback(() => {
    setPrefs(DEFAULT_DISPLAY_PREFS);
  }, []);

  return { prefs, updatePrefs, resetPrefs };
}
