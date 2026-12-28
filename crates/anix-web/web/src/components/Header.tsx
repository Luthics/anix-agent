import { useEffect, useRef, useState } from 'react';
import {
  Activity,
  ArrowLeft,
  Bell,
  BellRing,
  Bot,
  Check,
  ChevronRight,
  FileDiff,
  Folder,
  GitBranch,
  GitFork,
  ListCollapse,
  Loader2,
  Mail,
  MoreHorizontal,
  Network,
  PanelRight,
  Search,
  Settings,
  ShieldCheck,
  WifiOff,
  Wrench,
} from 'lucide-react';
import type { WsStatus } from '../hooks/useWorkbench';
import { formatAcpSessionTitle } from '../lib/acpProfiles';
import { cleanSessionTitle, folderBaseName } from '../lib/format';
import { useI18n } from '../lib/i18n';
import { formatMobileBackBadge } from '../lib/mobileNav';
import type { SessionSnapshot } from '../types';

export type InspectorTab = 'tree' | 'diff' | 'info' | 'hive' | 'device';

interface HeaderProps {
  isHero: boolean;
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  /** Unread regular sessions count excluding the currently open session (shown on mobile `← N` button). */
  otherChatUnreadCount?: number;
  snapshot: SessionSnapshot | null;
  wsStatus: WsStatus;
  hasDeviceTools: boolean;
  isCompactMode: boolean;
  showDevControls: boolean;
  onToggleCompactMode: () => void;
  inspectorTab: InspectorTab | null;
  onToggleInspector: (tab: InspectorTab) => void;
  onFocusWorker: (workerId: string) => void;
  onRenameSession: (title: string) => void;
  onForkSession?: () => void;
  forkingSession?: boolean;
  /** If this session is the underlying session of a Bot, show a 1-click Back-to-Bot pill. */
  boundBot?: { id: string; name: string } | null;
  onOpenBoundBot?: (botId: string) => void;
  /** One-click Promote Session -> Always-On Bot (shown for regular persisted sessions). */
  onPromoteToBot?: () => void;
  isActiveUnread?: boolean;
  onMarkUnread?: () => void;
  isSessionWatched?: boolean;
  onToggleSessionWatch?: () => void;
  unreadNotifications: number;
  onOpenNotifications: () => void;
  onOpenSecurity: () => void;
  onOpenSettings: () => void;
  onOpenCommandPalette: () => void;
}

