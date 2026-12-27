import {
  Activity,
  BarChart3,
  Bell,
  CalendarClock,
  ChevronRight,
  LogOut,
  Monitor,
  Moon,
  Network,
  Search,
  Settings,
  ShieldCheck,
  Sun,
  User,
  Workflow,
} from 'lucide-react';
import type { ThemePref } from '../hooks/useTheme';
import { useI18n } from '../lib/i18n';
import type { PrincipalDto } from '../types';
import type { SettingsTab } from './SettingsModal';

interface MobileMoreViewProps {
  hiveOnlineCount: number;
  hiveTotalCount: number;
  unreadNotifications: number;
  themePref: ThemePref;
  onChangeTheme: (pref: ThemePref) => void;
  onOpenView: (view: 'usage' | 'schedules' | 'hive' | 'tasks' | 'workflows') => void;
  onOpenInbox: () => void;
  onOpenSettings: (tab?: SettingsTab) => void;
  onOpenSecurity: () => void;
  onOpenCommandPalette: () => void;
  authPrincipal?: PrincipalDto | null;
  canSignOut?: boolean;
  onSignOut?: () => void;
}

export function MobileMoreView({
  hiveOnlineCount,
  hiveTotalCount,
  unreadNotifications,
  themePref,
  onChangeTheme,
  onOpenView,
  onOpenInbox,
  onOpenSettings,
  onOpenSecurity,
  onOpenCommandPalette,
  authPrincipal = null,
  canSignOut = false,
  onSignOut,
}: MobileMoreViewProps) {
  const { t } = useI18n();

  const workspaceItems: Array<{
    id: 'usage' | 'schedules' | 'hive' | 'tasks' | 'workflows';
    label: string;
    desc: string;
    icon: typeof BarChart3;
    meta?: string;
  }> = [
    {
      id: 'usage',
      label: t('nav.usage'),
      desc: t('mobile.more_usage_desc'),
      icon: BarChart3,
    },
    {
      id: 'schedules',
      label: t('nav.schedules'),
      desc: t('mobile.more_schedules_desc'),
      icon: CalendarClock,
    },
    {
      id: 'hive',
      label: t('nav.hive'),
      desc: t('mobile.more_hive_desc'),
      icon: Network,
      meta: hiveTotalCount > 0 ? `${hiveOnlineCount}/${hiveTotalCount}` : undefined,
    },
    {
      id: 'tasks',
      label: t('nav.tasks'),
      desc: t('mobile.more_tasks_desc'),
      icon: Activity,
    },
    {
      id: 'workflows',
      label: t('nav.workflows'),
      desc: t('mobile.more_workflows_desc'),
      icon: Workflow,
    },
  ];

  const principalLabel =
    authPrincipal?.kind === 'user'
      ? authPrincipal.display_name || authPrincipal.email || authPrincipal.subject || null
      : null;

  return (
    <div className="anix-mobile-hub" data-testid="mobile-more-view">
      <header className="anix-mobile-hub-hdr">
        <div className="anix-mobile-hub-hdr-left">
          <h1 className="anix-mobile-hub-title">{t('mobile.tab_more')}</h1>
        </div>
        <div className="anix-mobile-hub-hdr-actions">
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onOpenCommandPalette}
            title={t('sidebar.command_palette_tip')}
            aria-label={t('sidebar.command_palette_tip')}
          >
            <Search size={16} />
          </button>
        </div>
      </header>

      <div className="anix-mobile-hub-scroll">
        <section className="anix-mobile-hub-section">
          <div className="anix-mobile-hub-section-label">{t('mobile.more_workspace')}</div>
          <div className="anix-mobile-hub-card">
            {workspaceItems.map((item) => {
              const Icon = item.icon;
              return (
                <button
                  key={item.id}
                  type="button"
                  data-testid={`mobile-more-${item.id}`}
                  className="anix-mobile-hub-row"
                  onClick={() => onOpenView(item.id)}
                >
                  <span className="anix-mobile-hub-row-ico">
                    <Icon size={17} strokeWidth={1.75} />
                  </span>
                  <span className="anix-mobile-hub-row-copy">
                    <span className="anix-mobile-hub-row-title">{item.label}</span>
                    <span className="anix-mobile-hub-row-sub">{item.desc}</span>
                  </span>
                  <span className="anix-mobile-hub-row-tail">
                    {item.meta && <span className="anix-mobile-hub-meta">{item.meta}</span>}
                    <ChevronRight size={15} className="anix-mobile-hub-chev" />
                  </span>
                </button>
              );
            })}
          </div>
        </section>

        <section className="anix-mobile-hub-section">
          <div className="anix-mobile-hub-section-label">{t('mobile.more_system')}</div>
          <div className="anix-mobile-hub-card">
            <button
              type="button"
              className="anix-mobile-hub-row"
              onClick={onOpenInbox}
            >
              <span className="anix-mobile-hub-row-ico">
                <Bell size={17} strokeWidth={1.75} />
              </span>
              <span className="anix-mobile-hub-row-copy">
                <span className="anix-mobile-hub-row-title">{t('mobile.more_notifications')}</span>
              </span>
              <span className="anix-mobile-hub-row-tail">
                {unreadNotifications > 0 && (
                  <span className="anix-mobile-row-badge tone-danger">
                    {unreadNotifications > 99 ? '99+' : unreadNotifications}
                  </span>
                )}
                <ChevronRight size={15} className="anix-mobile-hub-chev" />
              </span>
            </button>

            <div className="anix-mobile-hub-row is-static">
              <span className="anix-mobile-hub-row-ico">
                {themePref === 'light' ? (
                  <Sun size={17} strokeWidth={1.75} />
                ) : themePref === 'dark' ? (
                  <Moon size={17} strokeWidth={1.75} />
                ) : (
                  <Monitor size={17} strokeWidth={1.75} />
                )}
              </span>
              <span className="anix-mobile-hub-row-copy">
                <span className="anix-mobile-hub-row-title">{t('mobile.more_appearance')}</span>
              </span>
              <div className="anix-mobile-theme-seg" role="group" aria-label={t('mobile.more_appearance')}>
                {(['system', 'light', 'dark'] as const).map((mode) => (
                  <button
                    key={mode}
                    type="button"
                    className={`anix-mobile-theme-pill${themePref === mode ? ' active' : ''}`}
                    onClick={() => onChangeTheme(mode)}
                  >
                    {mode === 'system'
                      ? t('sidebar.theme_auto')
                      : mode === 'light'
                        ? t('sidebar.theme_light')
                        : t('sidebar.theme_dark')}
                  </button>
                ))}
              </div>
            </div>

            <button
              type="button"
              className="anix-mobile-hub-row"
              onClick={() => onOpenSettings('display')}
            >
              <span className="anix-mobile-hub-row-ico">
                <Settings size={17} strokeWidth={1.75} />
              </span>
              <span className="anix-mobile-hub-row-copy">
                <span className="anix-mobile-hub-row-title">{t('mobile.more_settings')}</span>
              </span>
              <span className="anix-mobile-hub-row-tail">
                <ChevronRight size={15} className="anix-mobile-hub-chev" />
              </span>
            </button>

            <button
              type="button"
              className="anix-mobile-hub-row"
              onClick={onOpenSecurity}
            >
              <span className="anix-mobile-hub-row-ico">
                <ShieldCheck size={17} strokeWidth={1.75} />
              </span>
              <span className="anix-mobile-hub-row-copy">
                <span className="anix-mobile-hub-row-title">{t('mobile.more_security')}</span>
              </span>
              <span className="anix-mobile-hub-row-tail">
                <ChevronRight size={15} className="anix-mobile-hub-chev" />
              </span>
            </button>
          </div>
        </section>

        {(principalLabel || (canSignOut && onSignOut)) && (
          <section className="anix-mobile-hub-section">
            <div className="anix-mobile-hub-section-label">{t('mobile.more_account')}</div>
            <div className="anix-mobile-hub-card">
              {principalLabel && (
                <div className="anix-mobile-hub-row is-static">
                  <span className="anix-mobile-hub-row-ico">
                    <User size={17} strokeWidth={1.75} />
                  </span>
                  <span className="anix-mobile-hub-row-copy">
                    <span className="anix-mobile-hub-row-title">{principalLabel}</span>
                    {authPrincipal?.kind === 'user' && authPrincipal.email && authPrincipal.display_name && (
                      <span className="anix-mobile-hub-row-sub">{authPrincipal.email}</span>
                    )}
                  </span>
                </div>
              )}
              {canSignOut && onSignOut && (
                <button
                  type="button"
                  className="anix-mobile-hub-row is-danger"
                  onClick={onSignOut}
                >
                  <span className="anix-mobile-hub-row-ico">
                    <LogOut size={17} strokeWidth={1.75} />
                  </span>
                  <span className="anix-mobile-hub-row-copy">
                    <span className="anix-mobile-hub-row-title">{t('mobile.more_sign_out')}</span>
                  </span>
                </button>
              )}
            </div>
          </section>
        )}
      </div>
    </div>
  );
}
