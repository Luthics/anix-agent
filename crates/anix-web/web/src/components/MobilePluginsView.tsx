import { ChevronRight, Puzzle, RefreshCw, Settings } from 'lucide-react';
import { useI18n } from '../lib/i18n';
import { renderPluginIcon } from '../lib/pluginIcon';
import { pluginNavId } from '../lib/sidebarNav';
import type { InstalledPluginDto, PluginBadgeDto } from '../types';

interface MobilePluginsViewProps {
  installedPlugins: InstalledPluginDto[];
  pluginBadges: Record<string, PluginBadgeDto>;
  onSelectPlugin: (pluginId: string, menuId?: string | null) => void;
  onRefreshPlugins: () => void;
  onOpenPluginSettings: () => void;
}

function renderBadge(badge?: PluginBadgeDto) {
  if (!badge) return null;
  if (badge.label) {
    return (
      <span className={`anix-mobile-row-badge tone-${badge.tone || 'danger'}`}>
        {badge.label}
      </span>
    );
  }
  if (typeof badge.count === 'number' && badge.count > 0) {
    return (
      <span className={`anix-mobile-row-badge tone-${badge.tone || 'danger'}`}>
        {badge.count > 99 ? '99+' : badge.count}
      </span>
    );
  }
  if (badge.dot) {
    return (
      <span
        className={`anix-mobile-row-dot tone-${badge.tone || 'danger'}`}
        aria-hidden="true"
      />
    );
  }
  return null;
}

export function MobilePluginsView({
  installedPlugins,
  pluginBadges,
  onSelectPlugin,
  onRefreshPlugins,
  onOpenPluginSettings,
}: MobilePluginsViewProps) {
  const { t } = useI18n();

  const uiPlugins = installedPlugins.filter(
    (p) => (p.menus && p.menus.length > 0) || Boolean(p.entry),
  );

  const singlePlugins = uiPlugins.filter((p) => !p.menus || p.menus.length === 0);
  const multiMenuPlugins = uiPlugins.filter((p) => p.menus && p.menus.length > 0);

  return (
    <div className="anix-mobile-hub" data-testid="mobile-plugins-view">
      <header className="anix-mobile-hub-hdr">
        <div className="anix-mobile-hub-hdr-left">
          <h1 className="anix-mobile-hub-title">{t('mobile.tab_plugins')}</h1>
          {uiPlugins.length > 0 && (
            <span className="anix-bots-tab-count">{uiPlugins.length}</span>
          )}
        </div>
        <div className="anix-mobile-hub-hdr-actions">
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onRefreshPlugins}
            title={t('common.refresh')}
            aria-label={t('common.refresh')}
          >
            <RefreshCw size={15} />
          </button>
          <button
            type="button"
            className="anix-icon-btn"
            onClick={onOpenPluginSettings}
            title={t('mobile.plugins_manage')}
            aria-label={t('mobile.plugins_manage')}
          >
            <Settings size={15.5} />
          </button>
        </div>
      </header>

      <div className="anix-mobile-hub-scroll">
        {uiPlugins.length === 0 ? (
          <div className="anix-mobile-hub-empty">
            <span className="anix-mobile-hub-empty-ico">
              <Puzzle size={22} strokeWidth={1.65} />
            </span>
            <div className="anix-mobile-hub-empty-title">{t('mobile.plugins_empty')}</div>
            <p className="anix-mobile-hub-empty-desc">{t('mobile.plugins_empty_hint')}</p>
            <button
              type="button"
              className="anix-btn primary sm"
              onClick={onOpenPluginSettings}
            >
              <Settings size={13} />
              <span>{t('mobile.plugins_manage')}</span>
            </button>
          </div>
        ) : (
          <>
            {multiMenuPlugins.map((plugin) => (
              <section key={plugin.id} className="anix-mobile-hub-section">
                <div className="anix-mobile-hub-section-label">{plugin.name}</div>
                <div className="anix-mobile-hub-card">
                  {(plugin.menus ?? []).map((menu) => {
                    const badge = pluginBadges[pluginNavId(plugin.id, menu.id)];
                    return (
                      <button
                        key={menu.id}
                        type="button"
                        className="anix-mobile-hub-row"
                        onClick={() => onSelectPlugin(plugin.id, menu.id)}
                      >
                        <span className="anix-mobile-hub-row-ico">
                          {renderPluginIcon(menu.icon ?? plugin.icon, 17)}
                        </span>
                        <span className="anix-mobile-hub-row-copy">
                          <span className="anix-mobile-hub-row-title">{menu.label}</span>
                          {menu.description && (
                            <span className="anix-mobile-hub-row-sub">{menu.description}</span>
                          )}
                        </span>
                        <span className="anix-mobile-hub-row-tail">
                          {renderBadge(badge)}
                          <ChevronRight size={15} className="anix-mobile-hub-chev" />
                        </span>
                      </button>
                    );
                  })}
                </div>
              </section>
            ))}

            {singlePlugins.length > 0 && (
              <section className="anix-mobile-hub-section">
                {multiMenuPlugins.length > 0 && (
                  <div className="anix-mobile-hub-section-label">{t('mobile.tab_plugins')}</div>
                )}
                <div className="anix-mobile-hub-card">
                  {singlePlugins.map((plugin) => {
                    const badge = pluginBadges[pluginNavId(plugin.id, null)];
                    return (
                      <button
                        key={plugin.id}
                        type="button"
                        className="anix-mobile-hub-row"
                        onClick={() => onSelectPlugin(plugin.id, null)}
                      >
                        <span className="anix-mobile-hub-row-ico">
                          {renderPluginIcon(plugin.icon, 17)}
                        </span>
                        <span className="anix-mobile-hub-row-copy">
                          <span className="anix-mobile-hub-row-title">{plugin.name}</span>
                          {plugin.description && (
                            <span className="anix-mobile-hub-row-sub">{plugin.description}</span>
                          )}
                        </span>
                        <span className="anix-mobile-hub-row-tail">
                          {renderBadge(badge)}
                          <ChevronRight size={15} className="anix-mobile-hub-chev" />
                        </span>
                      </button>
                    );
                  })}
                </div>
              </section>
            )}
          </>
        )}
      </div>
    </div>
  );
}
