import { useEffect, useState } from 'react';
import {
  Activity,
  Bell,
  BellRing,
  ChevronRight,
  FileDiff,
  Folder,
  GitBranch,
  GitFork,
  ListCollapse,
  Loader2,
  Mail,
  Menu,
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
import type { SessionSnapshot } from '../types';

export type InspectorTab = 'tree' | 'diff' | 'info' | 'hive' | 'device';

interface HeaderProps {
  isHero: boolean;
  isMobile: boolean;
  onOpenMobileMenu: () => void;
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

  useEffect(() => {
    setEditing(false);
  }, [snapshot?.session_id]);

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

  return (
    <header className={`anix-header${isHero ? ' blank' : ''}`}>
      <div className="anix-crumbs">
        {isMobile && (
          <button
            type="button"
            className="anix-icon-btn anix-mobile-menu-btn"
            onClick={onOpenMobileMenu}
            aria-label="Open menu"
            title="Sessions & Views"
          >
            <Menu size={18} />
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

      <div className="anix-header-utils">
        {isMobile ? (
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onOpenCommandPalette}
            title={t('sidebar.command_palette_tip')}
            aria-label={t('sidebar.command_palette_tip')}
          >
            <Search size={15} />
          </button>
        ) : (
          <button
            type="button"
            className="anix-cmdk-trigger"
            onClick={onOpenCommandPalette}
            title={t('header.search_tip')}
          >
            <span className="anix-cmdk-trigger-left">
              <Search size={13} />
              <span>{t('header.search')}</span>
            </span>
            <kbd className="anix-cmdk-kbd">⌘K</kbd>
          </button>
        )}

        {!isMobile && <span className="anix-header-divider" aria-hidden="true" />}

        <div className="anix-header-group" role="group" aria-label="Cluster utilities">
          {!isHero && snapshot && snapshot.persisted && onToggleSessionWatch && (
            <button
              type="button"
              className={`anix-icon-btn${isSessionWatched ? ' active' : ''}`}
              onClick={onToggleSessionWatch}
              aria-pressed={isSessionWatched}
              title={
                isSessionWatched
                  ? t('header.watch_notify_on_tip')
                  : t('header.watch_notify_off_tip')
              }
            >
              <BellRing size={15} />
            </button>
          )}
          {!isHero && snapshot && snapshot.persisted && onMarkUnread && (
            <button
              type="button"
              className={`anix-icon-btn${isActiveUnread ? ' active' : ''}`}
              onClick={onMarkUnread}
              disabled={isActiveUnread}
              title={isActiveUnread ? t('header.already_unread_tip') : t('header.mark_unread_tip')}
            >
              <Mail size={15} />
            </button>
          )}
          {!isHero && snapshot && snapshot.capabilities.supports_fork && onForkSession && (
            <button
              type="button"
              className="anix-icon-btn"
              onClick={onForkSession}
              disabled={forkingSession}
              title={t('header.fork_session_tip')}
            >
              {forkingSession ? (
                <Loader2 size={15} className="anix-spin" />
              ) : (
                <GitFork size={15} />
              )}
            </button>
          )}
          <button
            type="button"
            className={`anix-icon-btn${isCompactMode ? ' active' : ''}`}
            onClick={onToggleCompactMode}
            aria-pressed={isCompactMode}
            title={isCompactMode ? t('header.compact_on_tip') : t('header.compact_off_tip')}
          >
            <ListCollapse size={15} />
          </button>
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onOpenSettings}
            title={t('header.settings_tip')}
          >
            <Settings size={15} />
          </button>
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onOpenSecurity}
            title={t('header.security_tip')}
          >
            <ShieldCheck size={15} />
          </button>
          <button
            type="button"
            className="anix-icon-btn anix-bell-btn"
            onClick={onOpenNotifications}
            title={
              unreadNotifications > 0
                ? t('header.notifications_unread_tip', { count: unreadNotifications })
                : t('header.notifications_tip')
            }
          >
            <Bell size={15} />
            {unreadNotifications > 0 && (
              <span className="anix-bell-badge">
                {unreadNotifications > 9 ? '9+' : unreadNotifications}
              </span>
            )}
          </button>
        </div>

        {!isMobile && <span className="anix-header-divider" aria-hidden="true" />}

        {!isMobile && (
          <div className="anix-inspector-rail" role="tablist" aria-label="Inspector views">
            {hasDeviceTools && (
              <button
                type="button"
                role="tab"
                aria-selected={inspectorTab === 'device'}
                className={`anix-inspector-rail-btn${inspectorTab === 'device' ? ' active' : ''}`}
                onClick={() => onToggleInspector('device')}
                title={t('header.device_tools')}
              >
                <Wrench size={14} />
              </button>
            )}
            {showDevControls && snapshot?.capabilities.supports_wal_tree && (
              <button
                type="button"
                role="tab"
                aria-selected={inspectorTab === 'tree'}
                className={`anix-inspector-rail-btn${inspectorTab === 'tree' ? ' active' : ''}`}
                onClick={() => onToggleInspector('tree')}
                title={t('header.wal_tree')}
              >
                <GitBranch size={14} />
              </button>
            )}
            {showDevControls && (
              <>
                <button
                  type="button"
                  role="tab"
                  aria-selected={inspectorTab === 'diff'}
                  className={`anix-inspector-rail-btn${inspectorTab === 'diff' ? ' active' : ''}`}
                  onClick={() => onToggleInspector('diff')}
                  title={t('header.git_diff')}
                >
                  <FileDiff size={14} />
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={inspectorTab === 'info'}
                  className={`anix-inspector-rail-btn${inspectorTab === 'info' ? ' active' : ''}`}
                  onClick={() => onToggleInspector('info')}
                  title={t('header.telemetry')}
                >
                  <Activity size={14} />
                </button>
              </>
            )}
            <button
              type="button"
              role="tab"
              aria-selected={inspectorTab === 'hive'}
              className={`anix-inspector-rail-btn${inspectorTab === 'hive' ? ' active' : ''}`}
              onClick={() => onToggleInspector('hive')}
              title={t('header.hive_mesh')}
            >
              <Network size={14} />
            </button>
          </div>
        )}

        <button
          type="button"
          className={`anix-icon-btn${inspectorTab !== null ? ' active' : ''}`}
          onClick={() =>
            onToggleInspector(
              inspectorTab ??
                (showDevControls
                  ? snapshot?.capabilities.supports_wal_tree
                    ? 'tree'
                    : 'diff'
                  : hasDeviceTools
                    ? 'device'
                    : 'hive'),
            )
          }
          title={
            isMobile
              ? showDevControls
                ? t('header.inspect_mobile_all')
                : t('header.inspect_mobile_hive')
              : t('header.toggle_inspector')
          }
        >
          <PanelRight size={isMobile ? 18 : 15} />
        </button>
      </div>
    </header>
  );
}
