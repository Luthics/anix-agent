import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  Activity,
  AlertTriangle,
  CheckCircle2,
  ExternalLink,
  Loader2,
  Lock,
  Palette,
  Puzzle,
  RefreshCw,
  Search,
  Shield,
  Sparkles,
  Terminal,
  X,
} from 'lucide-react';
import {
  fetchInstalledPlugins,
  refreshPluginProbes,
  updatePluginPermissions,
} from '../api';
import { useI18n } from '../lib/i18n';
import type { InstalledPluginDto } from '../types';

interface PluginsSectionProps {
  targetNodeId: string | null;
  nodeLabel: string;
  onOpenPlugin?: (pluginId: string, menuId?: string | null) => void;
  onPluginsChanged?: () => void;
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

export function PluginsSection({
  targetNodeId,
  nodeLabel,
  onOpenPlugin,
  onPluginsChanged,
  onToast,
}: PluginsSectionProps) {
  const { t } = useI18n();
  const [plugins, setPlugins] = useState<InstalledPluginDto[]>([]);
  const [pluginsDir, setPluginsDir] = useState('');
  const [localCanEdit, setLocalCanEdit] = useState(true);
  const [loading, setLoading] = useState(false);
  const [probing, setProbing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [query, setQuery] = useState('');
  const [savingScopeKey, setSavingScopeKey] = useState<string | null>(null);

  const isLocalTarget = targetNodeId === null;

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const res = await fetchInstalledPlugins(targetNodeId);
      setPlugins(res.plugins ?? []);
      setPluginsDir(res.plugins_dir ?? '');
      setLocalCanEdit(isLocalTarget && res.local_can_edit_permissions !== false);
    } catch (err) {
      setError((err as Error).message || t('settings.load_failed'));
    } finally {
      setLoading(false);
    }
  }, [isLocalTarget, t, targetNodeId]);

  useEffect(() => {
    void load();
  }, [load]);

  const handleReprobe = async () => {
    if (!isLocalTarget) return;
    setProbing(true);
    try {
      await refreshPluginProbes();
      await load();
      onPluginsChanged?.();
      onToast(t('settings.plugins_probed_toast'), 'success');
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setProbing(false);
    }
  };

  const handleToggleScope = async (plugin: InstalledPluginDto, scope: string, enabled: boolean) => {
    if (!localCanEdit) return;
    const key = `${plugin.id}:${scope}`;
    setSavingScopeKey(key);
    try {
      const current = new Set(plugin.granted_scopes ?? []);
      if (enabled) current.add(scope);
      else current.delete(scope);
      const nextScopes = Array.from(current);
      const res = await updatePluginPermissions(plugin.id, nextScopes);
      setPlugins((prev) =>
        prev.map((p) =>
          p.id === plugin.id
            ? {
                ...p,
                granted_scopes: res.granted_scopes,
                provides_allowed: res.provides_allowed ?? p.provides_allowed,
                service_autostart_allowed:
                  res.service_autostart_allowed ?? p.service_autostart_allowed,
              }
            : p,
        ),
      );
      await load();
      onPluginsChanged?.();
      onToast(
        enabled
          ? t('settings.plugins_scope_granted', { plugin: plugin.name, scope })
          : t('settings.plugins_scope_revoked', { plugin: plugin.name, scope }),
        'success',
      );
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setSavingScopeKey(null);
    }
  };

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return plugins;
    return plugins.filter((p) => {
      const hay = [
        p.id,
        p.name,
        p.description,
        ...(p.namespaces ?? []),
        ...(p.provides?.flatMap((s) => s.capabilities) ?? []),
        ...(p.menus?.map((m) => m.label) ?? []),
        ...(p.themes?.map((th) => th.label) ?? []),
      ]
        .join(' ')
        .toLowerCase();
      return hay.includes(q);
    });
  }, [plugins, query]);

  const hasAnyProbes = useMemo(
    () => plugins.some((p) => (p.provides?.length ?? 0) > 0 || Boolean(p.provides_status)),
    [plugins],
  );

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      {/* Toolbar */}
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          gap: 10,
          flexWrap: 'wrap',
        }}
      >
        <div
          style={{
            position: 'relative',
            flex: '1 1 220px',
            maxWidth: 320,
            display: 'flex',
            alignItems: 'center',
          }}
        >
          <Search
            size={13.5}
            style={{
              position: 'absolute',
              left: 10,
              color: 'var(--anix-alias-label-tertiary)',
              pointerEvents: 'none',
            }}
          />
          <input
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={t('settings.plugins_search_placeholder')}
            style={{
              width: '100%',
              padding: '6px 26px 6px 30px',
              borderRadius: 8,
              border: '0.5px solid var(--anix-alias-border-l2)',
              background: 'var(--anix-alias-bg-base)',
              color: 'var(--anix-alias-label-primary)',
              fontSize: 12.5,
              boxSizing: 'border-box',
            }}
          />
          {query && (
            <button
              type="button"
              className="anix-icon-btn quiet"
              style={{ position: 'absolute', right: 4, width: 22, height: 22 }}
              onClick={() => setQuery('')}
              aria-label={t('settings.clear_search')}
            >
              <X size={12} />
            </button>
          )}
        </div>

        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          {isLocalTarget && hasAnyProbes && (
            <button
              type="button"
              className="anix-btn"
              disabled={probing}
              onClick={() => void handleReprobe()}
              style={{
                fontSize: 12,
                padding: '5px 10px',
                display: 'inline-flex',
                alignItems: 'center',
                gap: 6,
              }}
            >
              <Activity size={13} className={probing ? 'anix-spin' : undefined} />
              <span>{t('settings.plugins_reprobe')}</span>
            </button>
          )}
          <button
            type="button"
            className="anix-btn"
            disabled={loading}
            onClick={() => void load()}
            style={{
              fontSize: 12,
              padding: '5px 10px',
              display: 'inline-flex',
              alignItems: 'center',
              gap: 6,
            }}
          >
            <RefreshCw size={13} className={loading ? 'anix-spin' : undefined} />
            <span>{t('common.refresh')}</span>
          </button>
        </div>
      </div>

      {/* Directory & security notice */}
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          gap: 10,
          flexWrap: 'wrap',
          fontSize: 11.5,
          color: 'var(--anix-alias-label-tertiary)',
        }}
      >
        {pluginsDir && (
          <span style={{ fontFamily: 'var(--anix-font-family-code)' }}>
            {t('settings.plugins_dir_label')}: {pluginsDir}
          </span>
        )}
        {!localCanEdit && (
          <span
            style={{
              display: 'inline-flex',
              alignItems: 'center',
              gap: 5,
              color: 'var(--anix-alias-label-secondary)',
            }}
          >
            <Lock size={11.5} />
            {t('settings.plugins_remote_readonly', { node: nodeLabel })}
          </span>
        )}
      </div>

      {error && (
        <div
          style={{
            padding: '10px 12px',
            borderRadius: 10,
            border: '0.5px solid var(--anix-alias-state-error-primary)',
            color: 'var(--anix-alias-state-error-primary)',
            fontSize: 12.5,
          }}
        >
          {error}
        </div>
      )}

      {loading && plugins.length === 0 ? (
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            gap: 8,
            padding: 20,
            color: 'var(--anix-alias-label-secondary)',
            fontSize: 13,
          }}
        >
          <Loader2 size={15} className="anix-spin" />
          <span>{t('common.loading')}</span>
        </div>
      ) : filtered.length === 0 ? (
        <div
          style={{
            padding: '28px 18px',
            borderRadius: 12,
            border: '0.5px solid var(--anix-alias-border-l1)',
            textAlign: 'center',
            color: 'var(--anix-alias-label-secondary)',
            display: 'flex',
            flexDirection: 'column',
            alignItems: 'center',
            gap: 8,
          }}
        >
          <Puzzle size={22} style={{ opacity: 0.55 }} />
          <div style={{ fontSize: 13.5, fontWeight: 500, color: 'var(--anix-alias-label-primary)' }}>
            {query ? t('settings.plugins_empty_search') : t('settings.plugins_empty')}
          </div>
          {!query && (
            <div style={{ fontSize: 12, maxWidth: 440, lineHeight: 1.55 }}>
              {t('settings.plugins_empty_hint')}
            </div>
          )}
        </div>
      ) : (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          {filtered.map((p) => {
            const grantedSet = new Set(p.granted_scopes ?? []);
            const syncedSet = new Set(p.synced_namespaces ?? []);
            const declaredCaps = Array.from(
              new Set(p.provides?.flatMap((s) => s.capabilities) ?? []),
            );
            const advertisedCaps = p.provides_status?.advertised_capabilities ?? [];
            const advertisedLabels = p.provides_status?.advertised_labels ?? {};
            const hasProvides = declaredCaps.length > 0 || Boolean(p.provides_status);
            const firstMenuId = p.menus && p.menus.length > 0 ? p.menus[0].id : null;

            return (
              <div
                key={p.id}
                style={{
                  padding: '14px 16px',
                  borderRadius: 12,
                  border: '0.5px solid var(--anix-alias-border-l1)',
                  background: 'color-mix(in srgb, var(--anix-alias-bg-layer-1) 52%, transparent)',
                  display: 'flex',
                  flexDirection: 'column',
                  gap: 10,
                }}
              >
                {/* Header */}
                <div
                  style={{
                    display: 'flex',
                    alignItems: 'flex-start',
                    justifyContent: 'space-between',
                    gap: 12,
                  }}
                >
                  <div style={{ minWidth: 0, display: 'flex', flexDirection: 'column', gap: 4 }}>
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        gap: 7,
                        flexWrap: 'wrap',
                      }}
                    >
                      <span
                        style={{
                          fontSize: 14,
                          fontWeight: 600,
                          color: 'var(--anix-alias-label-primary)',
                        }}
                      >
                        {p.name}
                      </span>
                      <span
                        style={{
                          fontSize: 11,
                          fontFamily: 'var(--anix-font-family-code)',
                          color: 'var(--anix-alias-label-tertiary)',
                        }}
                      >
                        {p.id} · v{p.version}
                      </span>
                      {p.has_ui && (
                        <span className="anix-chip-badge">
                          {t('settings.plugins_badge_ui')}
                        </span>
                      )}
                      {p.has_bin && (
                        <span className="anix-chip-badge">
                          <Terminal size={10} /> {t('settings.plugins_badge_cli')}
                        </span>
                      )}
                      {p.has_service && (
                        <span className="anix-chip-badge">
                          {p.service_autostart
                            ? t('settings.plugins_badge_autostart')
                            : t('settings.plugins_badge_service')}
                        </span>
                      )}
                      {(p.themes?.length ?? 0) > 0 && (
                        <span className="anix-chip-badge">
                          <Palette size={10} /> {p.themes!.length}
                        </span>
                      )}
                      {p.auto_context && (
                        <span className="anix-chip-badge">
                          <Sparkles size={10} /> {t('settings.plugins_badge_auto_ctx')}
                        </span>
                      )}
                    </div>
                    {p.description && (
                      <div
                        style={{
                          fontSize: 12.5,
                          color: 'var(--anix-alias-label-secondary)',
                          lineHeight: 1.45,
                        }}
                      >
                        {p.description}
                      </div>
                    )}
                  </div>

                  {isLocalTarget && p.has_ui && onOpenPlugin && (
                    <button
                      type="button"
                      className="anix-btn"
                      style={{
                        fontSize: 12,
                        padding: '4px 10px',
                        flexShrink: 0,
                        display: 'inline-flex',
                        alignItems: 'center',
                        gap: 5,
                      }}
                      onClick={() => onOpenPlugin(p.id, firstMenuId)}
                    >
                      <ExternalLink size={12} />
                      <span>{t('settings.plugins_open')}</span>
                    </button>
                  )}
                </div>

                {/* Metadata strip: menus / namespaces / mention */}
                {((p.menus?.length ?? 0) > 0 || p.namespaces.length > 0 || p.mention) && (
                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      gap: 10,
                      flexWrap: 'wrap',
                      fontSize: 11.5,
                      color: 'var(--anix-alias-label-tertiary)',
                    }}
                  >
                    {(p.menus?.length ?? 0) > 0 && (
                      <span>
                        {t('settings.plugins_menus_label')}:{' '}
                        <strong style={{ color: 'var(--anix-alias-label-secondary)', fontWeight: 500 }}>
                          {p.menus!.map((m) => m.label).join(', ')}
                        </strong>
                      </span>
                    )}
                    {p.namespaces.length > 0 && (
                      <span>
                        {t('settings.plugins_namespaces_label')}:{' '}
                        {p.namespaces.map((ns) => (
                          <code
                            key={ns}
                            style={{
                              marginRight: 5,
                              padding: '1px 5px',
                              borderRadius: 5,
                              background: 'var(--anix-alias-bg-layer-2)',
                              color: syncedSet.has(ns)
                                ? 'var(--anix-alias-brand-primary)'
                                : 'var(--anix-alias-label-secondary)',
                              fontSize: 11,
                            }}
                            title={
                              syncedSet.has(ns)
                                ? t('settings.plugins_ns_synced')
                                : t('settings.plugins_ns_local')
                            }
                          >
                            {ns}
                            {syncedSet.has(ns) ? ' ⇄' : ''}
                          </code>
                        ))}
                      </span>
                    )}
                    {p.mention && (
                      <span>
                        <code>@{p.mention.prefix}</code>
                      </span>
                    )}
                  </div>
                )}

                {/* Cluster Capabilities & Probe Health */}
                {hasProvides && (
                  <div
                    style={{
                      padding: '9px 11px',
                      borderRadius: 9,
                      border: '0.5px solid var(--anix-alias-border-l1)',
                      background: 'var(--anix-alias-bg-base)',
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 6,
                    }}
                  >
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        gap: 8,
                        flexWrap: 'wrap',
                      }}
                    >
                      <span
                        style={{
                          fontSize: 11.5,
                          fontWeight: 600,
                          color: 'var(--anix-alias-label-secondary)',
                          display: 'inline-flex',
                          alignItems: 'center',
                          gap: 5,
                        }}
                      >
                        <Activity size={12} />
                        {t('settings.plugins_capabilities_title')}
                      </span>

                      {p.provides_allowed === false ? (
                        <span
                          style={{
                            fontSize: 11,
                            color: 'var(--anix-alias-state-warn-primary, #d97706)',
                            display: 'inline-flex',
                            alignItems: 'center',
                            gap: 4,
                            fontWeight: 500,
                          }}
                        >
                          <Lock size={11} />
                          {t('settings.plugins_cap_perm_blocked')}
                        </span>
                      ) : p.provides_status ? (
                        <span
                          style={{
                            fontSize: 11,
                            color: p.provides_status.healthy
                              ? 'var(--anix-alias-state-success-primary, #16a34a)'
                              : 'var(--anix-alias-state-error-primary)',
                            display: 'inline-flex',
                            alignItems: 'center',
                            gap: 4,
                            fontWeight: 500,
                          }}
                        >
                          {p.provides_status.healthy ? (
                            <CheckCircle2 size={11.5} />
                          ) : (
                            <AlertTriangle size={11.5} />
                          )}
                          {p.provides_status.healthy
                            ? t('settings.plugins_probe_healthy')
                            : t('settings.plugins_probe_unhealthy')}
                        </span>
                      ) : null}
                    </div>

                    <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap' }}>
                      {(advertisedCaps.length > 0 ? advertisedCaps : declaredCaps).map((cap) => {
                        const live = advertisedCaps.includes(cap);
                        return (
                          <span
                            key={cap}
                            style={{
                              fontSize: 11,
                              fontFamily: 'var(--anix-font-family-code)',
                              padding: '2px 7px',
                              borderRadius: 999,
                              border: `0.5px solid ${
                                live
                                  ? 'color-mix(in srgb, var(--anix-alias-brand-primary) 45%, transparent)'
                                  : 'var(--anix-alias-border-l2)'
                              }`,
                              background: live
                                ? 'color-mix(in srgb, var(--anix-alias-brand-primary) 12%, transparent)'
                                : 'transparent',
                              color: live
                                ? 'var(--anix-alias-brand-primary)'
                                : 'var(--anix-alias-label-tertiary)',
                            }}
                          >
                            {cap}
                          </span>
                        );
                      })}
                      {Object.entries(advertisedLabels).map(([k, v]) => (
                        <span
                          key={k}
                          style={{
                            fontSize: 11,
                            fontFamily: 'var(--anix-font-family-code)',
                            padding: '2px 7px',
                            borderRadius: 999,
                            background: 'var(--anix-alias-bg-layer-2)',
                            color: 'var(--anix-alias-label-secondary)',
                          }}
                        >
                          {k}={v}
                        </span>
                      ))}
                    </div>

                    {p.provides_status?.reasons && p.provides_status.reasons.length > 0 && (
                      <div
                        style={{
                          fontSize: 11.5,
                          color: 'var(--anix-alias-label-tertiary)',
                          fontFamily: 'var(--anix-font-family-code)',
                        }}
                      >
                        {p.provides_status.reasons.join(' · ')}
                      </div>
                    )}
                  </div>
                )}

                {/* Declared Permission Scopes */}
                {(p.permissions?.length ?? 0) > 0 && (
                  <div
                    style={{
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 6,
                      paddingTop: 4,
                      borderTop: '0.5px solid var(--anix-alias-border-l1)',
                    }}
                  >
                    <div
                      style={{
                        fontSize: 11.5,
                        fontWeight: 600,
                        color: 'var(--anix-alias-label-secondary)',
                        display: 'inline-flex',
                        alignItems: 'center',
                        gap: 5,
                      }}
                    >
                      <Shield size={12} />
                      {t('settings.plugins_permissions_title')}
                    </div>
                    {p.permissions!.map((perm) => {
                      const granted = grantedSet.has(perm.scope);
                      const busy = savingScopeKey === `${p.id}:${perm.scope}`;
                      return (
                        <div
                          key={perm.scope}
                          style={{
                            display: 'flex',
                            alignItems: 'center',
                            justifyContent: 'space-between',
                            gap: 10,
                            padding: '4px 0',
                          }}
                        >
                          <div style={{ minWidth: 0 }}>
                            <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                              <code
                                style={{
                                  fontSize: 12,
                                  color: 'var(--anix-alias-label-primary)',
                                  fontWeight: 500,
                                }}
                              >
                                {perm.scope}
                              </code>
                              <span
                                style={{
                                  fontSize: 10.5,
                                  padding: '1px 5px',
                                  borderRadius: 4,
                                  background:
                                    perm.access === 'write'
                                      ? 'color-mix(in srgb, var(--anix-alias-state-warn-primary, #d97706) 16%, transparent)'
                                      : 'var(--anix-alias-bg-layer-2)',
                                  color:
                                    perm.access === 'write'
                                      ? 'var(--anix-alias-state-warn-primary, #d97706)'
                                      : 'var(--anix-alias-label-secondary)',
                                  textTransform: 'uppercase',
                                  fontWeight: 600,
                                }}
                              >
                                {perm.access}
                              </span>
                            </div>
                            {perm.description && (
                              <div
                                style={{
                                  fontSize: 11.5,
                                  color: 'var(--anix-alias-label-tertiary)',
                                  marginTop: 2,
                                }}
                              >
                                {perm.description}
                              </div>
                            )}
                          </div>

                          <label
                            className="anix-toggle"
                            style={{
                              opacity: !localCanEdit || busy ? 0.5 : 1,
                              cursor: localCanEdit && !busy ? 'pointer' : 'not-allowed',
                            }}
                          >
                            <input
                              type="checkbox"
                              checked={granted}
                              disabled={!localCanEdit || busy}
                              onChange={(e) =>
                                void handleToggleScope(p, perm.scope, e.target.checked)
                              }
                            />
                            <span className="anix-toggle-track" />
                          </label>
                        </div>
                      );
                    })}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
