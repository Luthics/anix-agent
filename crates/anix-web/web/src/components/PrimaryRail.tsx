import { useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import {
  Activity,
  BarChart3,
  Bell,
  Bot,
  CalendarClock,
  Cpu,
  KeyRound,
  LayoutGrid,
  MessageSquare,
  Moon,
  Network,
  Palette,
  Pin,
  PinOff,
  Puzzle,
  RotateCcw,
  Search,
  Settings,
  ShieldCheck,
  SlidersHorizontal,
  Sun,
  Workflow,
  X,
} from 'lucide-react';
import { useI18n } from '../lib/i18n';
import { renderPluginIcon } from '../lib/pluginIcon';
import {
  pinnableNavIdForRecent,
  selectVisibleRecentDockItems,
  type RecentDockItem,
} from '../lib/recentDock';
import {
  formatCtrlDigitShortcut,
  reorderPinnedSidebarNav,
  resolveSidebarNav,
  togglePinSidebarNav,
  type SettingsNavView,
  type SidebarNavItem,
} from '../lib/sidebarNav';
import type { SettingsTab } from './SettingsModal';
import type { ThemePref } from '../hooks/useTheme';
import type { BotListItemDto, InstalledPluginDto, PluginBadgeDto } from '../types';

export interface PrimaryRailProps {
  activeView: 'chat' | 'bots' | 'schedules' | 'hive' | 'workflows' | 'tasks' | 'usage' | 'plugin';
  activeBotId: string | null;
  activePluginId: string | null;
  activePluginMenuId: string | null;
  activeSettingsSection: SettingsNavView | null;
  chatPaneCollapsed: boolean;
  onToggleChatPane: () => void;
  onChangeView: (view: 'chat' | 'bots' | 'schedules' | 'hive' | 'workflows' | 'tasks' | 'usage') => void;
  onSelectBot: (botId: string) => void;
  onSelectPlugin: (pluginId: string, menuId?: string | null, subpath?: string | null) => void;
  onOpenSettings: (tab?: SettingsTab) => void;
  onOpenSecurity: () => void;
  onOpenCommandPalette: () => void;
  onOpenInbox: () => void;
  inboxUnreadCount: number;
  chatUnreadCount: number;
  hiveOnlineCount: number;
  hiveTotalCount: number;
  activeWorkflowCount: number;
  activeTasksCount: number;
  bots: BotListItemDto[];
  installedPlugins: InstalledPluginDto[];
  pluginBadges: Record<string, PluginBadgeDto>;
  hostDefaultPinnedNav: string[] | null;
  savedPinnedNavIds: string[] | null;
  onChangePinnedNavIds: (ids: string[] | null) => void;
  recentItems: RecentDockItem[];
  onActivateRecent: (item: RecentDockItem) => void;
  onDismissRecent: (id: string) => void;
  themePref: ThemePref;
  onChangeTheme: (pref: ThemePref) => void;
}

function shortRailLabel(label: string): string {
  const clean = label.trim();
  if (!clean) return '';
  // Keep compact 2-4 CJK or up to 7 ASCII chars for clean 62px Lark rail captions
  const hasCjk = /[\u4e00-\u9fff]/.test(clean);
  const max = hasCjk ? 4 : 7;
  return clean.length > max ? `${clean.slice(0, max - 1)}…` : clean;
}

export function PrimaryRail({
  activeView,
  activeBotId,
  activePluginId,
  activePluginMenuId,
  activeSettingsSection,
  chatPaneCollapsed,
  onToggleChatPane,
  onChangeView,
  onSelectBot,
  onSelectPlugin,
  onOpenSettings,
  onOpenSecurity,
  onOpenCommandPalette,
  onOpenInbox,
  inboxUnreadCount,
  chatUnreadCount,
  hiveOnlineCount,
  hiveTotalCount,
  activeWorkflowCount,
  activeTasksCount,
  bots,
  installedPlugins,
  pluginBadges,
  hostDefaultPinnedNav,
  savedPinnedNavIds,
  onChangePinnedNavIds,
  recentItems,
  onActivateRecent,
  onDismissRecent,
  themePref,
  onChangeTheme,
}: PrimaryRailProps) {
  const { t } = useI18n();
  const [moreOpen, setMoreOpen] = useState(false);
  const [draggingId, setDraggingId] = useState<string | null>(null);
  const [dropTarget, setDropTarget] = useState<{ id: string; position: 'before' | 'after' } | null>(
    null,
  );
  const moreRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!moreOpen) return;
    const onDocClick = (e: MouseEvent) => {
      if (moreRef.current && !moreRef.current.contains(e.target as Node)) {
        setMoreOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMoreOpen(false);
    };
    document.addEventListener('mousedown', onDocClick);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDocClick);
      document.removeEventListener('keydown', onKey);
    };
  }, [moreOpen]);

  const resolvedNav = useMemo(
    () => resolveSidebarNav(installedPlugins, savedPinnedNavIds, hostDefaultPinnedNav, bots),
    [installedPlugins, savedPinnedNavIds, hostDefaultPinnedNav, bots],
  );

  const pinnedIdSet = useMemo(
    () => new Set(resolvedNav.pinned.map((i) => i.id)),
    [resolvedNav.pinned],
  );

  const visibleRecent = useMemo(
    () => selectVisibleRecentDockItems(recentItems, pinnedIdSet, 5),
    [recentItems, pinnedIdSet],
  );

  const totalPendingBotRequests = useMemo(
    () => bots.reduce((acc, b) => acc + (b.pending_requests ?? 0), 0),
    [bots],
  );

  const handleTogglePin = (navId: string) => {
    const next = togglePinSidebarNav(
      installedPlugins,
      savedPinnedNavIds,
      navId,
      hostDefaultPinnedNav,
    );
    onChangePinnedNavIds(next);
  };

  const handleDrop = (targetId: string, position: 'before' | 'after') => {
    if (!draggingId || draggingId === targetId) return;
    const next = reorderPinnedSidebarNav(
      installedPlugins,
      savedPinnedNavIds,
      draggingId,
      targetId,
      position,
      hostDefaultPinnedNav,
    );
    onChangePinnedNavIds(next);
    setDraggingId(null);
    setDropTarget(null);
  };

  const describeNavItem = (item: SidebarNavItem, shortcutDigit: number | null) => {
    const sc = formatCtrlDigitShortcut(shortcutDigit);
    const withSc = (tip: string) => (sc ? `${tip} (${sc})` : tip);

    if (item.kind === 'bot') {
      return {
        label: item.name,
        shortLabel: shortRailLabel(item.name),
        title: withSc(`${item.name} (@${item.botId})`),
        icon: <Bot size={18} strokeWidth={1.75} />,
        isActive: activeView === 'bots' && activeBotId === item.botId,
        badge: item.pendingRequests > 0 ? String(item.pendingRequests) : null,
        badgeTone: item.pendingRequests > 0 ? 'warn' : null,
        statusDot: item.state,
        onActivate: () => onSelectBot(item.botId),
      };
    }

    if (item.kind === 'plugin') {
      const badge = pluginBadges[item.id] ?? pluginBadges[`plugin:${item.pluginId}`] ?? null;
      const badgeText =
        badge?.label?.trim() ||
        (typeof badge?.count === 'number' && badge.count > 0
          ? badge.count > 99
            ? '99+'
            : String(badge.count)
          : null);
      return {
        label: item.label,
        shortLabel: shortRailLabel(item.label),
        title: withSc(item.description ? `${item.label} — ${item.description}` : item.label),
        icon: renderPluginIcon(item.icon, 18),
        isActive:
          activeView === 'plugin' &&
          activePluginId === item.pluginId &&
          (item.menuId ? activePluginMenuId === item.menuId : true),
        badge: badgeText,
        badgeTone: badge?.tone ?? (badgeText ? 'accent' : null),
        statusDot: badge?.dot && !badgeText ? 'awake' : null,
        onActivate: () => onSelectPlugin(item.pluginId, item.menuId),
      };
    }

    if (item.kind === 'settings') {
      const map: Record<SettingsNavView, { label: string; tip: string; icon: ReactNode; open: () => void }> = {
        display: {
          label: t('settings.tab_display'),
          tip: t('settings.sub_display'),
          icon: <Palette size={18} strokeWidth={1.75} />,
          open: () => onOpenSettings('display'),
        },
        plugins: {
          label: t('settings.tab_plugins'),
          tip: t('settings.sub_plugins'),
          icon: <Puzzle size={18} strokeWidth={1.75} />,
          open: () => onOpenSettings('plugins'),
        },
        providers: {
          label: t('settings.tab_providers'),
          tip: t('settings.sub_providers'),
          icon: <KeyRound size={18} strokeWidth={1.75} />,
          open: () => onOpenSettings('providers'),
        },
        anix: {
          label: t('settings.tab_anix'),
          tip: t('settings.sub_anix'),
          icon: <Cpu size={18} strokeWidth={1.75} />,
          open: () => onOpenSettings('anix'),
        },
        agent: {
          label: t('settings.tab_agent'),
          tip: t('settings.sub_agent'),
          icon: <SlidersHorizontal size={18} strokeWidth={1.75} />,
          open: () => onOpenSettings('agent'),
        },
        cluster: {
          label: t('settings.tab_hive'),
          tip: t('settings.sub_cluster'),
          icon: <Network size={18} strokeWidth={1.75} />,
          open: () => onOpenSettings('cluster'),
        },
        security: {
          label: t('sidebar.security_label'),
          tip: t('header.security_tip'),
          icon: <ShieldCheck size={18} strokeWidth={1.75} />,
          open: () => onOpenSecurity(),
        },
      };
      const sm = map[item.section];
      return {
        label: sm.label,
        shortLabel: shortRailLabel(sm.label),
        title: withSc(sm.tip),
        icon: sm.icon,
        isActive: activeSettingsSection === item.section,
        badge: null,
        badgeTone: null,
        statusDot: null,
        onActivate: sm.open,
      };
    }

    switch (item.view) {
      case 'bots':
        return {
          label: t('nav.bots'),
          shortLabel: shortRailLabel(t('nav.bots')),
          title: withSc(t('sidebar.bots_tip')),
          icon: <Bot size={18} strokeWidth={1.75} />,
          isActive: activeView === 'bots' && !pinnedIdSet.has(`bot:${activeBotId ?? ''}`),
          badge: totalPendingBotRequests > 0 ? String(totalPendingBotRequests) : null,
          badgeTone: totalPendingBotRequests > 0 ? 'warn' : null,
          statusDot: null,
          onActivate: () => onChangeView('bots'),
        };
      case 'schedules':
        return {
          label: t('nav.schedules'),
          shortLabel: shortRailLabel(t('nav.schedules')),
          title: withSc(t('sidebar.schedules_tip')),
          icon: <CalendarClock size={18} strokeWidth={1.75} />,
          isActive: activeView === 'schedules',
          badge: null,
          badgeTone: null,
          statusDot: null,
          onActivate: () => onChangeView('schedules'),
        };
      case 'hive':
        return {
          label: t('nav.hive'),
          shortLabel: shortRailLabel(t('nav.hive')),
          title: withSc(t('sidebar.hive_topology_tip', { count: hiveOnlineCount })),
          icon: <Network size={18} strokeWidth={1.75} />,
          isActive: activeView === 'hive',
          badge: hiveTotalCount > 1 ? String(hiveOnlineCount) : null,
          badgeTone: null,
          statusDot: null,
          onActivate: () => onChangeView('hive'),
        };
      case 'tasks':
        return {
          label: t('nav.tasks'),
          shortLabel: shortRailLabel(t('nav.tasks')),
          title: withSc(t('sidebar.tasks_tip')),
          icon: <Activity size={18} strokeWidth={1.75} />,
          isActive: activeView === 'tasks',
          badge: activeTasksCount > 0 ? String(activeTasksCount) : null,
          badgeTone: activeTasksCount > 0 ? 'accent' : null,
          statusDot: null,
          onActivate: () => onChangeView('tasks'),
        };
      case 'workflows':
        return {
          label: t('nav.workflows'),
          shortLabel: shortRailLabel(t('nav.workflows')),
          title: withSc(t('sidebar.workflows_tip')),
          icon: <Workflow size={18} strokeWidth={1.75} />,
          isActive: activeView === 'workflows',
          badge: activeWorkflowCount > 0 ? String(activeWorkflowCount) : null,
          badgeTone: activeWorkflowCount > 0 ? 'accent' : null,
          statusDot: null,
          onActivate: () => onChangeView('workflows'),
        };
      case 'usage':
        return {
          label: t('nav.usage'),
          shortLabel: shortRailLabel(t('nav.usage')),
          title: withSc(t('sidebar.usage_analytics_tip')),
          icon: <BarChart3 size={18} strokeWidth={1.75} />,
          isActive: activeView === 'usage',
          badge: null,
          badgeTone: null,
          statusDot: null,
          onActivate: () => onChangeView('usage'),
        };
    }
  };

  const renderRecentIcon = (item: RecentDockItem) => {
    switch (item.kind) {
      case 'bot':
        return <Bot size={15} strokeWidth={1.8} />;
      case 'session':
        return <MessageSquare size={15} strokeWidth={1.8} />;
      case 'plugin':
        return renderPluginIcon(item.icon, 15);
      case 'settings':
        return <Settings size={15} strokeWidth={1.8} />;
      case 'core':
        if (item.view === 'hive') return <Network size={15} strokeWidth={1.8} />;
        if (item.view === 'schedules') return <CalendarClock size={15} strokeWidth={1.8} />;
        if (item.view === 'tasks') return <Activity size={15} strokeWidth={1.8} />;
        if (item.view === 'workflows') return <Workflow size={15} strokeWidth={1.8} />;
        if (item.view === 'usage') return <BarChart3 size={15} strokeWidth={1.8} />;
        return <Bot size={15} strokeWidth={1.8} />;
    }
  };

  const isDark =
    themePref === 'dark' ||
    (themePref === 'system' &&
      typeof document !== 'undefined' &&
      document.body.hasAttribute('data-anix-dark'));

  return (
    <aside className="anix-lark-rail" aria-label={t('rail.primary_nav_aria')}>
      {/* Brand mark */}
      <button
        type="button"
        className="anix-lark-brand"
        title="Anix"
        onClick={() => {
          if (activeView === 'chat') onToggleChatPane();
          else onChangeView('chat');
        }}
      >
        <span className="anix-lark-brand-badge">A</span>
      </button>

      {/* Primary Pinned Navigation */}
      <nav className="anix-lark-nav">
        {/* Fixed Chat Workbench item (Ctrl+1) */}
        <div className="anix-lark-item-wrap">
          <button
            type="button"
            className={`anix-lark-btn${activeView === 'chat' ? ' active' : ''}`}
            title={
              activeView === 'chat'
                ? chatPaneCollapsed
                  ? `${t('rail.expand_sessions')} (Ctrl+1)`
                  : `${t('rail.collapse_sessions')} (Ctrl+1)`
                : `${t('rail.chat_label')} (Ctrl+1)`
            }
            onClick={() => {
              if (activeView === 'chat') onToggleChatPane();
              else onChangeView('chat');
            }}
          >
            <span className="anix-lark-btn-ico">
              <MessageSquare size={18} strokeWidth={1.75} />
              {chatUnreadCount > 0 && (
                <span className="anix-lark-badge accent">
                  {chatUnreadCount > 99 ? '99+' : chatUnreadCount}
                </span>
              )}
            </span>
            <span className="anix-lark-btn-label">{t('rail.chat_label')}</span>
          </button>
        </div>

        {/* User-ordered pinned items (Core, Bots, Plugins, Settings) */}
        {resolvedNav.pinned.map((item, idx) => {
          const digit = idx < 8 ? idx + 2 : null;
          const meta = describeNavItem(item, digit);
          const isDropBefore = dropTarget?.id === item.id && dropTarget.position === 'before';
          const isDropAfter = dropTarget?.id === item.id && dropTarget.position === 'after';
          return (
            <div
              key={item.id}
              className={`anix-lark-item-wrap${draggingId === item.id ? ' is-dragging' : ''}${isDropBefore ? ' drop-before' : ''}${isDropAfter ? ' drop-after' : ''}`}
              draggable
              onDragStart={(e) => {
                setDraggingId(item.id);
                e.dataTransfer.effectAllowed = 'move';
                e.dataTransfer.setData('text/plain', item.id);
              }}
              onDragOver={(e) => {
                if (!draggingId || draggingId === item.id) return;
                e.preventDefault();
                const rect = e.currentTarget.getBoundingClientRect();
                const pos: 'before' | 'after' =
                  e.clientY < rect.top + rect.height / 2 ? 'before' : 'after';
                setDropTarget((prev) =>
                  prev && prev.id === item.id && prev.position === pos
                    ? prev
                    : { id: item.id, position: pos },
                );
              }}
              onDragLeave={(e) => {
                if (e.currentTarget.contains(e.relatedTarget as Node | null)) return;
                setDropTarget((prev) => (prev?.id === item.id ? null : prev));
              }}
              onDrop={(e) => {
                e.preventDefault();
                const rect = e.currentTarget.getBoundingClientRect();
                const pos: 'before' | 'after' =
                  e.clientY < rect.top + rect.height / 2 ? 'before' : 'after';
                handleDrop(item.id, pos);
              }}
              onDragEnd={() => {
                setDraggingId(null);
                setDropTarget(null);
              }}
            >
              <button
                type="button"
                className={`anix-lark-btn${meta.isActive ? ' active' : ''}`}
                title={meta.title}
                onClick={meta.onActivate}
              >
                <span className="anix-lark-btn-ico">
                  {meta.icon}
                  {meta.badge ? (
                    <span className={`anix-lark-badge${meta.badgeTone ? ` ${meta.badgeTone}` : ''}`}>
                      {meta.badge}
                    </span>
                  ) : meta.statusDot ? (
                    <span className={`anix-lark-status-dot ${meta.statusDot}`} />
                  ) : null}
                </span>
                <span className="anix-lark-btn-label">{meta.shortLabel}</span>
              </button>
              <button
                type="button"
                className="anix-lark-unpin-btn"
                title={
                  item.kind === 'settings'
                    ? t('settings.unpin_from_sidebar')
                    : t('sidebar.nav_unpin')
                }
                onClick={(e) => {
                  e.stopPropagation();
                  handleTogglePin(item.id);
                }}
              >
                <PinOff size={10} />
              </button>
            </div>
          );
        })}

        {/* More Popover */}
        <div className="anix-lark-item-wrap" ref={moreRef}>
          <button
            type="button"
            className={`anix-lark-btn${moreOpen ? ' active' : ''}`}
            title={t('sidebar.more_nav')}
            aria-expanded={moreOpen}
            onClick={() => setMoreOpen((v) => !v)}
          >
            <span className="anix-lark-btn-ico">
              <LayoutGrid size={17} strokeWidth={1.75} />
            </span>
            <span className="anix-lark-btn-label">{t('sidebar.more_nav')}</span>
          </button>

          {moreOpen && (
            <div className="anix-lark-more-pop" role="menu">
              {resolvedNav.overflow.map((item) => {
                const meta = describeNavItem(item, null);
                return (
                  <div key={item.id} className="anix-sidebar-pop-nav-row">
                    <button
                      type="button"
                      role="menuitem"
                      className={`anix-sidebar-pop-item${meta.isActive ? ' active' : ''}`}
                      onClick={() => {
                        setMoreOpen(false);
                        meta.onActivate();
                      }}
                    >
                      <span className="anix-nav-row-ico">{meta.icon}</span>
                      <span style={{ flex: 1, minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis' }}>
                        {meta.label}
                      </span>
                    </button>
                    <button
                      type="button"
                      className="anix-sidebar-pop-pin"
                      title={t('sidebar.nav_pin')}
                      onClick={(e) => {
                        e.stopPropagation();
                        handleTogglePin(item.id);
                      }}
                    >
                      <Pin size={12} />
                    </button>
                  </div>
                );
              })}

              {resolvedNav.overflow.length > 0 && <div className="anix-sidebar-pop-sep" />}

              <button
                type="button"
                role="menuitem"
                className="anix-sidebar-pop-item"
                onClick={() => {
                  setMoreOpen(false);
                  onOpenSettings('display');
                }}
              >
                <Settings size={14} />
                <span>{t('sidebar.more_open_settings')}</span>
              </button>

              {resolvedNav.isCustomized && (
                <button
                  type="button"
                  role="menuitem"
                  className="anix-sidebar-pop-item"
                  onClick={() => {
                    setMoreOpen(false);
                    onChangePinnedNavIds(null);
                  }}
                >
                  <RotateCcw size={14} />
                  <span>{t('sidebar.nav_reset')}</span>
                </button>
              )}
            </div>
          )}
        </div>
      </nav>

      {/* Lower Dynamic Recent Dock (any clickable item: Bot, Session, Plugin, Settings) */}
      {visibleRecent.length > 0 && (
        <div className="anix-lark-recent" aria-label={t('rail.recent_title')}>
          <div className="anix-lark-recent-sep" title={t('rail.recent_title')}>
            <span>{t('rail.recent_short')}</span>
          </div>
          {visibleRecent.map((item) => {
            const pinnableId = pinnableNavIdForRecent(item);
            const isActive =
              (item.kind === 'bot' && activeView === 'bots' && activeBotId === item.botId) ||
              (item.kind === 'plugin' &&
                activeView === 'plugin' &&
                activePluginId === item.pluginId &&
                (!item.menuId || activePluginMenuId === item.menuId));
            return (
              <div key={item.id} className="anix-lark-recent-wrap">
                <button
                  type="button"
                  className={`anix-lark-recent-btn${isActive ? ' active' : ''}`}
                  title={item.subtitle ? `${item.label} — ${item.subtitle}` : item.label}
                  onClick={() => onActivateRecent(item)}
                >
                  <span className="anix-lark-recent-ico">{renderRecentIcon(item)}</span>
                  <span className="anix-lark-recent-lbl">{shortRailLabel(item.label)}</span>
                </button>
                {pinnableId ? (
                  <button
                    type="button"
                    className="anix-lark-recent-act"
                    title={t('sidebar.nav_pin')}
                    onClick={(e) => {
                      e.stopPropagation();
                      handleTogglePin(pinnableId);
                    }}
                  >
                    <Pin size={9.5} />
                  </button>
                ) : (
                  <button
                    type="button"
                    className="anix-lark-recent-act"
                    title={t('common.close')}
                    onClick={(e) => {
                      e.stopPropagation();
                      onDismissRecent(item.id);
                    }}
                  >
                    <X size={9.5} />
                  </button>
                )}
              </div>
            );
          })}
        </div>
      )}

      {/* Bottom Utility Cluster */}
      <div className="anix-lark-footer">
        <button
          type="button"
          className="anix-lark-util-btn"
          title={`${t('header.search')} (⌘K)`}
          aria-label={t('header.search')}
          onClick={onOpenCommandPalette}
        >
          <Search size={16} strokeWidth={1.75} />
        </button>

        <button
          type="button"
          className="anix-lark-util-btn"
          title={t('header.notifications_label')}
          aria-label={t('header.notifications_label')}
          onClick={onOpenInbox}
        >
          <Bell size={16} strokeWidth={1.75} />
          {inboxUnreadCount > 0 && (
            <span className="anix-lark-badge danger">
              {inboxUnreadCount > 99 ? '99+' : inboxUnreadCount}
            </span>
          )}
        </button>

        <button
          type="button"
          className="anix-lark-util-btn"
          title={isDark ? t('sidebar.theme_light') : t('sidebar.theme_dark')}
          aria-label={isDark ? t('sidebar.theme_light') : t('sidebar.theme_dark')}
          onClick={() => onChangeTheme(isDark ? 'light' : 'dark')}
        >
          {isDark ? <Sun size={16} strokeWidth={1.75} /> : <Moon size={16} strokeWidth={1.75} />}
        </button>

        <button
          type="button"
          className={`anix-lark-util-btn${activeSettingsSection ? ' active' : ''}`}
          title={t('header.settings_tip')}
          aria-label={t('sidebar.settings_label')}
          onClick={() => onOpenSettings('display')}
        >
          <Settings size={16} strokeWidth={1.75} />
        </button>
      </div>
    </aside>
  );
}
