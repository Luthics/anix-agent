import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from 'react';
import {
  ArrowLeft,
  Bot,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Circle,
  Clock,
  Code2,
  Copy,
  ExternalLink,
  FileText,
  Folder,
  GitBranch,
  GripVertical,
  HelpCircle,
  KeyRound,
  Layers,
  Pin,
  PinOff,
  Play,
  Plus,
  Power,
  RefreshCw,
  RotateCcw,
  Save,
  Server,
  SlidersHorizontal,
  Sparkles,
  Target,
  Terminal,
  Trash2,
  Webhook,
  X,
  Zap,
} from 'lucide-react';
import {
  cancelBotTimer,
  createBot,
  createBotGoal,
  deleteBot,
  deleteBotGoal,
  deleteTrigger,
  ensureBotSession,
  fetchBotDetail,
  fetchBotDreamStatus,
  recoverBot,
  respondBotRequest,
  rolloverBotSession,
  toggleTrigger,
  triggerBotDream,
  updateBot,
  updateBotGoal,
  updateBotMemory,
  upsertTrigger,
  wakeBot,
} from '../api';
import {
  botEntryKey,
  botEntryMatches,
  filterClusterBots,
  type ClusterBotEntry,
} from '../hooks/useClusterBots';
import type { ClusterSessionEntry } from '../hooks/useClusterSessions';
import { isBotPureTimelineItem } from '../lib/botChatProjection';
import {
  filterOptimisticallyResolved,
  isIdempotentResolvedError,
  restoreRolledBackItem,
} from '../lib/approvalTransport';
import {
  botOrdersEqual,
  buildGlobalBotOrderKeys,
  canonicalBotOrderKey,
  reorderBotKeysWithinSubset,
} from '../lib/botOrder';
import {
  canonicalSessionKey,
  findBotChildThreads,
} from '../lib/conversationClassify';
import {
  evictCachedBotDetail,
  getCachedBotDetail,
  setCachedBotDetail,
  updateCachedBotDetail,
} from '../lib/botDetailCache';
import {
  BOT_DETAIL_RETRY_DELAYS_MS,
  isRetryableBotDetailError,
  normalizeBotHostNodeId,
  resolveBotChatStage,
  resolveBotComposerMode,
  shouldShowMobileFullBotRoster,
} from '../lib/botViewState';
import { copyTextToClipboard } from '../lib/clipboard';
import { cleanSessionTitle, fmtBytes, fmtRelativeTime, fmtTokens } from '../lib/format';
import { useI18n } from '../lib/i18n';
import { formatMobileBackBadge } from '../lib/mobileNav';
import { botNavId } from '../lib/sidebarNav';
import type {
  AsyncQuestionDto,
  BotDetailDto,
  BotDreamStatusDto,
  BotGoalDto,
  BotGoalStatus,
  GoalWakeContractDto,
  BotRequestDto,
  BotRuntimeState,
  GlobalMeshNode,
  SessionSnapshot,
} from '../types';
import { AsyncQuestionsBanner } from './AsyncQuestionsBanner';
import { Timeline } from './Timeline';

export interface ActiveBotChildThread {
  hostNodeId: string | null;
  nodeId: string;
  sessionId: string;
  title: string;
}

interface BotsViewProps {
  isMobile: boolean;
  /** Hide internal desktop left roster when App renders the unified Conversations list pane. */
  hideRoster?: boolean;
  /** Open the unified App-level Create Bot modal when provided. */
  onOpenCreateBot?: (defaultHostNodeId?: string | null) => void;
  /** On mobile, explicitly controls Tier-1 full-screen Bot list (`list`) vs Tier-2 live Bot chat (`detail`). */
  mobileMode?: 'list' | 'detail';
  /** Unread + pending requests count across all Bots OTHER than the currently open Bot (shown on `← N`). */
  otherBotsUnreadCount?: number;
  /** Mobile Tier-2 back button handler -> returns smoothly to Tier-1 Bot list. */
  onMobileBackToList?: () => void;
  onOpenMobileMenu: () => void;
  gateways: GlobalMeshNode[];
  localGatewayId: string | null;
  /** Host node of the currently selected Bot (`null` = local host). */
  selectedNodeId: string | null;
  selectedBotId: string | null;
  onSelectBot: (botId: string | null, hostNodeId: string | null) => void;
  /** Cluster-aggregated live bots list synced from App (shared with PrimaryRail & Cmd+K). */
  bots: ClusterBotEntry[];
  botsLoading?: boolean;
  /** Persisted canonical `<nodeId>:<botId>` custom order from PeerStore (`ui_prefs/bot_order`). */
  customOrder?: readonly string[];
  /** Persist manual drag-to-reorder changes to PeerStore + localStorage. */
  onReorderBots?: (nextOrder: string[]) => void;
  /** Cluster-wide sessions for in-place `delegate` child-thread discovery. */
  clusterSessions?: readonly ClusterSessionEntry[];
  /** Active Bot in-place view mode: clean pure IM (`bot_pure`) vs full transparent process (`full`). */
  botTimelineView?: 'bot_pure' | 'full';
  onChangeBotTimelineView?: (view: 'bot_pure' | 'full') => void;
  /** Optional in-place delegated child thread currently opened inside this Bot's chat pane. */
  activeChildThread?: ActiveBotChildThread | null;
  onOpenChildThread?: (child: ActiveBotChildThread) => void;
  onCloseChildThread?: () => void;
  onRefreshBots: (targetHostNodeId?: string | null | 'all') => Promise<void>;
  /** Mark a bot's proactive messages as read (persisted on its host node). */
  onMarkBotRead: (
    botId: string,
    hostNodeId: string | null,
    messageId?: string | null,
  ) => Promise<void>;
  /** Optimistically adjust a bot's pending_requests count badge on 0ms request dismissal / rollback. */
  onAdjustBotPendingRequests?: (
    botId: string,
    hostNodeId: string | null,
    delta: number,
  ) => void;
  /** Pinned nav IDs in the PrimaryRail so any bot (local or remote) can be pinned/unpinned directly. */
  pinnedNavIds: ReadonlySet<string>;
  onTogglePinBot: (botId: string, hostNodeId?: string | null) => void;
  /** Notify App of the currently viewed bot's bound session so live WebSocket chat binds to it. */
  onBindBotSession: (
    botId: string | null,
    hostNodeId: string | null,
    sessionId: string | null,
    view?: 'bot_pure' | 'full',
  ) => void;
  /** Escape hatch: jump straight to the underlying debug Session (thoughts, tools, raw wakeups). */
  onOpenUnderlyingSession: (hostNodeId: string | null, sessionId: string) => void;
  /** Bound live session snapshot when connected to this bot's underlying session. */
  activeSnapshot: SessionSnapshot | null;
  liveChatBound: boolean;
  /** Approval / Elicitation banners rendered above the composer when active. */
  liveOverlaysSlot: ReactNode;
  liveComposerSlot: ReactNode;
  /** Quote highlighted text from Bot pure chat directly into the composer. */
  onQuoteText?: (quotedMarkdown: string) => void;
  /** Prefill composer when user interacts with a `:::ui` card inside Bot pure chat. */
  onPrefillReply?: (text: string) => void;
  /** Whether an incremental "Show earlier history" page request is currently in flight. */
  loadingEarlier?: boolean;
  /** Load an earlier page of pure Bot chat messages (unified with regular session history). */
  onLoadEarlier?: () => void | Promise<void>;
  /** Monotonic tick bumped on SSE / notification updates to refresh proactive messages & goals. */
  refreshTick?: number;
  /** Session-level persistent `request_user_input_async` questions for the active bot session. */
  sessionQuestions: AsyncQuestionDto[];
  onRespondSessionQuestion: (
    q: AsyncQuestionDto,
    decision: 'answer' | 'cancel',
    answer?: string,
  ) => Promise<boolean | void>;
  /** Send a first message to a bot that doesn't yet have a session_id. */
  onSendFirstBotMessage: (
    hostNodeId: string | null,
    sessionId: string,
    text: string,
  ) => Promise<boolean>;
  onToast: (text: string, tone?: 'info' | 'error' | 'success') => void;
}

type DrawerTab = 'profile' | 'goals' | 'memory' | 'triggers';

function fmtUnix(unixSecs?: number | null): string {
  if (!unixSecs) return '';
  try {
    return new Date(unixSecs * 1000).toLocaleString();
  } catch {
    return String(unixSecs);
  }
}

const DELAY_OPTIONS: Array<{
  labelKey:
    | 'bots.delay_5m'
    | 'bots.delay_15m'
    | 'bots.delay_1h'
    | 'bots.delay_6h'
    | 'bots.delay_1d';
  secs: number;
}> = [
  { labelKey: 'bots.delay_5m', secs: 300 },
  { labelKey: 'bots.delay_15m', secs: 900 },
  { labelKey: 'bots.delay_1h', secs: 3600 },
  { labelKey: 'bots.delay_6h', secs: 21600 },
  { labelKey: 'bots.delay_1d', secs: 86400 },
];

