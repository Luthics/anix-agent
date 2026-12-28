import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
} from 'react';
import {
  Bot,
  FolderTree,
  GripVertical,
  Hash,
  MessageSquare,
  Pin,
  PinOff,
  Plus,
  RefreshCw,
  Server,
  SquarePen,
  User,
  Users,
} from 'lucide-react';
import {
  botEntryKey,
  botEntryMatches,
  filterClusterBots,
  type ClusterBotEntry,
} from '../hooks/useClusterBots';
import type { ClusterSessionEntry } from '../hooks/useClusterSessions';
import {
  botOrdersEqual,
  reorderBotKeysWithinSubset,
} from '../lib/botOrder';
import {
  buildTwoSectionImRoster,
  buildUnifiedGlobalOrderKeys,
  partitionImHumanSessions,
  pluginConvSelectionKey,
  type PluginConversationItem,
  type UnifiedRosterEntry,
} from '../lib/conversationBus';
import { cleanSessionTitle, fmtRelativeTime, folderBaseName } from '../lib/format';
import { useI18n } from '../lib/i18n';
import type { GlobalMeshNode } from '../types';

const MOBILE_LONG_PRESS_MS = 450;
const MOBILE_LONG_PRESS_MOVE_TOLERANCE_PX = 8;

export interface ImConversationsPaneProps {
  width: number;
  dragging?: boolean;
  collapsed?: boolean;
  isMobile: boolean;
  mobileFullPage?: boolean;
  gateways: GlobalMeshNode[];
  localGatewayId: string | null;
  bots: ClusterBotEntry[];
  botsLoading?: boolean;
  /** Plugin-provided conversations (humans, team rooms, external protocol bots) merged on equal footing with Bots. */
  pluginConversations?: readonly PluginConversationItem[];
  /** Ordered canonical keys pinned to the top of the IM list (`PeerStore ui_prefs/im_pinned`). */
  pinnedOrder?: readonly string[];
  onReorderPinned?: (nextPinned: string[]) => void;
  onTogglePinConversation?: (orderKey: string, opts?: { notify?: boolean }) => void;
  /** Human-initiated conversations strictly filtered by `filterHumanConversations`. */
  humanSessions: readonly ClusterSessionEntry[];
  activeView:
    | 'chat'
    | 'bots'
    | 'conversation'
    | 'schedules'
    | 'hive'
    | 'plugin'
    | 'workflows'
    | 'tasks'
    | 'usage';
  selectedBotId: string | null;
  selectedBotNodeId: string | null;
  selectedPluginConv?: {
    pluginId: string;
    conversationId: string;
    hostNodeId: string | null;
  } | null;
  activeSessionId: string | null;
  activeSessionNodeId: string | null;
  switchingSessionId: string | null;
  onSelectBot: (botId: string, hostNodeId: string | null) => void;
  onSelectPluginConversation?: (
    pluginId: string,
    conversationId: string,
    hostNodeId: string | null,
  ) => void;
  onSelectSession: (hostNodeId: string | null, sessionId: string) => void;
  onRefresh: () => void;
  onOpenCreateBot: (defaultHostNodeId?: string | null) => void;
  onOpenNewSession: (defaultHostNodeId?: string | null) => void;
  onSwitchToDirectoryView: () => void;
}

interface RosterDragState {
  fromKey: string;
  targetKey: string;
  position: 'before' | 'after';
  pointerId: number;
  startY: number;
  thresholdPx: number;
  active: boolean;
}

interface TouchLongPressState {
  timer: number;
  pointerId: number;
  startX: number;
  startY: number;
}

