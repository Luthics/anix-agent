import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  Bot,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  CornerDownRight,
  Database,
  FileText,
  Folder,
  Gauge,
  Laptop,
  ListChecks,
  Loader2,
  MoreHorizontal,
  Network,
  Paperclip,
  Pencil,
  Plus,
  Puzzle,
  RefreshCw,
  Shield,
  SlidersHorizontal,
  Sparkles,
  Terminal,
  Trash2,
  X,
} from 'lucide-react';
import { fetchContext, fetchMentionCandidates, fetchWorkspaceFiles, uploadMedia } from '../api';
import { getAcpModelOptions } from '../lib/acpProfiles';
import { fmtCost, fmtDuration, fmtTokens, folderBaseName, shortModelLabel } from '../lib/format';
import { PlanChecklist, summarizePlanSteps } from './PlanChecklist';
import {
  INITIAL_PLAN_DRAWER_STATE,
  buildPlanDrawerScopeKey,
  dismissPlanDrawer,
  isPlanDrawerVisible,
  planStepsSignature,
  reconcilePlanDrawer,
} from '../lib/planDrawer';
import {
  buildClusterBotMentionCandidates,
  computeSlashCandidates,
  detectAtMention,
  type MentionSpan,
  type PaletteCandidate,
} from '../lib/slash';
import { botEntryKey, type ClusterBotEntry } from '../hooks/useClusterBots';
import { isLightNode } from '../lib/lightNode';
import {
  createClientMessageId,
  getTabDraftClientId,
  makeDraftKey,
  normalizeDraftText,
  readLegacyDraft,
  reconcileRemoteDraft,
  shouldRestoreFailedSendDraft,
  writeLegacyDraft,
  type JustSentDraftGuard,
} from '../lib/draftSync';
import { useI18n } from '../lib/i18n';
import {
  canSteerQueuedItem,
  filterVisibleQueuedItems,
  resolveComposerDelivery,
} from '../lib/composerDelivery';
import {
  broadcastPluginEvent,
  buildPopoverContextMessage,
  parsePluginBridgeMessage,
  registerPluginFrame,
} from '../lib/pluginBridge';
import {
  detectHostTheme,
  injectThemeIntoPluginDocument,
  readHostPluginThemeTokens,
} from '../lib/pluginTheme';
import { renderSlotIcon } from '../lib/slotIcons';
import {
  buildIframeAllowAttr,
  collectComposerActions,
  collectComposerSlashCommands,
  computeComposerAcceptAttr,
  matchFileIngestPlugin,
  partitionComposerActionsForMobile,
  resolvePluginAssetUrl,
  resolvePluginServiceUrl,
  validateInternalNavigatePath,
  type ResolvedComposerAction,
  type SlotWhenContext,
} from '../lib/uiSlots';
import type { SendKeyMode } from '../hooks/useDisplayPrefs';
import type {
  ApprovalPolicy,
  ContextBreakdownDto,
  GlobalMeshNode,
  HostInfo,
  InstalledPluginDto,
  MentionCandidateDto,
  PluginIngestedAttachment,
  PromptDelivery,
  QueuedPromptSnapshot,
  SessionSnapshot,
  UploadedMediaDto,
} from '../types';

interface ComposerProps {
  variant: 'hero' | 'docked';
  host: HostInfo | null;
  snapshot: SessionSnapshot | null;
  fallbackModel?: string | null;
  fallbackCwd?: string | null;
  /** Target session ID while its live WebSocket snapshot is still binding (keeps draft isolation & preserves typing). */
  targetSessionId?: string | null;
  /** True while waiting for an existing session's live WebSocket snapshot to bind (keeps full Composer mounted without flashing fallback UI). */
  binding?: boolean;
  activeNodeId: string | null;
  localNodeId?: string | null;
  clusterBots?: ClusterBotEntry[];
  currentBotKey?: string | null;
  gateways: GlobalMeshNode[];
  recentDirs: string[];
  onSelectNode: (nodeId: string | null) => void;
  onSelectDirectory: (dir: string) => void;
  onOpenHiveView: () => void;
  onOpenNewModal: () => void;
  compactMetrics?: boolean;
  /** Mobile compact single-row composer with bottom sheet for secondary options (desktop stays untouched). */
  isMobile?: boolean;
  visualUi?: boolean;
  onToggleVisualUi?: () => void;
  sendKeyMode?: SendKeyMode;
  /** Default delivery mode when sending while the worker is busy (`queue` for regular chat, `steer` for Bot chat). */
  defaultBusyDelivery?: PromptDelivery;
  /** Hide redundant steer/queue switch buttons in composer footer when the surface sends via direct steer by default. */
  hideBusyDeliverySwitch?: boolean;
  /** Hide non-human (`agent` / `subagent` / `workflow`) queued items in Bot pure conversation view while keeping them visible in Process (`full`) view. */
  hideNonHumanQueuedItems?: boolean;
  externalInsert?: { id: number; text: string; mode: 'quote' | 'insert' | 'replace' } | null;
  onConsumeExternalInsert?: () => void;
  /** Hide agent-only controls (model, effort, policy, folder tray, context dock) for plugin-provided human/external-bot conversations. */
  externalConversation?: boolean;
  /** Installed plugins for declarative `ui_slots` (composer_actions, composer_slash, composer_file_ingest). */
  installedPlugins?: InstalledPluginDto[];
  /** Current UI view context used to evaluate `ui_slots.*.when` expressions. */
  slotContext?: SlotWhenContext;
  /** Currently selected Bot ID (if viewing a Bot conversation). */
  activeBotId?: string | null;
  /** Notify PluginStatusBar to refresh immediately (`anix:refresh-status` or `refresh_status_bar: true`). */
  onRefreshStatusBar?: (pluginId?: string | null) => void;
  /** Navigate from a declarative composer slot action or popover iframe. */
  onSlotNavigate?: (target: {
    path?: string | null;
    pluginId?: string | null;
    menuId?: string | null;
    view?: Exclude<SlotWhenContext['view'], 'conversation'> | null;
    botId?: string | null;
    subpath?: string | null;
  }) => void;
  /** Show a host toast message triggered by a plugin slot action or bridge message. */
  onToast?: (text: string, kind?: 'info' | 'error' | 'success') => void;
  sending?: boolean;
  onSyncDraft?: (sessionId: string, text: string, nodeId: string | null) => void;
  onSend: (
    text: string,
    mediaIds: string[],
    delivery?: PromptDelivery,
    clientMessageId?: string,
  ) => Promise<boolean> | boolean;
  onSteerQueued?: (messageId?: string) => Promise<boolean> | boolean;
  onCancelQueued?: (messageId: string) => Promise<boolean> | boolean;
  onSlashCommand: (rawLine: string) => boolean;
  onInterrupt: () => void;
  onSetModel: (model: string, effort?: string) => void;
  onRefreshModels?: () => Promise<void> | void;
  refreshingModels?: boolean;
  onSetPolicy: (policy: ApprovalPolicy, mode?: string) => void;
  onCompact: () => void;
  onError: (msg: string) => void;
}

const POLICY_LABELS: Record<ApprovalPolicy, string> = {
  ask: 'Ask',
  auto: 'Auto',
  plan: 'Plan',
};

const POLICIES: ApprovalPolicy[] = ['ask', 'auto', 'plan'];

