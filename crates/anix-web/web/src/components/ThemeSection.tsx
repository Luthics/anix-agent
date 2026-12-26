import { useRef, useState } from 'react';
import { Download, RefreshCw, Trash2, Upload } from 'lucide-react';
import {
  DEFAULT_DARK_THEME_ID,
  DEFAULT_LIGHT_THEME_ID,
  type useTheme,
} from '../hooks/useTheme';
import { useI18n } from '../lib/i18n';
import { resolveThemeTokensForMode, themeSupportsMode } from '../lib/pluginTheme';
import type { ColorThemeDto } from '../types';

export type ThemeController = ReturnType<typeof useTheme>;

interface ThemeSectionProps {
  theme: ThemeController;
  onToast?: (msg: string, tone?: 'info' | 'success' | 'error') => void;
}

function ThemeSwatch({ tokens, base }: { tokens?: Record<string, string>; base: 'dark' | 'light' }) {
  const bg = tokens?.bg || (base === 'dark' ? '#151517' : '#ffffff');
  const surface = tokens?.surface || (base === 'dark' ? '#232324' : '#f5f6f7');
  const accent = tokens?.accent || (base === 'dark' ? '#7aaaff' : '#4176e6');
  return (
    <span
      aria-hidden="true"
      style={{
        display: 'inline-flex',
        alignItems: 'center',
        gap: 3,
        padding: '3px 5px',
        borderRadius: 6,
        border: '0.5px solid var(--anix-alias-border-l2)',
        background: bg,
        flexShrink: 0,
      }}
    >
      <span style={{ width: 8, height: 8, borderRadius: '50%', background: surface, border: '0.5px solid rgba(128,128,128,0.35)' }} />
      <span style={{ width: 8, height: 8, borderRadius: '50%', background: accent }} />
    </span>
  );
}

