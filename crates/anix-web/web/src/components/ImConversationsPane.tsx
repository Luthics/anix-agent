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
  ChevronDown,
  ChevronRight,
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
  buildUnifiedGlobalOrderKeys,
  mergeUnifiedConversationsRoster,
  partitionImHumanSessions,
  pluginConvSelectionKey,
  pruneTrailingAutoSessionOrderKeys,
  type PluginConversationItem,
} from '../lib/conversationBus';
import { cleanSessionTitle, fmtRelativeTime, folderBaseName } from '../lib/format';
import { useI18n } from '../lib/i18n';
import { countSessionUnread } from '../lib/mobileNav';
import { botNavId } from '../lib/sidebarNav';
import type { GlobalMeshNode } from '../types';

const OLDER_CONVERSATIONS_PAGE_SIZE = 20;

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
  customOrder?: readonly string[];
  onReorderBots?: (nextOrder: string[]) => void;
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
  pinnedNavIds: ReadonlySet<string>;
  onTogglePinBot: (botId: string, hostNodeId?: string | null) => void;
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
  customOrder = [],
  onReorderBots,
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
  pinnedNavIds,
  onTogglePinBot,
}: ImConversationsPaneProps) {
  const { t } = useI18n();
  const [rosterNodeFilter, setRosterNodeFilter] = useState<string | null>(null);
  const [newMenuOpen, setNewMenuOpen] = useState(false);
  const newMenuRef = useRef<HTMLDivElement | null>(null);

  // Dormant historical sessions (>24h idle & read) live in a collapsed, paginated bottom section
  // so 150+ older chats never dilute the primary IM list.
  const [olderExpanded, setOlderExpanded] = useState<boolean>(false);
  const [olderVisibleLimit, setOlderVisibleLimit] = useState<number>(OLDER_CONVERSATIONS_PAGE_SIZE);

  useEffect(() => {
    setOlderVisibleLimit(OLDER_CONVERSATIONS_PAGE_SIZE);
  }, [rosterNodeFilter, olderExpanded]);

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

  const allSessionPartition = useMemo(
    () =>
      partitionImHumanSessions({
        sessions: humanSessions,
        customOrder,
        localGatewayId,
        activeSession: activeSessionRef,
        pinnedNavIds,
      }),
    [humanSessions, customOrder, localGatewayId, activeSessionRef, pinnedNavIds],
  );

  const visiblePrimarySessions = useMemo(() => {
    if (!rosterNodeFilter) return allSessionPartition.primary;
    return allSessionPartition.primary.filter((e) => e.nodeId === rosterNodeFilter);
  }, [allSessionPartition.primary, rosterNodeFilter]);

  const visibleOlderSessions = useMemo(() => {
    if (!rosterNodeFilter) return allSessionPartition.older;
    return allSessionPartition.older.filter((e) => e.nodeId === rosterNodeFilter);
  }, [allSessionPartition.older, rosterNodeFilter]);

  const allUnifiedRoster = useMemo(
    () =>
      mergeUnifiedConversationsRoster(
        bots,
        pluginConversations,
        allSessionPartition.primary,
        customOrder,
        localGatewayId,
      ),
    [bots, pluginConversations, allSessionPartition.primary, customOrder, localGatewayId],
  );

  const visibleUnifiedRoster = useMemo(
    () =>
      mergeUnifiedConversationsRoster(
        visibleBots,
        visiblePluginConvs,
        visiblePrimarySessions,
        customOrder,
        localGatewayId,
      ),
    [visibleBots, visiblePluginConvs, visiblePrimarySessions, customOrder, localGatewayId],
  );

  const distinctVisibleNodeCount = useMemo(
    () => new Set(visibleBots.map((e) => e.nodeId)).size,
    [visibleBots],
  );

  const olderUnreadCount = useMemo(
    () =>
      countSessionUnread(
        visibleOlderSessions,
        activeView === 'chat'
          ? {
              hostNodeId: activeSessionNodeId,
              sessionId: activeChatSessionId,
              localGatewayId,
            }
          : undefined,
      ),
    [visibleOlderSessions, activeView, activeSessionNodeId, activeChatSessionId, localGatewayId],
  );

  const pagedOlderSessions = useMemo(
    () => visibleOlderSessions.slice(0, olderVisibleLimit),
    [visibleOlderSessions, olderVisibleLimit],
  );
  const remainingOlderCount = Math.max(0, visibleOlderSessions.length - pagedOlderSessions.length);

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

  // Manual pointer drag-to-reorder across ALL unified roster items (native Bots + plugin conversations).
  const canReorderRoster = Boolean(onReorderBots) && visibleUnifiedRoster.length > 1;
  const rosterRowRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const suppressRowClickRef = useRef(false);
  const [rosterDrag, setRosterDrag] = useState<RosterDragState | null>(null);
  const rosterDragRef = useRef<RosterDragState | null>(null);
  rosterDragRef.current = rosterDrag;

  const visibleUnifiedRef = useRef(visibleUnifiedRoster);
  visibleUnifiedRef.current = visibleUnifiedRoster;
  const allUnifiedRef = useRef(allUnifiedRoster);
  allUnifiedRef.current = allUnifiedRoster;
  const customOrderRef = useRef(customOrder);
  customOrderRef.current = customOrder;
  const localGatewayIdRef = useRef(localGatewayId);
  localGatewayIdRef.current = localGatewayId;
  const onReorderBotsRef = useRef(onReorderBots);
  onReorderBotsRef.current = onReorderBots;

  const startRosterDrag = useCallback(
    (
      e: ReactPointerEvent<HTMLElement>,
      fromKey: string,
      opts: { fromHandle: boolean },
    ) => {
      if (!canReorderRoster) return;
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
    [canReorderRoster, isMobile],
  );

  const isRosterDragTracking = rosterDrag !== null;
  useEffect(() => {
    if (!isRosterDragTracking) return;

    const hitTestTarget = (
      clientY: number,
    ): { targetKey: string; position: 'before' | 'after' } | null => {
      const list = visibleUnifiedRef.current;
      if (list.length === 0) return null;
      const measured: Array<{ key: string; rect: DOMRect }> = [];
      for (const entry of list) {
        const key = entry.orderKey;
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
      const allOrderedKeys = buildUnifiedGlobalOrderKeys(
        customOrderRef.current,
        allUnifiedRef.current,
        localGatewayIdRef.current,
      );
      const visibleKeys = visibleUnifiedRef.current.map((e) => e.orderKey);
      const rawNextOrder = reorderBotKeysWithinSubset({
        allOrderedKeys,
        visibleKeys,
        fromKey: cur.fromKey,
        toKey: cur.targetKey,
        position: cur.position,
      });
      const nextOrder = pruneTrailingAutoSessionOrderKeys(
        rawNextOrder,
        customOrderRef.current,
        cur.fromKey,
        localGatewayIdRef.current,
      );
      if (!botOrdersEqual(customOrderRef.current, nextOrder)) {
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

  return (
    <aside
      className={`anix-bots-list-pane anix-im-pane${mobileFullPage ? ' mobile-full' : ''}`}
      style={isMobile ? undefined : { width }}
      data-testid="im-conversations-pane"
    >
      <div className="anix-bots-list-hdr">
        <div style={{ display: 'flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
          <span className="anix-bots-list-title">{t('nav.chat')}</span>
          {visibleUnifiedRoster.length > 0 && (
            <span className="anix-bots-tab-count">{visibleUnifiedRoster.length}</span>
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
        {botsLoading && visibleUnifiedRoster.length === 0 ? (
          <div className="anix-bots-empty" style={{ border: 'none', padding: '24px 12px' }}>
            {t('common.loading')}
          </div>
        ) : visibleUnifiedRoster.length === 0 ? (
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
          visibleUnifiedRoster.map((unified) => {
            const orderKey = unified.orderKey;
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
                  ref={(el) => {
                    if (el) {
                      rosterRowRefs.current.set(orderKey, el);
                    } else {
                      rosterRowRefs.current.delete(orderKey);
                    }
                  }}
                  data-session-id={s.id}
                  data-bot-order-key={orderKey}
                  data-testid={`im-session-row-${s.id}`}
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
                  {canReorderRoster && (
                    <span
                      role="button"
                      tabIndex={-1}
                      aria-label={t('bots.drag_reorder_handle')}
                      title={t('bots.drag_reorder_handle')}
                      data-testid={`session-drag-handle-${s.id}`}
                      className="anix-bots-roster-grip"
                      style={{ touchAction: 'none' }}
                      onPointerDown={(e) => startRosterDrag(e, orderKey, { fromHandle: true })}
                      onClick={(e) => e.stopPropagation()}
                    >
                      <GripVertical size={isMobile ? 15 : 13} strokeWidth={1.8} />
                    </span>
                  )}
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
                  ref={(el) => {
                    if (el) {
                      rosterRowRefs.current.set(orderKey, el);
                    } else {
                      rosterRowRefs.current.delete(orderKey);
                    }
                  }}
                  data-conv-id={conv.id}
                  data-conv-plugin={convItem.pluginId}
                  data-bot-order-key={orderKey}
                  data-testid={`plugin-conv-row-${conv.id}`}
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
                  {canReorderRoster && (
                    <span
                      role="button"
                      tabIndex={-1}
                      aria-label={t('bots.drag_reorder_handle')}
                      title={t('bots.drag_reorder_handle')}
                      data-testid={`conv-drag-handle-${conv.id}`}
                      className="anix-bots-roster-grip"
                      style={{ touchAction: 'none' }}
                      onPointerDown={(e) => startRosterDrag(e, orderKey, { fromHandle: true })}
                      onClick={(e) => e.stopPropagation()}
                    >
                      <GripVertical size={isMobile ? 15 : 13} strokeWidth={1.8} />
                    </span>
                  )}
                </div>
              );
            }

            const entry = unified.bot;
            const item = entry.item;
            const active =
              activeView === 'bots' &&
              botEntryMatches(entry, selectedBotId, effectiveBotNodeId);
            const isPinned = pinnedNavIds.has(botNavId(item.bot.id, entry.hostNodeId));
            const showNodeTag =
              distinctVisibleNodeCount > 1 && rosterNodeFilter === null && !entry.isLocal;
            const unreadCount = item.unread_count ?? 0;
            const pendingReqs = item.pending_requests ?? 0;
            const lastTime = item.last_message_at ? fmtRelativeTime(item.last_message_at) : '';
            const previewText = item.last_message_preview?.trim() || '';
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
                {!isMobile && (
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
                )}
              </div>
            );
          })
        )}

        {/* Minimal bottom paginated section for dormant historical sessions (>24h idle & read) */}
        {visibleOlderSessions.length > 0 && (
          <div className="anix-im-older-section" data-testid="im-older-conversations-section">
            <button
              type="button"
              className={`anix-im-older-toggle${olderExpanded ? ' is-open' : ''}`}
              data-testid="im-older-conversations-toggle"
              aria-expanded={olderExpanded}
              onClick={() => setOlderExpanded((v) => !v)}
            >
              <span className="anix-im-older-toggle-left">
                {olderExpanded ? <ChevronDown size={12.5} /> : <ChevronRight size={12.5} />}
                <span>{t('conv.older_section')}</span>
                <span className="anix-im-older-count">({visibleOlderSessions.length})</span>
              </span>
              {olderUnreadCount > 0 && (
                <span
                  className="anix-im-older-badge"
                  data-testid="im-older-unread-badge"
                >
                  {olderUnreadCount > 99 ? '99+' : olderUnreadCount}
                </span>
              )}
            </button>

            {olderExpanded && (
              <div className="anix-im-older-list" data-testid="im-older-conversations-list">
                {pagedOlderSessions.map((entry) => {
                  const s = entry.session;
                  const title = cleanSessionTitle(s.title || s.id);
                  const folder = folderBaseName(s.cwd);
                  const subtitle = folder ? `${entry.nodeId} · ${folder}` : entry.nodeId;
                  return (
                    <button
                      key={`${entry.nodeId}:${s.id}`}
                      type="button"
                      data-testid={`im-older-session-${s.id}`}
                      className="anix-im-older-row"
                      onClick={() => onSelectSession(entry.hostNodeId, s.id)}
                    >
                      <span className="anix-im-older-ico">
                        <MessageSquare size={13} strokeWidth={1.75} />
                      </span>
                      <span className="anix-im-older-copy">
                        <span className="anix-im-older-top">
                          <span className="anix-im-older-title">{title}</span>
                          <span className="anix-im-older-time">
                            {fmtRelativeTime(s.updated_at)}
                          </span>
                        </span>
                        <span className="anix-im-older-sub" title={s.cwd || entry.nodeId}>
                          {subtitle}
                        </span>
                      </span>
                    </button>
                  );
                })}
                {remainingOlderCount > 0 && (
                  <button
                    type="button"
                    className="anix-im-older-more"
                    data-testid="im-older-show-more"
                    onClick={() =>
                      setOlderVisibleLimit((n) => n + OLDER_CONVERSATIONS_PAGE_SIZE)
                    }
                  >
                    {t('conv.older_show_more', {
                      count: Math.min(OLDER_CONVERSATIONS_PAGE_SIZE, remainingOlderCount),
                    })}
                  </button>
                )}
              </div>
            )}
          </div>
        )}
      </div>
    </aside>
  );
}
