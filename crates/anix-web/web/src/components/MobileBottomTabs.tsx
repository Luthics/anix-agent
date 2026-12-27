import { Bot, LayoutGrid, MessageSquare, Puzzle } from 'lucide-react';
import { useI18n } from '../lib/i18n';
import type { MobileTabId } from '../lib/mobileNav';

interface MobileBottomTabsProps {
  activeTab: MobileTabId;
  onSelectTab: (tab: MobileTabId) => void;
  botUnreadCount: number;
  chatUnreadCount: number;
  pluginBadgeCount: number;
  pluginBadgeDot: boolean;
  moreUnreadCount: number;
}

function fmtTabBadge(count: number): string | null {
  if (count <= 0) return null;
  return count > 99 ? '99+' : String(count);
}

export function MobileBottomTabs({
  activeTab,
  onSelectTab,
  botUnreadCount,
  chatUnreadCount,
  pluginBadgeCount,
  pluginBadgeDot,
  moreUnreadCount,
}: MobileBottomTabsProps) {
  const { t } = useI18n();

  const tabs: Array<{
    id: MobileTabId;
    label: string;
    icon: typeof Bot;
    badge: string | null;
    dot: boolean;
  }> = [
    {
      id: 'bots',
      label: t('nav.bots'),
      icon: Bot,
      badge: fmtTabBadge(botUnreadCount),
      dot: false,
    },
    {
      id: 'chat',
      label: t('nav.chat'),
      icon: MessageSquare,
      badge: fmtTabBadge(chatUnreadCount),
      dot: false,
    },
    {
      id: 'plugins',
      label: t('mobile.tab_plugins'),
      icon: Puzzle,
      badge: fmtTabBadge(pluginBadgeCount),
      dot: pluginBadgeCount <= 0 && pluginBadgeDot,
    },
    {
      id: 'more',
      label: t('mobile.tab_more'),
      icon: LayoutGrid,
      badge: fmtTabBadge(moreUnreadCount),
      dot: false,
    },
  ];

  return (
    <nav
      className="anix-mobile-tabbar"
      aria-label="Primary navigation"
      data-testid="mobile-bottom-tabs"
    >
      {tabs.map((tab) => {
        const active = activeTab === tab.id;
        const Icon = tab.icon;
        return (
          <button
            key={tab.id}
            type="button"
            data-testid={`mobile-tab-${tab.id}`}
            className={`anix-mobile-tab${active ? ' active' : ''}`}
            aria-current={active ? 'page' : undefined}
            onClick={() => onSelectTab(tab.id)}
          >
            <span className="anix-mobile-tab-ico-wrap">
              <Icon size={20} strokeWidth={active ? 2.1 : 1.7} />
              {tab.badge ? (
                <span className="anix-mobile-tab-badge">{tab.badge}</span>
              ) : tab.dot ? (
                <span className="anix-mobile-tab-dot" aria-hidden="true" />
              ) : null}
            </span>
            <span className="anix-mobile-tab-label">{tab.label}</span>
          </button>
        );
      })}
    </nav>
  );
}