export function ThemeSection({ theme, onToast }: ThemeSectionProps) {
  const { t } = useI18n();
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const [busy, setBusy] = useState(false);

  const darkThemes = theme.availableThemes.filter((item) => themeSupportsMode(item, 'dark'));
  const lightThemes = theme.availableThemes.filter((item) => themeSupportsMode(item, 'light'));

  const selectedDark = darkThemes.find((item) => item.id === theme.darkThemeId) ?? null;
  const selectedLight = lightThemes.find((item) => item.id === theme.lightThemeId) ?? null;

  const removableTheme: ColorThemeDto | null =
    (theme.resolved === 'dark' ? selectedDark : selectedLight)?.removable
      ? (theme.resolved === 'dark' ? selectedDark : selectedLight)
      : selectedDark?.removable
        ? selectedDark
        : selectedLight?.removable
          ? selectedLight
          : null;

  const formatOptionLabel = (item: ColorThemeDto) =>
    item.source === 'plugin' && item.plugin_id
      ? `${item.label} (${item.plugin_id})`
      : item.label;

  const handleImportFile = async (file: File) => {
    setBusy(true);
    try {
      const text = await file.text();
      const stem = file.name.replace(/\.json$/i, '').trim();
      const saved = await theme.importThemeJson(text, stem || undefined);
      onToast?.(
        t('theme.imported_toast', { label: saved.label, base: saved.base }),
        'success',
      );
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      onToast?.(t('theme.import_failed_toast', { error: msg }), 'error');
    } finally {
      setBusy(false);
    }
  };

  const handleExportTemplate = () => {
    const json = theme.buildThemeTemplateJson('both');
    const blob = new Blob([json], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = 'anix-theme-adaptive.json';
    a.click();
    URL.revokeObjectURL(url);
    onToast?.(t('theme.exported_toast', { base: 'both' }), 'success');
  };

  const handleRemove = async (target: ColorThemeDto) => {
    setBusy(true);
    try {
      await theme.removeTheme(target);
      onToast?.(t('theme.removed_toast', { label: target.label }), 'success');
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      onToast?.(t('theme.remove_failed_toast', { error: msg }), 'error');
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <div className="anix-disp-row">
        <div className="anix-disp-row-info">
          <span className="anix-disp-row-label">{t('theme.dark_label')}</span>
          <span className="anix-disp-row-desc">{t('theme.dark_desc')}</span>
        </div>
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
          <ThemeSwatch
            tokens={selectedDark ? resolveThemeTokensForMode(selectedDark, 'dark') : undefined}
            base="dark"
          />
          <select
            className="anix-modal-input"
            style={{ width: 190, height: 30, fontSize: 12.5, padding: '0 8px' }}
            value={selectedDark ? selectedDark.id : DEFAULT_DARK_THEME_ID}
            disabled={theme.themesLoading || busy}
            onChange={(e) => theme.setDarkThemeId(e.target.value)}
            aria-label={t('theme.dark_label')}
          >
            <option value={DEFAULT_DARK_THEME_ID}>{t('theme.default_dark')}</option>
            {darkThemes.map((item) => (
              <option key={item.id} value={item.id}>
                {formatOptionLabel(item)}
              </option>
            ))}
          </select>
        </div>
      </div>

      <div className="anix-disp-row">
        <div className="anix-disp-row-info">
          <span className="anix-disp-row-label">{t('theme.light_label')}</span>
          <span className="anix-disp-row-desc">{t('theme.light_desc')}</span>
        </div>
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
          <ThemeSwatch
            tokens={selectedLight ? resolveThemeTokensForMode(selectedLight, 'light') : undefined}
            base="light"
          />
          <select
            className="anix-modal-input"
            style={{ width: 190, height: 30, fontSize: 12.5, padding: '0 8px' }}
            value={selectedLight ? selectedLight.id : DEFAULT_LIGHT_THEME_ID}
            disabled={theme.themesLoading || busy}
            onChange={(e) => theme.setLightThemeId(e.target.value)}
            aria-label={t('theme.light_label')}
          >
            <option value={DEFAULT_LIGHT_THEME_ID}>{t('theme.default_light')}</option>
            {lightThemes.map((item) => (
              <option key={item.id} value={item.id}>
                {formatOptionLabel(item)}
              </option>
            ))}
          </select>
        </div>
      </div>

      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, marginTop: 6, alignItems: 'center' }}>
        <input
          ref={fileInputRef}
          type="file"
          accept=".json,application/json"
          hidden
          onChange={(e) => {
            const f = e.target.files?.[0];
            if (f) void handleImportFile(f);
            e.target.value = '';
          }}
        />
        <button
          type="button"
          className="anix-btn-ghost"
          style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 11.5, padding: '4px 9px' }}
          disabled={busy}
          onClick={() => fileInputRef.current?.click()}
        >
          <Upload size={12} />
          <span>{t('theme.import_btn')}</span>
        </button>

        <button
          type="button"
          className="anix-btn-ghost"
          style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 11.5, padding: '4px 9px' }}
          onClick={handleExportTemplate}
        >
          <Download size={12} />
          <span>{t('theme.export_template_btn')}</span>
        </button>

        <button
          type="button"
          className="anix-btn-ghost"
          style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 11.5, padding: '4px 9px' }}
          disabled={busy}
          onClick={() => void theme.refreshThemes()}
          title={t('common.refresh')}
        >
          <RefreshCw size={12} />
          <span>{t('common.refresh')}</span>
        </button>

        {removableTheme && (
          <button
            type="button"
            className="anix-btn-ghost danger"
            style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 11.5, padding: '4px 9px' }}
            disabled={busy}
            onClick={() => void handleRemove(removableTheme)}
          >
            <Trash2 size={12} />
            <span>
              {t('theme.remove_btn')} ({removableTheme.label})
            </span>
          </button>
        )}
      </div>

      {theme.themesDir && (
        <div
          style={{
            marginTop: 4,
            fontSize: 11,
            color: 'var(--anix-alias-label-tertiary)',
            fontFamily: 'var(--anix-font-family-code)',
          }}
        >
          {t('theme.dir_hint', { dir: theme.themesDir })}
        </div>
      )}
    </>
  );
}