function QueueItemIcon() {
  return (
    <svg
      width="15"
      height="15"
      viewBox="0 0 16 16"
      fill="none"
      aria-hidden="true"
      className="anix-queue-icon"
    >
      <path
        d="M3 3.5H11.5M3 6.75H8.5M3.5 9.25V11.25C3.5 11.8023 3.94772 12.25 4.5 12.25H12.5M10.25 10L12.5 12.25L10.25 14.5"
        stroke="currentColor"
        strokeWidth="1.35"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function ContextRingSvg({ pct }: { pct: number }) {
  const r = 5.5;
  const circ = 2 * Math.PI * r;
  const clamped = Math.max(0, Math.min(100, pct));
  const offset = circ * (1 - clamped / 100);
  return (
    <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
      <circle
        cx="7"
        cy="7"
        r={r}
        fill="none"
        stroke="var(--anix-alias-border-l3)"
        strokeWidth="1.8"
      />
      <circle
        cx="7"
        cy="7"
        r={r}
        fill="none"
        stroke={
          clamped >= 85
            ? 'var(--anix-alias-state-warn-primary)'
            : 'var(--anix-alias-label-tertiary)'
        }
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeDasharray={circ}
        strokeDashoffset={offset}
        transform="rotate(-90 7 7)"
      />
    </svg>
  );
}

export function Composer({
  variant,
  host,
  snapshot,
  fallbackModel,
  fallbackCwd,
  targetSessionId,
  binding = false,
  activeNodeId,
  localNodeId,
  clusterBots,
  currentBotKey,
  gateways,
  recentDirs,
  onSelectNode,
  onSelectDirectory,
  onOpenHiveView,
  onOpenNewModal,
  compactMetrics = false,
  isMobile = false,
  visualUi = false,
  onToggleVisualUi,
  sendKeyMode = 'mod_enter',
  defaultBusyDelivery = 'queue',
  hideBusyDeliverySwitch: _hideBusyDeliverySwitch = false,
  hideNonHumanQueuedItems = false,
  externalInsert = null,
  onConsumeExternalInsert,
  externalConversation = false,
  installedPlugins = [],
  slotContext,
  activeBotId = null,
  onRefreshStatusBar,
  onSlotNavigate,
  onToast,
  sending = false,
  onSyncDraft,
  onSend,
  onSteerQueued,
  onCancelQueued,
  onSlashCommand,
  onInterrupt,
  onSetModel,
  onRefreshModels,
  refreshingModels = false,
  onSetPolicy,
  onCompact,
  onError,
}: ComposerProps) {
  const { t } = useI18n();
  const initialDraftKey = makeDraftKey(activeNodeId, snapshot?.session_id ?? targetSessionId);
  const initialServerDrafts = typeof snapshot?.draft_rev === 'number';
  const initialText = initialServerDrafts
    ? (snapshot?.draft_text ?? '')
    : binding && !snapshot
      ? ''
      : readLegacyDraft(initialDraftKey);
  const [text, setText] = useState(initialText);
  const [cursor, setCursor] = useState(initialText.length);
  const [attachments, setAttachments] = useState<UploadedMediaDto[]>([]);
  const [pluginAttachments, setPluginAttachments] = useState<PluginIngestedAttachment[]>([]);
  const [uploading, setUploading] = useState(false);
  const [busySlotKey, setBusySlotKey] = useState<string | null>(null);
  const [activeSlotPopover, setActiveSlotPopover] = useState<ResolvedComposerAction | null>(null);
  const [activePostPrompt, setActivePostPrompt] = useState<{
    entry: ResolvedComposerAction;
    value: string;
  } | null>(null);
  const [busyQueueIds, setBusyQueueIds] = useState<Record<string, boolean>>({});
  const [openQueueMenuId, setOpenQueueMenuId] = useState<string | null>(null);
  const [planExpanded, setPlanExpanded] = useState(false);
  const [planDrawerState, setPlanDrawerState] = useState(INITIAL_PLAN_DRAWER_STATE);
  const [openMenu, setOpenMenu] = useState<
    | 'model'
    | 'effort'
    | 'policy'
    | 'activity'
    | 'usage'
    | 'context'
    | 'device'
    | 'folder'
    | 'more'
    | 'mobile_plus'
    | null
  >(null);
  const [customDir, setCustomDir] = useState('');
  const [modelSearch, setModelSearch] = useState('');
  const [ctxBreakdown, setCtxBreakdown] = useState<ContextBreakdownDto | null>(null);
  const [mobileOptionsOpen, setMobileOptionsOpen] = useState(false);

  // Floating `/` slash & `@` mention/file palette state
  const [paletteDismissed, setPaletteDismissed] = useState(false);
  const [paletteIndex, setPaletteIndex] = useState(0);
  const [atFiles, setAtFiles] = useState<string[]>([]);
  const [atMentions, setAtMentions] = useState<MentionCandidateDto[]>([]);

  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const paletteListRef = useRef<HTMLDivElement | null>(null);
  const slotPopoverIframeRef = useRef<HTMLIFrameElement | null>(null);
  const slotPopoverEscCleanupRef = useRef<(() => void) | null>(null);

  const focusedWorker = useMemo(() => {
    if (!snapshot) return null;
    return (
      snapshot.workers.find((w) => w.worker_id === snapshot.focused_worker) ??
      snapshot.workers[0] ??
      null
    );
  }, [snapshot]);

  const sessionId = snapshot?.session_id;
  const draftSessionId = sessionId ?? targetSessionId ?? undefined;
  const isBindingDraft = Boolean(binding && !snapshot && targetSessionId);
  const draftKey = makeDraftKey(activeNodeId, draftSessionId);
  const supportsServerDraft = typeof snapshot?.draft_rev === 'number';
  const serverDraftText = snapshot?.draft_text ?? '';
  const serverDraftRev = snapshot?.draft_rev ?? 0;
  const serverDraftSourceClientId = snapshot?.draft_source_client_id ?? null;
  const tabDraftClientId = getTabDraftClientId();

  const textRef = useRef(text);
  textRef.current = text;
  const draftDirtyRef = useRef(false);
  const lastDraftKeyRef = useRef<string | null>(draftKey);
  const lastDraftMetaRef = useRef<{
    sessionId: string | null;
    nodeId: string | null;
    supportsServer: boolean;
    isBinding: boolean;
  }>({
    sessionId: draftSessionId ?? null,
    nodeId: activeNodeId,
    supportsServer: supportsServerDraft,
    isBinding: isBindingDraft,
  });
  const lastAppliedDraftRevRef = useRef(isBindingDraft ? -1 : serverDraftRev);
  const draftDebounceRef = useRef<number | null>(null);
  const activeSendOpsRef = useRef(0);
  const inFlightSendStatesRef = useRef<Set<{ userTyped: boolean }>>(new Set());
  const recentSyncedDraftsRef = useRef<{ key: string | null; texts: string[] }>({
    key: draftKey,
    texts: [],
  });
  const justSentRef = useRef<JustSentDraftGuard | null>(null);
  const onSyncDraftRef = useRef(onSyncDraft);
  onSyncDraftRef.current = onSyncDraft;

  const clearDraftDebounce = () => {
    if (draftDebounceRef.current !== null) {
      window.clearTimeout(draftDebounceRef.current);
      draftDebounceRef.current = null;
    }
  };

  const recordSyncedDraftText = (key: string | null, normalized: string) => {
    if (!key || !normalized) return;
    if (recentSyncedDraftsRef.current.key !== key) {
      recentSyncedDraftsRef.current = { key, texts: [normalized] };
      return;
    }
    const prev = recentSyncedDraftsRef.current.texts;
    if (prev[prev.length - 1] === normalized) return;
    const next = [...prev.filter((t) => t !== normalized), normalized];
    recentSyncedDraftsRef.current.texts = next.length > 8 ? next.slice(-8) : next;
  };

  const flushDraftFor = (
    meta: { sessionId: string | null; nodeId: string | null; supportsServer: boolean; isBinding?: boolean },
    rawValue: string,
  ) => {
    clearDraftDebounce();
    if (!meta.sessionId || meta.isBinding) return;
    const normalized = normalizeDraftText(rawValue);
    if (meta.supportsServer) {
      recordSyncedDraftText(makeDraftKey(meta.nodeId, meta.sessionId), normalized);
      onSyncDraftRef.current?.(meta.sessionId, normalized, meta.nodeId);
    } else {
      writeLegacyDraft(makeDraftKey(meta.nodeId, meta.sessionId), normalized);
    }
  };

  const scheduleDraftSync = (nextValue: string, immediate = false) => {
    const meta = lastDraftMetaRef.current;
    if (!meta.sessionId) return;
    if (meta.isBinding) {
      // Preserve text typed during the brief cross-node WS bind window; once snapshot binds,
      // the effect below keeps it and syncs it to the daemon.
      draftDirtyRef.current = true;
      return;
    }
    if (!meta.supportsServer) {
      writeLegacyDraft(makeDraftKey(meta.nodeId, meta.sessionId), nextValue);
      draftDirtyRef.current = false;
      return;
    }
    draftDirtyRef.current = true;
    clearDraftDebounce();
    if (immediate) {
      flushDraftFor(meta, nextValue);
      return;
    }
    draftDebounceRef.current = window.setTimeout(() => {
      draftDebounceRef.current = null;
      flushDraftFor(lastDraftMetaRef.current, textRef.current);
    }, 350);
  };

  const updateComposerText = (nextValue: string, immediate = false) => {
    textRef.current = nextValue;
    setText(nextValue);
    scheduleDraftSync(nextValue, immediate);
  };

  // Reconcile per-session drafts when switching sessions/nodes or when daemon broadcasts an
  // updated draft (from another tab/device/TUI or cleared on human prompt submission).
  useEffect(() => {
    const prevKey = lastDraftKeyRef.current;
    const prevMeta = lastDraftMetaRef.current;
    const sessionChanged = prevKey !== draftKey;

    if (
      sessionChanged &&
      prevKey &&
      !prevMeta.isBinding &&
      (draftDirtyRef.current || draftDebounceRef.current !== null)
    ) {
      flushDraftFor(prevMeta, textRef.current);
    }

    lastDraftKeyRef.current = draftKey;
    lastDraftMetaRef.current = {
      sessionId: draftSessionId ?? null,
      nodeId: activeNodeId,
      supportsServer: supportsServerDraft,
      isBinding: isBindingDraft,
    };

    if (!draftKey) {
      clearDraftDebounce();
      if (sessionChanged && textRef.current !== '') {
        textRef.current = '';
        setText('');
        setCursor(0);
      }
      draftDirtyRef.current = false;
      lastAppliedDraftRevRef.current = 0;
      return;
    }

    if (isBindingDraft) {
      clearDraftDebounce();
      if (sessionChanged) {
        if (textRef.current !== '') {
          textRef.current = '';
          setText('');
          setCursor(0);
        }
        setPaletteDismissed(false);
        draftDirtyRef.current = false;
        lastAppliedDraftRevRef.current = -1;
      }
      return;
    }

    if (!supportsServerDraft) {
      if (sessionChanged || (prevMeta.isBinding && !draftDirtyRef.current)) {
        const restored = readLegacyDraft(draftKey);
        textRef.current = restored;
        setText(restored);
        setCursor(restored.length);
        setPaletteDismissed(restored.length > 0);
        draftDirtyRef.current = false;
      } else if (prevMeta.isBinding && draftDirtyRef.current) {
        writeLegacyDraft(draftKey, textRef.current);
        draftDirtyRef.current = false;
      }
      return;
    }

    if (prevMeta.isBinding && !sessionChanged && draftDirtyRef.current) {
      lastAppliedDraftRevRef.current = serverDraftRev;
      scheduleDraftSync(textRef.current);
      return;
    }

    const decision = reconcileRemoteDraft({
      sessionChanged,
      localText: textRef.current,
      localDirty: draftDirtyRef.current,
      lastAppliedRev: lastAppliedDraftRevRef.current,
      incomingText: serverDraftText,
      incomingRev: serverDraftRev,
      sending: activeSendOpsRef.current > 0,
      localClientId: tabDraftClientId,
      incomingSourceClientId: serverDraftSourceClientId,
      draftKey,
      justSent: justSentRef.current,
    });
    if (sessionChanged) {
      justSentRef.current = null;
      recentSyncedDraftsRef.current = { key: draftKey, texts: [] };
    }
    lastAppliedDraftRevRef.current = decision.nextRev;
    draftDirtyRef.current = decision.nextDirty;
    if (decision.applyText) {
      textRef.current = decision.nextText;
      setText(decision.nextText);
      setCursor(decision.nextText.length);
      if (sessionChanged) {
        setPaletteDismissed(decision.nextText.length > 0);
      }
    }
  }, [
    draftKey,
    draftSessionId,
    activeNodeId,
    supportsServerDraft,
    isBindingDraft,
    serverDraftText,
    serverDraftRev,
    serverDraftSourceClientId,
    tabDraftClientId,
  ]);

  // Flush any pending debounced draft on unmount (e.g. switching to Hive/Usage or hero <-> docked),
  // but NEVER re-flush while an active send is in flight!
  useEffect(() => {
    return () => {
      if (activeSendOpsRef.current === 0 && (draftDirtyRef.current || draftDebounceRef.current !== null)) {
        flushDraftFor(lastDraftMetaRef.current, textRef.current);
      } else {
        clearDraftDebounce();
      }
    };
  }, []);

  // Prior human prompts in this session for Up/Down history recall.
  const promptHistory = useMemo(() => {
    const out: string[] = [];
    for (const item of snapshot?.timeline.items ?? []) {
      if (item.kind !== 'user_message') continue;
      if (item.origin && item.origin.kind !== 'human') continue;
      const trimmed = item.text.trim();
      if (!trimmed) continue;
      if (out[out.length - 1] !== trimmed) {
        out.push(trimmed);
      }
    }
    return out;
  }, [snapshot?.timeline.items]);
  const historyIdxRef = useRef(-1);
  const historyStashRef = useRef('');

  useEffect(() => {
    historyIdxRef.current = -1;
    historyStashRef.current = '';
  }, [draftKey]);

  // Apply external quote / insert / rewind-edit insertions into composer draft and focus textarea.
  const lastExternalInsertIdRef = useRef(0);
  useEffect(() => {
    if (!externalInsert || externalInsert.id === lastExternalInsertIdRef.current) return;
    lastExternalInsertIdRef.current = externalInsert.id;
    historyIdxRef.current = -1;
    const nextValue =
      externalInsert.mode === 'replace'
        ? externalInsert.text
        : externalInsert.mode === 'insert'
          ? textRef.current.length > 0
            ? `${textRef.current}${textRef.current.endsWith(' ') || textRef.current.endsWith('\n') ? '' : ' '}${externalInsert.text}`
            : externalInsert.text
          : textRef.current.trim().length > 0
            ? `${textRef.current.trimEnd()}\n\n${externalInsert.text}`
            : externalInsert.text;
    updateComposerText(nextValue, true);
    setCursor(nextValue.length);
    setPaletteDismissed(true);
    onConsumeExternalInsert?.();
    requestAnimationFrame(() => {
      const el = textareaRef.current;
      if (el) {
        el.focus();
        const end = el.value.length;
        el.setSelectionRange(end, end);
      }
    });
  }, [externalInsert, onConsumeExternalInsert]);

  const isBusy = Boolean(focusedWorker?.busy);
  const workerTotalTurns = focusedWorker?.total_turns ?? 0;
  const workerCtxTokens = focusedWorker?.context?.tokens ?? null;
  const workerModel = focusedWorker?.model ?? '';
  const loadedCtxSidRef = useRef<string | null>(null);

  const effectiveSlotContext = useMemo<SlotWhenContext>(
    () =>
      slotContext ?? {
        view: activeBotId ? 'bots' : 'chat',
        isMobile,
        hasSession: Boolean(snapshot),
        hasBot: Boolean(activeBotId),
      },
    [slotContext, activeBotId, isMobile, snapshot],
  );

  const matchedSlotActions = useMemo(
    () => collectComposerActions(installedPlugins, effectiveSlotContext),
    [installedPlugins, effectiveSlotContext],
  );
  const leftSlotActions = useMemo(
    () => matchedSlotActions.filter((entry) => entry.action.align !== 'right'),
    [matchedSlotActions],
  );
  const rightSlotActions = useMemo(
    () => matchedSlotActions.filter((entry) => entry.action.align === 'right'),
    [matchedSlotActions],
  );
  const mobileSlotPartition = useMemo(
    () => partitionComposerActionsForMobile(matchedSlotActions),
    [matchedSlotActions],
  );
  const matchedSlotSlashes = useMemo(
    () => collectComposerSlashCommands(installedPlugins, effectiveSlotContext),
    [installedPlugins, effectiveSlotContext],
  );
  const fileInputAccept = useMemo(
    () => computeComposerAcceptAttr(installedPlugins, effectiveSlotContext),
    [installedPlugins, effectiveSlotContext],
  );

  // Immediately clear stale dock stats, uploaded media attachments, and open popovers when
  // switching nodes, sessions, or Bots so Node A's `media_id` or popover iframe never leaks.
  useEffect(() => {
    setCtxBreakdown(null);
    loadedCtxSidRef.current = null;
    setAttachments([]);
    setPluginAttachments([]);
    setOpenMenu(null);
    setOpenQueueMenuId(null);
    setActiveSlotPopover(null);
    setActivePostPrompt(null);
    setPlanExpanded(false);
    setBusyQueueIds({});
    setModelSearch('');
    setMobileOptionsOpen(false);
  }, [sessionId, activeNodeId, activeBotId]);

  useEffect(() => {
    if (!isMobile) setMobileOptionsOpen(false);
  }, [isMobile]);

  useEffect(() => {
    if (!mobileOptionsOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMobileOptionsOpen(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [mobileOptionsOpen]);

  // Populate DSH bottom dock (Activity / Usage / ContextMeter) on session open and turn/telemetry
  // milestones — intentionally NOT on every timeline item/tool delta — with debouncing after initial load.
  useEffect(() => {
    if (!sessionId || variant !== 'docked' || externalConversation) return;
    let cancelled = false;
    const isInitialForSession = loadedCtxSidRef.current !== sessionId;
    const delayMs = isInitialForSession ? 0 : 300;
    const timer = window.setTimeout(() => {
      fetchContext(sessionId)
        .then((res) => {
          if (!cancelled) {
            loadedCtxSidRef.current = sessionId;
            setCtxBreakdown(res);
          }
        })
        .catch(() => {});
    }, delayMs);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [sessionId, variant, externalConversation, isBusy, workerTotalTurns, workerCtxTokens, workerModel]);

  useEffect(() => {
    if (!openMenu && !openQueueMenuId && !activeSlotPopover && !activePostPrompt) return;
    const onDocClick = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setOpenMenu(null);
        setOpenQueueMenuId(null);
        setActiveSlotPopover(null);
        setActivePostPrompt(null);
      }
    };
    const onDocKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        if (activeSlotPopover) setActiveSlotPopover(null);
        if (activePostPrompt) setActivePostPrompt(null);
        if (openMenu === 'mobile_plus') setOpenMenu(null);
      }
    };
    document.addEventListener('mousedown', onDocClick);
    document.addEventListener('keydown', onDocKey);
    return () => {
      document.removeEventListener('mousedown', onDocClick);
      document.removeEventListener('keydown', onDocKey);
    };
  }, [openMenu, openQueueMenuId, activeSlotPopover, activePostPrompt]);

  useEffect(() => {
    if ((openMenu === 'context' || openMenu === 'usage' || mobileOptionsOpen) && sessionId && !externalConversation) {
      fetchContext(sessionId)
        .then((res) => setCtxBreakdown(res))
        .catch(() => {});
    }
  }, [openMenu, mobileOptionsOpen, sessionId, externalConversation]);

  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = 'auto';
    const floor = isMobile ? 32 : variant === 'hero' ? 52 : 36;
    const cap = isMobile ? 120 : 280;
    el.style.height = `${Math.min(cap, Math.max(floor, el.scrollHeight))}px`;
  }, [text, variant, isMobile]);

  const isAcp = snapshot?.capabilities.kind.type === 'acp';
  const acpProfile =
    snapshot?.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;
  const isBootingAcp =
    Boolean(isAcp) &&
    isBusy &&
    (snapshot?.capabilities.available_models.length ?? 0) === 0 &&
    !focusedWorker?.model;
  const supportsNativeSteer = Boolean(snapshot?.capabilities.supports_native_steer);
  const queuedItems = useMemo<QueuedPromptSnapshot[]>(
    () => (focusedWorker?.queued_prompts ?? []).filter((q) => q.text.trim().length > 0),
    [focusedWorker?.queued_prompts],
  );
  const visibleQueuedItems = useMemo<QueuedPromptSnapshot[]>(
    () => filterVisibleQueuedItems(queuedItems, hideNonHumanQueuedItems),
    [queuedItems, hideNonHumanQueuedItems],
  );
  const hasQueuedMessages = queuedItems.length > 0;
  const hasVisibleQueuedMessages = visibleQueuedItems.length > 0;

  // Strictly capability-driven model catalog: never leak native models into ACP sessions!
  // For cold/dormant ACP sessions whose worker has not booted yet, fall back to cached
  // per-profile options discovered from previous handshakes on this host.
  const cachedAcpOptions = useMemo(
    () => (isAcp ? getAcpModelOptions(host, acpProfile) : []),
    [isAcp, acpProfile, host],
  );

  const selectableModels = useMemo(() => {
    if (!snapshot) return [];
    if (isAcp) {
      if (snapshot.capabilities.available_models.length > 0) {
        return snapshot.capabilities.available_models;
      }
      return cachedAcpOptions.map((o) => o.id);
    }
    return host?.known_models ?? [];
  }, [snapshot, isAcp, cachedAcpOptions, host?.known_models]);

  const recentSelectableModels = useMemo(() => {
    const rawRecent = host?.recent_models ?? [];
    if (rawRecent.length === 0 || selectableModels.length === 0) return [];
    const allowedLower = new Map<string, string>();
    for (const m of selectableModels) {
      allowedLower.set(m.toLowerCase(), m);
    }
    const out: string[] = [];
    const seen = new Set<string>();
    const acpPrefix = isAcp && acpProfile ? `acp:${acpProfile.toLowerCase()}/` : null;
    for (const r of rawRecent) {
      const trimmed = r.trim();
      const lower = trimmed.toLowerCase();
      if (acpPrefix) {
        if (!lower.startsWith(acpPrefix)) continue;
        const bare = trimmed.slice(acpPrefix.length);
        const canonical = allowedLower.get(bare.toLowerCase());
        if (canonical && !seen.has(canonical.toLowerCase())) {
          seen.add(canonical.toLowerCase());
          out.push(canonical);
        }
      } else {
        if (lower.startsWith('acp:')) continue;
        const canonical = allowedLower.get(lower);
        if (canonical && !seen.has(canonical.toLowerCase())) {
          seen.add(canonical.toLowerCase());
          out.push(canonical);
        }
      }
    }
    return out.slice(0, 6);
  }, [host?.recent_models, selectableModels, isAcp, acpProfile]);

  const modelOptionById = useMemo(() => {
    const map = new Map<string, { label: string; group?: string | null }>();
    const liveOpts = snapshot?.capabilities.model_options ?? [];
    const sourceOpts = liveOpts.length > 0 ? liveOpts : cachedAcpOptions;
    for (const opt of sourceOpts) {
      map.set(opt.id, { label: opt.label, group: opt.group });
    }
    if (!isAcp) {
      const providers = host?.configured_providers ?? [];
      for (const raw of host?.known_models ?? []) {
        if (map.has(raw)) continue;
        const slash = raw.indexOf('/');
        if (slash > 0) {
          const head = raw.slice(0, slash);
          const tail = raw.slice(slash + 1);
          if (
            tail &&
            providers.some((p) => p.toLowerCase() === head.toLowerCase())
          ) {
            map.set(raw, { label: tail, group: head });
          }
        }
      }
    }
    return map;
  }, [snapshot?.capabilities.model_options, cachedAcpOptions, isAcp, host?.configured_providers, host?.known_models]);

  const filteredModels = useMemo(() => {
    const q = modelSearch.trim().toLowerCase();
    if (!q) return selectableModels;
    return selectableModels.filter((m) => {
      if (m.toLowerCase().includes(q)) return true;
      const opt = modelOptionById.get(m);
      if (!opt) return false;
      return (
        opt.label.toLowerCase().includes(q) ||
        Boolean(opt.group && opt.group.toLowerCase().includes(q))
      );
    });
  }, [selectableModels, modelSearch, modelOptionById]);

  const currentModelRaw =
    focusedWorker?.model ||
    (snapshot?.draft_model && snapshot.draft_model !== 'default' ? snapshot.draft_model : '') ||
    (!isAcp ? fallbackModel || '' : '');
  const currentProvider =
    focusedWorker?.provider ||
    (snapshot?.draft_provider && snapshot.draft_provider !== '-' ? snapshot.draft_provider : '');
  const currentModelDisplay = isBootingAcp
    ? `Connecting ${acpProfile}…`
    : focusedWorker?.model_label ||
      modelOptionById.get(currentModelRaw)?.label ||
      shortModelLabel(currentProvider, currentModelRaw);

  const effortSpec = snapshot?.capabilities.effort ?? null;
  const effortOptions = effortSpec?.available ?? [];
  const currentEffort = effortSpec?.current || snapshot?.draft_effort || 'default';

  const activeMention: MentionSpan | null = useMemo(
    () => (paletteDismissed ? null : detectAtMention(text, cursor)),
    [text, cursor, paletteDismissed],
  );

  const mentionQuery = activeMention?.query;
  useEffect(() => {
    if (mentionQuery === undefined) {
      setAtFiles([]);
      setAtMentions([]);
      return;
    }
    let cancelled = false;
    const timer = window.setTimeout(() => {
      fetchWorkspaceFiles(sessionId, mentionQuery)
        .then((list) => {
          if (!cancelled) setAtFiles(list);
        })
        .catch(() => {
          if (!cancelled) setAtFiles([]);
        });
      fetchMentionCandidates(mentionQuery)
        .then((list) => {
          if (!cancelled) setAtMentions(list);
        })
        .catch(() => {
          if (!cancelled) setAtMentions([]);
        });
    }, 65);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [sessionId, mentionQuery]);

  const { paletteMode, paletteCandidates } = useMemo<{
    paletteMode: 'file' | 'slash' | null;
    paletteCandidates: PaletteCandidate[];
  }>(() => {
    if (paletteDismissed) return { paletteMode: null, paletteCandidates: [] };

    if (activeMention) {
      const botItems = buildClusterBotMentionCandidates(
        (clusterBots ?? []).map((entry) => ({
          key: botEntryKey(entry.hostNodeId, entry.item.bot.id),
          hostNodeId: entry.hostNodeId,
          id: entry.item.bot.id,
          name: entry.item.bot.name,
          description: entry.item.bot.description ?? '',
          tags: entry.item.bot.tags,
          enabled: entry.item.bot.enabled,
        })),
        activeMention.query,
        localNodeId,
        currentBotKey,
      );
      const seenInserts = new Set(botItems.map((it) => it.insertValue.trim().toLowerCase()));
      const mentionItems: PaletteCandidate[] = atMentions
        .filter((m) => !seenInserts.has(m.insert_value.trim().toLowerCase()))
        .map((m) => ({
          id: `mention:${m.id}`,
          label: m.label,
          description: m.description,
          badge: m.badge,
          insertValue: m.insert_value,
          executeOnEnter: false,
          kind: 'mention',
          mentionKind: m.kind === 'bot' ? 'bot' : m.kind === 'skill' ? 'skill' : 'plugin',
        }));
      const fileItems: PaletteCandidate[] = atFiles.map((filePath) => {
        const slashIdx = filePath.lastIndexOf('/');
        const base = slashIdx >= 0 ? filePath.slice(slashIdx + 1) : filePath;
        const dir = slashIdx >= 0 ? filePath.slice(0, slashIdx) : '';
        return {
          id: `file:${filePath}`,
          label: base,
          description: dir,
          insertValue: `@${filePath} `,
          executeOnEnter: false,
          kind: 'file',
        };
      });
      const items = [...botItems, ...mentionItems, ...fileItems].slice(0, 28);
      return { paletteMode: items.length > 0 ? 'file' : null, paletteCandidates: items };
    }

    const slashItems = computeSlashCandidates(
      text,
      snapshot?.capabilities ?? null,
      selectableModels,
      host?.acp_available ?? false,
      host?.custom_commands ?? [],
      matchedSlotSlashes.map((s) => ({
        command: s.slash.command,
        description: s.slash.description,
        pluginName: s.plugin.name,
        pluginId: s.plugin.id,
      })),
    );
    if (slashItems && slashItems.length > 0) {
      return { paletteMode: 'slash', paletteCandidates: slashItems };
    }
    return { paletteMode: null, paletteCandidates: [] };
  }, [
    paletteDismissed,
    activeMention,
    clusterBots,
    localNodeId,
    currentBotKey,
    atMentions,
    atFiles,
    text,
    snapshot?.capabilities,
    selectableModels,
    host?.acp_available,
    host?.custom_commands,
    matchedSlotSlashes,
  ]);

  useEffect(() => {
    setPaletteIndex(0);
  }, [paletteMode, text]);

  useEffect(() => {
    const list = paletteListRef.current;
    if (!list) return;
    const el = list.children[paletteIndex] as HTMLElement | undefined;
    el?.scrollIntoView({ block: 'nearest' });
  }, [paletteIndex]);

  const applyCandidate = (cand: PaletteCandidate, triggeredByEnter: boolean) => {
    if ((cand.kind === 'file' || cand.kind === 'mention') && activeMention) {
      const nextText =
        text.slice(0, activeMention.start) + cand.insertValue + text.slice(activeMention.end);
      const nextCursor = activeMention.start + cand.insertValue.length;
      updateComposerText(nextText);
      setCursor(nextCursor);
      setPaletteDismissed(false);
      requestAnimationFrame(() => {
        const el = textareaRef.current;
        if (el) {
          el.focus();
          el.setSelectionRange(nextCursor, nextCursor);
        }
      });
      return;
    }

    if (triggeredByEnter && cand.executeOnEnter) {
      const handled = onSlashCommand(cand.insertValue.trim());
      updateComposerText('', true);
      setCursor(0);
      setPaletteDismissed(false);
      if (!handled && snapshot) {
        void onSend(cand.insertValue.trim(), []);
      }
      return;
    }

    updateComposerText(cand.insertValue);
    setCursor(cand.insertValue.length);
    setPaletteDismissed(false);
    requestAnimationFrame(() => {
      const el = textareaRef.current;
      if (el) {
        el.focus();
        el.setSelectionRange(cand.insertValue.length, cand.insertValue.length);
      }
    });
  };

  const insertTextIntoComposer = useCallback(
    (snippet: string, mode: 'insert' | 'replace' = 'insert') => {
      const clean = snippet;
      if (!clean) return;
      historyIdxRef.current = -1;
      justSentRef.current = null;
      const nextValue =
        mode === 'replace'
          ? clean
          : textRef.current.length > 0
            ? `${textRef.current}${textRef.current.endsWith(' ') || textRef.current.endsWith('\n') ? '' : ' '}${clean}`
            : clean;
      updateComposerText(nextValue, true);
      setCursor(nextValue.length);
      setPaletteDismissed(true);
      requestAnimationFrame(() => {
        const el = textareaRef.current;
        if (el) {
          el.focus();
          const end = el.value.length;
          el.setSelectionRange(end, end);
        }
      });
    },
    [],
  );

  const emitSlotToast = useCallback(
    (message: string, tone?: string | null) => {
      const clean = message.trim();
      if (!clean) return;
      const kind = tone === 'error' ? 'error' : tone === 'success' ? 'success' : 'info';
      if (onToast) {
        onToast(clean, kind);
      } else if (kind === 'error') {
        onError(clean);
      }
    },
    [onError, onToast],
  );

  const applySlotActionResponse = useCallback(
    async (
      pluginId: string,
      data: Record<string, unknown>,
      allowAutoSend: boolean,
    ) => {
      if (typeof data.toast === 'string' && data.toast.trim()) {
        emitSlotToast(data.toast, typeof data.tone === 'string' ? data.tone : 'info');
      } else if (
        data.toast &&
        typeof data.toast === 'object' &&
        typeof (data.toast as { message?: unknown }).message === 'string'
      ) {
        const toastObj = data.toast as { message: string; tone?: string };
        emitSlotToast(toastObj.message, toastObj.tone);
      }
      if (data.refresh_status_bar === true) {
        onRefreshStatusBar?.(pluginId);
      } else if (typeof data.refresh_status_bar === 'string' && data.refresh_status_bar.trim()) {
        onRefreshStatusBar?.(data.refresh_status_bar.trim());
      }
      if (typeof data.insert_text === 'string' && data.insert_text.length > 0) {
        insertTextIntoComposer(data.insert_text, 'insert');
      }
      if (typeof data.send_text === 'string' && data.send_text.trim().length > 0) {
        if (allowAutoSend && snapshot) {
          const effectiveDelivery = resolveComposerDelivery(undefined, defaultBusyDelivery, {
            isBusy,
            isBootingAcp,
            supportsNativeSteer,
          });
          await onSend(
            data.send_text.trim(),
            [],
            effectiveDelivery,
            createClientMessageId(),
          );
        } else {
          insertTextIntoComposer(data.send_text, 'insert');
        }
      }
    },
    [
      defaultBusyDelivery,
      emitSlotToast,
      insertTextIntoComposer,
      isBootingAcp,
      isBusy,
      onRefreshStatusBar,
      onSend,
      snapshot,
      supportsNativeSteer,
    ],
  );

  const executeSlotPost = useCallback(
    async (
      entry: ResolvedComposerAction,
      promptInput?: string,
    ) => {
      const url = resolvePluginServiceUrl(entry.plugin.id, entry.action.endpoint, activeNodeId);
      if (!url) {
        emitSlotToast(t('slots.unsafe_endpoint'), 'error');
        return;
      }
      setBusySlotKey(entry.key);
      try {
        const res = await fetch(url, {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({
            action_id: entry.action.id,
            session_id: sessionId ?? null,
            node_id: activeNodeId ?? null,
            bot_id: activeBotId ?? null,
            view: effectiveSlotContext.view,
            text: textRef.current,
            ...(promptInput !== undefined ? { prompt: promptInput } : {}),
          }),
        });
        if (!res.ok) {
          emitSlotToast(t('slots.action_failed'), 'error');
          return;
        }
        try {
          const data = (await res.json()) as Record<string, unknown>;
          const canSendAction = entry.action.permissions?.includes('composer:send') ?? false;
          await applySlotActionResponse(entry.plugin.id, data, canSendAction);
        } catch {
          // 2xx with empty body is valid.
        }
      } catch {
        emitSlotToast(t('slots.action_failed'), 'error');
      } finally {
        setBusySlotKey((prev) => (prev === entry.key ? null : prev));
      }
    },
    [
      activeBotId,
      activeNodeId,
      applySlotActionResponse,
      effectiveSlotContext.view,
      emitSlotToast,
      sessionId,
      t,
    ],
  );

  const triggerSlotAction = useCallback(
    (entry: ResolvedComposerAction) => {
      setOpenMenu(null);
      if (entry.action.kind === 'navigate') {
        setActiveSlotPopover(null);
        setActivePostPrompt(null);
        const cleanPath = validateInternalNavigatePath(entry.action.path);
        if (cleanPath) {
          onSlotNavigate?.({ path: cleanPath });
        } else if (entry.action.menu_id) {
          onSlotNavigate?.({
            pluginId: entry.plugin.id,
            menuId: entry.action.menu_id,
          });
        }
        return;
      }
      if (entry.action.kind === 'popover_iframe') {
        setActivePostPrompt(null);
        setActiveSlotPopover((prev) => (prev?.key === entry.key ? null : entry));
        return;
      }
      if (entry.action.kind === 'post') {
        setActiveSlotPopover(null);
        if (entry.action.prompt_placeholder) {
          setActivePostPrompt((prev) =>
            prev?.entry.key === entry.key ? null : { entry, value: '' },
          );
          return;
        }
        setActivePostPrompt(null);
        void executeSlotPost(entry);
      }
    },
    [executeSlotPost, onSlotNavigate],
  );

  // Push read-only host context + host theme into mounted `popover_iframe` (0 resident when closed).
  const postSlotPopoverContext = useCallback(() => {
    const iframe = slotPopoverIframeRef.current;
    const win = iframe?.contentWindow;
    if (!win || !activeSlotPopover) return;
    const theme = detectHostTheme();
    const themeTokens = readHostPluginThemeTokens(theme);
    try {
      const doc = iframe?.contentDocument;
      if (doc?.documentElement) {
        injectThemeIntoPluginDocument(doc, theme, themeTokens);
      }
    } catch {
      // Ignore cross-origin restrictions if any.
    }
    win.postMessage(
      buildPopoverContextMessage({
        view: effectiveSlotContext.view,
        nodeId: activeNodeId ?? null,
        sessionId: sessionId ?? null,
        botId: activeBotId ?? null,
        theme,
      }),
      window.location.origin,
    );
  }, [activeBotId, activeNodeId, activeSlotPopover, effectiveSlotContext.view, sessionId]);

  // Register live `popover_iframe` in centralized `pluginBridge` and immediately unregister on close.
  const activePopoverFrameId = activeSlotPopover ? `popover_iframe:${activeSlotPopover.key}` : null;
  useEffect(() => {
    if (!activeSlotPopover || !activePopoverFrameId) {
      slotPopoverEscCleanupRef.current?.();
      slotPopoverEscCleanupRef.current = null;
      return;
    }
    const iframe = slotPopoverIframeRef.current;
    if (!iframe) return;
    const unregister = registerPluginFrame({
      frameId: activePopoverFrameId,
      pluginId: activeSlotPopover.plugin.id,
      kind: 'popover_iframe',
      iframe,
      permissions: new Set(activeSlotPopover.action.permissions ?? []),
    });
    const obs = new MutationObserver(() => postSlotPopoverContext());
    obs.observe(document.body, {
      attributes: true,
      attributeFilter: ['data-anix-dark', 'data-anix-theme-id'],
    });
    return () => {
      obs.disconnect();
      slotPopoverEscCleanupRef.current?.();
      slotPopoverEscCleanupRef.current = null;
      unregister();
    };
  }, [activePopoverFrameId, activeSlotPopover, postSlotPopoverContext]);

  // Re-push context whenever active view/session/bot changes while popover is open.
  useEffect(() => {
    if (activeSlotPopover) {
      postSlotPopoverContext();
    }
  }, [activeSlotPopover, postSlotPopoverContext]);

  // Same-origin postMessage bridge scoped exclusively to the active `popover_iframe`.
  useEffect(() => {
    if (!activeSlotPopover || !activePopoverFrameId) return;
    const allowAutoSend = activeSlotPopover.action.permissions?.includes('composer:send') ?? false;
    const onMsg = (ev: MessageEvent) => {
      if (ev.origin !== window.location.origin) return;
      const win = slotPopoverIframeRef.current?.contentWindow;
      if (!win || ev.source !== win) return;
      const parsed = parsePluginBridgeMessage(ev.data, {
        pluginId: activeSlotPopover.plugin.id,
        allowAutoSend,
      });
      if (!parsed) return;
      if (parsed.type === 'anix:ready') {
        postSlotPopoverContext();
        return;
      }
      if (parsed.type === 'anix:close') {
        setActiveSlotPopover(null);
        return;
      }
      if (parsed.type === 'anix:toast') {
        emitSlotToast(parsed.message, parsed.tone);
        return;
      }
      if (parsed.type === 'anix:refresh-status') {
        onRefreshStatusBar?.(parsed.pluginId);
        return;
      }
      if (parsed.type === 'anix:event') {
        broadcastPluginEvent(parsed.name, parsed.payload, {
          excludeFrameId: activePopoverFrameId,
        });
        return;
      }
      if (parsed.type === 'anix:navigate') {
        setActiveSlotPopover(null);
        if (parsed.path) {
          onSlotNavigate?.({ path: parsed.path });
        } else if (parsed.view) {
          onSlotNavigate?.({
            view: parsed.view,
            botId: parsed.botId ?? null,
            pluginId: parsed.pluginId ?? null,
            menuId: parsed.menuId ?? null,
            subpath: parsed.subpath ?? null,
          });
        }
        return;
      }
      if (parsed.type === 'anix:compose') {
        if (parsed.mode === 'send' || parsed.mode === 'steer') {
          if (snapshot) {
            const effectiveDelivery = resolveComposerDelivery(
              parsed.mode === 'steer' ? 'steer' : undefined,
              defaultBusyDelivery,
              { isBusy, isBootingAcp, supportsNativeSteer },
            );
            void onSend(
              parsed.text.trim(),
              parsed.mediaIds,
              effectiveDelivery,
              createClientMessageId(),
            );
          }
          if (parsed.closePopover) setActiveSlotPopover(null);
          return;
        }
        insertTextIntoComposer(parsed.text, parsed.mode === 'replace' ? 'replace' : 'insert');
        if (parsed.closePopover) setActiveSlotPopover(null);
      }
    };
    window.addEventListener('message', onMsg);
    return () => window.removeEventListener('message', onMsg);
  }, [
    activePopoverFrameId,
    activeSlotPopover,
    defaultBusyDelivery,
    emitSlotToast,
    insertTextIntoComposer,
    isBootingAcp,
    isBusy,
    onRefreshStatusBar,
    onSend,
    onSlotNavigate,
    postSlotPopoverContext,
    snapshot,
    supportsNativeSteer,
  ]);

  const handleSlotPopoverIframeLoad = useCallback(() => {
    postSlotPopoverContext();
    slotPopoverEscCleanupRef.current?.();
    slotPopoverEscCleanupRef.current = null;
    try {
      const doc = slotPopoverIframeRef.current?.contentDocument;
      if (doc) {
        const onIframeKey = (e: KeyboardEvent) => {
          if (e.key === 'Escape') setActiveSlotPopover(null);
        };
        doc.addEventListener('keydown', onIframeKey);
        slotPopoverEscCleanupRef.current = () => {
          try {
            doc.removeEventListener('keydown', onIframeKey);
          } catch {
            // ignore detached frame
          }
        };
      }
    } catch {
      // ignore cross-origin frame
    }
  }, [postSlotPopoverContext]);

  const handleFiles = async (files: FileList | File[]) => {
    if (binding) return;
    const list = Array.from(files);
    if (list.length === 0) return;

    const tasks = list
      .map((file) => ({
        file,
        ingest: matchFileIngestPlugin(installedPlugins, file, effectiveSlotContext),
      }))
      .filter((item) => item.ingest !== null || item.file.type.startsWith('image/'));
    if (tasks.length === 0) return;

    setUploading(true);
    try {
      const uploadedImages: UploadedMediaDto[] = [];
      const ingestedCapsules: PluginIngestedAttachment[] = [];

      for (const { file, ingest } of tasks) {
        if (ingest) {
          const url = resolvePluginServiceUrl(ingest.plugin.id, ingest.slot.endpoint, activeNodeId);
          if (!url) {
            emitSlotToast(t('slots.unsafe_endpoint'), 'error');
            continue;
          }
          const form = new FormData();
          form.append('file', file);
          if (sessionId) form.append('session_id', sessionId);
          if (activeNodeId) form.append('node_id', activeNodeId);
          if (activeBotId) form.append('bot_id', activeBotId);
          form.append('view', effectiveSlotContext.view);

          const res = await fetch(url, {
            method: 'POST',
            credentials: 'same-origin',
            body: form,
          });
          if (!res.ok) {
            throw new Error(t('slots.upload_failed'));
          }
          const body = (await res.json()) as Record<string, unknown>;
          const rawList = Array.isArray(body.attachments)
            ? body.attachments
            : body.attachment && typeof body.attachment === 'object'
              ? [body.attachment]
              : [body];
          for (const raw of rawList) {
            if (!raw || typeof raw !== 'object') continue;
            const rec = raw as Record<string, unknown>;
            const label =
              typeof rec.label === 'string' && rec.label.trim()
                ? rec.label.trim()
                : file.name;
            ingestedCapsules.push({
              id:
                typeof rec.id === 'string' && rec.id.trim()
                  ? rec.id.trim()
                  : `${ingest.plugin.id}:${Date.now()}:${Math.random().toString(36).slice(2, 7)}`,
              pluginId: ingest.plugin.id,
              label,
              summary: typeof rec.summary === 'string' ? rec.summary.trim() : undefined,
              ref_text: typeof rec.ref_text === 'string' ? rec.ref_text.trim() : undefined,
              url: typeof rec.url === 'string' ? rec.url.trim() : undefined,
            });
          }
          if (body.refresh_status_bar === true) {
            onRefreshStatusBar?.(ingest.plugin.id);
          }
          if (ingest.mode === 'mirror' && file.type.startsWith('image/')) {
            uploadedImages.push(await uploadMedia(file));
          }
        } else if (file.type.startsWith('image/')) {
          uploadedImages.push(await uploadMedia(file));
        }
      }

      if (uploadedImages.length > 0) {
        setAttachments((prev) => [...prev, ...uploadedImages]);
      }
      if (ingestedCapsules.length > 0) {
        setPluginAttachments((prev) => [...prev, ...ingestedCapsules]);
      }
    } catch (e) {
      onError(e instanceof Error ? e.message : t('slots.upload_failed'));
    } finally {
      setUploading(false);
    }
  };

  const handleSend = async (delivery?: PromptDelivery) => {
    if (!snapshot || uploading) return;
    const trimmed = text.trim();
    if (!trimmed && attachments.length === 0 && pluginAttachments.length === 0) return;

    if (trimmed.startsWith('/') && attachments.length === 0 && pluginAttachments.length === 0) {
      const spaceIdx = trimmed.indexOf(' ');
      const cmdToken = (spaceIdx >= 0 ? trimmed.slice(0, spaceIdx) : trimmed).toLowerCase();
      const cmdArgs = spaceIdx >= 0 ? trimmed.slice(spaceIdx + 1).trim() : '';
      const matchedPluginSlash = matchedSlotSlashes.find((s) => s.slash.command === cmdToken);
      if (matchedPluginSlash) {
        const url = resolvePluginServiceUrl(
          matchedPluginSlash.plugin.id,
          matchedPluginSlash.slash.endpoint,
          activeNodeId,
        );
        if (!url) {
          emitSlotToast(t('slots.unsafe_endpoint'), 'error');
          return;
        }
        updateComposerText('', true);
        setCursor(0);
        setPaletteDismissed(false);
        if (textareaRef.current) textareaRef.current.style.height = 'auto';
        try {
          const res = await fetch(url, {
            method: 'POST',
            credentials: 'same-origin',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({
              command: cmdToken,
              args: cmdArgs,
              raw: trimmed,
              session_id: sessionId ?? null,
              node_id: activeNodeId ?? null,
              bot_id: activeBotId ?? null,
              view: effectiveSlotContext.view,
            }),
          });
          if (!res.ok) {
            emitSlotToast(t('slots.action_failed'), 'error');
            return;
          }
          try {
            const data = (await res.json()) as Record<string, unknown>;
            await applySlotActionResponse(matchedPluginSlash.plugin.id, data, false);
          } catch {
            // Empty 2xx is valid.
          }
        } catch {
          emitSlotToast(t('slots.action_failed'), 'error');
        }
        return;
      }

      const handled = onSlashCommand(trimmed);
      if (handled) {
        updateComposerText('', true);
        setCursor(0);
        setPaletteDismissed(false);
        if (textareaRef.current) textareaRef.current.style.height = 'auto';
        return;
      }
    }

    const attachmentRefs = pluginAttachments
      .map((att) => {
        if (att.ref_text) return att.ref_text;
        const summaryPart = att.summary ? ` — ${att.summary}` : '';
        const urlPart = att.url ? ` (${att.url})` : '';
        return `[Attachment: ${att.label}${summaryPart}${urlPart}]`;
      })
      .join('\n');
    const outgoingText = attachmentRefs
      ? trimmed
        ? `${trimmed}\n\n${attachmentRefs}`
        : attachmentRefs
      : trimmed;

    const clientMessageId = createClientMessageId();
    const sentKey = lastDraftKeyRef.current;
    const sentMeta = { ...lastDraftMetaRef.current };
    const sentText = textRef.current;
    const sentNorm = normalizeDraftText(sentText);
    const sentAttachments = [...attachments];
    const sentPluginAttachments = [...pluginAttachments];
    const recentSyncedForKey =
      recentSyncedDraftsRef.current.key === sentKey
        ? [...recentSyncedDraftsRef.current.texts]
        : [];
    const mediaIds = sentAttachments.map((a) => a.id);
    const effectiveDelivery = resolveComposerDelivery(delivery, defaultBusyDelivery, {
      isBusy,
      isBootingAcp,
      supportsNativeSteer,
    });

    // Synchronous 0ms optimistic clear: immediately free the composer on tap/Enter while
    // keeping a lossless rollback snapshot + `justSentRef` bounce barrier in case delivery fails.
    const sendState = { userTyped: false };
    activeSendOpsRef.current += 1;
    inFlightSendStatesRef.current.add(sendState);
    clearDraftDebounce();
    if (sentKey && sentNorm) {
      justSentRef.current = {
        key: sentKey,
        normalizedText: sentNorm,
        recentSyncedTexts: recentSyncedForKey,
        at: Date.now(),
      };
    }
    if (recentSyncedDraftsRef.current.key === sentKey) {
      recentSyncedDraftsRef.current.texts = [];
    }
    if (!sentMeta.supportsServer) {
      writeLegacyDraft(sentKey, '');
    }
    textRef.current = '';
    setText('');
    setCursor(0);
    draftDirtyRef.current = false;
    setAttachments([]);
    setPluginAttachments([]);
    setPaletteDismissed(false);
    if (textareaRef.current) textareaRef.current.style.height = 'auto';

    let sent = false;
    try {
      sent = Boolean(await onSend(outgoingText, mediaIds, effectiveDelivery, clientMessageId));
    } finally {
      activeSendOpsRef.current = Math.max(0, activeSendOpsRef.current - 1);
      inFlightSendStatesRef.current.delete(sendState);
    }

    if (!sent) {
      if (justSentRef.current?.key === sentKey && justSentRef.current.normalizedText === sentNorm) {
        justSentRef.current = null;
      }
      if (
        shouldRestoreFailedSendDraft({
          sameSession: lastDraftKeyRef.current === sentKey,
          userTypedDuringSend: sendState.userTyped,
          currentText: textRef.current,
        })
      ) {
        textRef.current = sentText;
        setText(sentText);
        setCursor(sentText.length);
        draftDirtyRef.current = true;
        if (sentAttachments.length > 0) setAttachments(sentAttachments);
        if (sentPluginAttachments.length > 0) setPluginAttachments(sentPluginAttachments);
        flushDraftFor(sentMeta, sentText);
      } else {
        // User already started typing another message or switched sessions — never clobber their text!
        const snippet = sentText.trim().slice(0, 32) || '…';
        onToast?.(t('composer.send_failed_kept_new', { error: snippet }), 'error');
      }
      return;
    }

    if (sentKey && sentNorm && !sendState.userTyped) {
      justSentRef.current = {
        key: sentKey,
        normalizedText: sentNorm,
        recentSyncedTexts: recentSyncedForKey,
        at: Date.now(),
      };
    }
    if (
      sentMeta.supportsServer &&
      sentMeta.sessionId &&
      !sendState.userTyped &&
      lastDraftKeyRef.current === sentKey &&
      textRef.current === ''
    ) {
      // Explicitly send an empty draft sync to supersede any in-flight earlier WS `set_draft`.
      onSyncDraftRef.current?.(sentMeta.sessionId, '', sentMeta.nodeId);
    }
  };

  const restoreTextToDraft = (restored: string) => {
    const prev = textRef.current;
    const next = prev.trim().length > 0 ? `${restored}\n\n${prev}` : restored;
    updateComposerText(next, true);
    setCursor(next.length);
    setPaletteDismissed(true);
    requestAnimationFrame(() => {
      const el = textareaRef.current;
      if (el) {
        el.focus();
        const end = el.value.length;
        el.setSelectionRange(end, end);
      }
    });
  };

  const handleSteerQueued = async (messageId?: string) => {
    const key = messageId ?? '__all__';
    if (
      !onSteerQueued ||
      busyQueueIds[key] ||
      !isBusy ||
      isBootingAcp ||
      !supportsNativeSteer ||
      !hasQueuedMessages
    ) {
      return;
    }
    setBusyQueueIds((prev) => ({ ...prev, [key]: true }));
    try {
      await onSteerQueued(messageId);
    } finally {
      setBusyQueueIds((prev) => {
        const next = { ...prev };
        delete next[key];
        return next;
      });
    }
  };

  const handleDeleteQueued = async (messageId: string) => {
    if (!onCancelQueued || busyQueueIds[messageId]) return;
    setBusyQueueIds((prev) => ({ ...prev, [messageId]: true }));
    try {
      await onCancelQueued(messageId);
    } finally {
      setBusyQueueIds((prev) => {
        const next = { ...prev };
        delete next[messageId];
        return next;
      });
    }
  };

  const handleEditQueued = async (item: QueuedPromptSnapshot) => {
    if (onCancelQueued) {
      const ok = await handleDeleteQueuedOk(item.id);
      if (!ok) return;
    }
    restoreTextToDraft(item.text);
  };

  const handleDeleteQueuedOk = async (messageId: string): Promise<boolean> => {
    if (!onCancelQueued || busyQueueIds[messageId]) return false;
    setBusyQueueIds((prev) => ({ ...prev, [messageId]: true }));
    try {
      return Boolean(await onCancelQueued(messageId));
    } finally {
      setBusyQueueIds((prev) => {
        const next = { ...prev };
        delete next[messageId];
        return next;
      });
    }
  };

  const handleInterrupt = () => {
    const humanQueued = queuedItems.filter((q) => q.origin?.kind === 'human');
    if (humanQueued.length > 0) {
      restoreTextToDraft(humanQueued.map((q) => q.text).join('\n\n'));
    }
    onInterrupt();
  };

  // Global Alt+M (⌥M) shortcut matching native CLI UX:
  // - When busy with text in composer (and backend supports native steer): steer immediately.
  // - When busy with queued message(s) waiting: promote queued prompt(s) immediately.
  const altMStateRef = useRef({
    canSteerTyped: false,
    canSteerQueued: false,
    sendSteer: () => {},
    promoteQueued: () => {},
  });
  altMStateRef.current = {
    canSteerTyped: Boolean(
      isBusy &&
        !isBootingAcp &&
        supportsNativeSteer &&
        snapshot &&
        !uploading &&
        (text.trim().length > 0 || attachments.length > 0),
    ),
    canSteerQueued: Boolean(
      isBusy &&
        !isBootingAcp &&
        supportsNativeSteer &&
        hasQueuedMessages &&
        onSteerQueued &&
        !busyQueueIds['__all__'],
    ),
    sendSteer: () => {
      void handleSend('steer');
    },
    promoteQueued: () => {
      void handleSteerQueued();
    },
  };

  useEffect(() => {
    const onGlobalKeyDown = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      if (!e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
      if (e.code !== 'KeyM' && e.key.toLowerCase() !== 'm') return;
      const s = altMStateRef.current;
      if (s.canSteerTyped) {
        e.preventDefault();
        s.sendSteer();
      } else if (s.canSteerQueued) {
        e.preventDefault();
        s.promoteQueued();
      }
    };
    window.addEventListener('keydown', onGlobalKeyDown);
    return () => window.removeEventListener('keydown', onGlobalKeyDown);
  }, []);

  // Unified DSH bottom dock readings (prefers live worker stats, falls back to persisted/recovered context)
  const liveCtxMax = focusedWorker?.context?.max_tokens ?? 0;
  const hasLiveCtx = liveCtxMax > 0;
  const ctxKnown = hasLiveCtx || (ctxBreakdown?.context_known !== false && (ctxBreakdown?.max_tokens ?? 0) > 0);
  const ctxTokens = hasLiveCtx
    ? focusedWorker?.context?.tokens ?? 0
    : ctxKnown
      ? ctxBreakdown?.active_tokens ?? 0
      : 0;
  const ctxMax = hasLiveCtx ? liveCtxMax : ctxKnown ? ctxBreakdown?.max_tokens ?? 0 : 0;
  const ctxIsEstimated = !hasLiveCtx && Boolean(ctxBreakdown?.is_estimated);
  const ctxPct =
    ctxKnown && ctxMax > 0 && ctxTokens > 0
      ? Math.min(100, Math.round((ctxTokens / ctxMax) * 100))
      : null;

  const inputTok = focusedWorker?.session_usage.input_tokens || ctxBreakdown?.input_tokens || 0;
  const outputTok = focusedWorker?.session_usage.output_tokens || ctxBreakdown?.output_tokens || 0;
  const cacheReadTok =
    focusedWorker?.session_usage.cached_tokens || ctxBreakdown?.cache_read_tokens || 0;
  const totalTok = inputTok + outputTok;
  const cacheHitPct =
    inputTok > 0 && cacheReadTok > 0 ? Math.min(100, Math.round((cacheReadTok / inputTok) * 100)) : null;

  const totalTurns = focusedWorker?.total_turns || ctxBreakdown?.turns || 0;
  const totalTools = focusedWorker?.total_tools || 0;
  const tps = focusedWorker?.live_tps;
  const ttftMs = focusedWorker?.last_ttft_ms;
  const costDisplay = ctxBreakdown?.cost_display || fmtCost(focusedWorker?.session_cost_usd);

  const canSend = Boolean(
    snapshot &&
      !uploading &&
      (text.trim().length > 0 || attachments.length > 0 || pluginAttachments.length > 0),
  );
  const planSteps = focusedWorker?.plan_steps ?? [];
  const planSummary = useMemo(
    () => (planSteps.length > 0 ? summarizePlanSteps(planSteps) : null),
    [planSteps],
  );
  const planScopeKey = buildPlanDrawerScopeKey(activeNodeId, sessionId, focusedWorker?.worker_id);
  const planSig = useMemo(() => planStepsSignature(planSteps), [planSteps]);
  const planAllDone = Boolean(planSummary?.allDone);
  const effectivePlanDrawerState = useMemo(
    () =>
      reconcilePlanDrawer(planDrawerState, {
        scopeKey: planScopeKey,
        planSig,
        allDone: planAllDone,
        isBusy,
      }),
    [planDrawerState, planScopeKey, planSig, planAllDone, isBusy],
  );
  useEffect(() => {
    if (effectivePlanDrawerState !== planDrawerState) {
      setPlanDrawerState(effectivePlanDrawerState);
    }
  }, [effectivePlanDrawerState, planDrawerState]);
  const showPlanDrawer = Boolean(
    planSummary && isPlanDrawerVisible(effectivePlanDrawerState, planScopeKey, planSig),
  );
  const handleDismissPlan = () => {
    setPlanExpanded(false);
    setPlanDrawerState((prev) =>
      dismissPlanDrawer(
        reconcilePlanDrawer(prev, {
          scopeKey: planScopeKey,
          planSig,
          allDone: planAllDone,
          isBusy,
        }),
        planScopeKey,
        planSig,
      ),
    );
  };

  const activeCwd = snapshot?.cwd || fallbackCwd || host?.cwd || '';
  const folderName = useMemo(() => folderBaseName(activeCwd, 'Workspace'), [activeCwd]);

  const localGw = gateways.find((g) => g.is_local);
  const activeDeviceLabel = activeNodeId ? activeNodeId : t('common.this_computer');

  const modeSpec = snapshot?.capabilities.mode;
  const isAgySession =
    snapshot?.capabilities.kind.type === 'acp' &&
    snapshot.capabilities.kind.profile.toLowerCase() === 'agy';
  const rawBackendModes = modeSpec?.options ?? [];
  const backendModes =
    rawBackendModes.length > 0
      ? rawBackendModes
      : isAgySession
        ? [
            {
              id: 'default',
              label: 'Default',
              description: 'Ask before edits and commands, per your permission settings.',
            },
            {
              id: 'accept-edits',
              label: 'Accept edits',
              description: 'Approve file edits in the workspace without asking.',
            },
            {
              id: 'auto',
              label: 'Auto',
              description: 'Approve edits and safe commands; ask before irreversible actions.',
            },
            {
              id: 'bypassPermissions',
              label: 'Turbo',
              description:
                'Auto-approve all tools without review or sandbox (--dangerously-skip-permissions).',
            },
            {
              id: 'plan',
              label: 'Plan',
              description: 'Plan carefully before executing a task.',
            },
          ]
        : [];
  const activeModeId = modeSpec?.current ?? snapshot?.acp_mode ?? null;
  const activeModeOpt =
    (activeModeId ? backendModes.find((m) => m.id === activeModeId) : null) ?? null;
  const formatModeLabel = (label: string) =>
    /^Turbo\s*\([^)]*\)$/i.test(label.trim()) ? 'Turbo' : label;
  const policyTriggerLabel = snapshot
    ? activeModeOpt
      ? formatModeLabel(activeModeOpt.label)
      : POLICY_LABELS[snapshot.policy]
    : null;
  const policyTriggerTitle = activeModeOpt?.description
    ? `${formatModeLabel(activeModeOpt.label)}: ${activeModeOpt.description}`
    : 'Permission mode';

  const selectModelEntry = (m: string) => {
    const canonicalKey = isAcp && acpProfile ? `acp:${acpProfile}/${m}` : m;
    const rememberedEffort = host?.model_efforts?.[canonicalKey];
    const targetEffort =
      rememberedEffort || (currentEffort === 'default' ? undefined : currentEffort);
    onSetModel(m, targetEffort);
    setOpenMenu(null);
    setModelSearch('');
  };
  const isModelActive = (m: string, hasOpt: boolean) => {
    if (m === currentModelRaw) return true;
    if (currentProvider && m === `${currentProvider}/${currentModelRaw}`) return true;
    if (!currentProvider && !hasOpt && shortModelLabel('', m) === currentModelRaw) {
      return true;
    }
    return false;
  };

  const textareaElement = (
    <textarea
      ref={textareaRef}
      className="anix-composer-textarea"
      rows={1}
      value={text}
      placeholder={
        isBootingAcp
          ? `Initializing ${acpProfile} ACP bridge — type to queue your first prompt…`
          : isBusy
            ? supportsNativeSteer
              ? defaultBusyDelivery === 'steer'
                ? t('composer.busy_steer_placeholder')
                : sendKeyMode === 'enter'
                  ? 'Type to queue next message… (Enter queues · ⌥M sends now)'
                  : 'Type to queue next message… (⌘/Ctrl+Enter queues · ⌥M sends now)'
              : 'Type to queue next message for after this turn…'
            : isMobile
              ? t('composer.placeholder_mobile')
              : t('composer.placeholder')
      }
      onChange={(e) => {
        historyIdxRef.current = -1;
        if (inFlightSendStatesRef.current.size > 0) {
          for (const st of inFlightSendStatesRef.current) {
            st.userTyped = true;
          }
        }
        justSentRef.current = null;
        updateComposerText(e.target.value);
        setCursor(e.target.selectionStart ?? e.target.value.length);
        setPaletteDismissed(false);
      }}
      onBlur={() => {
        if (activeSendOpsRef.current > 0) return;
        if (draftDirtyRef.current || draftDebounceRef.current !== null) {
          flushDraftFor(lastDraftMetaRef.current, textRef.current);
        }
      }}
      onSelect={(e) => {
        const el = e.currentTarget;
        setCursor(el.selectionStart ?? el.value.length);
      }}
      onPaste={(e) => {
        const directFiles = Array.from(e.clipboardData.files || []).filter(
          (f) =>
            f.type.startsWith('image/') ||
            matchFileIngestPlugin(installedPlugins, f, effectiveSlotContext) !== null,
        );
        const itemFiles =
          directFiles.length > 0
            ? directFiles
            : Array.from(e.clipboardData.items || [])
                .filter((it) => it.kind === 'file')
                .map((it) => it.getAsFile())
                .filter(
                  (f): f is File =>
                    f !== null &&
                    (f.type.startsWith('image/') ||
                      matchFileIngestPlugin(installedPlugins, f, effectiveSlotContext) !== null),
                );
        if (itemFiles.length > 0) {
          e.preventDefault();
          void handleFiles(itemFiles);
        }
      }}
      onKeyDown={(e) => {
        if (e.nativeEvent.isComposing) return;

        if (paletteMode && paletteCandidates.length > 0) {
          if (e.key === 'ArrowDown') {
            e.preventDefault();
            setPaletteIndex((i) => (i + 1) % paletteCandidates.length);
            return;
          }
          if (e.key === 'ArrowUp') {
            e.preventDefault();
            setPaletteIndex((i) => (i - 1 + paletteCandidates.length) % paletteCandidates.length);
            return;
          }
          if (e.key === 'Tab') {
            e.preventDefault();
            const cand = paletteCandidates[paletteIndex];
            if (cand) applyCandidate(cand, false);
            return;
          }
          if (e.key === 'Escape') {
            e.preventDefault();
            setPaletteDismissed(true);
            return;
          }
          if (e.key === 'Enter' && !e.shiftKey && !e.ctrlKey && !e.metaKey) {
            e.preventDefault();
            const cand = paletteCandidates[paletteIndex];
            if (cand) {
              applyCandidate(cand, true);
              return;
            }
          }
        }

        // Recall prior human prompts with Up/Down when input is empty or actively browsing history.
        if (
          e.key === 'ArrowUp' &&
          !e.shiftKey &&
          !e.ctrlKey &&
          !e.metaKey &&
          !e.altKey &&
          promptHistory.length > 0
        ) {
          const el = e.currentTarget;
          const atFirstLine =
            el.selectionStart === el.selectionEnd &&
            !el.value.slice(0, el.selectionStart).includes('\n');
          if (atFirstLine && (el.value.length === 0 || historyIdxRef.current >= 0)) {
            e.preventDefault();
            if (historyIdxRef.current === -1) {
              historyStashRef.current = textRef.current;
              historyIdxRef.current = promptHistory.length - 1;
            } else if (historyIdxRef.current > 0) {
              historyIdxRef.current -= 1;
            }
            const recalled = promptHistory[historyIdxRef.current] ?? '';
            updateComposerText(recalled);
            setCursor(recalled.length);
            setPaletteDismissed(true);
            requestAnimationFrame(() => {
              const box = textareaRef.current;
              if (box) box.setSelectionRange(recalled.length, recalled.length);
            });
            return;
          }
        }

        if (
          e.key === 'ArrowDown' &&
          !e.shiftKey &&
          !e.ctrlKey &&
          !e.metaKey &&
          !e.altKey &&
          historyIdxRef.current >= 0
        ) {
          const el = e.currentTarget;
          const atLastLine =
            el.selectionStart === el.selectionEnd &&
            !el.value.slice(el.selectionEnd).includes('\n');
          if (atLastLine) {
            e.preventDefault();
            let nextVal: string;
            if (historyIdxRef.current < promptHistory.length - 1) {
              historyIdxRef.current += 1;
              nextVal = promptHistory[historyIdxRef.current] ?? '';
            } else {
              historyIdxRef.current = -1;
              nextVal = historyStashRef.current;
            }
            updateComposerText(nextVal);
            setCursor(nextVal.length);
            setPaletteDismissed(true);
            requestAnimationFrame(() => {
              const box = textareaRef.current;
              if (box) box.setSelectionRange(nextVal.length, nextVal.length);
            });
            return;
          }
        }

        if (
          e.key === 'Enter' &&
          (e.ctrlKey || e.metaKey || (sendKeyMode === 'enter' && !e.shiftKey && !e.altKey))
        ) {
          e.preventDefault();
          void handleSend();
        }
      }}
    />
  );

  const sendActionButtons = (
    <>
      {isBusy && !isBootingAcp && (
        <button
          type="button"
          className="anix-circle-stop"
          onClick={handleInterrupt}
          title={
            queuedItems.length > 0
              ? t('composer.stop_and_return_queue')
              : t('composer.stop_generation')
          }
        >
          <svg viewBox="0 0 16 16" width="14" height="14" aria-hidden="true">
            <rect x="3" y="3" width="10" height="10" rx="2.5" fill="currentColor" />
          </svg>
        </button>
      )}

      <button
        type="button"
        className="anix-circle-send"
        disabled={!canSend}
        onPointerDown={(e) => e.preventDefault()}
        onMouseDown={(e) => e.preventDefault()}
        onClick={() => void handleSend()}
        title={
          sending
            ? 'Sending message…'
            : binding && !snapshot
              ? t('composer.connecting_session')
              : isBusy
                ? supportsNativeSteer
                  ? defaultBusyDelivery === 'steer'
                    ? t('composer.busy_steer_send_tip')
                    : sendKeyMode === 'enter'
                      ? 'Queue next message (Enter · ⌥M to send immediately)'
                      : 'Queue next message (Ctrl/⌘+Enter · ⌥M to send immediately)'
                  : sendKeyMode === 'enter'
                    ? 'Queue next message for after this turn (Enter)'
                    : 'Queue next message for after this turn (Ctrl/⌘+Enter)'
                : sendKeyMode === 'enter'
                  ? 'Send message (Enter · Shift+Enter for newline)'
                  : 'Send message (Ctrl/⌘+Enter)'
        }
      >
        {sending && !canSend ? (
          <Loader2 size={15} className="anix-spin" />
        ) : (
          <svg viewBox="0 0 16 16" width="15" height="15" aria-hidden="true">
            <path
              d="M8.3125 0.980183C8.66767 1.0531 8.97902 1.20418 9.2627 1.43233C9.48724 1.61297 9.73029 1.85793 9.97949 2.10714L14.707 6.83468L13.293 8.24874L9 3.95577V15.0417H7V3.95577L2.70703 8.24874L1.29297 6.83468L6.02051 2.10714C6.26971 1.85793 6.51277 1.61297 6.7373 1.43233C6.97662 1.23986 7.28445 1.04402 7.6875 0.980183C7.8973 0.947006 8.1031 0.95516 8.3125 0.980183Z"
              fill="currentColor"
            />
          </svg>
        )}
      </button>
    </>
  );

  const showTrayContainer =
    !externalConversation && (!isMobile || showPlanDrawer || hasVisibleQueuedMessages);

  return (
    <div
      ref={rootRef}
      className={`anix-composer-wrap${variant === 'hero' ? ' hero' : ''}${isMobile ? ' is-mobile-compact' : ''}`}
      data-binding={binding && !snapshot ? 'true' : undefined}
    >
      {/* Unified tucked top shelf: optional Plan Drawer + Queue Drawer + Desktop Device/Folder bar */}
      {showTrayContainer && (
      <div
        className={`anix-composer-tray${hasVisibleQueuedMessages ? ' has-queue' : ''}${showPlanDrawer ? ' has-plan' : ''}`}
      >
        {showPlanDrawer && planSummary && (
          <div className={`anix-plan-drawer${planExpanded ? ' expanded' : ''}`}>
            <div className="anix-plan-header-row">
              <button
                type="button"
                className="anix-plan-header"
                aria-expanded={planExpanded}
                onClick={() => setPlanExpanded((v) => !v)}
              >
                <span
                  className={`anix-plan-status-icon${
                    planSummary.allDone
                      ? ' is-done'
                      : planSummary.failedCount > 0
                        ? ' is-failed'
                        : planSummary.activeStep
                          ? ' is-active'
                          : ''
                  }`}
                  aria-hidden="true"
                >
                  {planSummary.allDone ? (
                    <CheckCircle2 size={14} />
                  ) : planSummary.failedCount > 0 ? (
                    <AlertCircle size={14} />
                  ) : (
                    <ListChecks size={14} />
                  )}
                </span>
                <span className="anix-plan-count">
                  {planSummary.doneCount}/{planSteps.length}
                </span>
                <span className="anix-plan-sep" aria-hidden="true">
                  ·
                </span>
                <span className="anix-plan-summary" title={planSummary.headline}>
                  {planSummary.headline}
                </span>
                <span className="anix-plan-chevron" aria-hidden="true">
                  {planExpanded ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
                </span>
              </button>
              <button
                type="button"
                className="anix-plan-dismiss"
                title={t('composer.hide_plan')}
                aria-label={t('composer.hide_plan')}
                onClick={handleDismissPlan}
              >
                <X size={13} />
              </button>
            </div>
            {planExpanded && <PlanChecklist steps={planSteps} />}
          </div>
        )}
        {hasVisibleQueuedMessages && (
          <div
            className={`anix-queue-drawer${visibleQueuedItems.length > 5 && !openQueueMenuId ? ' scrollable' : ''}`}
            role="status"
            aria-live="polite"
            data-testid="composer-queue-drawer"
          >
            {visibleQueuedItems.map((item) => {
              const rowBusy = Boolean(busyQueueIds[item.id] || busyQueueIds['__all__']);
              const menuOpen = openQueueMenuId === item.id;
              const isHumanItem = item.origin?.kind === 'human';
              const canSteerItem = canSteerQueuedItem({
                supportsNativeSteer,
                isBusy,
                isBootingAcp,
                hasSteerHandler: Boolean(onSteerQueued),
              });
              const originKind =
                item.origin?.kind === 'subagent' && item.origin.event === 'approval_required'
                  ? 'approval'
                  : item.origin?.kind === 'agent' ||
                      item.origin?.kind === 'subagent' ||
                      item.origin?.kind === 'workflow'
                    ? item.origin.kind
                    : null;
              const originLabel =
                originKind === 'agent'
                  ? t('composer.queue_origin_agent')
                  : originKind === 'approval'
                    ? t('composer.queue_origin_approval')
                    : originKind === 'subagent'
                      ? t('composer.queue_origin_subagent')
                      : originKind === 'workflow'
                        ? t('composer.queue_origin_workflow')
                        : null;
              return (
                <div key={item.id} className="anix-queue-row">
                  <QueueItemIcon />
                  {originLabel && (
                    <span className={`anix-queue-origin-badge ${originKind}`}>{originLabel}</span>
                  )}
                  <span className="anix-queue-text" title={item.text}>
                    {item.text}
                  </span>
                  <div className="anix-queue-actions">
                    {canSteerItem ? (
                      <button
                        type="button"
                        className="anix-queue-steer-btn"
                        disabled={rowBusy}
                        onClick={() => void handleSteerQueued(item.id)}
                        title={t('composer.steer_now_tip')}
                      >
                        {rowBusy ? (
                          <Loader2 size={12.5} className="anix-spin" />
                        ) : (
                          <CornerDownRight size={13} />
                        )}
                        <span>{t('composer.steer_now')}</span>
                      </button>
                    ) : (
                      <span className="anix-queue-hint">{isAcp ? t('composer.next_turn') : t('composer.next_step')}</span>
                    )}
                    {onCancelQueued && (
                      <button
                        type="button"
                        className="anix-queue-icon-btn danger"
                        disabled={rowBusy}
                        onClick={() => void handleDeleteQueued(item.id)}
                        title={t('common.delete')}
                        aria-label={t('common.delete')}
                      >
                        <Trash2 size={13.5} />
                      </button>
                    )}
                    {(isHumanItem || canSteerItem) && (
                      <div className="anix-popover-anchor">
                        <button
                          type="button"
                          className="anix-queue-icon-btn"
                          aria-expanded={menuOpen}
                          onClick={() => {
                            setOpenMenu(null);
                            setOpenQueueMenuId((v) => (v === item.id ? null : item.id));
                          }}
                          title={t('common.more_actions')}
                          aria-label={t('common.more_actions')}
                        >
                          <MoreHorizontal size={14} />
                        </button>
                        {menuOpen && (
                          <div className="anix-menu-surface" style={{ minWidth: 168 }}>
                            {isHumanItem && (
                              <button
                                type="button"
                                className="anix-menu-item"
                                onClick={() => {
                                  setOpenQueueMenuId(null);
                                  void handleEditQueued(item);
                                }}
                              >
                                <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                                  <Pencil size={13} />
                                  <span>{t('composer.edit_to_draft')}</span>
                                </span>
                              </button>
                            )}
                            {canSteerItem && (
                              <button
                                type="button"
                                className="anix-menu-item"
                                onClick={() => {
                                  setOpenQueueMenuId(null);
                                  void handleSteerQueued(item.id);
                                }}
                              >
                                <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                                  <CornerDownRight size={13} />
                                  <span>{t('composer.steer_now_long')}</span>
                                </span>
                                <span style={{ fontSize: 11, color: 'var(--anix-alias-label-caption)' }}>
                                ⌥M
                              </span>
                            </button>
                          )}
                          {onCancelQueued && (
                            <button
                              type="button"
                              className="anix-menu-item danger"
                              onClick={() => {
                                setOpenQueueMenuId(null);
                                void handleDeleteQueued(item.id);
                              }}
                            >
                              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                                <Trash2 size={13} />
                                <span>{t('common.delete')}</span>
                              </span>
                            </button>
                          )}
                            </div>
                          )}
                        </div>
                      )}
                  </div>
                </div>
              );
            })}
          </div>
        )}

        {!isMobile && (
        <div className="anix-composer-tray-bar">
        {/* Device selector */}
        <div className="anix-popover-anchor">
          <button
            type="button"
            className={`anix-tray-btn device-btn${activeNodeId ? ' remote' : ''}`}
            aria-expanded={openMenu === 'device'}
            onClick={() => setOpenMenu((v) => (v === 'device' ? null : 'device'))}
            title={
              activeNodeId
                ? `Running on remote Hive node: ${activeNodeId}`
                : `Running on this computer (${localGw?.id || host?.hostname || 'local'})`
            }
          >
            <Laptop size={13.5} style={{ flexShrink: 0 }} />
            <span className="anix-tray-label">{activeDeviceLabel}</span>
            {activeNodeId && <span className="anix-tray-dot" />}
          </button>

          {openMenu === 'device' && (
            <div className="anix-menu-surface align-left" style={{ minWidth: 252 }}>
              <div className="anix-menu-section-label">Run On Device (Hive Mesh)</div>
              <button
                type="button"
                className={`anix-menu-item${activeNodeId === null ? ' active' : ''}`}
                onClick={() => {
                  onSelectNode(null);
                  setOpenMenu(null);
                }}
              >
                <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                  <span className="anix-hive-dot ok" />
                  <span>{t('common.this_computer')}</span>
                  <span style={{ fontSize: 11, color: 'var(--anix-alias-label-caption)' }}>
                    {localGw?.id || host?.hostname || 'local'}
                  </span>
                </span>
                {activeNodeId === null && <Check size={14} />}
              </button>

              {gateways
                .filter((g) => !g.is_local)
                .map((gw) => {
                  const selected = activeNodeId === gw.id;
                  const light = isLightNode(gw);
                  const disabled = !gw.online && !light;
                  return (
                    <button
                      key={gw.id}
                      type="button"
                      disabled={disabled}
                      className={`anix-menu-item${selected ? ' active' : ''}`}
                      style={{ opacity: gw.online ? 1 : 0.55 }}
                      title={
                        !gw.online
                          ? `${gw.id} is offline`
                          : light
                            ? `${gw.id} (IoT / Light node · ${gw.os || 'device'})`
                            : `${gw.id} (${gw.os || 'remote'} · ${
                                !gw.advertise || gw.advertise.startsWith('local://')
                                  ? 'relay'
                                  : gw.advertise
                              })`
                      }
                      onClick={() => {
                        onSelectNode(gw.id);
                        setOpenMenu(null);
                      }}
                    >
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
                        <span className={`anix-hive-dot ${gw.online ? 'ok' : 'err'}`} />
                        <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {gw.id}
                        </span>
                        {light && (
                          <span className="anix-light-iot-pill">IOT</span>
                        )}
                        {gw.ewma_latency_ms != null &&
                          gw.ewma_latency_ms > 0 &&
                          (gw.successes > 0 || Math.abs(gw.ewma_latency_ms - 500) > 0.5) &&
                          gw.online && (
                            <span style={{ fontSize: 11, color: 'var(--anix-alias-label-caption)' }}>
                              {Math.round(gw.ewma_latency_ms)}ms
                            </span>
                          )}
                      </span>
                      {selected && <Check size={14} />}
                    </button>
                  );
                })}

              {gateways.filter((g) => !g.is_local).length === 0 && (
                <div
                  style={{
                    padding: '6px 10px',
                    fontSize: 11.5,
                    color: 'var(--anix-alias-label-caption)',
                  }}
                >
                  {t('composer.no_other_devices')}
                </div>
              )}

              <div className="anix-stat-dialog-rule" style={{ margin: '4px 0' }} />
              <button
                type="button"
                className="anix-menu-item"
                onClick={() => {
                  setOpenMenu(null);
                  onOpenHiveView();
                }}
              >
                <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                  <Network size={13} />
                  <span>{t('composer.open_hive_topology')}</span>
                </span>
              </button>
            </div>
          )}
        </div>

        {/* Folder selector */}
        <div className="anix-popover-anchor">
          <button
            type="button"
            className="anix-tray-btn"
            aria-expanded={openMenu === 'folder'}
            onClick={() => {
              setCustomDir(activeCwd);
              setOpenMenu((v) => (v === 'folder' ? null : 'folder'));
            }}
            title={activeCwd || 'Workspace folder'}
          >
            <Folder size={13.5} />
            <span className="anix-tray-folder-name">{folderName}</span>
          </button>

          {openMenu === 'folder' && (
            <div className="anix-menu-surface align-left" style={{ minWidth: 290 }}>
              <div className="anix-menu-section-label">
                {t('composer.workspace_folder', { device: activeDeviceLabel })}
              </div>
              <form
                onSubmit={(e) => {
                  e.preventDefault();
                  const next = customDir.trim();
                  if (!next || next === activeCwd) {
                    setOpenMenu(null);
                    return;
                  }
                  onSelectDirectory(next);
                  setOpenMenu(null);
                }}
                style={{ padding: '4px 6px 6px', display: 'flex', gap: 6 }}
              >
                <input
                  type="text"
                  className="anix-search-input"
                  style={{ paddingLeft: 9, fontFamily: 'var(--anix-font-family-code)', fontSize: 12 }}
                  placeholder="/path/to/workspace"
                  autoFocus
                  value={customDir}
                  onChange={(e) => setCustomDir(e.target.value)}
                />
                <button
                  type="submit"
                  className="anix-hive-btn primary"
                  style={{ height: 28, padding: '0 9px', flexShrink: 0 }}
                >
                  Open
                </button>
              </form>

              {recentDirs.length > 0 && (
                <div className="anix-menu-list" style={{ maxHeight: 190 }}>
                  {recentDirs.map((dir) => {
                    const active = dir === activeCwd;
                    const base = folderBaseName(dir, dir);
                    return (
                      <button
                        key={dir}
                        type="button"
                        className={`anix-menu-item${active ? ' active' : ''}`}
                        title={dir}
                        onClick={() => {
                          if (!active) onSelectDirectory(dir);
                          setOpenMenu(null);
                        }}
                      >
                        <span style={{ display: 'flex', flexDirection: 'column', minWidth: 0, textAlign: 'left' }}>
                          <span style={{ fontSize: 12.5 }}>{base}</span>
                          <span
                            style={{
                              fontSize: 10.5,
                              color: 'var(--anix-alias-label-caption)',
                              fontFamily: 'var(--anix-font-family-code)',
                              overflow: 'hidden',
                              textOverflow: 'ellipsis',
                              whiteSpace: 'nowrap',
                            }}
                          >
                            {dir}
                          </span>
                        </span>
                        {active && <Check size={14} />}
                      </button>
                    );
                  })}
                </div>
              )}
            </div>
          )}
        </div>

        {/* More actions (...) */}
        <div className="anix-popover-anchor">
          <button
            type="button"
            className="anix-tray-btn icon-only"
            aria-expanded={openMenu === 'more'}
            onClick={() => setOpenMenu((v) => (v === 'more' ? null : 'more'))}
            title="Session & Engine options"
          >
            <MoreHorizontal size={14} />
          </button>

          {openMenu === 'more' && (
            <div className="anix-menu-surface align-left" style={{ minWidth: 220 }}>
              <button
                type="button"
                className="anix-menu-item"
                onClick={() => {
                  setOpenMenu(null);
                  onOpenNewModal();
                }}
              >
                <span>{t('composer.switch_engine_new')}</span>
              </button>
              <button
                type="button"
                className="anix-menu-item"
                onClick={() => {
                  setOpenMenu(null);
                  onOpenHiveView();
                }}
              >
                <span>Hive Mesh Topology</span>
              </button>
            </div>
          )}
        </div>
        </div>
        )}
      </div>
      )}

      {isMobile && !externalConversation && (
        <div className="anix-mobile-composer-meta">
          <button
            type="button"
            data-testid="mobile-composer-options-btn"
            className="anix-mobile-composer-pill"
            aria-expanded={mobileOptionsOpen}
            onClick={() => {
              setModelSearch('');
              setMobileOptionsOpen(true);
            }}
            title={t('composer.mobile_options_btn')}
          >
            {isBootingAcp ? (
              <Loader2 size={11} className="anix-spin" />
            ) : (
              <SlidersHorizontal size={11} />
            )}
            <span className="anix-mobile-composer-pill-model">{currentModelDisplay}</span>
            {policyTriggerLabel && (
              <>
                <span className="anix-mobile-composer-pill-sep">·</span>
                <span>{policyTriggerLabel}</span>
              </>
            )}
            {ctxPct !== null && (
              <>
                <span className="anix-mobile-composer-pill-sep">·</span>
                <span>{ctxPct}%</span>
              </>
            )}
            <ChevronDown size={11} style={{ opacity: 0.65, flexShrink: 0 }} />
          </button>
        </div>
      )}

      <div
        className={`anix-composer-card${isMobile ? ' is-mobile-compact' : ''}`}
        onDragOver={(e) => {
          if (e.dataTransfer.types.includes('Files')) e.preventDefault();
        }}
        onDrop={(e) => {
          if (e.dataTransfer.files?.length) {
            e.preventDefault();
            void handleFiles(e.dataTransfer.files);
          }
        }}
      >
        {paletteMode && paletteCandidates.length > 0 && (
          <div className="anix-trigger-menu" role="listbox" aria-label="Command palette">
            <div className="anix-trigger-header">
              <span>{paletteMode === 'file' ? 'Context & files' : 'Commands'}</span>
              <span>{paletteCandidates.length}</span>
            </div>
            <div ref={paletteListRef} className="anix-trigger-list">
              {paletteCandidates.map((cand, idx) => {
                const selected = idx === paletteIndex;
                return (
                  <button
                    key={cand.id}
                    type="button"
                    role="option"
                    aria-selected={selected}
                    className={`anix-trigger-row${selected ? ' selected' : ''}`}
                    onMouseEnter={() => setPaletteIndex(idx)}
                    onMouseDown={(e) => {
                      e.preventDefault();
                      applyCandidate(cand, true);
                    }}
                  >
                    {cand.kind === 'mention' && cand.mentionKind === 'bot' ? (
                      <Bot
                        size={13.5}
                        style={{
                          flexShrink: 0,
                          color: selected
                            ? 'var(--anix-alias-state-business-primary)'
                            : 'var(--anix-alias-label-tertiary)',
                        }}
                      />
                    ) : cand.kind === 'mention' ? (
                      <Puzzle
                        size={13.5}
                        style={{
                          flexShrink: 0,
                          color: selected
                            ? 'var(--anix-alias-state-business-primary)'
                            : 'var(--anix-alias-label-tertiary)',
                        }}
                      />
                    ) : cand.kind === 'file' ? (
                      <FileText
                        size={14}
                        style={{ flexShrink: 0, color: 'var(--anix-alias-label-tertiary)' }}
                      />
                    ) : (
                      <Terminal
                        size={13}
                        style={{
                          flexShrink: 0,
                          color: selected
                            ? 'var(--anix-alias-state-business-primary)'
                            : 'var(--anix-alias-label-tertiary)',
                        }}
                      />
                    )}
                    <span className="anix-trigger-name">{cand.label}</span>
                    {cand.argsHint && <span className="anix-trigger-args">{cand.argsHint}</span>}
                    {cand.badge && <span className="anix-trigger-badge">{cand.badge}</span>}
                    {cand.description && (
                      <span className="anix-trigger-desc">{cand.description}</span>
                    )}
                  </button>
                );
              })}
            </div>
            <div className="anix-trigger-hint">
              <span>↑↓ navigate</span>
              <span>Tab complete</span>
              <span>Enter {paletteMode === 'file' ? 'insert' : 'select / run'}</span>
              <span>Esc dismiss</span>
            </div>
          </div>
        )}

        {(attachments.length > 0 || pluginAttachments.length > 0) && (
          <div className="anix-composer-attachments">
            {attachments.map((att) => (
              <div key={att.id} className="anix-attach-pill">
                <img src={att.url} alt={att.filename} className="anix-attach-thumb" />
                <span style={{ maxWidth: 130, overflow: 'hidden', textOverflow: 'ellipsis' }}>
                  {att.filename}
                </span>
                <button
                  type="button"
                  aria-label={t('slots.remove_attachment')}
                  onClick={() => setAttachments((prev) => prev.filter((x) => x.id !== att.id))}
                >
                  <X size={12} />
                </button>
              </div>
            ))}
            {pluginAttachments.map((att) => (
              <div
                key={att.id}
                className="anix-attach-pill plugin-capsule"
                title={att.summary || att.label}
                data-testid={`plugin-attachment-${att.id}`}
              >
                <Paperclip size={13} style={{ flexShrink: 0, opacity: 0.8 }} />
                <span className="anix-attach-capsule-label">{att.label}</span>
                {att.summary && <span className="anix-attach-capsule-sub">{att.summary}</span>}
                <button
                  type="button"
                  aria-label={t('slots.remove_attachment')}
                  onClick={() =>
                    setPluginAttachments((prev) => prev.filter((x) => x.id !== att.id))
                  }
                >
                  <X size={12} />
                </button>
              </div>
            ))}
          </div>
        )}

        {/* On-demand controlled `popover_iframe` slot card (unmounts completely on close: 0 resident iframe) */}
        {activeSlotPopover && activeSlotPopover.action.kind === 'popover_iframe' && (() => {
          const popoverUrl = resolvePluginAssetUrl(
            activeSlotPopover.plugin.id,
            activeSlotPopover.action.entry_path,
            activeNodeId,
            {
              theme: detectHostTheme(),
              v: activeSlotPopover.plugin.version,
            },
          );
          if (!popoverUrl) return null;
          const allowAttr = buildIframeAllowAttr(activeSlotPopover.action.permissions);
          const w = activeSlotPopover.action.width ?? 320;
          const h = activeSlotPopover.action.height ?? 220;
          const alignRight = activeSlotPopover.action.align === 'right';
          return (
            <div
              className={`anix-slot-popover-card${alignRight ? ' align-right' : ' align-left'}`}
              style={{ width: `min(${w}px, calc(100vw - 24px))` }}
              role="dialog"
              aria-label={activeSlotPopover.action.label}
              data-testid="composer-slot-popover"
            >
              <div className="anix-slot-popover-hdr">
                <span className="anix-slot-popover-title">
                  {renderSlotIcon(activeSlotPopover.action.icon, 13, 'puzzle')}
                  <span>{activeSlotPopover.action.label}</span>
                </span>
                <button
                  type="button"
                  className="anix-icon-btn"
                  aria-label={t('common.close')}
                  data-testid="composer-slot-popover-close"
                  onClick={() => setActiveSlotPopover(null)}
                >
                  <X size={13} />
                </button>
              </div>
              <iframe
                ref={slotPopoverIframeRef}
                key={activeSlotPopover.key}
                className="anix-slot-popover-iframe"
                style={{ height: h }}
                src={popoverUrl}
                title={activeSlotPopover.action.label}
                allow={allowAttr || undefined}
                data-testid="composer-slot-popover-iframe"
                onLoad={handleSlotPopoverIframeLoad}
              />
            </div>
          );
        })()}

        {/* Minimal host-native single-line prompt popover for `kind === 'post'` with `prompt_placeholder` */}
        {activePostPrompt && (
          <form
            className={`anix-slot-prompt-popover${activePostPrompt.entry.action.align === 'right' ? ' align-right' : ' align-left'}`}
            data-testid="composer-slot-prompt-popover"
            onSubmit={(e) => {
              e.preventDefault();
              const promptVal = activePostPrompt.value.trim();
              if (!promptVal) return;
              const target = activePostPrompt.entry;
              setActivePostPrompt(null);
              void executeSlotPost(target, promptVal);
            }}
          >
            <div className="anix-slot-prompt-hdr">
              <span className="anix-slot-popover-title">
                {renderSlotIcon(activePostPrompt.entry.action.icon, 13, 'puzzle')}
                <span>{activePostPrompt.entry.action.label}</span>
              </span>
              <button
                type="button"
                className="anix-icon-btn"
                aria-label={t('slots.prompt_cancel')}
                onClick={() => setActivePostPrompt(null)}
              >
                <X size={13} />
              </button>
            </div>
            <div className="anix-slot-prompt-row">
              <input
                type="text"
                className="anix-search-input"
                style={{ paddingLeft: 10, flex: 1, minWidth: 0 }}
                placeholder={activePostPrompt.entry.action.prompt_placeholder || ''}
                autoFocus
                value={activePostPrompt.value}
                onChange={(e) =>
                  setActivePostPrompt((prev) =>
                    prev ? { ...prev, value: e.target.value } : null,
                  )
                }
              />
              <button
                type="submit"
                className="anix-hive-btn primary"
                disabled={!activePostPrompt.value.trim() || busySlotKey === activePostPrompt.entry.key}
                style={{ height: 28, padding: '0 10px', flexShrink: 0 }}
              >
                {t('slots.prompt_submit')}
              </button>
            </div>
          </form>
        )}

        {isMobile && openMenu === 'mobile_plus' && mobileSlotPartition.overflow.length > 0 && (
          <div
            className="anix-menu-surface align-left anix-mobile-slot-menu"
            data-testid="mobile-composer-slot-menu"
          >
            <button
              type="button"
              className="anix-menu-item"
              onClick={() => {
                setOpenMenu(null);
                fileInputRef.current?.click();
              }}
            >
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                <Plus size={14} />
                <span>
                  {fileInputAccept === 'image/*'
                    ? t('composer.mobile_attach_image')
                    : t('slots.attach_files')}
                </span>
              </span>
            </button>
            {mobileSlotPartition.overflow.map((entry) => (
              <button
                key={entry.key}
                type="button"
                className="anix-menu-item"
                disabled={busySlotKey === entry.key}
                data-testid={`mobile-slot-overflow-${entry.action.id}`}
                onClick={() => triggerSlotAction(entry)}
              >
                <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                  {busySlotKey === entry.key ? (
                    <Loader2 size={14} className="anix-spin" />
                  ) : (
                    renderSlotIcon(entry.action.icon, 14, 'puzzle')
                  )}
                  <span>{entry.action.label}</span>
                </span>
              </button>
            ))}
          </div>
        )}

        <input
          ref={fileInputRef}
          type="file"
          accept={fileInputAccept}
          multiple
          hidden
          onChange={(e) => {
            if (e.target.files) void handleFiles(e.target.files);
            e.target.value = '';
          }}
        />

        {isMobile ? (
          <div className="anix-mobile-composer-row">
            <button
              type="button"
              className="anix-circle-add"
              title={
                mobileSlotPartition.overflow.length > 0
                  ? t('slots.more_actions')
                  : fileInputAccept === 'image/*'
                    ? t('composer.attach_image_tip')
                    : t('slots.attach_files')
              }
              aria-expanded={
                mobileSlotPartition.overflow.length > 0 ? openMenu === 'mobile_plus' : undefined
              }
              data-testid="mobile-composer-plus-btn"
              disabled={uploading || binding}
              onClick={() => {
                if (mobileSlotPartition.overflow.length > 0) {
                  setOpenMenu((v) => (v === 'mobile_plus' ? null : 'mobile_plus'));
                } else {
                  fileInputRef.current?.click();
                }
              }}
            >
              {uploading ? (
                <Loader2 size={15} className="anix-spin" />
              ) : (
                <Plus size={16} strokeWidth={2} />
              )}
            </button>
            <div className="anix-mobile-composer-input-wrap">{textareaElement}</div>
            <div className="anix-mobile-composer-actions">
              {mobileSlotPartition.pinned.map((entry) => {
                const isOpen =
                  activeSlotPopover?.key === entry.key ||
                  activePostPrompt?.entry.key === entry.key;
                const isSlotBusy = busySlotKey === entry.key;
                return (
                  <button
                    key={entry.key}
                    type="button"
                    className={`anix-circle-add anix-slot-action-btn${isOpen ? ' is-open' : ''}`}
                    title={entry.action.tooltip || entry.action.label}
                    aria-label={entry.action.label}
                    aria-expanded={
                      entry.action.kind === 'popover_iframe' ? isOpen : undefined
                    }
                    disabled={isSlotBusy || binding}
                    data-testid={`composer-slot-btn-${entry.action.id}`}
                    onClick={() => triggerSlotAction(entry)}
                  >
                    {isSlotBusy ? (
                      <Loader2 size={15} className="anix-spin" />
                    ) : (
                      renderSlotIcon(entry.action.icon, 15, 'puzzle')
                    )}
                  </button>
                );
              })}
              {sendActionButtons}
            </div>
          </div>
        ) : (
        <>
        {textareaElement}

        {/* DSH InputBar toolbar: left (+ attach + left slot actions + Permission policy), right (Effort + Model + right slot actions + Send/Stop) */}
        <div className="anix-composer-toolbar">
          <div className="anix-toolbar-left">
            <button
              type="button"
              className="anix-circle-add"
              title={
                fileInputAccept === 'image/*'
                  ? t('composer.attach_image_tip')
                  : t('slots.attach_files')
              }
              disabled={uploading || binding}
              onClick={() => fileInputRef.current?.click()}
            >
              {uploading ? (
                <Loader2 size={15} className="anix-spin" />
              ) : (
                <Plus size={16} strokeWidth={2} />
              )}
            </button>

            {leftSlotActions.map((entry) => {
              const isOpen =
                activeSlotPopover?.key === entry.key ||
                activePostPrompt?.entry.key === entry.key;
              const isSlotBusy = busySlotKey === entry.key;
              return (
                <button
                  key={entry.key}
                  type="button"
                  className={`anix-circle-add anix-slot-action-btn${isOpen ? ' is-open' : ''}`}
                  title={entry.action.tooltip || entry.action.label}
                  aria-label={entry.action.label}
                  aria-expanded={entry.action.kind === 'popover_iframe' ? isOpen : undefined}
                  disabled={isSlotBusy || binding}
                  data-testid={`composer-slot-btn-${entry.action.id}`}
                  onClick={() => triggerSlotAction(entry)}
                >
                  {isSlotBusy ? (
                    <Loader2 size={15} className="anix-spin" />
                  ) : (
                    renderSlotIcon(entry.action.icon, 15, 'puzzle')
                  )}
                </button>
              );
            })}

            {snapshot && !externalConversation && (
                <div className="anix-popover-anchor">
                  <button
                    type="button"
                    className="anix-ghost-trigger"
                    aria-expanded={openMenu === 'policy'}
                    onClick={() => setOpenMenu((v) => (v === 'policy' ? null : 'policy'))}
                    title={policyTriggerTitle}
                  >
                    <Shield size={13} style={{ flexShrink: 0 }} />
                    <span className="anix-ghost-trigger-label">{policyTriggerLabel}</span>
                    <ChevronDown size={12} style={{ flexShrink: 0, color: 'var(--anix-alias-label-caption)' }} />
                  </button>
                  {openMenu === 'policy' && (
                    <div
                      className="anix-menu-surface align-left"
                      style={{ minWidth: backendModes.length > 0 ? 248 : 180, maxWidth: 320 }}
                    >
                      <div className="anix-menu-list">
                        {backendModes.length > 0
                          ? backendModes.map((opt, idx) => {
                              const prevGroup = idx > 0 ? backendModes[idx - 1]?.group : null;
                              const showGroup = Boolean(opt.group && opt.group !== prevGroup);
                              const active = activeModeId === opt.id;
                              return (
                                <div key={opt.id}>
                                  {showGroup && (
                                    <div
                                      className="anix-menu-section-label"
                                      style={idx > 0 ? { marginTop: 4 } : undefined}
                                    >
                                      {opt.group}
                                    </div>
                                  )}
                                  <button
                                    type="button"
                                    className={`anix-menu-item${active ? ' active' : ''}`}
                                    style={{ alignItems: 'flex-start', padding: '7px 10px' }}
                                    onClick={() => {
                                      onSetPolicy(snapshot.policy, opt.id);
                                      setOpenMenu(null);
                                    }}
                                  >
                                    <span
                                      style={{
                                        display: 'flex',
                                        flexDirection: 'column',
                                        alignItems: 'flex-start',
                                        gap: 2,
                                        minWidth: 0,
                                        textAlign: 'left',
                                      }}
                                    >
                                      <span>{formatModeLabel(opt.label)}</span>
                                      {opt.description && (
                                        <span
                                          style={{
                                            fontSize: 11,
                                            lineHeight: 1.35,
                                            color: 'var(--anix-alias-label-tertiary)',
                                            whiteSpace: 'normal',
                                          }}
                                        >
                                          {opt.description}
                                        </span>
                                      )}
                                    </span>
                                    {active && (
                                      <Check size={14} style={{ flexShrink: 0, marginTop: 2 }} />
                                    )}
                                  </button>
                                </div>
                              );
                            })
                          : POLICIES.map((p) => (
                              <button
                                key={p}
                                type="button"
                                className={`anix-menu-item${snapshot.policy === p ? ' active' : ''}`}
                                onClick={() => {
                                  onSetPolicy(p);
                                  setOpenMenu(null);
                                }}
                              >
                                <span>
                                  {p === 'ask'
                                    ? 'Ask before commands'
                                    : p === 'auto'
                                      ? 'Auto approve'
                                      : 'Plan (Read-only)'}
                                </span>
                                {snapshot.policy === p && <Check size={14} />}
                              </button>
                            ))}
                      </div>
                    </div>
                  )}
                </div>
            )}
          </div>

          <div className="anix-toolbar-right">
            {!externalConversation && effortOptions.length > 0 && (
              <div className="anix-popover-anchor">
                <button
                  type="button"
                  className="anix-ghost-trigger"
                  aria-expanded={openMenu === 'effort'}
                  onClick={() => setOpenMenu((v) => (v === 'effort' ? null : 'effort'))}
                  title="Reasoning effort"
                  style={
                    currentEffort.toLowerCase() === 'persistent'
                      ? { color: '#c084fc' }
                      : undefined
                  }
                >
                  <span className="anix-ghost-trigger-label">
                    {currentEffort.toLowerCase() === 'persistent' ? `∞ ${currentEffort}` : currentEffort}
                  </span>
                  <ChevronDown size={12} style={{ flexShrink: 0, color: 'var(--anix-alias-label-caption)' }} />
                </button>
                {openMenu === 'effort' && (
                  <div className="anix-menu-surface" style={{ minWidth: 140 }}>
                    <div className="anix-menu-list">
                      {effortOptions.map((lvl) => (
                        <button
                          key={lvl}
                          type="button"
                          className={`anix-menu-item${lvl === currentEffort ? ' active' : ''}`}
                          style={
                            lvl.toLowerCase() === 'persistent'
                              ? { color: '#c084fc' }
                              : undefined
                          }
                          onClick={() => {
                            const targetModel = currentModelRaw || selectableModels[0] || '';
                            onSetModel(targetModel, lvl);
                            setOpenMenu(null);
                          }}
                        >
                          <span>{lvl.toLowerCase() === 'persistent' ? `∞ ${lvl}` : lvl}</span>
                          {lvl === currentEffort && <Check size={14} />}
                        </button>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}

            {!externalConversation && (
            <div className="anix-popover-anchor">
              <button
                type="button"
                className="anix-ghost-trigger"
                disabled={!snapshot}
                aria-expanded={openMenu === 'model'}
                onClick={() => {
                  setModelSearch('');
                  setOpenMenu((v) => (v === 'model' ? null : 'model'));
                }}
                title={currentModelRaw || currentModelDisplay}
              >
                {isBootingAcp && (
                  <Loader2
                    size={12}
                    className="anix-spin"
                    style={{ color: 'var(--anix-alias-state-business-primary)' }}
                  />
                )}
                <span className="anix-ghost-trigger-label">{currentModelDisplay}</span>
                {snapshot && !isBootingAcp && (
                  <ChevronDown size={12} style={{ color: 'var(--anix-alias-label-caption)' }} />
                )}
              </button>
              {openMenu === 'model' && snapshot && (() => {
                const typedQuery = modelSearch.trim();
                const exactMatch =
                  typedQuery.length > 0 &&
                  selectableModels.some((m) => m.toLowerCase() === typedQuery.toLowerCase());
                return (
                  <div className="anix-menu-surface">
                    <div
                      className="anix-menu-search"
                      style={{ display: 'flex', alignItems: 'center', gap: 6 }}
                    >
                      <input
                        type="text"
                        className="anix-search-input"
                        style={{ paddingLeft: 10, flex: 1, minWidth: 0 }}
                        placeholder={
                          isAcp ? 'Search or enter model ID…' : 'Search or enter provider/model…'
                        }
                        autoFocus
                        value={modelSearch}
                        onChange={(e) => setModelSearch(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter' && typedQuery) {
                            e.preventDefault();
                            if (filteredModels.length > 0 && exactMatch) {
                              selectModelEntry(filteredModels[0]);
                            } else if (filteredModels.length === 1) {
                              selectModelEntry(filteredModels[0]);
                            } else {
                              selectModelEntry(typedQuery);
                            }
                          }
                        }}
                      />
                      {!isAcp && onRefreshModels && (
                        <button
                          type="button"
                          className="anix-icon-btn"
                          style={{ width: 28, height: 28, flexShrink: 0 }}
                          disabled={refreshingModels}
                          title="Refresh models from configured providers"
                          onClick={() => void onRefreshModels()}
                        >
                          <RefreshCw size={13} className={refreshingModels ? 'anix-spin' : undefined} />
                        </button>
                      )}
                    </div>
                    <div className="anix-menu-list">
                      {!typedQuery && recentSelectableModels.length > 0 && (
                        <>
                          <div className="anix-menu-section-label">Recent</div>
                          {recentSelectableModels.map((m) => {
                            const opt = modelOptionById.get(m);
                            const displayLabel = opt?.label ?? m;
                            const active = isModelActive(m, Boolean(opt));
                            const canonicalKey = isAcp && acpProfile ? `acp:${acpProfile}/${m}` : m;
                            const rememberedEffort = host?.model_efforts?.[canonicalKey];
                            return (
                              <button
                                key={`recent:${m}`}
                                type="button"
                                className={`anix-menu-item${active ? ' active' : ''}`}
                                onClick={() => selectModelEntry(m)}
                              >
                                <span
                                  style={{
                                    overflow: 'hidden',
                                    textOverflow: 'ellipsis',
                                    whiteSpace: 'nowrap',
                                    fontFamily: 'var(--anix-font-family-code)',
                                    fontSize: 12,
                                  }}
                                  title={opt?.group ? `${displayLabel} · ${opt.group}` : displayLabel}
                                >
                                  {displayLabel}
                                </span>
                                <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexShrink: 0 }}>
                                  {opt?.group && (
                                    <span style={{ fontSize: 10.5, color: 'var(--anix-alias-label-caption)' }}>
                                      {opt.group}
                                    </span>
                                  )}
                                  {rememberedEffort && (
                                    <span style={{ fontSize: 10.5, color: 'var(--anix-alias-label-caption)' }}>
                                      {rememberedEffort}
                                    </span>
                                  )}
                                  {active && <Check size={14} />}
                                </span>
                              </button>
                            );
                          })}
                          <div className="anix-menu-section-label" style={{ marginTop: 4 }}>
                            All Models
                          </div>
                        </>
                      )}
                      {filteredModels.map((m) => {
                        const opt = modelOptionById.get(m);
                        const displayLabel = opt?.label ?? m;
                        const active = isModelActive(m, Boolean(opt));
                        const canonicalKey = isAcp && acpProfile ? `acp:${acpProfile}/${m}` : m;
                        const rememberedEffort = host?.model_efforts?.[canonicalKey];
                        return (
                          <button
                            key={m}
                            type="button"
                            className={`anix-menu-item${active ? ' active' : ''}`}
                            onClick={() => selectModelEntry(m)}
                          >
                            <span
                              style={{
                                overflow: 'hidden',
                                textOverflow: 'ellipsis',
                                whiteSpace: 'nowrap',
                                fontFamily: 'var(--anix-font-family-code)',
                                fontSize: 12,
                              }}
                              title={opt?.group ? `${displayLabel} · ${opt.group}` : displayLabel}
                            >
                              {displayLabel}
                            </span>
                            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexShrink: 0 }}>
                              {opt?.group && (
                                <span style={{ fontSize: 10.5, color: 'var(--anix-alias-label-caption)' }}>
                                  {opt.group}
                                </span>
                              )}
                              {rememberedEffort && (
                                <span style={{ fontSize: 10.5, color: 'var(--anix-alias-label-caption)' }}>
                                  {rememberedEffort}
                                </span>
                              )}
                              {active && <Check size={14} />}
                            </span>
                          </button>
                        );
                      })}
                      {typedQuery && !exactMatch && (
                        <button
                          type="button"
                          className="anix-menu-item"
                          onClick={() => selectModelEntry(typedQuery)}
                        >
                          <span
                            style={{
                              overflow: 'hidden',
                              textOverflow: 'ellipsis',
                              whiteSpace: 'nowrap',
                              fontFamily: 'var(--anix-font-family-code)',
                              fontSize: 12,
                            }}
                          >
                            Use “{typedQuery}”
                          </span>
                          <span style={{ fontSize: 10.5, color: 'var(--anix-alias-label-caption)', flexShrink: 0 }}>
                            Enter
                          </span>
                        </button>
                      )}
                      {selectableModels.length === 0 && !typedQuery && (
                        <div
                          style={{
                            padding: '10px 10px 8px',
                            fontSize: 12,
                            color: 'var(--anix-alias-label-tertiary)',
                            display: 'flex',
                            flexDirection: 'column',
                            gap: 8,
                          }}
                        >
                          <span>
                            {isAcp
                              ? `No cached models for ${acpProfile} yet. Send a message to wake backend, or type a model ID above.`
                              : 'No cached models yet. Fetch from configured providers or type provider/model above.'}
                          </span>
                          {!isAcp && onRefreshModels && (
                            <button
                              type="button"
                              className="anix-btn-ghost"
                              style={{ alignSelf: 'flex-start', padding: '4px 10px', fontSize: 12 }}
                              disabled={refreshingModels}
                              onClick={() => void onRefreshModels()}
                            >
                              <RefreshCw size={12} className={refreshingModels ? 'anix-spin' : undefined} />
                              <span>{refreshingModels ? 'Fetching…' : 'Fetch models'}</span>
                            </button>
                          )}
                        </div>
                      )}
                    </div>
                  </div>
                );
              })()}
            </div>
            )}

            {rightSlotActions.map((entry) => {
              const isOpen =
                activeSlotPopover?.key === entry.key ||
                activePostPrompt?.entry.key === entry.key;
              const isSlotBusy = busySlotKey === entry.key;
              return (
                <button
                  key={entry.key}
                  type="button"
                  className={`anix-circle-add anix-slot-action-btn${isOpen ? ' is-open' : ''}`}
                  title={entry.action.tooltip || entry.action.label}
                  aria-label={entry.action.label}
                  aria-expanded={entry.action.kind === 'popover_iframe' ? isOpen : undefined}
                  disabled={isSlotBusy || binding}
                  data-testid={`composer-slot-btn-${entry.action.id}`}
                  onClick={() => triggerSlotAction(entry)}
                >
                  {isSlotBusy ? (
                    <Loader2 size={15} className="anix-spin" />
                  ) : (
                    renderSlotIcon(entry.action.icon, 15, 'puzzle')
                  )}
                </button>
              );
            })}

            {sendActionButtons}
          </div>
        </div>
        </>
        )}
      </div>

      {/* Mobile Bottom Sheet for Model / Reasoning Effort / Permission Mode / Visual UI / Context */}
      {isMobile && mobileOptionsOpen && (
        <>
          <div
            className="anix-mobile-backdrop anix-mobile-composer-backdrop"
            onClick={() => setMobileOptionsOpen(false)}
            aria-hidden="true"
          />
          <div
            className="anix-mobile-composer-sheet"
            role="dialog"
            aria-modal="true"
            aria-label={t('composer.mobile_options_title')}
            data-testid="mobile-composer-options-sheet"
          >
            <div
              className="anix-sheet-handle-row"
              onClick={() => setMobileOptionsOpen(false)}
              aria-hidden="true"
            >
              <span className="anix-sheet-handle" />
            </div>
            <div className="anix-mobile-sheet-hdr">
              <span className="anix-mobile-sheet-title">{t('composer.mobile_options_title')}</span>
              <button
                type="button"
                className="anix-icon-btn"
                onClick={() => setMobileOptionsOpen(false)}
                aria-label={t('common.close')}
              >
                <X size={16} />
              </button>
            </div>

            <div className="anix-mobile-sheet-body">
              {/* 1. Model */}
              {snapshot && (
                <div className="anix-mobile-sheet-section">
                  <div className="anix-mobile-sheet-section-hdr">
                    <span>{t('composer.mobile_model_section')}</span>
                    {!isAcp && onRefreshModels && (
                      <button
                        type="button"
                        className="anix-btn subtle sm"
                        disabled={refreshingModels}
                        onClick={() => void onRefreshModels()}
                      >
                        <RefreshCw size={12} className={refreshingModels ? 'anix-spin' : undefined} />
                        <span>
                          {refreshingModels
                            ? t('composer.fetching_models')
                            : t('composer.fetch_models')}
                        </span>
                      </button>
                    )}
                  </div>
                  <input
                    type="text"
                    className="anix-search-input"
                    style={{ paddingLeft: 10 }}
                    placeholder={
                      isAcp ? 'Search or enter model ID…' : 'Search or enter provider/model…'
                    }
                    value={modelSearch}
                    onChange={(e) => setModelSearch(e.target.value)}
                    onKeyDown={(e) => {
                      const typed = modelSearch.trim();
                      if (e.key === 'Enter' && typed) {
                        e.preventDefault();
                        selectModelEntry(filteredModels.length === 1 ? filteredModels[0] : typed);
                        setMobileOptionsOpen(false);
                      }
                    }}
                  />
                  <div className="anix-mobile-sheet-model-list">
                    {filteredModels.slice(0, 18).map((m) => {
                      const opt = modelOptionById.get(m);
                      const displayLabel = opt?.label ?? m;
                      const active = isModelActive(m, Boolean(opt));
                      return (
                        <button
                          key={m}
                          type="button"
                          className={`anix-menu-item${active ? ' active' : ''}`}
                          onClick={() => {
                            selectModelEntry(m);
                            setMobileOptionsOpen(false);
                          }}
                        >
                          <span
                            style={{
                              overflow: 'hidden',
                              textOverflow: 'ellipsis',
                              whiteSpace: 'nowrap',
                              fontFamily: 'var(--anix-font-family-code)',
                              fontSize: 12.5,
                            }}
                          >
                            {displayLabel}
                          </span>
                          {active && <Check size={14} />}
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}

              {/* 2. Reasoning Effort */}
              {snapshot && effortOptions.length > 0 && (
                <div className="anix-mobile-sheet-section">
                  <div className="anix-mobile-sheet-section-hdr">
                    <span>{t('composer.mobile_effort_section')}</span>
                  </div>
                  <div className="anix-mobile-sheet-pills">
                    {effortOptions.map((lvl) => (
                      <button
                        key={lvl}
                        type="button"
                        className={`anix-mobile-opt-pill${lvl === currentEffort ? ' active' : ''}`}
                        onClick={() => {
                          const targetModel = currentModelRaw || selectableModels[0] || '';
                          onSetModel(targetModel, lvl);
                        }}
                      >
                        {lvl.toLowerCase() === 'persistent' ? `∞ ${lvl}` : lvl}
                      </button>
                    ))}
                  </div>
                </div>
              )}

              {/* 3. Permission / Mode */}
              {snapshot && (
                <div className="anix-mobile-sheet-section">
                  <div className="anix-mobile-sheet-section-hdr">
                    <span>{t('composer.mobile_mode_section')}</span>
                  </div>
                  <div className="anix-mobile-sheet-pills">
                    {backendModes.length > 0
                      ? backendModes.map((opt) => (
                          <button
                            key={opt.id}
                            type="button"
                            className={`anix-mobile-opt-pill${activeModeId === opt.id ? ' active' : ''}`}
                            onClick={() => onSetPolicy(snapshot.policy, opt.id)}
                          >
                            <Shield size={11.5} />
                            <span>{formatModeLabel(opt.label)}</span>
                          </button>
                        ))
                      : POLICIES.map((p) => (
                          <button
                            key={p}
                            type="button"
                            className={`anix-mobile-opt-pill${snapshot.policy === p ? ' active' : ''}`}
                            onClick={() => onSetPolicy(p)}
                          >
                            <Shield size={11.5} />
                            <span>{POLICY_LABELS[p]}</span>
                          </button>
                        ))}
                  </div>
                </div>
              )}

              {/* 4. Visual UI & Quick Actions */}
              <div className="anix-mobile-sheet-section">
                <div className="anix-mobile-sheet-section-hdr">
                  <span>{t('composer.mobile_actions_section')}</span>
                </div>
                <div className="anix-mobile-sheet-actions">
                  {onToggleVisualUi && (
                    <button
                      type="button"
                      className={`anix-mobile-sheet-action-row${visualUi ? ' active' : ''}`}
                      onClick={onToggleVisualUi}
                    >
                      <span className="anix-mobile-sheet-action-left">
                        <Sparkles size={14} />
                        <span>{t('composer.mobile_visual_ui')}</span>
                      </span>
                      <span className={`anix-mobile-switch${visualUi ? ' on' : ''}`} />
                    </button>
                  )}
                  <button
                    type="button"
                    className="anix-mobile-sheet-action-row"
                    disabled={uploading || binding}
                    onClick={() => {
                      setMobileOptionsOpen(false);
                      fileInputRef.current?.click();
                    }}
                  >
                    <span className="anix-mobile-sheet-action-left">
                      <Plus size={14} />
                      <span>{t('composer.mobile_attach_image')}</span>
                    </span>
                  </button>
                  {snapshot?.capabilities.supports_compact && (
                    <button
                      type="button"
                      className="anix-mobile-sheet-action-row"
                      disabled={isBusy}
                      onClick={() => {
                        setMobileOptionsOpen(false);
                        onCompact();
                      }}
                    >
                      <span className="anix-mobile-sheet-action-left">
                        <Database size={14} />
                        <span>{t('composer.mobile_compact')}</span>
                      </span>
                      {ctxPct !== null && (
                        <span className="anix-mobile-hub-meta">{ctxPct}%</span>
                      )}
                    </button>
                  )}
                  <button
                    type="button"
                    className="anix-mobile-sheet-action-row"
                    onClick={() => {
                      setMobileOptionsOpen(false);
                      onOpenNewModal();
                    }}
                  >
                    <span className="anix-mobile-sheet-action-left">
                      <Terminal size={14} />
                      <span>{t('composer.switch_engine_new')}</span>
                    </span>
                  </button>
                </div>
              </div>

              {/* 5. Device, Workspace & Stats Summary */}
              <div className="anix-mobile-sheet-section">
                <div className="anix-mobile-sheet-section-hdr">
                  <span>{t('composer.mobile_device_section')}</span>
                </div>
                <div className="anix-mobile-sheet-meta-card">
                  <div className="anix-ctx-row">
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <Laptop size={12.5} />
                      {activeDeviceLabel}
                    </span>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                      <Folder size={12.5} />
                      {folderName}
                    </span>
                  </div>
                  {(totalTok > 0 || ctxPct !== null) && (
                    <div className="anix-ctx-row" style={{ marginTop: 6 }}>
                      <span>
                        {totalTurns > 0 ? `${totalTurns} turns · ` : ''}
                        {totalTok > 0 ? `${fmtTokens(totalTok)} tokens` : ''}
                        {costDisplay ? ` · ${costDisplay}` : ''}
                      </span>
                      {ctxPct !== null && <span>{ctxPct}% ctx</span>}
                    </div>
                  )}
                </div>
              </div>
            </div>
          </div>
        </>
      )}

      {/* Bottom Dock: ActivityPill · UsagePill · ContextMeter (desktop only — mobile moves into Options Sheet) */}
      {!isMobile &&
        !externalConversation &&
        variant === 'docked' &&
        (!compactMetrics || (ctxPct !== null && ctxPct >= 75)) && (
          <div className="anix-composer-dock">
            {/* 1. ActivityPill (Gauge + turns / tok/s) */}
            {!compactMetrics && (totalTurns > 0 || (tps != null && tps > 0)) && (
            <div className="anix-popover-anchor">
              <button
                type="button"
                className="anix-stat-pill"
                aria-expanded={openMenu === 'activity'}
                onClick={() => setOpenMenu((v) => (v === 'activity' ? null : 'activity'))}
                title="Session activity & speed"
              >
                <Gauge size={13} />
                <span>
                  {totalTurns > 0 ? (
                    <>
                      {totalTurns}
                      <span className="anix-hide-xs">{` turn${totalTurns === 1 ? '' : 's'}`}</span>
                      <span className="anix-show-xs">t</span>
                    </>
                  ) : null}
                  {tps != null && tps > 0 ? (
                    <span className="anix-hide-xs">
                      {totalTurns > 0 ? ' · ' : ''}
                      {tps.toFixed(0)} tok/s
                    </span>
                  ) : null}
                </span>
              </button>
              {openMenu === 'activity' && (
                <div className="anix-menu-surface center anix-ctx-panel">
                  <div className="anix-stat-dialog-head">
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <Gauge size={13} />
                      Activity
                    </span>
                    <span>
                      {totalTurns} turn{totalTurns === 1 ? '' : 's'}
                    </span>
                  </div>
                  <div className="anix-stat-dialog-rule" />
                  <div className="anix-ctx-row">
                    <span>Tool calls</span>
                    <span>{totalTools}</span>
                  </div>
                  {ttftMs != null && (
                    <div className="anix-ctx-row">
                      <span>TTFT</span>
                      <span>{fmtDuration(ttftMs)}</span>
                    </div>
                  )}
                  {tps != null && tps > 0 && (
                    <div className="anix-ctx-row">
                      <span>Decode speed</span>
                      <span>{tps.toFixed(1)} tok/s</span>
                    </div>
                  )}
                </div>
              )}
            </div>
          )}

            {/* 2. UsagePill (Database + total tokens · cache hit %) */}
            {!compactMetrics && totalTok > 0 && (
            <div className="anix-popover-anchor">
              <button
                type="button"
                className="anix-stat-pill"
                aria-expanded={openMenu === 'usage'}
                onClick={() => setOpenMenu((v) => (v === 'usage' ? null : 'usage'))}
                title="Token usage & cache hit"
              >
                <Database size={13} />
                <span>
                  {fmtTokens(totalTok)}
                  <span className="anix-hide-xs"> tokens</span>
                  {cacheHitPct !== null && (
                    <span className="anix-hide-xs">{` · ${cacheHitPct}% cache`}</span>
                  )}
                  {costDisplay ? ` · ${costDisplay}` : ''}
                </span>
              </button>
              {openMenu === 'usage' && (
                <div className="anix-menu-surface center anix-ctx-panel">
                  <div className="anix-stat-dialog-head">
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <Database size={13} />
                      Token Usage
                    </span>
                    <span>{totalTok.toLocaleString()}</span>
                  </div>
                  <div className="anix-stat-dialog-rule" />
                  {cacheHitPct !== null && (
                    <div className="anix-ctx-row">
                      <span>Cache hit</span>
                      <span>{cacheHitPct}%</span>
                    </div>
                  )}
                  <div className="anix-ctx-row">
                    <span>Input</span>
                    <span>{inputTok.toLocaleString()}</span>
                  </div>
                  {cacheReadTok > 0 && (
                    <div className="anix-ctx-row">
                      <span>Cached reads</span>
                      <span>{cacheReadTok.toLocaleString()}</span>
                    </div>
                  )}
                  <div className="anix-ctx-row">
                    <span>Output</span>
                    <span>{outputTok.toLocaleString()}</span>
                  </div>
                  {costDisplay && (
                    <div className="anix-ctx-row">
                      <span>Cost</span>
                      <span>{costDisplay}</span>
                    </div>
                  )}
                </div>
              )}
            </div>
          )}

            {/* 3. ContextMeter (SVG Ring + %) */}
            {ctxPct !== null && (!compactMetrics || ctxPct >= 75) && (
            <div className="anix-popover-anchor">
              <button
                type="button"
                className="anix-stat-pill"
                aria-expanded={openMenu === 'context'}
                onClick={() => setOpenMenu((v) => (v === 'context' ? null : 'context'))}
                title="Context window occupancy"
              >
                <ContextRingSvg pct={ctxPct} />
                <span>{ctxPct}%</span>
              </button>

              {openMenu === 'context' && (
                <div className="anix-menu-surface center anix-ctx-panel">
                  <div className="anix-stat-dialog-head">
                    <span>
                      Context Window{ctxIsEstimated ? ' (est.)' : ''}
                    </span>
                    <span>
                      {fmtTokens(ctxTokens)} / {fmtTokens(ctxMax)}
                    </span>
                  </div>

                  {ctxBreakdown && ctxBreakdown.supported && ctxBreakdown.max_tokens > 0 ? (
                    <>
                      <div className="anix-ctx-bar">
                        {[
                          ['var(--anix-alias-chart-system)', ctxBreakdown.system_tokens],
                          [
                            'var(--anix-alias-chart-messages)',
                            ctxBreakdown.user_tokens + ctxBreakdown.assistant_tokens,
                          ],
                          [
                            'var(--anix-alias-chart-tools)',
                            ctxBreakdown.tool_call_tokens + ctxBreakdown.tool_output_tokens,
                          ],
                        ].map(([color, val], i) => {
                          const denom = Math.max(ctxBreakdown.max_tokens, ctxBreakdown.active_tokens, 1);
                          const w = Math.min(100, ((val as number) / denom) * 100);
                          if (w <= 0) return null;
                          return (
                            <div
                              key={i}
                              style={{ width: `${w}%`, background: color as string, minWidth: 2 }}
                            />
                          );
                        })}
                      </div>
                      <div className="anix-ctx-row">
                        <span>
                          <span
                            className="anix-ctx-swatch"
                            style={{ background: 'var(--anix-alias-chart-system)' }}
                          />
                          System
                        </span>
                        <span>{fmtTokens(ctxBreakdown.system_tokens)}</span>
                      </div>
                      <div className="anix-ctx-row">
                        <span>
                          <span
                            className="anix-ctx-swatch"
                            style={{ background: 'var(--anix-alias-chart-messages)' }}
                          />
                          Messages
                        </span>
                        <span>
                          {fmtTokens(ctxBreakdown.user_tokens + ctxBreakdown.assistant_tokens)}
                        </span>
                      </div>
                      <div className="anix-ctx-row">
                        <span>
                          <span
                            className="anix-ctx-swatch"
                            style={{ background: 'var(--anix-alias-chart-tools)' }}
                          />
                          Tools
                        </span>
                        <span>
                          {fmtTokens(
                            ctxBreakdown.tool_call_tokens + ctxBreakdown.tool_output_tokens,
                          )}
                        </span>
                      </div>
                    </>
                  ) : ctxMax > 0 ? (
                    <div className="anix-ctx-bar">
                      <div
                        style={{
                          width: `${Math.min(100, (ctxTokens / ctxMax) * 100)}%`,
                          background:
                            ctxPct >= 85
                              ? 'var(--anix-alias-state-warn-primary)'
                              : 'var(--anix-alias-chart-messages)',
                          minWidth: ctxTokens > 0 ? 3 : 0,
                        }}
                      />
                    </div>
                  ) : null}

                  {snapshot?.capabilities.supports_compact && (
                    <>
                      <div className="anix-stat-dialog-rule" />
                      <button
                        type="button"
                        className="anix-menu-item"
                        style={{ padding: '4px 6px', fontSize: 12 }}
                        disabled={isBusy}
                        onClick={() => {
                          onCompact();
                          setOpenMenu(null);
                        }}
                      >
                        <span>Compact context</span>
                        <span style={{ color: 'var(--anix-alias-label-caption)', fontSize: 11 }}>
                          /compact
                        </span>
                      </button>
                    </>
                  )}
                </div>
              )}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
