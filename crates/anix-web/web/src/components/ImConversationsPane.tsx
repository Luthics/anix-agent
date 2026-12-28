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
  pluginConvSelectionKey,
  type PluginConversationItem,
} from '../lib/conversationBus';
import { cleanSessionTitle, fmtRelativeTime, folderBaseName } from '../lib/format';
import { useI18n } from '../lib/i18n';
import { countTempSessionUnread } from '../lib/mobileNav';
import { botNavId } from '../lib/sidebarNav';
import type { GlobalMeshNode } from '../types';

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
  /** Human-initiated temporary sessions strictly filtered by `filterHumanTempSessions`. */
  tempSessions: readonly ClusterSessionEntry[];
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
  onSelectTempSession: (hostNodeId: string | null, sessionId: string) => void;
  onRefresh: () => void;
  onOpenCreateBot: (defaultHostNodeId?: string | null) => void;
  onOpenNewTempSession: (defaultHostNodeId?: string | null) => void;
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
  tempSessions,
  activeView,
  selectedBotId,
  selectedBotNodeId,
  selectedPluginConv = null,
  activeSessionId,
  activeSessionNodeId,
  switchingSessionId,
  onSelectBot,
  onSelectPluginConversation,
  onSelectTempSession,
  onRefresh,
  onOpenCreateBot,
  onOpenNewTempSession,
  onSwitchToDirectoryView,
  pinnedNavIds,
  onTogglePinBot,
}: ImConversationsPaneProps) {
  const { t } = useI18n();
  const [rosterNodeFilter, setRosterNodeFilter] = useState<string | null>(null);
  const [newMenuOpen, setNewMenuOpen] = useState(false);
  const newMenuRef = useRef<HTMLDivElement | null>(null);

  // Option A: bottom collapsible "Temporary chats (N)" starts collapsed by default,
  // and expands automatically whenever the user opens a temporary session.
  const [tempExpanded, setTempExpanded] = useState<boolean>(false);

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

  const allUnifiedRoster = useMemo(
    () => mergeUnifiedConversationsRoster(bots, pluginConversations, customOrder, localGatewayId),
    [bots, pluginConversations, customOrder, localGatewayId],
  );

  const visibleUnifiedRoster = useMemo(
    () =>
      mergeUnifiedConversationsRoster(
        visibleBots,
        visiblePluginConvs,
        customOrder,
        localGatewayId,
      ),
    [visibleBots, visiblePluginConvs, customOrder, localGatewayId],
  );

  const distinctVisibleNodeCount = useMemo(
    () => new Set(visibleBots.map((e) => e.nodeId)).size,
    [visibleBots],
  );

  const visibleTempSessions = useMemo(() => {
    if (!rosterNodeFilter) return tempSessions;
    return tempSessions.filter((e) => e.nodeId === rosterNodeFilter);
  }, [tempSessions, rosterNodeFilter]);

  const activeTempSessionId = activeView === 'chat' ? (switchingSessionId ?? activeSessionId) : null;
  const activeTempKey = useMemo(() => {
    if (!activeTempSessionId) return null;
    const match = visibleTempSessions.find(
      (e) => e.session.id === activeTempSessionId && e.hostNodeId === activeSessionNodeId,
    );
    return match ? `${match.nodeId}:${match.session.id}` : null;
  }, [activeTempSessionId, activeSessionNodeId, visibleTempSessions]);

  const lastAutoExpandedTempKeyRef = useRef<string | null>(null);
  useEffect(() => {
    if (activeTempKey && activeTempKey !== lastAutoExpandedTempKeyRef.current) {
      lastAutoExpandedTempKeyRef.current = activeTempKey;
      setTempExpanded(true);
    } else if (!activeTempKey) {
      lastAutoExpandedTempKeyRef.current = null;
    }
  }, [activeTempKey]);

  const tempUnreadCount = useMemo(
    () =>
      countTempSessionUnread(
        visibleTempSessions,
        activeView === 'chat'
          ? {
              hostNodeId: activeSessionNodeId,
              sessionId: activeTempSessionId,
              localGatewayId,
            }
          : undefined,
      ),
    [visibleTempSessions, activeView, activeSessionNodeId, activeTempSessionId, localGatewayId],
  );

  const tempHasBusy = useMemo(
    () => visibleTempSessions.some((e) => Boolean(e.session.is_busy)),
    [visibleTempSessions],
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
                  data-testid="conv-new-temp"
                  className="anix-im-new-item"
                  onClick={() => {
                    setNewMenuOpen(false);
                    onOpenNewTempSession(targetCreateHostNode);
                  }}
                >
                  <SquarePen size={14} strokeWidth={1.8} />
                  <span>{t('conv.new_temp_chat')}</span>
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

        {/* Option A: Subtle collapsible bottom section for human-initiated temporary chats */}
        <div className="anix-im-temp-section" data-testid="im-temp-chats-section">
          <button
            type="button"
            className={`anix-im-temp-toggle${tempExpanded ? ' is-open' : ''}`}
            data-testid="im-temp-chats-toggle"
            aria-expanded={tempExpanded}
            onClick={() => setTempExpanded((v) => !v)}
          >
            <span className="anix-im-temp-toggle-left">
              {tempExpanded ? <ChevronDown size={12.5} /> : <ChevronRight size={12.5} />}
              <span>{t('conv.temp_section')}</span>
              <span className="anix-im-temp-count">({visibleTempSessions.length})</span>
            </span>
            {tempUnreadCount > 0 ? (
              <span
                className="anix-im-temp-unread-badge"
                data-testid="im-temp-unread-badge"
              >
                {tempUnreadCount > 99 ? '99+' : tempUnreadCount}
              </span>
            ) : !tempExpanded && tempHasBusy ? (
              <span className="anix-im-temp-indicator is-busy" aria-hidden="true" />
            ) : null}
          </button>

          {tempExpanded && (
            <div className="anix-im-temp-list" data-testid="im-temp-chats-list">
              {visibleTempSessions.length === 0 ? (
                <div className="anix-im-temp-empty">{t('conv.temp_empty')}</div>
              ) : (
                visibleTempSessions.map((entry) => {
                  const s = entry.session;
                  const isSelected =
                    activeView === 'chat' &&
                    entry.hostNodeId === activeSessionNodeId &&
                    (s.id === activeSessionId || s.id === switchingSessionId);
                  const isUnread = Boolean(
                    s.has_pending_approval || s.has_pending_elicitation || s.has_unread,
                  );
                  const title = cleanSessionTitle(s.title || s.id);
                  const folder = folderBaseName(s.cwd);
                  const subtitle = folder ? `${entry.nodeId} · ${folder}` : entry.nodeId;
                  return (
                    <button
                      key={`${entry.nodeId}:${s.id}`}
                      type="button"
                      data-testid={`im-temp-session-${s.id}`}
                      className={`anix-im-temp-row${isSelected ? ' active' : ''}${isUnread ? ' has-unread' : ''}`}
                      onClick={() => onSelectTempSession(entry.hostNodeId, s.id)}
                    >
                      <span className="anix-im-temp-ico">
                        <MessageSquare size={13.5} strokeWidth={1.75} />
                        {s.is_busy ? (
                          <span className="anix-im-temp-dot is-busy" aria-hidden="true" />
                        ) : isUnread ? (
                          <span className="anix-im-temp-dot is-unread" aria-hidden="true" />
                        ) : null}
                      </span>
                      <span className="anix-im-temp-copy">
                        <span className="anix-im-temp-top">
                          <span className="anix-im-temp-title">{title}</span>
                          <span className="anix-im-temp-time">
                            {fmtRelativeTime(s.updated_at)}
                          </span>
                        </span>
                        <span className="anix-im-temp-sub" title={s.cwd || entry.nodeId}>
                          {subtitle}
                        </span>
                      </span>
                    </button>
                  );
                })
              )}
            </div>
          )}
        </div>
      </div>
    </aside>
  );
}