export function BotsView({
  isMobile,
  hideRoster = false,
  onOpenCreateBot,
  mobileMode = 'detail',
  otherBotsUnreadCount = 0,
  onMobileBackToList,
  onOpenMobileMenu,
  gateways,
  localGatewayId,
  selectedNodeId,
  selectedBotId,
  onSelectBot,
  bots: clusterBots,
  botsLoading = false,
  customOrder = [],
  onReorderBots,
  clusterSessions = [],
  botTimelineView = 'bot_pure',
  onChangeBotTimelineView,
  activeChildThread = null,
  onOpenChildThread,
  onCloseChildThread,
  onRefreshBots,
  onMarkBotRead,
  onAdjustBotPendingRequests,
  pinnedNavIds,
  onTogglePinBot,
  onBindBotSession,
  onOpenUnderlyingSession,
  activeSnapshot,
  liveChatBound,
  liveOverlaysSlot,
  liveComposerSlot,
  onQuoteText,
  onPrefillReply,
  loadingEarlier = false,
  onLoadEarlier,
  refreshTick = 0,
  sessionQuestions,
  onRespondSessionQuestion,
  onSendFirstBotMessage,
  onToast,
}: BotsViewProps) {
  const { t } = useI18n();
  /** Optional node filter for the roster (`null` = All online nodes aggregated). */
  const [rosterNodeFilter, setRosterNodeFilter] = useState<string | null>(null);
  const [createTargetNodeId, setCreateTargetNodeId] = useState<string | null>(null);
  const [rawDetail, setRawDetail] = useState<BotDetailDto | null>(null);
  const [rawDetailKey, setRawDetailKey] = useState<string | null>(null);
  const rawDetailKeyRef = useRef<string | null>(null);
  const [detailFailedKey, setDetailFailedKey] = useState<string | null>(null);
  const [localDetailRetryTick, setLocalDetailRetryTick] = useState<number>(0);
  const detailReqSeqRef = useRef(0);
  const inFlightBotReqIdsRef = useRef<Map<string, Set<string>>>(new Map());
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [mobileRosterOpen, setMobileRosterOpen] = useState(false);
  const [drawerTab, setDrawerTab] = useState<DrawerTab>('profile');
  const shellRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!isMobile) setMobileRosterOpen(false);
  }, [isMobile]);

  useEffect(() => {
    if (!mobileRosterOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMobileRosterOpen(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [mobileRosterOpen]);
  const [rosterWidth, setRosterWidth] = useState<number>(() => {
    try {
      const raw = Number(window.localStorage.getItem('anix.bots_roster_width.v1'));
      if (Number.isFinite(raw) && raw >= 180 && raw <= 380) return Math.round(raw);
    } catch {
      // ignore
    }
    return 248;
  });
  const [rosterDragging, setRosterDragging] = useState(false);
  const rosterWidthRef = useRef(rosterWidth);
  rosterWidthRef.current = rosterWidth;

  useEffect(() => {
    if (!rosterDragging) return;
    const onMove = (e: MouseEvent) => {
      const left = shellRef.current?.getBoundingClientRect().left ?? 0;
      const next = Math.min(380, Math.max(180, Math.round(e.clientX - left)));
      rosterWidthRef.current = next;
      setRosterWidth(next);
    };
    const onUp = () => {
      setRosterDragging(false);
      try {
        window.localStorage.setItem('anix.bots_roster_width.v1', String(rosterWidthRef.current));
      } catch {
        // ignore
      }
    };
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
    return () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
    };
  }, [rosterDragging]);

  // Optional inline Goals panel & delegated sub-threads popover
  const [goalsOpen, setGoalsOpen] = useState(false);
  const [subthreadsOpen, setSubthreadsOpen] = useState(false);
  const subthreadsWrapRef = useRef<HTMLDivElement | null>(null);
  const [newGoalTitle, setNewGoalTitle] = useState('');

  useEffect(() => {
    setSubthreadsOpen(false);
  }, [selectedBotId, selectedNodeId]);

  useEffect(() => {
    if (!subthreadsOpen) return;
    const onPointerDown = (e: PointerEvent) => {
      if (subthreadsWrapRef.current && !subthreadsWrapRef.current.contains(e.target as Node)) {
        setSubthreadsOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setSubthreadsOpen(false);
    };
    window.addEventListener('pointerdown', onPointerDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('pointerdown', onPointerDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [subthreadsOpen]);
  const [newGoalDesired, setNewGoalDesired] = useState('');
  const [showGoalDesired, setShowGoalDesired] = useState(false);
  const [showClosedGoals, setShowClosedGoals] = useState(false);
  const [savingGoal, setSavingGoal] = useState(false);
  const [rollingOver, setRollingOver] = useState(false);
  const [dreaming, setDreaming] = useState(false);
  const [liveDreamStatus, setLiveDreamStatus] = useState<BotDreamStatusDto | null>(null);
  const [recoveringBot, setRecoveringBot] = useState(false);

  // Optional inline Schedule Reminder inside Triggers drawer
  const [schedulePrompt, setSchedulePrompt] = useState('');
  const [scheduleDelaySecs, setScheduleDelaySecs] = useState(900);
  const [scheduling, setScheduling] = useState(false);

  // First-turn starter input when bot has no session yet
  const [firstPrompt, setFirstPrompt] = useState('');
  const [startingChat, setStartingChat] = useState(false);

  // Config drawer edit form
  const [editName, setEditName] = useState('');
  const [editDesc, setEditDesc] = useState('');
  const [editInstr, setEditInstr] = useState('');
  const [editExport, setEditExport] = useState<'private' | 'federated' | 'public'>('private');
  const [editApprovers, setEditApprovers] = useState('');
  const [editAllowedMembers, setEditAllowedMembers] = useState('');
  const [editPolicy, setEditPolicy] = useState<'auto' | 'ask' | 'plan'>('auto');
  const [editAcpProfile, setEditAcpProfile] = useState('');
  const [editIdleSleep, setEditIdleSleep] = useState('300');
  const [savingSpec, setSavingSpec] = useState(false);

  // Memory editor
  const [memoryDraft, setMemoryDraft] = useState('');
  const [savingMemory, setSavingMemory] = useState(false);

  // Create Bot modal
  const [createOpen, setCreateOpen] = useState(false);
  const [newId, setNewId] = useState('');
  const [newName, setNewName] = useState('');
  const [newDesc, setNewDesc] = useState('');
  const [newInstr, setNewInstr] = useState('');
  const [newAcp, setNewAcp] = useState('');
  const [creating, setCreating] = useState(false);

  // Add Trigger inline form
  const [showAddTrig, setShowAddTrig] = useState(false);
  const [trigName, setTrigName] = useState('');
  const [trigPrompt, setTrigPrompt] = useState('');
  const [trigCron, setTrigCron] = useState('');
  const [trigWebhookSlug, setTrigWebhookSlug] = useState('');
  const [trigStoreNs, setTrigStoreNs] = useState('');
  const [trigStorePrefix, setTrigStorePrefix] = useState('');
  const [trigStoreDebounce, setTrigStoreDebounce] = useState('');
  const [savingTrig, setSavingTrig] = useState(false);
  const [revealedSecret, setRevealedSecret] = useState<{ slug: string; secret: string } | null>(
    null,
  );

  const effectiveNodeId = selectedNodeId === localGatewayId ? null : selectedNodeId;
  const currentBotSelectionKey = selectedBotId
    ? botEntryKey(effectiveNodeId, selectedBotId)
    : null;
  // Hydrate synchronously from module-level LRU cache so mobile Tier-1 <-> Tier-2 remounts
  // and Bot switches render metadata & drawers in 0ms without blank Loading flashes.
  const cachedDetail = selectedBotId
    ? getCachedBotDetail(effectiveNodeId, selectedBotId)
    : null;
  const detail =
    rawDetail && currentBotSelectionKey && rawDetailKey === currentBotSelectionKey
      ? rawDetail
      : cachedDetail;
  const detailFailedForCurrent = Boolean(
    currentBotSelectionKey && detailFailedKey === currentBotSelectionKey && !cachedDetail,
  );

  const visibleBots = useMemo(
    () => filterClusterBots(clusterBots, rosterNodeFilter),
    [clusterBots, rosterNodeFilter],
  );

  const distinctVisibleNodeCount = useMemo(
    () => new Set(visibleBots.map((e) => e.nodeId)).size,
    [visibleBots],
  );

  const selectedEntry = useMemo(
    () =>
      selectedBotId
        ? (clusterBots.find((e) => botEntryMatches(e, selectedBotId, effectiveNodeId)) ?? null)
        : null,
    [clusterBots, selectedBotId, effectiveNodeId],
  );

  // Auto-select the first visible Bot on DESKTOP when entering `/bots` with no active selection.
  // On mobile, Tier-1 shows the full-screen Bot list (WeChat/Lark style) so pressing `←` never loops!
  useEffect(() => {
    if (!isMobile && !selectedBotId && visibleBots.length > 0) {
      onSelectBot(visibleBots[0].item.bot.id, visibleBots[0].hostNodeId);
    }
  }, [isMobile, onSelectBot, selectedBotId, visibleBots]);

  const refreshList = useCallback(
    async (target: string | null | 'all' = effectiveNodeId) => {
      try {
        await onRefreshBots(target);
      } catch (err) {
        onToast(err instanceof Error ? err.message : String(err), 'error');
      }
    },
    [effectiveNodeId, onRefreshBots, onToast],
  );

  const refreshDetail = useCallback(
    async (botId: string | null, hostOverride?: string | null) => {
      const reqSeq = ++detailReqSeqRef.current;
      if (!botId) {
        setRawDetail(null);
        setRawDetailKey(null);
        rawDetailKeyRef.current = null;
        setDetailFailedKey(null);
        return;
      }
      const targetNode = hostOverride !== undefined ? hostOverride : effectiveNodeId;
      const selectionKey = botEntryKey(targetNode, botId);

      for (let attempt = 0; attempt <= BOT_DETAIL_RETRY_DELAYS_MS.length; attempt += 1) {
        if (reqSeq !== detailReqSeqRef.current) return;
        try {
          const fetched = await fetchBotDetail(botId, targetNode);
          if (reqSeq !== detailReqSeqRef.current) return;
          const rawRequests = fetched.requests ?? [];
          const filteredRequests = filterOptimisticallyResolved(
            rawRequests,
            inFlightBotReqIdsRef.current.get(selectionKey),
            (r) => r.id,
          );
          const d =
            filteredRequests === rawRequests
              ? fetched
              : { ...fetched, requests: filteredRequests };
          setCachedBotDetail(targetNode, botId, d);
          setRawDetail(d);
          setRawDetailKey(selectionKey);
          rawDetailKeyRef.current = selectionKey;
          setDetailFailedKey((prev) => (prev === selectionKey ? null : prev));
          setEditName(d.bot.name);
          setEditDesc(d.bot.description);
          setEditInstr(d.bot.instructions);
          setEditExport(d.bot.export);
          setEditApprovers((d.bot.approvers ?? []).join(', '));
          setEditAllowedMembers((d.bot.allowed_members ?? []).join(', '));
          setEditPolicy(d.bot.binding.policy);
          setEditAcpProfile(d.bot.binding.acp_profile ?? '');
          setEditIdleSleep(String(d.bot.binding.idle_sleep_secs ?? 300));
          setMemoryDraft(d.memory ?? '');
          return;
        } catch (err) {
          if (reqSeq !== detailReqSeqRef.current) return;
          const canRetry =
            attempt < BOT_DETAIL_RETRY_DELAYS_MS.length && isRetryableBotDetailError(err);
          if (canRetry) {
            await new Promise((resolve) =>
              window.setTimeout(resolve, BOT_DETAIL_RETRY_DELAYS_MS[attempt]),
            );
            continue;
          }
          // Keep already-loaded or cached chat visible on transient background refresh failures;
          // only record load failure when this selection has no cached or loaded detail yet.
          if (rawDetailKeyRef.current !== selectionKey && !getCachedBotDetail(targetNode, botId)) {
            setRawDetail(null);
            setRawDetailKey(null);
            rawDetailKeyRef.current = null;
            setDetailFailedKey(selectionKey);
          }
          return;
        }
      }
    },
    [effectiveNodeId],
  );

  const handleRetryDetail = useCallback(() => {
    setDetailFailedKey(null);
    setLocalDetailRetryTick((n) => n + 1);
  }, []);

  useEffect(() => {
    setDetailFailedKey((prev) => (prev === currentBotSelectionKey ? null : prev));
    void refreshDetail(selectedBotId, effectiveNodeId);
  }, [refreshDetail, selectedBotId, effectiveNodeId, currentBotSelectionKey, refreshTick, localDetailRetryTick]);

  // Gently refresh Bot goals/metadata when underlying session finishes a turn.
  // Live `bot say` replies arrive instantaneously via WS `TimelinePatches` on `view=bot_pure`.
  const activeBusy = Boolean(activeSnapshot?.workers.some((w) => w.busy));
  const prevBusyRef = useRef(activeBusy);
  useEffect(() => {
    if (prevBusyRef.current && !activeBusy && selectedBotId) {
      void refreshDetail(selectedBotId);
    }
    prevBusyRef.current = activeBusy;
  }, [activeBusy, selectedBotId, refreshDetail]);

  // Bind the active Bot's underlying persistent session to App's live WebSocket chat!
  // Uses `selectedEntry`'s `session_id` immediately while `fetchBotDetail` is in flight so
  // HTTP detail fetch and cross-node WS binding run in parallel without flashing fallback UI.
  const resolvedBotSessionId = detail
    ? (detail.bot.session_id ?? null)
    : (selectedEntry?.item.bot.session_id ?? null);
  const effectiveTargetSessionId = activeChildThread
    ? activeChildThread.sessionId
    : resolvedBotSessionId;
  const composerMode = resolveBotComposerMode({
    botSessionId: effectiveTargetSessionId,
    liveChatBound,
  });

  useEffect(() => {
    if (activeChildThread) return;
    onBindBotSession(selectedBotId, effectiveNodeId, resolvedBotSessionId, botTimelineView);
  }, [
    activeChildThread,
    selectedBotId,
    effectiveNodeId,
    resolvedBotSessionId,
    botTimelineView,
    onBindBotSession,
  ]);

  const botRequests = useMemo(() => detail?.requests ?? [], [detail?.requests]);
  const pendingBotRequests = useMemo(
    () => botRequests.filter((r) => r.status === 'pending'),
    [botRequests],
  );
  const botGoals = useMemo(() => detail?.goals ?? [], [detail?.goals]);
  const openGoals = useMemo(
    () => botGoals.filter((g) => g.status === 'active' || g.status === 'waiting' || g.status === 'blocked'),
    [botGoals],
  );
  const closedGoals = useMemo(
    () =>
      botGoals.filter(
        (g) => g.status === 'done' || g.status === 'parked' || g.status === 'abandoned',
      ),
    [botGoals],
  );
  const latestProactiveMessageId = useMemo(() => {
    if (liveChatBound && activeSnapshot) {
      const items = activeSnapshot.timeline.items;
      for (let i = items.length - 1; i >= 0; i -= 1) {
        const it = items[i];
        if (it?.kind === 'bot_say') {
          return it.message_id;
        }
      }
    }
    return selectedEntry?.item.last_message_id ?? detail?.last_message_id ?? null;
  }, [
    liveChatBound,
    activeSnapshot,
    detail?.last_message_id,
    selectedEntry?.item.last_message_id,
  ]);

  // Automatically clear unread state when viewing a Bot in a visible foreground tab
  // (including when new proactive messages arrive live or when returning to the tab).
  const lastMarkedReadRef = useRef<Map<string, string>>(new Map());
  const selectedUnreadCount = Math.max(
    selectedEntry?.item.unread_count ?? 0,
    detail?.bot.id === selectedBotId ? (detail?.unread_count ?? 0) : 0,
  );
  useEffect(() => {
    if (!selectedBotId) return;
    const bKey = botEntryKey(effectiveNodeId, selectedBotId);
    const cursorToken = latestProactiveMessageId ?? '__none__';

    const syncMarkReadIfVisible = () => {
      if (document.visibilityState !== 'visible') return;
      const alreadyMarked = lastMarkedReadRef.current.get(bKey);
      const needsRead =
        selectedUnreadCount > 0 ||
        (latestProactiveMessageId !== null &&
          alreadyMarked !== undefined &&
          alreadyMarked !== cursorToken);
      if (!needsRead) {
        if (alreadyMarked === undefined && latestProactiveMessageId !== null) {
          lastMarkedReadRef.current.set(bKey, cursorToken);
        }
        return;
      }
      if (alreadyMarked === cursorToken && selectedUnreadCount === 0) return;
      lastMarkedReadRef.current.set(bKey, cursorToken);
      void onMarkBotRead(selectedBotId, effectiveNodeId, latestProactiveMessageId);
      updateCachedBotDetail(effectiveNodeId, selectedBotId, (prev) => ({
        ...prev,
        unread_count: 0,
      }));
      setRawDetail((prev) =>
        prev &&
        prev.bot.id === selectedBotId &&
        rawDetailKeyRef.current === bKey
          ? { ...prev, unread_count: 0 }
          : prev,
      );
    };

    syncMarkReadIfVisible();
    document.addEventListener('visibilitychange', syncMarkReadIfVisible);
    window.addEventListener('focus', syncMarkReadIfVisible);
    return () => {
      document.removeEventListener('visibilitychange', syncMarkReadIfVisible);
      window.removeEventListener('focus', syncMarkReadIfVisible);
    };
  }, [
    selectedBotId,
    effectiveNodeId,
    selectedUnreadCount,
    latestProactiveMessageId,
    onMarkBotRead,
  ]);
  const fmtCompactDuration = (secs: number): string => {
    const s = Math.max(1, Math.round(secs));
    if (s >= 86400 && s % 86400 === 0) return `${s / 86400}d`;
    if (s >= 3600 && s % 3600 === 0) return `${s / 3600}h`;
    if (s >= 60 && s % 60 === 0) return `${s / 60}m`;
    return `${s}s`;
  };

  const fmtWakeContractChip = (
    wc: GoalWakeContractDto | null | undefined,
  ): { label: string; title: string; kind: 'watch' | 'check' | 'wait' } | null => {
    if (!wc || wc.kind === 'none') return null;
    if (wc.kind === 'watch_cmd') {
      const dur = fmtCompactDuration(wc.interval_secs);
      return {
        kind: 'watch',
        label: t('bots.goal_wake_watch', { interval: dur }),
        title: wc.cmd,
      };
    }
    if (wc.kind === 'next_check_at') {
      const dur = fmtCompactDuration(wc.backoff_secs);
      return {
        kind: 'check',
        label: t('bots.goal_wake_check', { interval: dur }),
        title: fmtUnix(wc.fire_at_unix) || dur,
      };
    }
    if (wc.kind === 'wait_for') {
      const detailText = wc.summary?.trim() || (wc.ref_id ? `${wc.wait_kind}:${wc.ref_id}` : wc.wait_kind);
      return {
        kind: 'wait',
        label: t('bots.goal_wake_wait'),
        title: detailText,
      };
    }
    return null;
  };

  const activeBotNodeDisplayId =
    selectedEntry?.nodeId ?? effectiveNodeId ?? localGatewayId ?? null;

  const botChildThreads = useMemo(() => {
    const bid = detail?.bot.id ?? selectedEntry?.item.bot.id ?? selectedBotId;
    if (!bid || clusterSessions.length === 0) return [];
    const knownIds = new Set<string>();
    if (resolvedBotSessionId) {
      knownIds.add(resolvedBotSessionId);
      if (activeBotNodeDisplayId) {
        knownIds.add(canonicalSessionKey(activeBotNodeDisplayId, resolvedBotSessionId));
      }
    }
    return findBotChildThreads(clusterSessions, knownIds, bid, activeBotNodeDisplayId);
  }, [
    detail?.bot.id,
    selectedEntry?.item.bot.id,
    selectedBotId,
    clusterSessions,
    resolvedBotSessionId,
    activeBotNodeDisplayId,
  ]);

  const runningChildThreadsCount = useMemo(
    () => botChildThreads.filter((c) => c.session.is_busy).length,
    [botChildThreads],
  );

  const isTransparentProcessView = Boolean(activeChildThread || botTimelineView === 'full');
  const hasSessionId = Boolean(
    effectiveTargetSessionId && effectiveTargetSessionId.trim().length > 0,
  );
  const hasVisibleMessages = useMemo(() => {
    if (!liveChatBound || !activeSnapshot) return false;
    if (isTransparentProcessView) {
      return activeSnapshot.timeline.items.length > 0;
    }
    return activeSnapshot.timeline.items.some(isBotPureTimelineItem);
  }, [liveChatBound, activeSnapshot, isTransparentProcessView]);
  const chatStage = resolveBotChatStage({
    hasSessionId,
    liveChatBound,
    hasMessages: hasVisibleMessages,
    isBusy: activeBusy,
  });

  const agentCardText = useMemo(
    () => (detail?.agent_card ? JSON.stringify(detail.agent_card, null, 2) : ''),
    [detail?.agent_card],
  );

  const onlineGateways = useMemo(
    () => gateways.filter((g) => g.online || g.id === localGatewayId),
    [gateways, localGatewayId],
  );

  const stateLabel = (state: BotRuntimeState): string => {
    switch (state) {
      case 'running':
        return t('bots.state_running');
      case 'awake':
        return t('bots.state_awake');
      case 'sleeping':
        return t('bots.state_sleeping');
      case 'disabled':
        return t('bots.state_disabled');
    }
  };

  const reqStatusLabel = (status: string): string => {
    switch (status) {
      case 'pending':
        return t('bots.req_status_pending');
      case 'resolved':
        return t('bots.req_status_resolved');
      case 'expired':
        return t('bots.req_status_expired');
      case 'cancelled':
        return t('bots.req_status_cancelled');
      default:
        return status;
    }
  };

  const reqDecisionLabel = (decision: string): string => {
    switch (decision) {
      case 'answered':
      case 'answer':
        return t('bots.req_decision_answered');
      case 'approved':
      case 'approve':
        return t('bots.req_decision_approved');
      case 'rejected':
      case 'reject':
        return t('bots.req_decision_rejected');
      case 'cancelled':
      case 'cancel':
        return t('bots.req_decision_cancelled');
      default:
        return decision;
    }
  };

  const handleStartFirstChat = async (textOverride?: string) => {
    if (!detail) return;
    const text = (textOverride ?? firstPrompt).trim();
    if (!text) return;
    setStartingChat(true);
    try {
      const ensured = await ensureBotSession(detail.bot.id, effectiveNodeId);
      setFirstPrompt('');
      onBindBotSession(detail.bot.id, effectiveNodeId, ensured.session_id);
      await refreshDetail(detail.bot.id);
      await onSendFirstBotMessage(effectiveNodeId, ensured.session_id, text);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setStartingChat(false);
    }
  };

  const goalStatusLabel = (status: BotGoalStatus): string => {
    switch (status) {
      case 'active':
        return t('bots.goal_status_active');
      case 'waiting':
        return t('bots.goal_status_waiting');
      case 'blocked':
        return t('bots.goal_status_blocked');
      case 'done':
        return t('bots.goal_status_done');
      case 'parked':
        return t('bots.goal_status_parked');
      case 'abandoned':
        return t('bots.goal_status_abandoned');
    }
  };

  const handleAddGoal = async () => {
    if (!detail || !newGoalTitle.trim()) return;
    setSavingGoal(true);
    try {
      await createBotGoal(
        detail.bot.id,
        {
          title: newGoalTitle.trim(),
          desired_state: newGoalDesired.trim() || undefined,
          status: 'active',
        },
        effectiveNodeId,
      );
      setNewGoalTitle('');
      setNewGoalDesired('');
      setShowGoalDesired(false);
      onToast(t('bots.goal_added_toast'), 'success');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingGoal(false);
    }
  };

  const handleToggleGoalDone = async (goal: BotGoalDto) => {
    if (!detail) return;
    const nextStatus: BotGoalStatus =
      goal.status === 'done' || goal.status === 'parked' || goal.status === 'abandoned'
        ? 'active'
        : 'done';
    try {
      await updateBotGoal(detail.bot.id, goal.id, { status: nextStatus }, effectiveNodeId);
      if (nextStatus === 'done') {
        onToast(t('bots.goal_done_toast'), 'success');
      }
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleCycleGoalStatus = async (goal: BotGoalDto) => {
    if (!detail) return;
    const order: BotGoalStatus[] = ['active', 'waiting', 'blocked'];
    const idx = order.indexOf(goal.status);
    const next = order[(idx + 1) % order.length];
    try {
      await updateBotGoal(detail.bot.id, goal.id, { status: next }, effectiveNodeId);
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleDeleteGoal = async (goalId: string) => {
    if (!detail) return;
    try {
      await deleteBotGoal(detail.bot.id, goalId, effectiveNodeId);
      onToast(t('bots.goal_deleted_toast'), 'info');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const detailDreamStatus = useMemo<BotDreamStatusDto | null>(() => {
    if (detail && liveDreamStatus && liveDreamStatus.bot_id === detail.bot.id) {
      return liveDreamStatus;
    }
    return detail?.dream_status ?? null;
  }, [detail, liveDreamStatus]);

  useEffect(() => {
    setLiveDreamStatus(null);
  }, [selectedBotId, effectiveNodeId]);

  useEffect(() => {
    if (!drawerOpen || !detail?.bot.id) return;
    if (drawerTab !== 'profile' && drawerTab !== 'memory') return;
    let cancelled = false;
    const bid = detail.bot.id;
    const node = effectiveNodeId;
    void fetchBotDreamStatus(bid, node)
      .then((res) => {
        if (!cancelled) setLiveDreamStatus(res);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [drawerOpen, drawerTab, detail?.bot.id, effectiveNodeId]);

  const handleTriggerDream = async () => {
    if (!detail || dreaming || detailDreamStatus?.running) return;
    const bid = detail.bot.id;
    setDreaming(true);
    try {
      const res = await triggerBotDream(
        bid,
        { mode: 'auto', dry_run: false },
        effectiveNodeId,
      );
      if (res.status === 'rolled_over' && res.rollover?.session_id) {
        onToast(t('bots.dream_toast_rolled_over'), 'success');
        onBindBotSession(bid, effectiveNodeId, res.rollover.session_id);
      } else if (res.status === 'applied') {
        onToast(
          t('bots.dream_toast_applied', {
            summary: res.report?.summary || res.dream_state.last_summary || 'OK',
          }),
          'success',
        );
      } else if (res.status === 'skipped_no_signal') {
        onToast(t('bots.dream_toast_no_signal'), 'info');
      } else if (res.status === 'preempted') {
        onToast(t('bots.dream_toast_preempted'), 'info');
      } else {
        onToast(
          t('bots.dream_toast_failed', { error: res.error || res.status }),
          'error',
        );
      }
      const [freshDream] = await Promise.all([
        fetchBotDreamStatus(bid, effectiveNodeId).catch(() => null),
        refreshList(),
        refreshDetail(bid),
      ]);
      if (freshDream) setLiveDreamStatus(freshDream);
    } catch (err) {
      onToast(
        t('bots.dream_toast_failed', {
          error: err instanceof Error ? err.message : String(err),
        }),
        'error',
      );
    } finally {
      setDreaming(false);
    }
  };

  const handleRolloverSession = async () => {
    if (!detail) return;
    if (!window.confirm(t('bots.rollover_confirm', { name: detail.bot.name }))) return;
    setRollingOver(true);
    try {
      const res = await rolloverBotSession(detail.bot.id, undefined, effectiveNodeId);
      onToast(t('bots.rollover_toast', { count: res.archived_messages }), 'success');
      onBindBotSession(detail.bot.id, effectiveNodeId, res.session_id);
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setRollingOver(false);
    }
  };

  const handleRecoverBot = async () => {
    const bid = detail?.bot.id ?? selectedEntry?.item.bot.id ?? selectedBotId;
    if (!bid || recoveringBot) return;
    setRecoveringBot(true);
    try {
      const res = await recoverBot(bid, { retryLastPrompt: true }, effectiveNodeId);
      onToast(
        res.retried ? t('bots.toast_recovered_retried') : t('bots.toast_recovered'),
        'success',
      );
      if (res.session_id) {
        onBindBotSession(bid, effectiveNodeId, res.session_id);
      }
      await Promise.all([refreshList(), refreshDetail(bid)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setRecoveringBot(false);
    }
  };

  const handleScheduleWake = async () => {
    if (!detail || !schedulePrompt.trim()) return;
    setScheduling(true);
    try {
      await wakeBot(
        detail.bot.id,
        {
          prompt: schedulePrompt.trim(),
          delay_secs: scheduleDelaySecs,
          source: 'webui:schedule',
        },
        effectiveNodeId,
      );
      setSchedulePrompt('');
      onToast(t('bots.toast_scheduled'), 'success');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setScheduling(false);
    }
  };

  const openCreateModal = () => {
    const defaultHost =
      rosterNodeFilter && rosterNodeFilter !== localGatewayId ? rosterNodeFilter : null;
    setMobileRosterOpen(false);
    if (onOpenCreateBot) {
      onOpenCreateBot(defaultHost);
      return;
    }
    setCreateTargetNodeId(defaultHost);
    setCreateOpen(true);
  };

  const handleCreateBot = async () => {
    const cleanId = newId.trim().toLowerCase();
    if (!cleanId) {
      onToast(t('bots.err_id_required'), 'error');
      return;
    }
    const targetHost =
      createTargetNodeId && createTargetNodeId !== localGatewayId ? createTargetNodeId : null;
    setCreating(true);
    try {
      const created = await createBot(
        {
          id: cleanId,
          name: newName.trim() || cleanId,
          description: newDesc.trim(),
          instructions: newInstr.trim(),
          export: 'private',
          binding: {
            acp_profile: newAcp.trim() || undefined,
            policy: 'auto',
            idle_sleep_secs: 300,
            muted_in_sidebar: true,
          },
        },
        targetHost,
      );
      setCreateOpen(false);
      setNewId('');
      setNewName('');
      setNewDesc('');
      setNewInstr('');
      setNewAcp('');
      onToast(t('bots.toast_created', { id: created.bot.id }), 'success');
      await refreshList(targetHost);
      onSelectBot(created.bot.id, targetHost);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setCreating(false);
    }
  };

  const handleSaveSpec = async () => {
    if (!detail) return;
    setSavingSpec(true);
    try {
      const parseRules = (raw: string) =>
        raw
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean);
      await updateBot(
        detail.bot.id,
        {
          name: editName.trim() || detail.bot.id,
          description: editDesc.trim(),
          instructions: editInstr.trim(),
          export: editExport,
          approvers: parseRules(editApprovers),
          allowed_members: parseRules(editAllowedMembers),
          binding: {
            policy: editPolicy,
            acp_profile: editAcpProfile.trim(),
            idle_sleep_secs: Math.max(0, Number.parseInt(editIdleSleep, 10) || 0),
          },
        },
        effectiveNodeId,
      );
      onToast(t('bots.toast_saved'), 'success');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingSpec(false);
    }
  };

  const handleToggleEnabled = async () => {
    if (!detail) return;
    try {
      await updateBot(detail.bot.id, { enabled: !detail.bot.enabled }, effectiveNodeId);
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleDeleteBot = async () => {
    if (!detail) return;
    if (!window.confirm(t('bots.confirm_delete', { id: detail.bot.id }))) return;
    try {
      await deleteBot(detail.bot.id, true, effectiveNodeId);
      evictCachedBotDetail(effectiveNodeId, detail.bot.id);
      onToast(t('bots.toast_deleted', { id: detail.bot.id }), 'success');
      setDrawerOpen(false);
      onSelectBot(null, null);
      setRawDetail(null);
      setRawDetailKey(null);
      rawDetailKeyRef.current = null;
      setDetailFailedKey(null);
      await refreshList(effectiveNodeId);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleSaveMemory = async () => {
    if (!detail) return;
    setSavingMemory(true);
    try {
      await updateBotMemory(detail.bot.id, memoryDraft, effectiveNodeId);
      onToast(t('bots.toast_memory_saved'), 'success');
      await refreshDetail(detail.bot.id);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingMemory(false);
    }
  };

  const handleAddTrigger = async () => {
    if (!detail) return;
    const cleanName = trigName.trim();
    if (!cleanName) {
      onToast(t('bots.err_trigger_name_required'), 'error');
      return;
    }
    setSavingTrig(true);
    try {
      const debounceVal = Number.parseInt(trigStoreDebounce, 10);
      const res = await upsertTrigger(
        cleanName,
        {
          target_kind: 'bot',
          bot_id: detail.bot.id,
          prompt: trigPrompt.trim(),
          enabled: true,
          schedule: trigCron.trim() || null,
          webhook_slug: trigWebhookSlug.trim() || null,
          store_namespace: trigStoreNs.trim() || null,
          store_key_prefix: trigStorePrefix.trim() || null,
          store_debounce_secs:
            Number.isFinite(debounceVal) && debounceVal > 0 ? debounceVal : 0,
        },
        effectiveNodeId,
      );
      if (res.webhook_secret && res.trigger.webhook?.slug) {
        setRevealedSecret({ slug: res.trigger.webhook.slug, secret: res.webhook_secret });
      }
      setShowAddTrig(false);
      setTrigName('');
      setTrigPrompt('');
      setTrigCron('');
      setTrigWebhookSlug('');
      setTrigStoreNs('');
      setTrigStorePrefix('');
      setTrigStoreDebounce('');
      onToast(t('bots.toast_trigger_saved', { name: cleanName }), 'success');
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingTrig(false);
    }
  };

  const handleCancelTimer = async (timerId: string) => {
    if (!detail) return;
    try {
      await cancelBotTimer(detail.bot.id, timerId, effectiveNodeId);
      await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleRespondBotReq = async (
    req: BotRequestDto,
    decision: 'answer' | 'approve' | 'reject' | 'cancel',
    overrideAnswer?: string,
  ): Promise<boolean> => {
    if (!detail) return false;
    const baseDetail = detail;
    const botId = baseDetail.bot.id;
    const targetNode = effectiveNodeId;
    const selectionKey = botEntryKey(targetNode, botId);
    const baseRequests = baseDetail.requests ?? [];
    const originalIndex = Math.max(
      0,
      baseRequests.findIndex((r) => r.id === req.id),
    );

    let inFlightSet = inFlightBotReqIdsRef.current.get(selectionKey);
    if (!inFlightSet) {
      inFlightSet = new Set();
      inFlightBotReqIdsRef.current.set(selectionKey, inFlightSet);
    }
    inFlightSet.add(req.id);

    // 0ms optimistic removal from live detail, LRU cache, and sidebar pending badge.
    const nextRequests = baseRequests.filter((r) => r.id !== req.id);
    setRawDetail((prev) => {
      if (prev && rawDetailKeyRef.current === selectionKey) {
        return { ...prev, requests: (prev.requests ?? []).filter((r) => r.id !== req.id) };
      }
      return { ...baseDetail, requests: nextRequests };
    });
    setRawDetailKey(selectionKey);
    rawDetailKeyRef.current = selectionKey;
    updateCachedBotDetail(targetNode, botId, (prev) => ({
      ...prev,
      requests: (prev.requests ?? []).filter((r) => r.id !== req.id),
    }));
    onAdjustBotPendingRequests?.(botId, targetNode, -1);

    const clearInFlight = () => {
      const set = inFlightBotReqIdsRef.current.get(selectionKey);
      if (!set) return;
      set.delete(req.id);
      if (set.size === 0) inFlightBotReqIdsRef.current.delete(selectionKey);
    };

    try {
      await respondBotRequest(
        botId,
        req.id,
        {
          decision,
          answer: overrideAnswer,
          resolved_by: 'human:webui',
        },
        targetNode,
      );
      clearInFlight();
      onToast(t('bots.toast_request_resolved'), 'success');
      void Promise.all([refreshList(targetNode), refreshDetail(botId, targetNode)]);
      return true;
    } catch (err) {
      clearInFlight();
      if (isIdempotentResolvedError(err)) {
        onToast(t('bots.toast_request_resolved'), 'success');
        void Promise.all([refreshList(targetNode), refreshDetail(botId, targetNode)]);
        return true;
      }
      // Genuine failure -> lossless rollback of request card + pending badge.
      setRawDetail((prev) => {
        if (!prev || rawDetailKeyRef.current !== selectionKey) return prev;
        const curRequests = prev.requests ?? [];
        const restored = restoreRolledBackItem(
          curRequests,
          req,
          originalIndex,
          (r) => r.id,
        );
        return restored === curRequests ? prev : { ...prev, requests: restored };
      });
      updateCachedBotDetail(targetNode, botId, (prev) => {
        const curRequests = prev.requests ?? [];
        const restored = restoreRolledBackItem(
          curRequests,
          req,
          originalIndex,
          (r) => r.id,
        );
        return restored === curRequests ? prev : { ...prev, requests: restored };
      });
      onAdjustBotPendingRequests?.(botId, targetNode, +1);
      onToast(err instanceof Error ? err.message : String(err), 'error');
      return false;
    }
  };

  const activeBotId = detail?.bot.id ?? selectedEntry?.item.bot.id ?? selectedBotId;
  const activeBotName = detail?.bot.name ?? selectedEntry?.item.bot.name ?? selectedBotId ?? '';
  const activeBotState: BotRuntimeState = detail?.state ?? selectedEntry?.item.state ?? 'sleeping';
  const activeBotBusy = detail?.busy ?? selectedEntry?.item.busy ?? activeBusy;
  const activeBotDescription = detail?.bot.description ?? selectedEntry?.item.bot.description ?? '';
  const activeBotCwd = detail?.bot.binding.cwd ?? selectedEntry?.item.bot.binding.cwd ?? null;
  const activeBotLastWakeAt = detail?.bot.last_wake_at ?? selectedEntry?.item.bot.last_wake_at ?? null;
  const activeBotTags = detail?.bot.tags ?? selectedEntry?.item.bot.tags ?? [];
  const activeOpenGoalCount = detail
    ? openGoals.length
    : (selectedEntry?.item.open_goals_count ?? 0);
  // Decouple main chat stage from `fetchBotDetail`: once the Bot entry or cached detail is known,
  // render the header & stage immediately (`chat` / quiet `binding` / `welcome`) without flashes.
  const canRenderChatStage = Boolean(detail || selectedEntry);

  const activeBotPinned = activeBotId
    ? pinnedNavIds.has(botNavId(activeBotId, effectiveNodeId))
    : false;
  const activeHostDisplay =
    selectedEntry && !selectedEntry.isLocal
      ? selectedEntry.nodeId
      : effectiveNodeId;
  // On mobile, Tier-1 (`mobileMode === 'list'`) shows the full-screen Bot list (when not hidden by
  // App's unified IM list); Tier-2 (`mobileMode === 'detail'`) NEVER hijacks back to `mobile-full`
  // even if `fetchBotDetail` fails on weak networks — it stays in the chat shell with `←` back + retry.
  const showMobileFullRoster = shouldShowMobileFullBotRoster({
    isMobile,
    mobileMode,
    hideRoster,
    hasMatchingDetail: Boolean(detail),
    selectedBotId,
    detailFailedForCurrent,
    botsLoading,
    visibleBotsCount: visibleBots.length,
  });
  const showMobileRosterSheet = isMobile && !showMobileFullRoster;
  const mobileBackBadge = formatMobileBackBadge(otherBotsUnreadCount);

  // Tactile drag-to-reorder for Bot roster (desktop hover grip / row drag; mobile dedicated grip
  // with `touch-action: none` so normal vertical scrolling on the list body is never intercepted).
  const canReorderRoster = Boolean(
    onReorderBots && visibleBots.length > 1 && (!isMobile || showMobileFullRoster),
  );
  const rosterRowRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const suppressRowClickRef = useRef(false);
  const [rosterDrag, setRosterDrag] = useState<{
    fromKey: string;
    targetKey: string;
    position: 'before' | 'after';
    pointerId: number;
    startY: number;
    thresholdPx: number;
    active: boolean;
  } | null>(null);
  const rosterDragRef = useRef(rosterDrag);
  rosterDragRef.current = rosterDrag;
  const visibleBotsRef = useRef(visibleBots);
  visibleBotsRef.current = visibleBots;
  const clusterBotsRef = useRef(clusterBots);
  clusterBotsRef.current = clusterBots;
  const customOrderRef = useRef(customOrder);
  customOrderRef.current = customOrder;
  const onReorderBotsRef = useRef(onReorderBots);
  onReorderBotsRef.current = onReorderBots;
  const localGatewayIdRef = useRef(localGatewayId);
  localGatewayIdRef.current = localGatewayId;

  const startRosterDrag = useCallback(
    (
      e: ReactPointerEvent,
      orderKey: string,
      opts: { fromHandle: boolean },
    ) => {
      if (!canReorderRoster) return;
      if (e.pointerType === 'mouse' && e.button !== 0) return;
      // On mobile, drag ONLY initiates from the dedicated grip handle so list scrolling stays native.
      if (isMobile && !opts.fromHandle) return;
      if (opts.fromHandle) {
        e.stopPropagation();
        e.preventDefault();
        try {
          (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
        } catch {
          // ignore if synthetic pointer event has no active capture target
        }
      }
      setRosterDrag({
        fromKey: orderKey,
        targetKey: orderKey,
        position: 'before',
        pointerId: e.pointerId,
        startY: e.clientY,
        thresholdPx: opts.fromHandle ? 3 : 6,
        active: false,
      });
    },
    [canReorderRoster, isMobile],
  );

  const isRosterDragTracking = rosterDrag !== null;
  useEffect(() => {
    if (!isRosterDragTracking) return;

    const hitTestTarget = (clientY: number): { targetKey: string; position: 'before' | 'after' } | null => {
      const list = visibleBotsRef.current;
      if (list.length === 0) return null;
      const measured: Array<{ key: string; rect: DOMRect }> = [];
      for (const entry of list) {
        const key = canonicalBotOrderKey(entry);
        const el = rosterRowRefs.current.get(key);
        if (!el) continue;
        measured.push({ key, rect: el.getBoundingClientRect() });
      }
      if (measured.length === 0) return null;
      if (clientY <= measured[0].rect.top) {
        return { targetKey: measured[0].key, position: 'before' };
      }
      const last = measured[measured.length - 1];
      if (clientY >= last.rect.bottom) {
        return { targetKey: last.key, position: 'after' };
      }
      let best = measured[0];
      let bestDist = Number.POSITIVE_INFINITY;
      for (const item of measured) {
        if (clientY >= item.rect.top && clientY <= item.rect.bottom) {
          const mid = item.rect.top + item.rect.height / 2;
          return {
            targetKey: item.key,
            position: clientY < mid ? 'before' : 'after',
          };
        }
        const mid = item.rect.top + item.rect.height / 2;
        const dist = Math.abs(clientY - mid);
        if (dist < bestDist) {
          bestDist = dist;
          best = item;
        }
      }
      const bestMid = best.rect.top + best.rect.height / 2;
      return {
        targetKey: best.key,
        position: clientY < bestMid ? 'before' : 'after',
      };
    };

    const onPointerMove = (e: PointerEvent) => {
      const cur = rosterDragRef.current;
      if (!cur || e.pointerId !== cur.pointerId) return;
      const dy = e.clientY - cur.startY;
      if (!cur.active && Math.abs(dy) < cur.thresholdPx) return;
      if (e.cancelable) e.preventDefault();
      const hit = hitTestTarget(e.clientY);
      setRosterDrag((prev) => {
        if (!prev || prev.pointerId !== e.pointerId) return prev;
        return {
          ...prev,
          active: true,
          targetKey: hit ? hit.targetKey : prev.targetKey,
          position: hit ? hit.position : prev.position,
        };
      });
    };

    const finishDrag = (e: PointerEvent, commit: boolean) => {
      const cur = rosterDragRef.current;
      if (!cur || e.pointerId !== cur.pointerId) return;
      setRosterDrag(null);
      if (!cur.active) return;
      suppressRowClickRef.current = true;
      window.setTimeout(() => {
        suppressRowClickRef.current = false;
      }, 120);
      if (!commit || cur.targetKey === cur.fromKey) return;
      const reorder = onReorderBotsRef.current;
      if (!reorder) return;
      const allOrderedKeys = buildGlobalBotOrderKeys(
        customOrderRef.current,
        clusterBotsRef.current,
        localGatewayIdRef.current,
      );
      const visibleKeys = visibleBotsRef.current.map(canonicalBotOrderKey);
      const nextOrder = reorderBotKeysWithinSubset({
        allOrderedKeys,
        visibleKeys,
        fromKey: cur.fromKey,
        toKey: cur.targetKey,
        position: cur.position,
      });
      if (!botOrdersEqual(allOrderedKeys, nextOrder)) {
        reorder(nextOrder);
      }
    };

    const onPointerUp = (e: PointerEvent) => finishDrag(e, true);
    const onPointerCancel = (e: PointerEvent) => finishDrag(e, false);
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        setRosterDrag(null);
      }
    };

    window.addEventListener('pointermove', onPointerMove, { passive: false });
    window.addEventListener('pointerup', onPointerUp);
    window.addEventListener('pointercancel', onPointerCancel);
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('pointermove', onPointerMove);
      window.removeEventListener('pointerup', onPointerUp);
      window.removeEventListener('pointercancel', onPointerCancel);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, [isRosterDragTracking]);

  const handleMobileBack = () => {
    setDrawerOpen(false);
    setGoalsOpen(false);
    setMobileRosterOpen(false);
    if (onMobileBackToList) {
      onMobileBackToList();
    } else {
      onOpenMobileMenu();
    }
  };

  const renderInternalRoster = !hideRoster || isMobile;

  return (
    <div ref={shellRef} className={`anix-bots-shell${rosterDragging ? ' is-resizing-col' : ''}`}>
      {renderInternalRoster && showMobileRosterSheet && mobileRosterOpen && (
        <div
          className="anix-mobile-backdrop anix-bots-sheet-backdrop"
          onClick={() => setMobileRosterOpen(false)}
          aria-hidden="true"
        />
      )}

      {/* Column 2: Desktop Secondary Pane (when standalone) / Mobile On-Demand Bottom Sheet */}
      {renderInternalRoster && (
      <aside
        className={`anix-bots-list-pane${showMobileRosterSheet ? ` mobile-sheet${mobileRosterOpen ? ' open' : ''}` : ''}${showMobileFullRoster ? ' mobile-full' : ''}`}
        style={isMobile ? undefined : { width: rosterWidth }}
        aria-hidden={showMobileRosterSheet && !mobileRosterOpen ? true : undefined}
      >
        {showMobileRosterSheet && (
          <div
            className="anix-sheet-handle-row"
            onClick={() => setMobileRosterOpen(false)}
            aria-hidden="true"
          >
            <span className="anix-sheet-handle" />
          </div>
        )}
        <div className="anix-bots-list-hdr">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, minWidth: 0 }}>
            <span className="anix-bots-list-title">{t('nav.bots')}</span>
            {visibleBots.length > 0 && (
              <span className="anix-bots-tab-count">{visibleBots.length}</span>
            )}
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
            <button
              type="button"
              className="anix-icon-btn"
              onClick={() => {
                void refreshList('all');
                if (selectedBotId) void refreshDetail(selectedBotId, effectiveNodeId);
              }}
              title={t('common.refresh')}
            >
              <RefreshCw size={13.5} />
            </button>
            <button
              type="button"
              className="anix-icon-btn"
              onClick={openCreateModal}
              title={t('bots.new_btn')}
              aria-label={t('bots.new_btn')}
            >
              <Plus size={15} />
            </button>
            {showMobileRosterSheet && (
              <button
                type="button"
                className="anix-icon-btn"
                onClick={() => setMobileRosterOpen(false)}
                aria-label={t('common.close')}
              >
                <X size={15} />
              </button>
            )}
          </div>
        </div>

        {onlineGateways.length > 1 && (
          <div className="anix-bots-list-node">
            <Server size={12.5} />
            <select
              className="anix-input"
              value={rosterNodeFilter ?? '__all__'}
              onChange={(e) => {
                const val = e.target.value;
                const nextFilter = val === '__all__' || !val ? null : val;
                setRosterNodeFilter(nextFilter);
                const nextVisible = filterClusterBots(clusterBots, nextFilter);
                if (
                  nextVisible.length > 0 &&
                  !nextVisible.some((entry) =>
                    botEntryMatches(entry, selectedBotId, effectiveNodeId),
                  )
                ) {
                  onSelectBot(nextVisible[0].item.bot.id, nextVisible[0].hostNodeId);
                }
              }}
            >
              <option value="__all__">
                {t('sidebar.all_nodes_online', { count: onlineGateways.length })}
              </option>
              {onlineGateways.map((g) => (
                <option key={g.id} value={g.id}>
                  {g.id === localGatewayId ? `${g.id} (${t('common.this_computer')})` : g.id}
                </option>
              ))}
            </select>
          </div>
        )}

        <div className={`anix-bots-list-scroll${rosterDrag?.active ? ' is-reordering' : ''}`}>
          {botsLoading ? (
            <div className="anix-bots-empty" style={{ border: 'none', padding: '24px 12px' }}>
              {t('common.loading')}
            </div>
          ) : visibleBots.length === 0 ? (
            <div className="anix-bots-empty" style={{ padding: '24px 12px' }}>
              <span className="anix-bots-empty-ico">
                <Bot size={18} />
              </span>
              <span>{t('bots.empty_list')}</span>
              <button
                type="button"
                className="anix-btn primary sm"
                onClick={openCreateModal}
              >
                <Plus size={13} />
                <span>{t('bots.new_btn')}</span>
              </button>
            </div>
          ) : (
            visibleBots.map((entry) => {
              const item = entry.item;
              const active = botEntryMatches(entry, selectedBotId, effectiveNodeId);
              const isPinned = pinnedNavIds.has(botNavId(item.bot.id, entry.hostNodeId));
              const showNodeTag =
                distinctVisibleNodeCount > 1 && rosterNodeFilter === null && !entry.isLocal;
              const unreadCount = item.unread_count ?? 0;
              const pendingReqs = item.pending_requests ?? 0;
              const lastTime = item.last_message_at ? fmtRelativeTime(item.last_message_at) : '';
              const previewText = item.last_message_preview?.trim() || '';
              const orderKey = canonicalBotOrderKey(entry);
              const isDraggingRow = Boolean(rosterDrag?.active && rosterDrag.fromKey === orderKey);
              const showDropBefore = Boolean(
                rosterDrag?.active &&
                  rosterDrag.fromKey !== orderKey &&
                  rosterDrag.targetKey === orderKey &&
                  rosterDrag.position === 'before',
              );
              const showDropAfter = Boolean(
                rosterDrag?.active &&
                  rosterDrag.fromKey !== orderKey &&
                  rosterDrag.targetKey === orderKey &&
                  rosterDrag.position === 'after',
              );
              return (
                <div
                  key={botEntryKey(entry.hostNodeId, item.bot.id)}
                  ref={(el) => {
                    if (el) {
                      rosterRowRefs.current.set(orderKey, el);
                    } else {
                      rosterRowRefs.current.delete(orderKey);
                    }
                  }}
                  data-bot-id={item.bot.id}
                  data-bot-order-key={orderKey}
                  className={`anix-bots-roster-wrap${canReorderRoster ? ' can-reorder' : ''}${isDraggingRow ? ' is-dragging' : ''}${showDropBefore ? ' drop-before' : ''}${showDropAfter ? ' drop-after' : ''}`}
                >
                  <button
                    type="button"
                    onPointerDown={(e) => {
                      if (!isMobile && canReorderRoster) {
                        startRosterDrag(e, orderKey, { fromHandle: false });
                      }
                    }}
                    onClick={() => {
                      if (suppressRowClickRef.current) return;
                      if (
                        detailFailedForCurrent &&
                        item.bot.id === selectedBotId &&
                        normalizeBotHostNodeId(entry.hostNodeId, localGatewayId) === effectiveNodeId
                      ) {
                        handleRetryDetail();
                      }
                      onSelectBot(item.bot.id, entry.hostNodeId);
                      if (isMobile) setMobileRosterOpen(false);
                    }}
                    className={`anix-bots-roster-item${active ? ' active' : ''}${unreadCount > 0 ? ' has-unread' : ''}`}
                  >
                    <span className="anix-bots-avatar">
                      <Bot size={16} strokeWidth={1.8} />
                      <span className={`anix-bots-avatar-dot ${item.state}`} />
                    </span>
                    <span className="anix-bots-roster-copy">
                      <span className="anix-bots-roster-top">
                        <span className="anix-bots-roster-name">{item.bot.name}</span>
                        <span className="anix-bots-roster-badges">
                          {lastTime && (
                            <span className="anix-bots-roster-time">{lastTime}</span>
                          )}
                          {pendingReqs > 0 && (
                            <span className="anix-bots-roster-pill warn">
                              {pendingReqs > 99 ? '99+' : pendingReqs}
                            </span>
                          )}
                          {unreadCount > 0 && (
                            <span
                              className="anix-bots-roster-pill unread"
                              title={t('bots.roster_unread', { count: unreadCount })}
                            >
                              {unreadCount > 99 ? '99+' : unreadCount}
                            </span>
                          )}
                        </span>
                      </span>
                      <span className="anix-bots-roster-meta-row">
                        {previewText ? (
                          <span className="anix-bots-roster-preview" title={previewText}>
                            {previewText}
                          </span>
                        ) : (
                          <span className="anix-bots-roster-slug">@{item.bot.id}</span>
                        )}
                        {showNodeTag && (
                          <span className="anix-bots-node-pill" title={entry.nodeId}>
                            <Server size={9.5} />
                            <span>{entry.nodeId}</span>
                          </span>
                        )}
                      </span>
                    </span>
                  </button>
                  {canReorderRoster && (
                    <span
                      role="button"
                      tabIndex={-1}
                      aria-label={t('bots.drag_reorder_handle')}
                      title={t('bots.drag_reorder_handle')}
                      data-testid={`bot-drag-handle-${item.bot.id}`}
                      className="anix-bots-roster-grip"
                      style={{ touchAction: 'none' }}
                      onPointerDown={(e) => startRosterDrag(e, orderKey, { fromHandle: true })}
                      onClick={(e) => e.stopPropagation()}
                    >
                      <GripVertical size={isMobile ? 15 : 13} strokeWidth={1.8} />
                    </span>
                  )}
                  <button
                    type="button"
                    className={`anix-bots-roster-pin${isPinned ? ' is-pinned' : ''}`}
                    title={isPinned ? t('sidebar.nav_unpin') : t('sidebar.nav_pin')}
                    onPointerDown={(e) => e.stopPropagation()}
                    onClick={(e) => {
                      e.stopPropagation();
                      onTogglePinBot(item.bot.id, entry.hostNodeId);
                    }}
                  >
                    {isPinned ? <PinOff size={11.5} /> : <Pin size={11.5} />}
                  </button>
                </div>
              );
            })
          )}
        </div>
      </aside>
      )}

      {renderInternalRoster && !isMobile && (
        <div
          className={`anix-sidebar-sash${rosterDragging ? ' dragging' : ''}`}
          onMouseDown={(e) => {
            e.preventDefault();
            setRosterDragging(true);
          }}
          onDoubleClick={() => {
            setRosterWidth(248);
            try {
              window.localStorage.setItem('anix.bots_roster_width.v1', '248');
            } catch {
              // ignore
            }
          }}
        />
      )}

      {/* Column 3: Grok-Bot Standalone Live Chat Window */}
      {!showMobileFullRoster && (
      <section className="anix-bots-chat-pane">
        {!canRenderChatStage ? (
          isMobile || Boolean(selectedBotId) ? (
            <>
              <header className="anix-bots-chat-hdr">
                <div className="anix-bots-chat-hdr-left">
                  {isMobile && (
                    <button
                      type="button"
                      data-testid="bot-mobile-back"
                      className={`anix-mobile-back-btn${mobileBackBadge ? ' has-badge' : ''}`}
                      onClick={handleMobileBack}
                      aria-label={t('mobile.back')}
                    >
                      <ArrowLeft size={18} />
                      {mobileBackBadge && (
                        <span className="anix-mobile-back-count">{mobileBackBadge}</span>
                      )}
                    </button>
                  )}
                  {isMobile ? (
                    <button
                      type="button"
                      data-testid="bot-mobile-switcher"
                      className="anix-bots-mobile-switcher"
                      aria-expanded={mobileRosterOpen}
                      onClick={() => {
                        setDrawerOpen(false);
                        setMobileRosterOpen(true);
                      }}
                    >
                      {selectedEntry && (
                        <span className="anix-bots-avatar" style={{ marginTop: 0 }}>
                          <Bot size={15} strokeWidth={1.8} />
                          <span className={`anix-bots-avatar-dot ${selectedEntry.item.state}`} />
                        </span>
                      )}
                      <span className="anix-bots-chat-name">
                        {selectedEntry?.item.bot.name || selectedBotId || t('nav.bots')}
                      </span>
                      <ChevronDown size={13.5} className="anix-bots-mobile-chevron" />
                    </button>
                  ) : (
                    <>
                      <span className="anix-bots-avatar" style={{ marginTop: 0 }}>
                        <Bot size={16} strokeWidth={1.8} />
                        {selectedEntry && (
                          <span className={`anix-bots-avatar-dot ${selectedEntry.item.state}`} />
                        )}
                      </span>
                      <div className="anix-bots-chat-hdr-copy">
                        <div className="anix-bots-chat-hdr-row">
                          <span className="anix-bots-chat-name">
                            {selectedEntry?.item.bot.name || selectedBotId || t('nav.bots')}
                          </span>
                          {selectedBotId && (
                            <code className="anix-bots-slug-chip">@{selectedBotId}</code>
                          )}
                          {activeHostDisplay && (
                            <span className="anix-bots-host-chip" title={activeHostDisplay}>
                              <Server size={10.5} />
                              <span>{activeHostDisplay}</span>
                            </span>
                          )}
                        </div>
                      </div>
                    </>
                  )}
                </div>
              </header>
              <div className="anix-bots-chat-stage">
                {detailFailedForCurrent ? (
                  <div
                    className="anix-bots-chat-empty anix-bots-detail-error-card"
                    data-testid="bot-detail-error-card"
                  >
                    <span>{t('bots.detail_load_failed')}</span>
                    <button
                      type="button"
                      className="anix-btn primary sm"
                      data-testid="bot-detail-retry-btn"
                      onClick={handleRetryDetail}
                    >
                      <RefreshCw size={13} />
                      <span>{t('common.retry')}</span>
                    </button>
                  </div>
                ) : (
                  <div className="anix-bots-chat-empty">
                    <span>{t('common.loading')}</span>
                  </div>
                )}
                {composerMode !== 'cold_starter' && liveComposerSlot}
              </div>
            </>
          ) : (
            <div className="anix-bots-chat-empty">
              <span className="anix-bots-hero-avatar">
                <Bot size={22} strokeWidth={1.7} />
              </span>
              <h2>{t('bots.title')}</h2>
              <p>{t('bots.select_hint')}</p>
              <button type="button" className="anix-btn primary" onClick={openCreateModal}>
                <Plus size={14} />
                <span>{t('bots.new_btn')}</span>
              </button>
            </div>
          )
        ) : (
          <>
            {/* Minimal Chat Header */}
            <header className="anix-bots-chat-hdr">
              <div className="anix-bots-chat-hdr-left">
                {isMobile && (
                  <button
                    type="button"
                    data-testid="bot-mobile-back"
                    className={`anix-mobile-back-btn${mobileBackBadge ? ' has-badge' : ''}`}
                    onClick={handleMobileBack}
                    aria-label={t('mobile.back')}
                  >
                    <ArrowLeft size={18} />
                    {mobileBackBadge && (
                      <span className="anix-mobile-back-count">{mobileBackBadge}</span>
                    )}
                  </button>
                )}
                {isMobile ? (
                  <button
                    type="button"
                    data-testid="bot-mobile-switcher"
                    className="anix-bots-mobile-switcher"
                    aria-expanded={mobileRosterOpen}
                    onClick={() => {
                      setDrawerOpen(false);
                      setMobileRosterOpen(true);
                    }}
                  >
                    <span className="anix-bots-avatar" style={{ marginTop: 0 }}>
                      <Bot size={15} strokeWidth={1.8} />
                      <span className={`anix-bots-avatar-dot ${activeBotState}`} />
                    </span>
                    <span className="anix-bots-chat-name">{activeBotName}</span>
                    <ChevronDown size={13.5} className="anix-bots-mobile-chevron" />
                  </button>
                ) : (
                  <>
                    <span className="anix-bots-avatar" style={{ marginTop: 0 }}>
                      <Bot size={16} strokeWidth={1.8} />
                      <span className={`anix-bots-avatar-dot ${activeBotState}`} />
                    </span>
                    <div className="anix-bots-chat-hdr-copy">
                      <div className="anix-bots-chat-hdr-row">
                        <span className="anix-bots-chat-name">{activeBotName}</span>
                        <span className={`anix-bots-state-pill ${activeBotState}`}>
                          <span className="dot" />
                          {stateLabel(activeBotState)}
                        </span>
                        {activeBotId && (
                          <code className="anix-bots-slug-chip">@{activeBotId}</code>
                        )}
                        {activeHostDisplay && (
                          <span className="anix-bots-host-chip" title={activeHostDisplay}>
                            <Server size={10.5} />
                            <span>{activeHostDisplay}</span>
                          </span>
                        )}
                      </div>
                    </div>
                  </>
                )}
              </div>

              <div className="anix-bots-chat-hdr-actions">
                {resolvedBotSessionId && !activeChildThread && onChangeBotTimelineView && (
                  <div
                    className="anix-bots-mode-seg"
                    role="tablist"
                    aria-label={t('bots.mode_switch_aria')}
                    data-testid="bot-view-mode-switch"
                  >
                    <button
                      type="button"
                      role="tab"
                      aria-selected={botTimelineView === 'bot_pure'}
                      data-testid="bot-view-mode-chat"
                      className={`anix-bots-mode-seg-btn${botTimelineView === 'bot_pure' ? ' active' : ''}`}
                      onClick={() => onChangeBotTimelineView('bot_pure')}
                    >
                      {t('bots.mode_chat')}
                    </button>
                    <button
                      type="button"
                      role="tab"
                      aria-selected={botTimelineView === 'full'}
                      data-testid="bot-view-mode-process"
                      className={`anix-bots-mode-seg-btn${botTimelineView === 'full' ? ' active' : ''}${activeBotBusy && botTimelineView !== 'full' ? ' has-busy' : ''}`}
                      onClick={() => onChangeBotTimelineView('full')}
                    >
                      {t('bots.mode_process')}
                    </button>
                  </div>
                )}
                {botChildThreads.length > 0 && onOpenChildThread && (
                  <div className="anix-bots-subthreads-wrap" ref={subthreadsWrapRef}>
                    <button
                      type="button"
                      data-testid="bot-subthreads-btn"
                      aria-expanded={subthreadsOpen}
                      className={`anix-btn subtle sm anix-bots-hdr-btn anix-bots-subthreads-pill${runningChildThreadsCount > 0 ? ' is-running' : ''}${subthreadsOpen || activeChildThread ? ' is-active' : ''}`}
                      title={t('bots.subthreads_title')}
                      onClick={() => setSubthreadsOpen((v) => !v)}
                    >
                      {runningChildThreadsCount > 0 ? (
                        <span className="anix-bots-subthreads-pulse" aria-hidden="true" />
                      ) : (
                        <GitBranch size={12.5} />
                      )}
                      <span>
                        {isMobile
                          ? runningChildThreadsCount > 0
                            ? runningChildThreadsCount
                            : botChildThreads.length
                          : runningChildThreadsCount > 0
                            ? t('bots.subthreads_running', { count: runningChildThreadsCount })
                            : t('bots.subthreads_count', { count: botChildThreads.length })}
                      </span>
                    </button>
                    {subthreadsOpen && (
                      <div
                        className="anix-bots-subthreads-popover"
                        data-testid="bot-subthreads-popover"
                        role="menu"
                      >
                        <div className="anix-bots-subthreads-pop-hdr">
                          <span>{t('bots.subthreads_title')}</span>
                          <span className="anix-bots-tab-count">{botChildThreads.length}</span>
                        </div>
                        <div className="anix-bots-subthreads-list">
                          {botChildThreads.map((child) => {
                            const isCurrent =
                              activeChildThread?.sessionId === child.session.id &&
                              activeChildThread?.nodeId === child.nodeId;
                            const title = cleanSessionTitle(
                              child.session.title || child.session.id,
                              child.session.id,
                            );
                            return (
                              <button
                                key={canonicalSessionKey(child.nodeId, child.session.id)}
                                type="button"
                                role="menuitem"
                                data-testid={`bot-subthread-item-${child.session.id}`}
                                className={`anix-bots-subthread-row${isCurrent ? ' active' : ''}`}
                                onClick={() => {
                                  setSubthreadsOpen(false);
                                  onOpenChildThread({
                                    hostNodeId: child.hostNodeId,
                                    nodeId: child.nodeId,
                                    sessionId: child.session.id,
                                    title,
                                  });
                                }}
                              >
                                <span
                                  className={`anix-bots-subthread-dot${child.session.is_busy ? ' busy' : ''}`}
                                  aria-hidden="true"
                                />
                                <span className="anix-bots-subthread-copy">
                                  <span className="anix-bots-subthread-title">{title}</span>
                                  <span className="anix-bots-subthread-meta">
                                    <span>{child.nodeId}</span>
                                    <span>·</span>
                                    <span>
                                      {t('bots.subthreads_turns', {
                                        count: child.session.turn_count ?? 0,
                                      })}
                                    </span>
                                    {child.session.updated_at && (
                                      <>
                                        <span>·</span>
                                        <span>{fmtRelativeTime(child.session.updated_at)}</span>
                                      </>
                                    )}
                                  </span>
                                </span>
                              </button>
                            );
                          })}
                        </div>
                      </div>
                    )}
                  </div>
                )}
                <button
                  type="button"
                  data-testid="bot-goals-btn"
                  aria-expanded={goalsOpen}
                  className={`anix-btn subtle sm anix-bots-hdr-btn${goalsOpen ? ' is-active' : ''}`}
                  title={t('bots.goals_btn')}
                  onClick={() => setGoalsOpen((v) => !v)}
                >
                  <Target size={13} />
                  <span className="anix-bots-hdr-btn-lbl">{t('bots.goals_btn')}</span>
                  {activeOpenGoalCount > 0 && (
                    <span className="anix-bots-tab-count">{activeOpenGoalCount}</span>
                  )}
                </button>
                {activeBotId && (
                  <button
                    type="button"
                    className={`anix-btn subtle sm anix-bots-hdr-pin${activeBotPinned ? ' is-active' : ''}`}
                    title={activeBotPinned ? t('sidebar.nav_unpin') : t('sidebar.nav_pin')}
                    onClick={() => onTogglePinBot(activeBotId, effectiveNodeId)}
                  >
                    {activeBotPinned ? <PinOff size={13} /> : <Pin size={13} />}
                  </button>
                )}
                <button
                  type="button"
                  data-testid="bot-config-btn"
                  className={`anix-btn sm anix-bots-hdr-btn${drawerOpen ? ' primary' : ''}`}
                  onClick={() => {
                    setMobileRosterOpen(false);
                    setDrawerOpen((v) => !v);
                  }}
                >
                  <SlidersHorizontal size={13} />
                  <span className="anix-bots-hdr-btn-lbl">{t('bots.config_drawer_btn')}</span>
                </button>
              </div>
            </header>

            {detailFailedForCurrent && !detail && (
              <div
                className="anix-bots-detail-degraded"
                data-testid="bot-detail-retry-banner"
                role="status"
              >
                <span>{t('bots.detail_load_failed_inline')}</span>
                <button
                  type="button"
                  className="anix-btn subtle xs"
                  data-testid="bot-detail-retry-btn"
                  onClick={handleRetryDetail}
                >
                  <RefreshCw size={11.5} />
                  <span>{t('common.retry')}</span>
                </button>
              </div>
            )}

            {activeChildThread && onCloseChildThread && (
              <div
                className="anix-bots-subthread-bar"
                data-testid="bot-subthread-breadcrumb"
                role="navigation"
              >
                <button
                  type="button"
                  data-testid="bot-subthread-back"
                  className="anix-bots-subthread-back"
                  onClick={onCloseChildThread}
                >
                  <ArrowLeft size={13.5} />
                  <span>{t('bots.subthread_back', { name: activeBotName })}</span>
                </button>
                <span className="anix-bots-subthread-sep" aria-hidden="true">
                  /
                </span>
                <span className="anix-bots-subthread-crumb-title">
                  {activeChildThread.title}
                </span>
                <span className="anix-bots-node-pill">
                  <Server size={9.5} />
                  <span>{activeChildThread.nodeId}</span>
                </span>
                <span className={`anix-bots-subthread-status${activeBusy ? ' busy' : ''}`}>
                  {activeBusy ? t('common.running') : t('common.idle')}
                </span>
              </div>
            )}

            {/* Lightweight Collapsible Goals Strip (tucked cleanly behind header pill) */}
            {detail && goalsOpen && (
              <div className="anix-bot-goals-strip" role="region" aria-label={t('bots.goals_btn')}>
                <div className="anix-bot-goals-inner">
                  <div className="anix-bot-goals-add-row">
                    <Target size={13.5} className="anix-bots-wake-ico" />
                    <input
                      type="text"
                      className="anix-bots-wake-input"
                      placeholder={t('bots.goals_add_ph')}
                      value={newGoalTitle}
                      onChange={(e) => setNewGoalTitle(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' && !e.shiftKey) {
                          e.preventDefault();
                          void handleAddGoal();
                        }
                      }}
                    />
                    <button
                      type="button"
                      className={`anix-btn subtle sm${showGoalDesired ? ' is-active' : ''}`}
                      onClick={() => setShowGoalDesired((v) => !v)}
                      title={t('bots.goals_desired_ph')}
                    >
                      <span>{t('bots.goals_desired_btn')}</span>
                    </button>
                    <button
                      type="button"
                      className="anix-btn primary sm"
                      disabled={savingGoal || !newGoalTitle.trim()}
                      onClick={() => void handleAddGoal()}
                    >
                      <span>{t('bots.goals_add_btn')}</span>
                    </button>
                    <button
                      type="button"
                      className="anix-icon-btn"
                      onClick={() => setGoalsOpen(false)}
                      aria-label={t('common.close')}
                    >
                      <X size={13} />
                    </button>
                  </div>

                  {showGoalDesired && (
                    <input
                      type="text"
                      className="anix-input anix-bot-goals-desired-input"
                      placeholder={t('bots.goals_desired_ph')}
                      value={newGoalDesired}
                      onChange={(e) => setNewGoalDesired(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' && newGoalTitle.trim()) {
                          e.preventDefault();
                          void handleAddGoal();
                        }
                      }}
                    />
                  )}

                  {openGoals.length === 0 ? (
                    <div className="anix-bot-goals-empty">{t('bots.goals_empty')}</div>
                  ) : (
                    <div className="anix-bot-goals-list">
                      {openGoals.map((g) => {
                        const wakeChip = fmtWakeContractChip(g.wake_contract);
                        return (
                          <div key={g.id} className="anix-bot-goal-row">
                            <button
                              type="button"
                              className="anix-bot-goal-check"
                              title={t('bots.goal_status_done')}
                              onClick={() => void handleToggleGoalDone(g)}
                            >
                              <Circle size={15} strokeWidth={1.7} />
                            </button>
                            <div className="anix-bot-goal-copy">
                              <div className="anix-bot-goal-title">{g.title}</div>
                              {(g.desired_state || g.note || wakeChip) && (
                                <div className="anix-bot-goal-sub">
                                  {g.desired_state && <span>{g.desired_state}</span>}
                                  {g.note && <span>{g.note}</span>}
                                  {wakeChip && (
                                    <span
                                      className={`anix-bot-goal-wake is-${wakeChip.kind}`}
                                      title={wakeChip.title}
                                    >
                                      <Clock size={10.5} />
                                      <span>{wakeChip.label}</span>
                                    </span>
                                  )}
                                </div>
                              )}
                            </div>
                            <button
                              type="button"
                              className={`anix-bot-goal-status is-${g.status}`}
                              onClick={() => void handleCycleGoalStatus(g)}
                            >
                              {goalStatusLabel(g.status)}
                            </button>
                            <button
                              type="button"
                              className="anix-bot-goal-del"
                              onClick={() => void handleDeleteGoal(g.id)}
                              aria-label={t('common.delete')}
                            >
                              <Trash2 size={12.5} />
                            </button>
                          </div>
                        );
                      })}
                    </div>
                  )}

                  {closedGoals.length > 0 && (
                    <div className="anix-bot-goals-closed-wrap">
                      <button
                        type="button"
                        className="anix-bot-goals-closed-toggle"
                        onClick={() => setShowClosedGoals((v) => !v)}
                      >
                        {showClosedGoals
                          ? t('bots.goals_hide_closed')
                          : t('bots.goals_show_closed', { count: closedGoals.length })}
                      </button>
                      {showClosedGoals && (
                        <div className="anix-bot-goals-list is-closed">
                          {closedGoals.slice(0, 12).map((g) => (
                            <div key={g.id} className={`anix-bot-goal-row is-${g.status}`}>
                              <button
                                type="button"
                                className="anix-bot-goal-check is-done"
                                onClick={() => void handleToggleGoalDone(g)}
                              >
                                <CheckCircle2 size={15} strokeWidth={1.8} />
                              </button>
                              <div className="anix-bot-goal-copy">
                                <div className="anix-bot-goal-title">{g.title}</div>
                              </div>
                              {g.status !== 'done' && (
                                <span className={`anix-bot-goal-status is-${g.status}`}>
                                  {goalStatusLabel(g.status)}
                                </span>
                              )}
                              <button
                                type="button"
                                className="anix-bot-goal-del"
                                onClick={() => void handleDeleteGoal(g.id)}
                                aria-label={t('common.delete')}
                              >
                                <Trash2 size={12.5} />
                              </button>
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              </div>
            )}

            {/* Main Pure Minimalist Chat Area (unified Timeline / calm binding placeholder / Welcome Hero) */}
            <div className="anix-bots-chat-stage">
              {chatStage === 'chat' ? (
                <>
                  <Timeline
                    snapshot={liveChatBound ? activeSnapshot : null}
                    activeNodeId={activeChildThread ? activeChildThread.hostNodeId : effectiveNodeId}
                    botView={
                      isTransparentProcessView
                        ? undefined
                        : {
                            botId: activeBotId || '',
                            botName: activeBotName,
                            goals: botGoals,
                            recovering: recoveringBot,
                            onRecoverBot: () => void handleRecoverBot(),
                            onInspectSession: (sid) => {
                              const target = sid || resolvedBotSessionId;
                              if (!target) return;
                              if (target === resolvedBotSessionId && onChangeBotTimelineView) {
                                onChangeBotTimelineView('full');
                              } else if (onOpenChildThread) {
                                onOpenChildThread({
                                  hostNodeId: effectiveNodeId,
                                  nodeId: activeBotNodeDisplayId || 'local',
                                  sessionId: target,
                                  title: target,
                                });
                              } else {
                                onOpenUnderlyingSession(effectiveNodeId, target);
                              }
                            },
                          }
                    }
                    loadingEarlier={loadingEarlier}
                    onLoadEarlier={onLoadEarlier}
                    onQuoteText={onQuoteText}
                    onPrefillReply={onPrefillReply}
                  />
                  <div className="anix-overlays-stack">
                    {liveOverlaysSlot}
                    <AsyncQuestionsBanner
                      questions={sessionQuestions}
                      botRequests={pendingBotRequests}
                      onRespondQuestion={onRespondSessionQuestion}
                      onRespondBotRequest={handleRespondBotReq}
                    />
                  </div>
                  {composerMode !== 'cold_starter' ? (
                    liveComposerSlot
                  ) : (
                    <div className="anix-bot-fallback-composer">
                      <div className="anix-bots-wake" style={{ width: '100%', maxWidth: 740 }}>
                        <Sparkles size={15} className="anix-bots-wake-ico" />
                        <input
                          type="text"
                          className="anix-bots-wake-input"
                          placeholder={t('bots.chat_placeholder', { name: activeBotName })}
                          value={firstPrompt}
                          onChange={(e) => setFirstPrompt(e.target.value)}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter' && !e.shiftKey) {
                              e.preventDefault();
                              void handleStartFirstChat();
                            }
                          }}
                        />
                        <button
                          type="button"
                          className="anix-btn primary sm"
                          disabled={startingChat || !firstPrompt.trim()}
                          onClick={() => void handleStartFirstChat()}
                        >
                          <Play size={12.5} />
                          <span>{t('bots.send_btn')}</span>
                        </button>
                      </div>
                    </div>
                  )}
                </>
              ) : chatStage === 'binding' ? (
                <>
                  <div
                    className="anix-bots-binding-stage"
                    data-testid="bot-binding-stage"
                    role="status"
                    aria-live="polite"
                  >
                    <span className="anix-bots-binding-hint">
                      {t('composer.connecting_session')}
                    </span>
                  </div>
                  <div className="anix-overlays-stack">
                    {liveOverlaysSlot}
                    <AsyncQuestionsBanner
                      questions={sessionQuestions}
                      botRequests={pendingBotRequests}
                      onRespondQuestion={onRespondSessionQuestion}
                      onRespondBotRequest={handleRespondBotReq}
                    />
                  </div>
                  {liveComposerSlot}
                </>
              ) : (
                <div className="anix-bots-welcome-wrap">
                  <div className="anix-bots-welcome">
                    <span className="anix-bots-welcome-avatar">
                      <Bot size={26} strokeWidth={1.65} />
                    </span>
                    <h1 className="anix-bots-welcome-name">{activeBotName}</h1>
                    {activeBotDescription && (
                      <p className="anix-bots-welcome-desc">{activeBotDescription}</p>
                    )}
                    <div className="anix-bots-welcome-meta">
                      {activeBotCwd && (
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                          <Folder size={12} />
                          <code>{activeBotCwd}</code>
                        </span>
                      )}
                      {activeBotLastWakeAt && (
                        <span>
                          {t('bots.last_wake', { time: fmtRelativeTime(activeBotLastWakeAt) })}
                        </span>
                      )}
                      {activeOpenGoalCount > 0 && (
                        <button
                          type="button"
                          className="anix-bots-tag is-clickable"
                          onClick={() => setGoalsOpen(true)}
                        >
                          <Target size={11} />
                          <span>{t('bots.roster_goals', { count: activeOpenGoalCount })}</span>
                        </button>
                      )}
                      {activeBotTags.map((tag) => (
                        <span key={tag} className="anix-bots-tag">
                          #{tag}
                        </span>
                      ))}
                    </div>

                    <div className="anix-overlays-stack">
                      {liveOverlaysSlot}
                      <AsyncQuestionsBanner
                        questions={sessionQuestions}
                        botRequests={pendingBotRequests}
                        onRespondQuestion={onRespondSessionQuestion}
                        onRespondBotRequest={handleRespondBotReq}
                      />
                    </div>

                    {composerMode !== 'cold_starter' ? (
                      <div className="anix-bots-welcome-composer">{liveComposerSlot}</div>
                    ) : (
                      <div className="anix-bots-wake" style={{ width: '100%', maxWidth: 720 }}>
                        <Sparkles size={15} className="anix-bots-wake-ico" />
                        <input
                          type="text"
                          className="anix-bots-wake-input"
                          placeholder={t('bots.chat_placeholder', { name: activeBotName })}
                          value={firstPrompt}
                          onChange={(e) => setFirstPrompt(e.target.value)}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter' && !e.shiftKey) {
                              e.preventDefault();
                              void handleStartFirstChat();
                            }
                          }}
                        />
                        <button
                          type="button"
                          className="anix-btn primary sm"
                          disabled={startingChat || !firstPrompt.trim()}
                          onClick={() => void handleStartFirstChat()}
                        >
                          <Play size={12.5} />
                          <span>{t('bots.send_btn')}</span>
                        </button>
                      </div>
                    )}
                  </div>
                </div>
              )}
            </div>
          </>
        )}
      </section>
      )}

      {/* Collapsible Right Bot Config Drawer (default closed so chat is pure) */}
      {detail && drawerOpen && isMobile && (
        <div
          className="anix-mobile-backdrop anix-bots-drawer-backdrop"
          onClick={() => setDrawerOpen(false)}
          aria-hidden="true"
        />
      )}
      {detail && drawerOpen && (
        <aside className="anix-bots-drawer" aria-label={t('bots.config_drawer_btn')}>
          <div className="anix-bots-drawer-hdr">
            <div className="anix-disp-seg" role="tablist">
              <button
                type="button"
                className={`anix-disp-seg-btn${drawerTab === 'profile' ? ' active' : ''}`}
                onClick={() => setDrawerTab('profile')}
              >
                <Sparkles size={12} />
                <span>{t('bots.drawer_profile')}</span>
              </button>
              <button
                type="button"
                className={`anix-disp-seg-btn${drawerTab === 'goals' ? ' active' : ''}`}
                onClick={() => setDrawerTab('goals')}
              >
                <Target size={12} />
                <span>{t('bots.goals_btn')}</span>
              </button>
              <button
                type="button"
                className={`anix-disp-seg-btn${drawerTab === 'memory' ? ' active' : ''}`}
                onClick={() => setDrawerTab('memory')}
              >
                <FileText size={12} />
                <span>{t('bots.tab_memory')}</span>
              </button>
              <button
                type="button"
                className={`anix-disp-seg-btn${drawerTab === 'triggers' ? ' active' : ''}`}
                onClick={() => setDrawerTab('triggers')}
              >
                <Zap size={12} />
                <span>{t('bots.tab_triggers')}</span>
              </button>
            </div>
            <button
              type="button"
              className="anix-icon-btn"
              onClick={() => setDrawerOpen(false)}
              aria-label={t('common.close')}
            >
              <X size={15} />
            </button>
          </div>

          <div className="anix-bots-drawer-body">
            {drawerTab === 'profile' && (
              <div className="anix-bots-stack" style={{ gap: 14 }}>
                {detail.bot.session_id && (
                  <button
                    type="button"
                    className="anix-btn subtle sm"
                    style={{ justifyContent: 'space-between', width: '100%' }}
                    onClick={() => {
                      setDrawerOpen(false);
                      onOpenUnderlyingSession(effectiveNodeId, detail.bot.session_id!);
                    }}
                  >
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <Terminal size={13} />
                      <span>{t('bots.underlying_session_btn')}</span>
                    </span>
                    <ExternalLink size={12} style={{ opacity: 0.7 }} />
                  </button>
                )}
                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_name')}</span>
                  <input
                    className="anix-input"
                    value={editName}
                    onChange={(e) => setEditName(e.target.value)}
                  />
                </label>

                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_desc')}</span>
                  <input
                    className="anix-input"
                    value={editDesc}
                    onChange={(e) => setEditDesc(e.target.value)}
                  />
                </label>

                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_instructions')}</span>
                  <textarea
                    className="anix-input mono"
                    rows={6}
                    value={editInstr}
                    onChange={(e) => setEditInstr(e.target.value)}
                  />
                </label>

                <div className="anix-bots-grid-2" style={{ gap: 10 }}>
                  <label className="anix-bots-field">
                    <span className="anix-bots-field-label">{t('bots.field_policy')}</span>
                    <select
                      className="anix-input"
                      value={editPolicy}
                      onChange={(e) => setEditPolicy(e.target.value as 'auto' | 'ask' | 'plan')}
                    >
                      <option value="auto">{t('bots.policy_auto')}</option>
                      <option value="ask">{t('bots.policy_ask')}</option>
                      <option value="plan">{t('bots.policy_plan')}</option>
                    </select>
                  </label>
                  <label className="anix-bots-field">
                    <span className="anix-bots-field-label">{t('bots.field_idle_sleep')}</span>
                    <input
                      className="anix-input"
                      type="number"
                      min={0}
                      value={editIdleSleep}
                      onChange={(e) => setEditIdleSleep(e.target.value)}
                    />
                  </label>
                </div>

                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_acp')}</span>
                  <input
                    className="anix-input"
                    placeholder={t('bots.field_acp_ph')}
                    value={editAcpProfile}
                    onChange={(e) => setEditAcpProfile(e.target.value)}
                  />
                </label>

                {/* Advanced A2A Export Scope & JSON tucked cleanly into collapsible disclosure */}
                <details className="anix-bots-a2a">
                  <summary className="anix-bots-a2a-summary">
                    <span className="anix-bots-a2a-summary-left">
                      <ChevronRight size={13.5} />
                      <Code2 size={13.5} />
                      <span>{t('bots.advanced_a2a')}</span>
                    </span>
                    <button
                      type="button"
                      className="anix-btn sm"
                      onClick={(e) => {
                        e.preventDefault();
                        e.stopPropagation();
                        void copyTextToClipboard(agentCardText);
                        onToast(t('bots.toast_card_copied'), 'success');
                      }}
                    >
                      <Copy size={11.5} />
                      <span>{t('common.copy')}</span>
                    </button>
                  </summary>
                  <div style={{ padding: '10px 12px', display: 'flex', flexDirection: 'column', gap: 10 }}>
                    <label className="anix-bots-field">
                      <span className="anix-bots-field-label">{t('bots.field_export')}</span>
                      <select
                        className="anix-input"
                        disabled={detail.can_manage === false}
                        value={editExport}
                        onChange={(e) =>
                          setEditExport(e.target.value as 'private' | 'federated' | 'public')
                        }
                      >
                        <option value="private">{t('bots.export_private')}</option>
                        <option value="federated">{t('bots.export_federated')}</option>
                        <option value="public">{t('bots.export_public')}</option>
                      </select>
                    </label>
                    <label className="anix-bots-field">
                      <span className="anix-bots-field-label">{t('bots.field_approvers')}</span>
                      <input
                        className="anix-input"
                        disabled={detail.can_manage === false}
                        placeholder={t('bots.field_approvers_ph')}
                        value={editApprovers}
                        onChange={(e) => setEditApprovers(e.target.value)}
                      />
                    </label>
                    <label className="anix-bots-field">
                      <span className="anix-bots-field-label">{t('bots.field_allowed_members')}</span>
                      <input
                        className="anix-input"
                        disabled={detail.can_manage === false}
                        placeholder={t('bots.field_allowed_members_ph')}
                        value={editAllowedMembers}
                        onChange={(e) => setEditAllowedMembers(e.target.value)}
                      />
                    </label>
                    <pre className="anix-bots-a2a-pre" style={{ borderRadius: 8, border: '0.5px solid var(--anix-alias-border-l1)' }}>
                      {agentCardText}
                    </pre>
                  </div>
                </details>

                {/* Idle Dreaming & Auto-Maintenance Status */}
                {(() => {
                  const ds = detailDreamStatus;
                  const st = ds?.dream_state;
                  const pol = ds?.policy;
                  const met = ds?.metrics ?? null;
                  const isRunning = Boolean(dreaming || ds?.running);
                  const dreamEnabled = pol?.enabled ?? true;
                  const compactThreshold = pol?.compact_token_threshold ?? 200_000;
                  const rolloverThreshold = pol?.rollover_token_threshold ?? 380_000;
                  const ctxTokens = met?.last_context_tokens ?? null;
                  const ctxPct =
                    ctxTokens != null && rolloverThreshold > 0
                      ? Math.min(100, Math.round((ctxTokens / rolloverThreshold) * 100))
                      : 0;
                  const ctxTone =
                    ctxTokens != null && ctxTokens >= rolloverThreshold
                      ? 'is-danger'
                      : ctxTokens != null && ctxTokens >= compactThreshold
                        ? 'is-warn'
                        : '';
                  const lastDreamRel =
                    st && st.last_dream_at_unix > 0
                      ? fmtRelativeTime(new Date(st.last_dream_at_unix * 1000).toISOString())
                      : null;
                  const lastCompactRel =
                    st && st.last_compact_at_unix > 0
                      ? fmtRelativeTime(new Date(st.last_compact_at_unix * 1000).toISOString())
                      : null;
                  const lastRolloverRel =
                    st && st.last_rollover_at_unix > 0
                      ? fmtRelativeTime(new Date(st.last_rollover_at_unix * 1000).toISOString())
                      : null;

                  return (
                    <div className="anix-bots-card anix-bot-dream-card" data-testid="bot-dream-card">
                      <div className="anix-bots-card-top">
                        <span
                          className="anix-bots-section-title"
                          style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}
                        >
                          <Sparkles size={13} />
                          <span>{t('bots.dream_section_title')}</span>
                          <span
                            className={`anix-bot-dream-pill${
                              isRunning ? ' is-running' : dreamEnabled ? ' is-auto' : ''
                            }`}
                          >
                            {isRunning
                              ? t('bots.dream_running')
                              : dreamEnabled
                                ? t('bots.dream_status_enabled')
                                : t('bots.dream_status_disabled')}
                          </span>
                        </span>
                        {detail.can_manage !== false && (
                          <button
                            type="button"
                            className="anix-btn sm"
                            data-testid="bot-dream-now-btn"
                            disabled={isRunning}
                            title={t('bots.dream_now_tip')}
                            onClick={() => void handleTriggerDream()}
                          >
                            <RefreshCw
                              size={12}
                              className={isRunning ? 'anix-spin' : undefined}
                            />
                            <span>
                              {isRunning ? t('bots.dream_running') : t('bots.dream_now_btn')}
                            </span>
                          </button>
                        )}
                      </div>

                      {met && (
                        <div className="anix-bot-dream-ctx">
                          <div className="anix-bot-dream-meta-row">
                            <span className="anix-bot-dream-label">
                              {t('bots.dream_context_usage')}
                            </span>
                            <span className="anix-bot-dream-val">
                              {ctxTokens != null
                                ? `${fmtTokens(ctxTokens)} / ${fmtTokens(rolloverThreshold)}`
                                : '—'}
                              {' · '}
                              {t('bots.dream_turns', { count: met.turn_count })}
                            </span>
                          </div>
                          {ctxTokens != null && (
                            <div className="anix-bot-dream-bar" aria-hidden="true">
                              <div
                                className={`anix-bot-dream-bar-fill${ctxTone ? ` ${ctxTone}` : ''}`}
                                style={{ width: `${ctxPct}%` }}
                              />
                            </div>
                          )}
                        </div>
                      )}

                      <div className="anix-bot-dream-rows">
                        <div className="anix-bot-dream-meta-row">
                          <span className="anix-bot-dream-label">{t('bots.dream_last_run')}</span>
                          <span className="anix-bot-dream-val">
                            {lastDreamRel ? (
                              <>
                                {st?.last_mode && (
                                  <span className="anix-bot-dream-mode">
                                    {st.last_mode === 'deep'
                                      ? t('bots.dream_mode_deep')
                                      : t('bots.dream_mode_light')}
                                  </span>
                                )}
                                <span>{lastDreamRel}</span>
                              </>
                            ) : (
                              <span className="anix-bot-dream-muted">{t('bots.dream_never')}</span>
                            )}
                          </span>
                        </div>

                        {st?.last_summary && (
                          <p className="anix-bot-dream-summary">{st.last_summary}</p>
                        )}

                        {lastCompactRel && (
                          <div className="anix-bot-dream-meta-row">
                            <span className="anix-bot-dream-label">
                              {t('bots.dream_last_compact')}
                            </span>
                            <span className="anix-bot-dream-val">
                              {lastCompactRel}
                              {st?.last_compact_tokens != null
                                ? ` · ${fmtTokens(st.last_compact_tokens)}`
                                : ''}
                            </span>
                          </div>
                        )}

                        {lastRolloverRel && (
                          <div className="anix-bot-dream-meta-row">
                            <span className="anix-bot-dream-label">
                              {t('bots.dream_last_rollover')}
                            </span>
                            <span className="anix-bot-dream-val">{lastRolloverRel}</span>
                          </div>
                        )}

                        {st && st.consecutive_failures > 0 && st.last_error && (
                          <div className="anix-bot-dream-error">
                            <span>
                              {t('bots.dream_backoff_hint', { count: st.consecutive_failures })}
                            </span>
                            <span className="anix-bot-dream-error-detail">{st.last_error}</span>
                          </div>
                        )}
                      </div>
                    </div>
                  );
                })()}

                {/* Seamless Session Roll-over & Underlying Session History */}
                <div className="anix-bots-card" style={{ gap: 8 }}>
                  <div className="anix-bots-card-top">
                    <span className="anix-bots-section-title" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                      <Layers size={13} />
                      <span>{t('bots.rollover_section_title')}</span>
                    </span>
                    <button
                      type="button"
                      className="anix-btn sm"
                      disabled={rollingOver}
                      title={t('bots.rollover_tip')}
                      onClick={() => void handleRolloverSession()}
                    >
                      <RotateCcw size={12} />
                      <span>{t('bots.rollover_btn')}</span>
                    </button>
                  </div>
                  <p className="anix-bots-section-sub" style={{ margin: 0, lineHeight: 1.45 }}>
                    {t('bots.rollover_tip')}
                  </p>
                  {(detail.bot.session_id || (detail.bot.previous_session_ids?.length ?? 0) > 0) && (
                    <div className="anix-bot-prev-sessions">
                      <span className="anix-bots-field-label">{t('bots.previous_sessions')}</span>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 5 }}>
                        {detail.bot.session_id && (
                          <button
                            type="button"
                            className="anix-bots-code-chip ok"
                            style={{ cursor: 'pointer' }}
                            onClick={() =>
                              onOpenUnderlyingSession(effectiveNodeId, detail.bot.session_id!)
                            }
                          >
                            <span>{t('bots.current_session')}: {detail.bot.session_id}</span>
                            <ExternalLink size={10} />
                          </button>
                        )}
                        {(detail.bot.previous_session_ids ?? []).slice().reverse().map((psid) => (
                          <button
                            key={psid}
                            type="button"
                            className="anix-bots-code-chip"
                            style={{ cursor: 'pointer' }}
                            onClick={() => onOpenUnderlyingSession(effectiveNodeId, psid)}
                          >
                            <span>{psid}</span>
                            <ExternalLink size={10} />
                          </button>
                        ))}
                      </div>
                    </div>
                  )}
                </div>

                {detail.can_manage !== false && (
                  <>
                    <button
                      type="button"
                      className="anix-btn primary"
                      disabled={savingSpec}
                      onClick={() => void handleSaveSpec()}
                    >
                      <Save size={13.5} />
                      <span>{t('bots.save_btn')}</span>
                    </button>

                    <div className="anix-bots-drawer-danger-row">
                      <button type="button" className="anix-btn sm" onClick={handleToggleEnabled}>
                        <Power size={12.5} />
                        <span>{detail.bot.enabled ? t('bots.disable') : t('bots.enable')}</span>
                      </button>
                      <button
                        type="button"
                        className="anix-btn subtle danger sm"
                        onClick={handleDeleteBot}
                      >
                        <Trash2 size={12.5} />
                        <span>{t('bots.delete')}</span>
                      </button>
                    </div>
                  </>
                )}
              </div>
            )}

            {drawerTab === 'goals' && (
              <div className="anix-bots-stack" style={{ gap: 12 }}>
                <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                  <div style={{ display: 'flex', gap: 6 }}>
                    <input
                      className="anix-input"
                      placeholder={t('bots.goals_add_ph')}
                      value={newGoalTitle}
                      onChange={(e) => setNewGoalTitle(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' && !e.shiftKey) {
                          e.preventDefault();
                          void handleAddGoal();
                        }
                      }}
                    />
                    <button
                      type="button"
                      className="anix-btn primary sm"
                      disabled={savingGoal || !newGoalTitle.trim()}
                      onClick={() => void handleAddGoal()}
                    >
                      <Plus size={12.5} />
                    </button>
                  </div>
                  <input
                    className="anix-input"
                    placeholder={t('bots.goals_desired_ph')}
                    value={newGoalDesired}
                    onChange={(e) => setNewGoalDesired(e.target.value)}
                  />
                </div>

                {openGoals.length === 0 ? (
                  <div className="anix-bots-empty" style={{ padding: '20px 14px' }}>
                    {t('bots.goals_empty')}
                  </div>
                ) : (
                  <div className="anix-bot-goals-list">
                    {openGoals.map((g) => {
                      const wakeChip = fmtWakeContractChip(g.wake_contract);
                      return (
                        <div key={g.id} className="anix-bot-goal-row">
                          <button
                            type="button"
                            className="anix-bot-goal-check"
                            onClick={() => void handleToggleGoalDone(g)}
                          >
                            <Circle size={15} strokeWidth={1.7} />
                          </button>
                          <div className="anix-bot-goal-copy">
                            <div className="anix-bot-goal-title">{g.title}</div>
                            {(g.desired_state || g.note || wakeChip) && (
                              <div className="anix-bot-goal-sub">
                                {g.desired_state && <span>{g.desired_state}</span>}
                                {g.note && <span>{g.note}</span>}
                                {wakeChip && (
                                  <span
                                    className={`anix-bot-goal-wake is-${wakeChip.kind}`}
                                    title={wakeChip.title}
                                  >
                                    <Clock size={10.5} />
                                    <span>{wakeChip.label}</span>
                                  </span>
                                )}
                              </div>
                            )}
                          </div>
                          <button
                            type="button"
                            className={`anix-bot-goal-status is-${g.status}`}
                            onClick={() => void handleCycleGoalStatus(g)}
                          >
                            {goalStatusLabel(g.status)}
                          </button>
                          <button
                            type="button"
                            className="anix-bot-goal-del"
                            onClick={() => void handleDeleteGoal(g.id)}
                          >
                            <Trash2 size={12.5} />
                          </button>
                        </div>
                      );
                    })}
                  </div>
                )}

                {closedGoals.length > 0 && (
                  <div className="anix-bot-goals-closed-wrap">
                    <span className="anix-bots-field-label">
                      {t('bots.goal_status_done')} ({closedGoals.length})
                    </span>
                    <div className="anix-bot-goals-list is-closed">
                      {closedGoals.slice(0, 12).map((g) => (
                        <div key={g.id} className={`anix-bot-goal-row is-${g.status}`}>
                          <button
                            type="button"
                            className="anix-bot-goal-check is-done"
                            onClick={() => void handleToggleGoalDone(g)}
                          >
                            <Check size={13} />
                          </button>
                          <div className="anix-bot-goal-copy">
                            <div className="anix-bot-goal-title">{g.title}</div>
                          </div>
                          {g.status !== 'done' && (
                            <span className={`anix-bot-goal-status is-${g.status}`}>
                              {goalStatusLabel(g.status)}
                            </span>
                          )}
                          <button
                            type="button"
                            className="anix-bot-goal-del"
                            onClick={() => void handleDeleteGoal(g.id)}
                          >
                            <Trash2 size={12.5} />
                          </button>
                        </div>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}

            {drawerTab === 'memory' && (
              <div className="anix-bots-stack" style={{ gap: 10 }}>
                <div className="anix-bots-card-top">
                  <span className="anix-bots-section-sub">
                    MEMORY.md · {fmtBytes(detail.memory_bytes ?? 0)}
                  </span>
                  <button
                    type="button"
                    className="anix-btn primary sm"
                    disabled={savingMemory}
                    onClick={() => void handleSaveMemory()}
                  >
                    <Save size={12.5} />
                    <span>{t('bots.save_memory')}</span>
                  </button>
                </div>
                <p className="anix-bots-section-sub" style={{ margin: 0 }}>
                  {t('bots.memory_hint')}
                </p>
                <textarea
                  className="anix-bots-memory-editor"
                  rows={16}
                  value={memoryDraft}
                  onChange={(e) => setMemoryDraft(e.target.value)}
                />
              </div>
            )}

            {drawerTab === 'triggers' && (
              <div className="anix-bots-stack" style={{ gap: 12 }}>
                <div className="anix-bots-card-top">
                  <span className="anix-bots-section-title">
                    {t('bots.tab_triggers')} ({detail.triggers.length})
                  </span>
                  <button
                    type="button"
                    className="anix-btn primary sm"
                    onClick={() => setShowAddTrig((v) => !v)}
                  >
                    <Plus size={12.5} />
                    <span>{t('bots.add_trigger')}</span>
                  </button>
                </div>

                {revealedSecret && (
                  <div className="anix-bots-secret-banner">
                    <div className="anix-bots-card-top">
                      <strong style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                        <KeyRound size={12.5} />
                        {t('bots.webhook_secret_once')}
                      </strong>
                      <button
                        type="button"
                        className="anix-icon-btn"
                        onClick={() => setRevealedSecret(null)}
                      >
                        <X size={13} />
                      </button>
                    </div>
                    <code style={{ fontFamily: 'var(--anix-font-family-code)' }}>
                      POST /api/hooks/{revealedSecret.slug}
                    </code>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      <code style={{ fontFamily: 'var(--anix-font-family-code)', wordBreak: 'break-all' }}>
                        {revealedSecret.secret}
                      </code>
                      <button
                        type="button"
                        className="anix-btn sm"
                        onClick={() => {
                          void copyTextToClipboard(revealedSecret.secret);
                          onToast(t('bots.toast_secret_copied'), 'success');
                        }}
                      >
                        <Copy size={12} />
                      </button>
                    </div>
                  </div>
                )}

                {showAddTrig && (
                  <div className="anix-bots-card" style={{ gap: 10 }}>
                    <label className="anix-bots-field">
                      <span className="anix-bots-field-label">{t('bots.trig_name')}</span>
                      <input
                        className="anix-input"
                        placeholder="morning-check"
                        value={trigName}
                        onChange={(e) => setTrigName(e.target.value)}
                      />
                    </label>
                    <label className="anix-bots-field">
                      <span className="anix-bots-field-label">{t('bots.trig_cron')}</span>
                      <input
                        className="anix-input"
                        placeholder="*/30 * * * *"
                        value={trigCron}
                        onChange={(e) => setTrigCron(e.target.value)}
                      />
                    </label>
                    <label className="anix-bots-field">
                      <span className="anix-bots-field-label">{t('bots.trig_webhook_slug')}</span>
                      <input
                        className="anix-input"
                        placeholder="ops-alert"
                        value={trigWebhookSlug}
                        onChange={(e) => setTrigWebhookSlug(e.target.value)}
                      />
                    </label>
                    <div className="anix-bots-grid-2" style={{ gap: 8 }}>
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.trig_store_ns')}</span>
                        <input
                          className="anix-input"
                          placeholder="board"
                          value={trigStoreNs}
                          onChange={(e) => setTrigStoreNs(e.target.value)}
                        />
                      </label>
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.trig_store_prefix')}</span>
                        <input
                          className="anix-input"
                          placeholder="alerts/"
                          value={trigStorePrefix}
                          onChange={(e) => setTrigStorePrefix(e.target.value)}
                        />
                      </label>
                    </div>
                    {trigStoreNs.trim() && (
                      <label className="anix-bots-field">
                        <span className="anix-bots-field-label">{t('bots.trig_store_debounce')}</span>
                        <input
                          className="anix-input"
                          type="number"
                          min={0}
                          max={3600}
                          placeholder="0"
                          value={trigStoreDebounce}
                          onChange={(e) => setTrigStoreDebounce(e.target.value)}
                        />
                      </label>
                    )}
                    <label className="anix-bots-field">
                      <span className="anix-bots-field-label">{t('bots.trig_prompt')}</span>
                      <input
                        className="anix-input"
                        placeholder={t('bots.trig_prompt_ph')}
                        value={trigPrompt}
                        onChange={(e) => setTrigPrompt(e.target.value)}
                      />
                    </label>
                    <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 6 }}>
                      <button
                        type="button"
                        className="anix-btn sm"
                        onClick={() => setShowAddTrig(false)}
                      >
                        {t('common.cancel')}
                      </button>
                      <button
                        type="button"
                        className="anix-btn primary sm"
                        disabled={savingTrig}
                        onClick={() => void handleAddTrigger()}
                      >
                        {t('bots.save_trigger')}
                      </button>
                    </div>
                  </div>
                )}

                {detail.triggers.length === 0 ? (
                  <div className="anix-bots-empty" style={{ padding: '20px 14px' }}>
                    {t('bots.no_triggers')}
                  </div>
                ) : (
                  detail.triggers.map((tr) => {
                    const isDirectSay = tr.target.kind === 'bot_say';
                    return (
                      <div key={tr.name} className="anix-bots-card">
                        <div className="anix-bots-card-top">
                          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, minWidth: 0 }}>
                            <strong style={{ fontSize: 13 }}>{tr.name}</strong>
                            <span
                              style={{
                                fontSize: 10,
                                padding: '1px 6px',
                                borderRadius: 999,
                                fontWeight: 600,
                                background: isDirectSay
                                  ? 'color-mix(in srgb, var(--anix-alias-state-business-primary) 14%, transparent)'
                                  : 'var(--anix-alias-bg-tertiary)',
                                color: isDirectSay
                                  ? 'var(--anix-alias-state-business-primary)'
                                  : 'var(--anix-alias-label-secondary)',
                              }}
                            >
                              {isDirectSay
                                ? tr.target.kind === 'bot_say' && tr.target.file
                                  ? t('schedules.badge_direct_say_file')
                                  : t('schedules.badge_direct_say')
                                : t('schedules.badge_wake')}
                            </span>
                          </span>
                          <div style={{ display: 'flex', gap: 4 }}>
                            <button
                              type="button"
                              className="anix-btn sm"
                              onClick={async () => {
                                await toggleTrigger(tr.name, !tr.enabled, effectiveNodeId);
                                await refreshDetail(detail.bot.id);
                              }}
                            >
                              {tr.enabled ? t('bots.disable') : t('bots.enable')}
                            </button>
                            <button
                              type="button"
                              className="anix-btn subtle danger sm"
                              style={{ width: 27, padding: 0 }}
                              onClick={async () => {
                                await deleteTrigger(tr.name, effectiveNodeId);
                                await Promise.all([refreshList(), refreshDetail(detail.bot.id)]);
                              }}
                            >
                              <Trash2 size={12.5} />
                            </button>
                          </div>
                        </div>
                        <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap' }}>
                          {tr.schedule && <code className="anix-bots-code-chip">cron: {tr.schedule}</code>}
                          {tr.webhook && (
                            <code className="anix-bots-code-chip">
                              <Webhook size={10.5} />
                              {tr.webhook.path}
                            </code>
                          )}
                          {tr.store && (
                            <code className="anix-bots-code-chip">
                              store: {tr.store.namespace}
                              {tr.store.key_prefix ? `:${tr.store.key_prefix}` : ''}
                              {tr.store.debounce_secs ? ` · ${tr.store.debounce_secs}s` : ''}
                            </code>
                          )}
                        </div>
                      </div>
                    );
                  })
                )}

                {/* Quick Self-Timer Scheduler tucked inside Triggers drawer */}
                <div className="anix-bots-card" style={{ gap: 8 }}>
                  <span className="anix-bots-section-title" style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                    <Clock size={12.5} />
                    <span>{t('bots.schedule_btn')}</span>
                  </span>
                  <input
                    type="text"
                    className="anix-input"
                    placeholder={t('bots.schedule_prompt_ph')}
                    value={schedulePrompt}
                    onChange={(e) => setSchedulePrompt(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' && !e.shiftKey) {
                        e.preventDefault();
                        void handleScheduleWake();
                      }
                    }}
                  />
                  <div style={{ display: 'flex', gap: 6, justifyContent: 'space-between' }}>
                    <select
                      className="anix-input"
                      style={{ flex: 1 }}
                      value={scheduleDelaySecs}
                      onChange={(e) => setScheduleDelaySecs(Number(e.target.value))}
                    >
                      {DELAY_OPTIONS.map((opt) => (
                        <option key={opt.secs} value={opt.secs}>
                          {t(opt.labelKey)}
                        </option>
                      ))}
                    </select>
                    <button
                      type="button"
                      className="anix-btn primary sm"
                      disabled={scheduling || !schedulePrompt.trim()}
                      onClick={() => void handleScheduleWake()}
                    >
                      <Play size={12} />
                      <span>{t('bots.schedule_btn')}</span>
                    </button>
                  </div>
                </div>

                {detail.timers.length > 0 && (
                  <>
                    <div className="anix-bots-section-title" style={{ marginTop: 6 }}>
                      {t('bots.tab_timers')} ({detail.timers.length})
                    </div>
                    {detail.timers.map((tm) => {
                      const actionKind = tm.action?.kind ?? 'wake';
                      const isDirect = actionKind === 'say' || actionKind === 'say_file';
                      const preview =
                        tm.action?.kind === 'say'
                          ? tm.action.text
                          : tm.action?.kind === 'say_file'
                            ? `file: ${tm.action.path}`
                            : tm.prompt;
                      return (
                        <div key={tm.id} className="anix-bots-card-row" style={{ padding: '10px 12px' }}>
                          <div style={{ display: 'flex', flexDirection: 'column', gap: 3, minWidth: 0 }}>
                            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                              <span style={{ fontSize: 12, fontWeight: 600 }}>
                                {fmtUnix(tm.fire_at_unix)}
                              </span>
                              <span
                                data-testid={`bot-drawer-timer-badge-${tm.id}`}
                                style={{
                                  fontSize: 10,
                                  padding: '1px 6px',
                                  borderRadius: 999,
                                  fontWeight: 600,
                                  background: isDirect
                                    ? 'color-mix(in srgb, var(--anix-alias-state-business-primary) 14%, transparent)'
                                    : 'var(--anix-alias-bg-tertiary)',
                                  color: isDirect
                                    ? 'var(--anix-alias-state-business-primary)'
                                    : 'var(--anix-alias-label-secondary)',
                                }}
                              >
                                {actionKind === 'say_file'
                                  ? t('schedules.badge_direct_say_file')
                                  : actionKind === 'say'
                                    ? t('schedules.badge_direct_say')
                                    : t('schedules.badge_wake')}
                              </span>
                            </span>
                            <span className="anix-bots-card-body">{preview}</span>
                          </div>
                          <button
                            type="button"
                            className="anix-btn subtle danger sm"
                            style={{ width: 27, padding: 0 }}
                            onClick={() => void handleCancelTimer(tm.id)}
                            title={t('bots.cancel_timer')}
                          >
                            <Trash2 size={12.5} />
                          </button>
                        </div>
                      );
                    })}
                  </>
                )}

                {botRequests.length > 0 && (
                  <>
                    <div className="anix-bots-section-title" style={{ marginTop: 6 }}>
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                        <HelpCircle size={13} />
                        {t('bots.tab_requests')} ({botRequests.length})
                      </span>
                    </div>
                    {botRequests.map((req) => (
                      <div key={req.id} className="anix-bots-card" style={{ padding: '10px 12px' }}>
                        <div className="anix-bots-card-top">
                          <strong style={{ fontSize: 12.5 }}>{req.title}</strong>
                          <code
                            className={`anix-bots-code-chip${req.status === 'resolved' ? ' ok' : req.status === 'pending' ? ' warn' : ''}`}
                          >
                            {reqStatusLabel(req.status)}
                          </code>
                        </div>
                        {req.resolution && (
                          <div className="anix-bots-card-body">
                            <strong>{reqDecisionLabel(req.resolution.decision)}</strong>
                            {req.resolution.answer ? `: ${req.resolution.answer}` : ''}
                          </div>
                        )}
                      </div>
                    ))}
                  </>
                )}
              </div>
            )}
          </div>
        </aside>
      )}

      {/* Create Bot Modal */}
      {createOpen && (
        <div
          className="anix-modal-backdrop"
          role="dialog"
          aria-modal="true"
          onClick={(e) => {
            if (e.target === e.currentTarget) setCreateOpen(false);
          }}
        >
          <div className="anix-modal" style={{ maxWidth: 500, width: '92vw' }}>
            <div className="anix-modal-header" style={{ justifyContent: 'space-between' }}>
              <span style={{ fontWeight: 600, fontSize: 14.5 }}>{t('bots.create_title')}</span>
              <button
                type="button"
                className="anix-icon-btn"
                onClick={() => setCreateOpen(false)}
              >
                <X size={15} />
              </button>
            </div>
            <div className="anix-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
              {onlineGateways.length > 1 && (
                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_host_node')}</span>
                  <select
                    className="anix-input"
                    value={createTargetNodeId ?? localGatewayId ?? ''}
                    onChange={(e) => {
                      const val = e.target.value;
                      setCreateTargetNodeId(val === localGatewayId || !val ? null : val);
                    }}
                  >
                    {onlineGateways.map((g) => (
                      <option key={g.id} value={g.id}>
                        {g.id === localGatewayId ? `${g.id} (${t('common.this_computer')})` : g.id}
                      </option>
                    ))}
                  </select>
                </label>
              )}
              <div className="anix-bots-grid-2">
                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_id')}</span>
                  <input
                    className="anix-input"
                    placeholder="ops-watchdog"
                    value={newId}
                    onChange={(e) => setNewId(e.target.value)}
                  />
                </label>
                <label className="anix-bots-field">
                  <span className="anix-bots-field-label">{t('bots.field_name')}</span>
                  <input
                    className="anix-input"
                    placeholder="Ops Watchdog"
                    value={newName}
                    onChange={(e) => setNewName(e.target.value)}
                  />
                </label>
              </div>
              <label className="anix-bots-field">
                <span className="anix-bots-field-label">{t('bots.field_desc')}</span>
                <input
                  className="anix-input"
                  value={newDesc}
                  onChange={(e) => setNewDesc(e.target.value)}
                />
              </label>
              <label className="anix-bots-field">
                <span className="anix-bots-field-label">{t('bots.field_acp')}</span>
                <input
                  className="anix-input"
                  placeholder={t('bots.field_acp_ph')}
                  value={newAcp}
                  onChange={(e) => setNewAcp(e.target.value)}
                />
              </label>
              <label className="anix-bots-field">
                <span className="anix-bots-field-label">{t('bots.field_instructions')}</span>
                <textarea
                  className="anix-input mono"
                  rows={4}
                  value={newInstr}
                  onChange={(e) => setNewInstr(e.target.value)}
                />
              </label>
              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
                <button
                  type="button"
                  className="anix-btn"
                  onClick={() => setCreateOpen(false)}
                >
                  {t('common.cancel')}
                </button>
                <button
                  type="button"
                  className="anix-btn primary"
                  disabled={creating}
                  onClick={() => void handleCreateBot()}
                >
                  {t('bots.create_btn')}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