export function ImConversationsPane({
  width,
  collapsed = false,
  isMobile,
  mobileFullPage = false,
  gateways,
  localGatewayId,
  bots,
  botsLoading = false,
  pluginConversations = [],
  pinnedOrder = [],
  onReorderPinned,
  onTogglePinConversation,
  humanSessions,
  activeView,
  selectedBotId,
  selectedBotNodeId,
  selectedPluginConv = null,
  activeSessionId,
  activeSessionNodeId,
  switchingSessionId,
  onSelectBot,
  onSelectPluginConversation,
  onSelectSession,
  onRefresh,
  onOpenCreateBot,
  onOpenNewSession,
  onSwitchToDirectoryView,
}: ImConversationsPaneProps) {
  const { t } = useI18n();
  const [rosterNodeFilter, setRosterNodeFilter] = useState<string | null>(null);
  const [newMenuOpen, setNewMenuOpen] = useState(false);
  const newMenuRef = useRef<HTMLDivElement | null>(null);

  const effectiveBotNodeId =
    selectedBotNodeId && selectedBotNodeId !== localGatewayId ? selectedBotNodeId : null;

  const onlineGateways = useMemo(
    () => gateways.filter((g) => g.online || g.id === localGatewayId),
    [gateways, localGatewayId],
  );

  const visibleBots = useMemo(
    () => filterClusterBots(bots, rosterNodeFilter),
    [bots, rosterNodeFilter],
  );

  const visiblePluginConvs = useMemo(() => {
    if (!rosterNodeFilter) return pluginConversations;
    return pluginConversations.filter((c) => c.nodeId === rosterNodeFilter);
  }, [pluginConversations, rosterNodeFilter]);

  const activeChatSessionId = activeView === 'chat' ? (switchingSessionId ?? activeSessionId) : null;
  const activeSessionRef = useMemo(
    () =>
      activeChatSessionId
        ? { hostNodeId: activeSessionNodeId, sessionId: activeChatSessionId }
        : null,
    [activeChatSessionId, activeSessionNodeId],
  );

  // Pinned human sessions (`pinnedOrder`) stay surfaced regardless of age; unpinned idle/read
  // sessions keep only the active/unread/recent-24h window (capped at 8).
  const allSessionPartition = useMemo(
    () =>
      partitionImHumanSessions({
        sessions: humanSessions,
        customOrder: pinnedOrder,
        localGatewayId,
        activeSession: activeSessionRef,
      }),
    [humanSessions, pinnedOrder, localGatewayId, activeSessionRef],
  );

  const visiblePrimarySessions = useMemo(() => {
    if (!rosterNodeFilter) return allSessionPartition.primary;
    return allSessionPartition.primary.filter((e) => e.nodeId === rosterNodeFilter);
  }, [allSessionPartition.primary, rosterNodeFilter]);

  const allTwoSection = useMemo(
    () =>
      buildTwoSectionImRoster(
        bots,
        pluginConversations,
        allSessionPartition.primary,
        pinnedOrder,
        localGatewayId,
      ),
    [bots, pluginConversations, allSessionPartition.primary, pinnedOrder, localGatewayId],
  );

  const visibleTwoSection = useMemo(
    () =>
      buildTwoSectionImRoster(
        visibleBots,
        visiblePluginConvs,
        visiblePrimarySessions,
        pinnedOrder,
        localGatewayId,
      ),
    [visibleBots, visiblePluginConvs, visiblePrimarySessions, pinnedOrder, localGatewayId],
  );

  const visibleTotalCount = visibleTwoSection.pinned.length + visibleTwoSection.recent.length;

  const distinctVisibleNodeCount = useMemo(
    () => new Set(visibleBots.map((e) => e.nodeId)).size,
    [visibleBots],
  );

  // Close `+` popover on outside click / Escape
  useEffect(() => {
    if (!newMenuOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      if (newMenuRef.current && !newMenuRef.current.contains(e.target as Node)) {
        setNewMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setNewMenuOpen(false);
    };
    document.addEventListener('mousedown', onPointerDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onPointerDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [newMenuOpen]);

  // Classic WeChat / Telegram model: ONLY the Pinned zone supports drag-to-reorder.
  // The unpinned Recent zone stays 100% drag-free (sorted by true last-message/activity time desc).
  const canReorderPinned = Boolean(onReorderPinned) && visibleTwoSection.pinned.length > 1;
  const pinnedRowRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const suppressRowClickRef = useRef(false);
  const [rosterDrag, setRosterDrag] = useState<RosterDragState | null>(null);
  const rosterDragRef = useRef<RosterDragState | null>(null);
  rosterDragRef.current = rosterDrag;

  const visiblePinnedRef = useRef(visibleTwoSection.pinned);
  visiblePinnedRef.current = visibleTwoSection.pinned;
  const allPinnedRef = useRef(allTwoSection.pinned);
  allPinnedRef.current = allTwoSection.pinned;
  const pinnedOrderRef = useRef(pinnedOrder);
  pinnedOrderRef.current = pinnedOrder;
  const localGatewayIdRef = useRef(localGatewayId);
  localGatewayIdRef.current = localGatewayId;
  const onReorderPinnedRef = useRef(onReorderPinned);
  onReorderPinnedRef.current = onReorderPinned;

  // Mobile long-press (~450ms, scroll-safe) to pin/unpin a conversation with subtle toast.
  const longPressRef = useRef<TouchLongPressState | null>(null);
  const clearTouchLongPress = useCallback(() => {
    const cur = longPressRef.current;
    if (cur) {
      window.clearTimeout(cur.timer);
      longPressRef.current = null;
    }
  }, []);

  useEffect(() => clearTouchLongPress, [clearTouchLongPress]);

  const startTouchLongPress = useCallback(
    (e: ReactPointerEvent<HTMLElement>, orderKey: string) => {
      if (!isMobile || e.pointerType !== 'touch' || !onTogglePinConversation) return;
      clearTouchLongPress();
      const pointerId = e.pointerId;
      const startX = e.clientX;
      const startY = e.clientY;
      const timer = window.setTimeout(() => {
        longPressRef.current = null;
        suppressRowClickRef.current = true;
        window.setTimeout(() => {
          suppressRowClickRef.current = false;
        }, 250);
        onTogglePinConversation(orderKey, { notify: true });
      }, MOBILE_LONG_PRESS_MS);
      longPressRef.current = { timer, pointerId, startX, startY };
    },
    [isMobile, onTogglePinConversation, clearTouchLongPress],
  );

  const handleTouchLongPressMove = useCallback(
    (e: ReactPointerEvent<HTMLElement>) => {
      const cur = longPressRef.current;
      if (!cur || e.pointerId !== cur.pointerId) return;
      const dx = e.clientX - cur.startX;
      const dy = e.clientY - cur.startY;
      if (Math.hypot(dx, dy) > MOBILE_LONG_PRESS_MOVE_TOLERANCE_PX) {
        clearTouchLongPress();
      }
    },
    [clearTouchLongPress],
  );

  const startPinnedDrag = useCallback(
    (
      e: ReactPointerEvent<HTMLElement>,
      fromKey: string,
      opts: { fromHandle: boolean },
    ) => {
      if (!canReorderPinned) return;
      if (e.pointerType === 'mouse' && e.button !== 0) return;
      if (!opts.fromHandle && (isMobile || e.pointerType === 'touch')) return;
      if (opts.fromHandle) {
        e.stopPropagation();
        if (e.pointerType === 'touch') e.preventDefault();
      }
      setRosterDrag({
        fromKey,
        targetKey: fromKey,
        position: 'before',
        pointerId: e.pointerId,
        startY: e.clientY,
        thresholdPx: opts.fromHandle ? 3 : 6,
        active: false,
      });
    },
    [canReorderPinned, isMobile],
  );

  const isRosterDragTracking = rosterDrag !== null;
  useEffect(() => {
    if (!isRosterDragTracking) return;

    const hitTestTarget = (
      clientY: number,
    ): { targetKey: string; position: 'before' | 'after' } | null => {
      const list = visiblePinnedRef.current;
      if (list.length === 0) return null;
      const measured: Array<{ key: string; rect: DOMRect }> = [];
      for (const entry of list) {
        const key = entry.orderKey;
        const el = pinnedRowRefs.current.get(key);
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
      const reorder = onReorderPinnedRef.current;
      if (!reorder) return;
      const allOrderedKeys = buildUnifiedGlobalOrderKeys(
        pinnedOrderRef.current,
        allPinnedRef.current,
        localGatewayIdRef.current,
      );
      const visibleKeys = visiblePinnedRef.current.map((e) => e.orderKey);
      const nextOrder = reorderBotKeysWithinSubset({
        allOrderedKeys,
        visibleKeys,
        fromKey: cur.fromKey,
        toKey: cur.targetKey,
        position: cur.position,
      });
      if (!botOrdersEqual(pinnedOrderRef.current, nextOrder)) {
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

  if (collapsed && !isMobile) {
    return null;
  }

  const targetCreateHostNode =
    rosterNodeFilter && rosterNodeFilter !== localGatewayId ? rosterNodeFilter : null;

  const renderRosterRow = (unified: UnifiedRosterEntry, isPinnedSection: boolean) => {
    const orderKey = unified.orderKey;
    const allowDrag = isPinnedSection && canReorderPinned;
    const isDraggingRow = Boolean(
      isPinnedSection && rosterDrag?.active && rosterDrag.fromKey === orderKey,
    );
    const showDropBefore = Boolean(
      isPinnedSection &&
        rosterDrag?.active &&
        rosterDrag.fromKey !== orderKey &&
        rosterDrag.targetKey === orderKey &&
        rosterDrag.position === 'before',
    );
    const showDropAfter = Boolean(
      isPinnedSection &&
        rosterDrag?.active &&
        rosterDrag.fromKey !== orderKey &&
        rosterDrag.targetKey === orderKey &&
        rosterDrag.position === 'after',
    );

    const rowTestSlug =
      unified.type === 'bot'
        ? `bot-${unified.bot.item.bot.id}`
        : unified.type === 'plugin_conv'
          ? `conv-${unified.conv.conversation.id}`
          : `session-${unified.entry.session.id}`;

    const dragHandleTestId =
      unified.type === 'bot'
        ? `bot-drag-handle-${unified.bot.item.bot.id}`
        : unified.type === 'plugin_conv'
          ? `conv-drag-handle-${unified.conv.conversation.id}`
          : `session-drag-handle-${unified.entry.session.id}`;

    const rowPinButton = onTogglePinConversation ? (
      <button
        type="button"
        className={`anix-bots-roster-pin${isPinnedSection ? ' is-pinned' : ''}${isMobile ? ' is-mobile' : ''}`}
        data-testid={`im-pin-btn-${rowTestSlug}`}
        aria-label={isPinnedSection ? t('conv.unpin') : t('conv.pin_to_top')}
        title={isPinnedSection ? t('conv.unpin') : t('conv.pin_to_top')}
        onPointerDown={(e) => e.stopPropagation()}
        onClick={(e) => {
          e.stopPropagation();
          onTogglePinConversation(orderKey, { notify: isMobile });
        }}
      >
        {isPinnedSection ? (
          <PinOff size={isMobile ? 12.5 : 11.5} />
        ) : (
          <Pin size={isMobile ? 12.5 : 11.5} />
        )}
      </button>
    ) : null;

    const dragGrip = allowDrag ? (
      <span
        role="button"
        tabIndex={-1}
        aria-label={t('bots.drag_reorder_handle')}
        title={t('bots.drag_reorder_handle')}
        data-testid={dragHandleTestId}
        className="anix-bots-roster-grip"
        style={{ touchAction: 'none' }}
        onPointerDown={(e) => startPinnedDrag(e, orderKey, { fromHandle: true })}
        onClick={(e) => e.stopPropagation()}
      >
        <GripVertical size={isMobile ? 15 : 13} strokeWidth={1.8} />
      </span>
    ) : null;

    const attachRowRef = (el: HTMLDivElement | null) => {
      if (isPinnedSection && el) {
        pinnedRowRefs.current.set(orderKey, el);
      } else {
        pinnedRowRefs.current.delete(orderKey);
      }
    };

    const rowPointerProps = {
      onPointerDown: (e: ReactPointerEvent<HTMLButtonElement>) => {
        if (allowDrag && !isMobile) {
          startPinnedDrag(e, orderKey, { fromHandle: false });
        } else if (isMobile && e.pointerType === 'touch') {
          startTouchLongPress(e, orderKey);
        }
      },
      onPointerMove: isMobile ? handleTouchLongPressMove : undefined,
      onPointerUp: isMobile ? clearTouchLongPress : undefined,
      onPointerCancel: isMobile ? clearTouchLongPress : undefined,
    };

    const wrapClass = `anix-bots-roster-wrap${isPinnedSection ? ' is-pinned-row' : ''}${allowDrag ? ' can-reorder' : ''}${isDraggingRow ? ' is-dragging' : ''}${showDropBefore ? ' drop-before' : ''}${showDropAfter ? ' drop-after' : ''}`;

    if (unified.type === 'session') {
      const sessEntry = unified.entry;
      const s = sessEntry.session;
      const isSelected =
        activeView === 'chat' &&
        sessEntry.hostNodeId === activeSessionNodeId &&
        (s.id === activeSessionId || s.id === switchingSessionId);
      const hasPending = Boolean(s.has_pending_approval || s.has_pending_elicitation);
      const isUnread = Boolean(hasPending || s.has_unread);
      const title = cleanSessionTitle(s.title || s.id);
      const folder = folderBaseName(s.cwd);
      const subtitle = folder ? `${sessEntry.nodeId} · ${folder}` : sessEntry.nodeId;
      const lastTime = s.updated_at ? fmtRelativeTime(s.updated_at) : '';
      const dotClass = hasPending
        ? 'warn'
        : s.is_busy
          ? 'running'
          : s.has_unread
            ? 'awake'
            : null;
      return (
        <div
          key={orderKey}
          ref={attachRowRef}
          data-session-id={s.id}
          data-bot-order-key={orderKey}
          data-pinned={isPinnedSection ? 'true' : 'false'}
          data-testid={`im-session-row-${s.id}`}
          className={wrapClass}
        >
          <button
            type="button"
            {...rowPointerProps}
            onClick={() => {
              if (suppressRowClickRef.current) return;
              onSelectSession(sessEntry.hostNodeId, s.id);
            }}
            className={`anix-bots-roster-item${isSelected ? ' active' : ''}${isUnread ? ' has-unread' : ''}`}
          >
            <span className="anix-bots-avatar anix-session-avatar">
              <MessageSquare size={15.5} strokeWidth={1.8} />
              {dotClass && <span className={`anix-bots-avatar-dot ${dotClass}`} />}
            </span>
            <span className="anix-bots-roster-copy">
              <span className="anix-bots-roster-top">
                <span className="anix-bots-roster-name">{title}</span>
                <span className="anix-bots-roster-badges">
                  {lastTime && <span className="anix-bots-roster-time">{lastTime}</span>}
                  {hasPending && (
                    <span
                      className="anix-bots-roster-pill warn"
                      data-testid={`im-session-pending-${s.id}`}
                    >
                      !
                    </span>
                  )}
                </span>
              </span>
              <span className="anix-bots-roster-meta-row">
                <span
                  className="anix-bots-roster-preview"
                  title={s.cwd || sessEntry.nodeId}
                >
                  {subtitle}
                </span>
              </span>
            </span>
          </button>
          {dragGrip}
          {rowPinButton}
        </div>
      );
    }

    if (unified.type === 'plugin_conv') {
      const convItem = unified.conv;
      const conv = convItem.conversation;
      const activeSelKey = selectedPluginConv
        ? pluginConvSelectionKey(
            selectedPluginConv.hostNodeId,
            selectedPluginConv.pluginId,
            selectedPluginConv.conversationId,
          )
        : null;
      const active =
        activeView === 'conversation' && activeSelKey === convItem.selectionKey;
      const unreadCount = Math.max(0, Math.floor(conv.unread_count ?? 0));
      const lastTime = conv.last_message_at ? fmtRelativeTime(conv.last_message_at) : '';
      const previewText = conv.last_preview?.trim() || conv.subtitle?.trim() || '';
      const kind = (conv.kind || 'human').toLowerCase();
      const badgeText =
        conv.badge?.trim() ||
        (kind === 'external_bot'
          ? t('conv.badge_external_bot')
          : kind === 'group'
            ? t('conv.kind_group')
            : kind === 'channel'
              ? t('conv.kind_channel')
              : null);
      const dotState = conv.busy ? 'running' : conv.online ? 'awake' : 'sleeping';
      return (
        <div
          key={convItem.orderKey}
          ref={attachRowRef}
          data-conv-id={conv.id}
          data-conv-plugin={convItem.pluginId}
          data-bot-order-key={orderKey}
          data-pinned={isPinnedSection ? 'true' : 'false'}
          data-testid={`plugin-conv-row-${conv.id}`}
          className={wrapClass}
        >
          <button
            type="button"
            {...rowPointerProps}
            onClick={() => {
              if (suppressRowClickRef.current) return;
              onSelectPluginConversation?.(
                convItem.pluginId,
                conv.id,
                convItem.hostNodeId,
              );
            }}
            className={`anix-bots-roster-item${active ? ' active' : ''}${unreadCount > 0 ? ' has-unread' : ''}`}
          >
            <span className={`anix-bots-avatar anix-conv-avatar kind-${kind}`}>
              {conv.avatar_text?.trim() ? (
                <span className="anix-conv-avatar-text">
                  {conv.avatar_text.trim().slice(0, 2)}
                </span>
              ) : kind === 'group' ? (
                <Users size={15.5} strokeWidth={1.8} />
              ) : kind === 'external_bot' ? (
                <Bot size={15.5} strokeWidth={1.8} />
              ) : kind === 'channel' ? (
                <Hash size={15} strokeWidth={1.8} />
              ) : (
                <User size={15.5} strokeWidth={1.8} />
              )}
              {(conv.online || conv.busy) && (
                <span className={`anix-bots-avatar-dot ${dotState}`} />
              )}
            </span>
            <span className="anix-bots-roster-copy">
              <span className="anix-bots-roster-top">
                <span className="anix-bots-roster-name">{conv.name}</span>
                <span className="anix-bots-roster-badges">
                  {lastTime && <span className="anix-bots-roster-time">{lastTime}</span>}
                  {unreadCount > 0 && (
                    <span
                      className="anix-bots-roster-pill unread"
                      data-testid={`plugin-conv-unread-${conv.id}`}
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
                  <span className="anix-bots-roster-slug">{convItem.pluginName}</span>
                )}
                {badgeText && (
                  <span className="anix-conv-kind-pill" title={convItem.pluginName}>
                    {badgeText}
                  </span>
                )}
              </span>
            </span>
          </button>
          {dragGrip}
          {rowPinButton}
        </div>
      );
    }

    const entry = unified.bot;
    const item = entry.item;
    const active =
      activeView === 'bots' &&
      botEntryMatches(entry, selectedBotId, effectiveBotNodeId);
    const showNodeTag =
      distinctVisibleNodeCount > 1 && rosterNodeFilter === null && !entry.isLocal;
    const unreadCount = item.unread_count ?? 0;
    const pendingReqs = item.pending_requests ?? 0;
    const lastTime = item.last_message_at ? fmtRelativeTime(item.last_message_at) : '';
    const previewText = item.last_message_preview?.trim() || '';
    return (
      <div
        key={botEntryKey(entry.hostNodeId, item.bot.id)}
        ref={attachRowRef}
        data-bot-id={item.bot.id}
        data-bot-order-key={orderKey}
        data-pinned={isPinnedSection ? 'true' : 'false'}
        className={wrapClass}
      >
        <button
          type="button"
          {...rowPointerProps}
          onClick={() => {
            if (suppressRowClickRef.current) return;
            onSelectBot(item.bot.id, entry.hostNodeId);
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
                {lastTime && <span className="anix-bots-roster-time">{lastTime}</span>}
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
        {dragGrip}
        {rowPinButton}
      </div>
    );
  };

  return (
    <aside
      className={`anix-bots-list-pane anix-im-pane${mobileFullPage ? ' mobile-full' : ''}`}
      style={isMobile ? undefined : { width }}
      data-testid="im-conversations-pane"
    >
      <div className="anix-bots-list-hdr">
        <div style={{ display: 'flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
          <span className="anix-bots-list-title">{t('nav.chat')}</span>
          {visibleTotalCount > 0 && (
            <span className="anix-bots-tab-count">{visibleTotalCount}</span>
          )}
        </div>
        <div className="anix-im-hdr-actions">
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onRefresh}
            title={t('common.refresh')}
            aria-label={t('common.refresh')}
          >
            <RefreshCw size={13.5} />
          </button>
          <button
            type="button"
            className="anix-icon-btn"
            data-testid="conv-view-toggle-directory"
            onClick={onSwitchToDirectoryView}
            title={t('conv.switch_to_directory')}
            aria-label={t('conv.switch_to_directory')}
          >
            <FolderTree size={14.5} />
          </button>
          <div className="anix-im-new-wrap" ref={newMenuRef}>
            <button
              type="button"
              className={`anix-icon-btn${newMenuOpen ? ' active' : ''}`}
              data-testid="conv-new-btn"
              onClick={() => setNewMenuOpen((v) => !v)}
              title={t('conv.new_btn')}
              aria-label={t('conv.new_btn')}
              aria-expanded={newMenuOpen}
              aria-haspopup="menu"
            >
              <Plus size={15} />
            </button>
            {newMenuOpen && (
              <div
                className="anix-im-new-popover"
                role="menu"
                data-testid="conv-new-menu"
              >
                <button
                  type="button"
                  role="menuitem"
                  data-testid="conv-new-bot"
                  className="anix-im-new-item"
                  onClick={() => {
                    setNewMenuOpen(false);
                    onOpenCreateBot(targetCreateHostNode);
                  }}
                >
                  <Bot size={14} strokeWidth={1.8} />
                  <span>{t('conv.new_bot')}</span>
                </button>
                <button
                  type="button"
                  role="menuitem"
                  data-testid="conv-new-chat"
                  className="anix-im-new-item"
                  onClick={() => {
                    setNewMenuOpen(false);
                    onOpenNewSession(targetCreateHostNode);
                  }}
                >
                  <SquarePen size={14} strokeWidth={1.8} />
                  <span>{t('conv.new_chat')}</span>
                </button>
              </div>
            )}
          </div>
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
              setRosterNodeFilter(val === '__all__' || !val ? null : val);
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
        {botsLoading && visibleTotalCount === 0 ? (
          <div className="anix-bots-empty" style={{ border: 'none', padding: '24px 12px' }}>
            {t('common.loading')}
          </div>
        ) : visibleTotalCount === 0 ? (
          <div className="anix-bots-empty" style={{ padding: '24px 12px' }}>
            <span className="anix-bots-empty-ico">
              <Bot size={18} />
            </span>
            <span>{t('bots.empty_list')}</span>
            <button
              type="button"
              className="anix-btn primary sm"
              onClick={() => onOpenCreateBot(targetCreateHostNode)}
            >
              <Plus size={13} />
              <span>{t('conv.new_bot')}</span>
            </button>
          </div>
        ) : (
          <>
            {visibleTwoSection.pinned.length > 0 && (
              <div className="anix-im-pinned-zone" data-testid="im-pinned-zone">
                {visibleTwoSection.pinned.map((unified) => renderRosterRow(unified, true))}
              </div>
            )}
            {visibleTwoSection.pinned.length > 0 && visibleTwoSection.recent.length > 0 && (
              <div
                className="anix-im-section-divider"
                data-testid="im-section-divider"
                aria-hidden="true"
              />
            )}
            {visibleTwoSection.recent.length > 0 && (
              <div className="anix-im-recent-zone" data-testid="im-recent-zone">
                {visibleTwoSection.recent.map((unified) => renderRosterRow(unified, false))}
              </div>
            )}
          </>
        )}
      </div>
    </aside>
  );
}