export function Header({
  isHero,
  isMobile,
  onOpenMobileMenu,
  otherChatUnreadCount = 0,
  snapshot,
  wsStatus,
  inspectorTab,
  hasDeviceTools,
  isCompactMode,
  showDevControls,
  onToggleCompactMode,
  onToggleInspector,
  onFocusWorker,
  onRenameSession,
  onForkSession,
  forkingSession = false,
  boundBot = null,
  onOpenBoundBot,
  onPromoteToBot,
  isActiveUnread = false,
  onMarkUnread,
  isSessionWatched = false,
  onToggleSessionWatch,
  unreadNotifications,
  onOpenNotifications,
  onOpenSecurity,
  onOpenSettings,
  onOpenCommandPalette,
}: HeaderProps) {
  const { t } = useI18n();
  const [editing, setEditing] = useState(false);
  const [draftTitle, setDraftTitle] = useState('');
  const [moreOpen, setMoreOpen] = useState(false);
  const moreRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    setEditing(false);
    setMoreOpen(false);
  }, [snapshot?.session_id]);

  useEffect(() => {
    if (!moreOpen) return;
    const onDown = (e: MouseEvent) => {
      if (moreRef.current && !moreRef.current.contains(e.target as Node)) {
        setMoreOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMoreOpen(false);
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [moreOpen]);

  const rawTitle = snapshot?.title || 'New session';
  const cleanTitle = cleanSessionTitle(rawTitle);
  const acpProfile =
    snapshot?.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;
  const anyWorkerBusy = Boolean(snapshot?.workers.some((w) => w.busy));
  const wsName = folderBaseName(snapshot?.cwd);

  const startEdit = () => {
    if (!snapshot) return;
    setDraftTitle(cleanTitle);
    setEditing(true);
  };

  const commitEdit = () => {
    setEditing(false);
    const trimmed = draftTitle.trim();
    if (!trimmed || !snapshot || trimmed === cleanTitle) return;
    const finalTitle = formatAcpSessionTitle(trimmed, acpProfile);
    onRenameSession(finalTitle);
  };

  const defaultInspectorTab: InspectorTab = showDevControls
    ? snapshot?.capabilities.supports_wal_tree
      ? 'tree'
      : 'diff'
    : hasDeviceTools
      ? 'device'
      : 'hive';

  const otherUnreadBadge = formatMobileBackBadge(otherChatUnreadCount);

  return (
    <header className={`anix-header${isHero ? ' blank' : ''}${moreOpen ? ' has-open-menu' : ''}`}>
      <div className="anix-crumbs">
        {isMobile && (
          <button
            type="button"
            data-testid="chat-mobile-back"
            className={`anix-mobile-back-btn${otherUnreadBadge ? ' has-badge' : ''}`}
            onClick={onOpenMobileMenu}
            aria-label={t('mobile.back')}
            title={t('mobile.back')}
          >
            <ArrowLeft size={18} />
            {otherUnreadBadge && (
              <span className="anix-mobile-back-count">{otherUnreadBadge}</span>
            )}
          </button>
        )}
        {!isHero && snapshot && (
          <>
            <span className="anix-crumb-ws" title={snapshot.cwd}>
              <Folder size={13} className="anix-crumb-ws-ico" />
              <span className="anix-crumb-ws-name">{wsName}</span>
            </span>
            <ChevronRight size={13} className="anix-crumb-sep" aria-hidden="true" />
            {editing ? (
              <input
                className="anix-crumb-input"
                value={draftTitle}
                autoFocus
                onChange={(e) => setDraftTitle(e.target.value)}
                onBlur={commitEdit}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') commitEdit();
                  if (e.key === 'Escape') setEditing(false);
                }}
              />
            ) : (
              <span
                className="anix-crumb-current"
                title={t('header.rename_tip')}
                onClick={startEdit}
              >
                {cleanTitle}
              </span>
            )}

            {acpProfile && showDevControls && (
              <span
                className={`anix-header-badge${anyWorkerBusy ? ' busy' : ''}`}
                title={snapshot.capabilities.external_session_id || `ACP ${acpProfile}`}
              >
                <span className="anix-header-badge-dot" aria-hidden="true" />
                <span>acp:{acpProfile}</span>
              </span>
            )}

            {snapshot.workers.length > 1 && (
              <div className="anix-worker-tabs">
                {snapshot.workers.map((w) => (
                  <button
                    key={w.worker_id}
                    type="button"
                    className={`anix-worker-tab${w.worker_id === snapshot.focused_worker ? ' active' : ''}`}
                    onClick={() => onFocusWorker(w.worker_id)}
                  >
                    {w.busy && <span className="anix-state-dot busy" />}
                    <span>{w.worker_id}</span>
                  </button>
                ))}
              </div>
            )}
          </>
        )}

        {wsStatus !== 'connected' && (
          <span className="anix-header-badge warn">
            <WifiOff size={11} />
            {wsStatus === 'connecting' ? t('header.connecting') : t('header.reconnecting')}
          </span>
        )}
      </div>

      {/* Ultra-quiet top-right matching ChatGPT Desktop: only Inspector + Overflow (Bell/Watch pop out only when active!) */}
      <div className="anix-header-utils">
        {!isHero && boundBot && onOpenBoundBot && (
          <button
            type="button"
            className="anix-btn subtle sm anix-back-to-bot-pill"
            onClick={() => onOpenBoundBot(boundBot.id)}
            title={t('bots.back_to_bot_tip')}
          >
            <ArrowLeft size={12.5} />
            <Bot size={13} />
            <span>{t('bots.back_to_bot')}</span>
          </button>
        )}

        {!isHero && snapshot && snapshot.persisted && isSessionWatched && onToggleSessionWatch && (
          <button
            type="button"
            className="anix-icon-btn active"
            onClick={onToggleSessionWatch}
            aria-pressed
            title={t('header.watch_notify_on_tip')}
          >
            <BellRing size={14.5} />
          </button>
        )}

        {unreadNotifications > 0 && (
          <button
            type="button"
            className="anix-icon-btn anix-bell-btn has-unread"
            onClick={onOpenNotifications}
            title={t('header.notifications_unread_tip', { count: unreadNotifications })}
          >
            <Bell size={15} />
            <span className="anix-bell-badge">
              {unreadNotifications > 9 ? '9+' : unreadNotifications}
            </span>
          </button>
        )}

        <button
          type="button"
          className={`anix-icon-btn${inspectorTab !== null ? ' active' : ' quiet'}`}
          onClick={() => onToggleInspector(inspectorTab ?? defaultInspectorTab)}
          title={
            isMobile
              ? showDevControls
                ? t('header.inspect_mobile_all')
                : t('header.inspect_mobile_hive')
              : t('header.toggle_inspector')
          }
        >
          <PanelRight size={isMobile ? 17 : 15} />
        </button>

        {!isMobile && !isHero && snapshot && snapshot.persisted && !boundBot && onPromoteToBot && (
          <button
            type="button"
            data-testid="header-promote-bot-btn"
            className="anix-btn subtle sm anix-bots-hdr-btn"
            title={t('header.promote_to_bot_tip')}
            onClick={onPromoteToBot}
          >
            <Bot size={13} />
            <span>{t('header.promote_to_bot')}</span>
          </button>
        )}

        <div className="anix-header-more-anchor" ref={moreRef}>
          <button
            type="button"
            className={`anix-icon-btn${moreOpen ? ' active' : ' quiet'}`}
            aria-expanded={moreOpen}
            aria-haspopup="menu"
            title={t('header.more_actions')}
            onClick={() => setMoreOpen((v) => !v)}
          >
            <MoreHorizontal size={15} />
          </button>

          {moreOpen && (
            <div className="anix-header-more-menu" role="menu">
              {!isHero && snapshot && snapshot.persisted && onToggleSessionWatch && (
                <button
                  type="button"
                  role="menuitem"
                  className={`anix-header-more-item${isSessionWatched ? ' active' : ''}`}
                  onClick={() => {
                    onToggleSessionWatch();
                    setMoreOpen(false);
                  }}
                >
                  <BellRing size={13.5} />
                  <span>{t('header.watch_notify_label')}</span>
                  {isSessionWatched && <Check size={13} className="anix-header-more-check" />}
                </button>
              )}

              {!isHero && snapshot && snapshot.persisted && onMarkUnread && (
                <button
                  type="button"
                  role="menuitem"
                  className="anix-header-more-item"
                  disabled={isActiveUnread}
                  onClick={() => {
                    onMarkUnread();
                    setMoreOpen(false);
                  }}
                >
                  <Mail size={13.5} />
                  <span>{t('header.mark_unread_label')}</span>
                </button>
              )}

              {!isHero && snapshot && snapshot.capabilities.supports_fork && onForkSession && (
                <button
                  type="button"
                  role="menuitem"
                  className="anix-header-more-item"
                  disabled={forkingSession}
                  onClick={() => {
                    onForkSession();
                    setMoreOpen(false);
                  }}
                >
                  {forkingSession ? (
                    <Loader2 size={13.5} className="anix-spin" />
                  ) : (
                    <GitFork size={13.5} />
                  )}
                  <span>{t('header.fork_session_label')}</span>
                </button>
              )}

              {!isHero && snapshot && snapshot.persisted && !boundBot && onPromoteToBot && (
                <button
                  type="button"
                  role="menuitem"
                  className="anix-header-more-item"
                  title={t('header.promote_to_bot_tip')}
                  onClick={() => {
                    onPromoteToBot();
                    setMoreOpen(false);
                  }}
                >
                  <Bot size={13.5} />
                  <span>{t('header.promote_to_bot')}</span>
                </button>
              )}

              <button
                type="button"
                role="menuitem"
                className={`anix-header-more-item${isCompactMode ? ' active' : ''}`}
                onClick={() => {
                  onToggleCompactMode();
                  setMoreOpen(false);
                }}
              >
                <ListCollapse size={13.5} />
                <span>{t('header.compact_mode_label')}</span>
                {isCompactMode && <Check size={13} className="anix-header-more-check" />}
              </button>

              <div className="anix-header-more-sep" />
              <div className="anix-header-more-label">{t('header.inspector_section')}</div>
              {hasDeviceTools && (
                <button
                  type="button"
                  role="menuitem"
                  className={`anix-header-more-item${inspectorTab === 'device' ? ' active' : ''}`}
                  onClick={() => {
                    onToggleInspector('device');
                    setMoreOpen(false);
                  }}
                >
                  <Wrench size={13.5} />
                  <span>{t('header.device_tools')}</span>
                </button>
              )}
              {snapshot?.capabilities.supports_wal_tree && (
                <button
                  type="button"
                  role="menuitem"
                  className={`anix-header-more-item${inspectorTab === 'tree' ? ' active' : ''}`}
                  onClick={() => {
                    onToggleInspector('tree');
                    setMoreOpen(false);
                  }}
                >
                  <GitBranch size={13.5} />
                  <span>{t('header.wal_tree')}</span>
                </button>
              )}
              <button
                type="button"
                role="menuitem"
                className={`anix-header-more-item${inspectorTab === 'diff' ? ' active' : ''}`}
                onClick={() => {
                  onToggleInspector('diff');
                  setMoreOpen(false);
                }}
              >
                <FileDiff size={13.5} />
                <span>{t('header.git_diff')}</span>
              </button>
              <button
                type="button"
                role="menuitem"
                className={`anix-header-more-item${inspectorTab === 'info' ? ' active' : ''}`}
                onClick={() => {
                  onToggleInspector('info');
                  setMoreOpen(false);
                }}
              >
                <Activity size={13.5} />
                <span>{t('header.telemetry')}</span>
              </button>
              <button
                type="button"
                role="menuitem"
                className={`anix-header-more-item${inspectorTab === 'hive' ? ' active' : ''}`}
                onClick={() => {
                  onToggleInspector('hive');
                  setMoreOpen(false);
                }}
              >
                <Network size={13.5} />
                <span>{t('header.hive_mesh')}</span>
              </button>

              <div className="anix-header-more-sep" />
              <button
                type="button"
                role="menuitem"
                className="anix-header-more-item"
                onClick={() => {
                  onOpenNotifications();
                  setMoreOpen(false);
                }}
              >
                <Bell size={13.5} />
                <span>{t('header.notifications_label')}</span>
                {unreadNotifications > 0 && (
                  <span className="anix-header-more-kbd">{unreadNotifications}</span>
                )}
              </button>
              <button
                type="button"
                role="menuitem"
                className="anix-header-more-item"
                onClick={() => {
                  onOpenCommandPalette();
                  setMoreOpen(false);
                }}
              >
                <Search size={13.5} />
                <span>{t('header.search')}</span>
                <kbd className="anix-header-more-kbd">⌘K</kbd>
              </button>
              <button
                type="button"
                role="menuitem"
                className="anix-header-more-item"
                onClick={() => {
                  onOpenSettings();
                  setMoreOpen(false);
                }}
              >
                <Settings size={13.5} />
                <span>{t('sidebar.settings_label')}</span>
              </button>
              <button
                type="button"
                role="menuitem"
                className="anix-header-more-item"
                onClick={() => {
                  onOpenSecurity();
                  setMoreOpen(false);
                }}
              >
                <ShieldCheck size={13.5} />
                <span>{t('sidebar.security_label')}</span>
              </button>
            </div>
          )}
        </div>
      </div>
    </header>
  );
}
