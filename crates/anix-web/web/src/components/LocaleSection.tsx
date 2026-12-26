import { useRef, useState, type CSSProperties } from 'react';
import { Download, Globe, RefreshCw, Trash2, Upload } from 'lucide-react';
import { useI18n } from '../lib/i18n';

interface LocaleSectionProps {
  cardStyle?: CSSProperties;
  onToast?: (msg: string, tone?: 'info' | 'success' | 'error') => void;
}

export function LocaleSection({ cardStyle, onToast }: LocaleSectionProps) {
  const {
    localePref,
    resolvedLocale,
    availableLocales,
    localesDir,
    loading,
    totalKeyCount,
    setLocalePref,
    refreshLocales,
    importLocaleJson,
    removeLocale,
    buildEnglishTemplateJson,
    t,
  } = useI18n();

  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const [busy, setBusy] = useState(false);

  const selectedExternal =
    localePref !== 'auto' && localePref !== 'en'
      ? availableLocales.find((l) => l.code === localePref) ?? null
      : resolvedLocale !== 'en'
        ? availableLocales.find((l) => l.code === resolvedLocale) ?? null
        : null;

  const handleImportFile = async (file: File) => {
    setBusy(true);
    try {
      const text = await file.text();
      const stem = file.name.replace(/\.json$/i, '').trim();
      const pack = await importLocaleJson(text, stem || undefined);
      onToast?.(t('locale.imported_toast', { name: pack.name, code: pack.code }), 'success');
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      onToast?.(t('locale.import_failed_toast', { error: msg }), 'error');
    } finally {
      setBusy(false);
    }
  };

  const handleExportTemplate = () => {
    const json = buildEnglishTemplateJson();
    const blob = new Blob([json], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = 'anix-locale-en.json';
    a.click();
    URL.revokeObjectURL(url);
    onToast?.(t('locale.exported_toast', { count: totalKeyCount }), 'success');
  };

  const handleRemove = async (code: string) => {
    setBusy(true);
    try {
      await removeLocale(code);
      onToast?.(t('locale.removed_toast', { code }), 'success');
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      onToast?.(t('locale.remove_failed_toast', { error: msg }), 'error');
    } finally {
      setBusy(false);
    }
  };

  return (
    <div style={cardStyle}>
      <div className="anix-disp-card-title" style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
        <Globe size={13} />
        <span>{t('locale.section_title')}</span>
      </div>

      <div className="anix-disp-row">
        <div className="anix-disp-row-info">
          <span className="anix-disp-row-label">{t('locale.label')}</span>
          <span className="anix-disp-row-desc">{t('locale.desc')}</span>
        </div>
        <select
          className="anix-modal-input"
          style={{ width: 200, height: 32, fontSize: 12.5, padding: '0 8px' }}
          value={localePref}
          disabled={loading || busy}
          onChange={(e) => setLocalePref(e.target.value)}
          aria-label={t('locale.label')}
        >
          <option value="auto">{t('locale.auto_option')}</option>
          <option value="en">{t('locale.en_option')}</option>
          {availableLocales.map((loc) => {
            const pct = totalKeyCount > 0 ? Math.min(100, Math.round((loc.key_count / totalKeyCount) * 100)) : 100;
            return (
              <option key={loc.code} value={loc.code}>
                {loc.name} ({loc.code}) · {pct}%
              </option>
            );
          })}
        </select>
      </div>

      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, marginTop: 8, alignItems: 'center' }}>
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
          style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, padding: '5px 10px' }}
          disabled={busy}
          onClick={() => fileInputRef.current?.click()}
        >
          <Upload size={12.5} />
          <span>{t('locale.import_btn')}</span>
        </button>

        <button
          type="button"
          className="anix-btn-ghost"
          style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, padding: '5px 10px' }}
          onClick={handleExportTemplate}
        >
          <Download size={12.5} />
          <span>{t('locale.export_template_btn')}</span>
        </button>

        <button
          type="button"
          className="anix-btn-ghost"
          style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, padding: '5px 10px' }}
          disabled={busy}
          onClick={() => void refreshLocales()}
          title={t('common.refresh')}
        >
          <RefreshCw size={12.5} />
          <span>{t('common.refresh')}</span>
        </button>

        {selectedExternal && (
          <button
            type="button"
            className="anix-btn-ghost danger"
            style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, padding: '5px 10px' }}
            disabled={busy}
            onClick={() => void handleRemove(selectedExternal.code)}
          >
            <Trash2 size={12.5} />
            <span>
              {t('locale.remove_btn')} ({selectedExternal.code})
            </span>
          </button>
        )}
      </div>

      <div style={{ marginTop: 6, fontSize: 11.5, color: 'var(--anix-alias-label-tertiary)', lineHeight: 1.5 }}>
        {availableLocales.length === 0 ? (
          <span>{t('locale.empty_hint')}</span>
        ) : (
          selectedExternal && (
            <span>
              {selectedExternal.name} ({selectedExternal.code}) ·{' '}
              {t('locale.coverage', {
                count: selectedExternal.key_count,
                total: totalKeyCount,
                pct: Math.min(100, Math.round((selectedExternal.key_count / Math.max(1, totalKeyCount)) * 100)),
              })}
            </span>
          )
        )}
        {localesDir && (
          <div style={{ fontFamily: 'var(--anix-font-family-code)', fontSize: 11, marginTop: 2 }}>
            {t('locale.dir_hint', { dir: localesDir })}
          </div>
        )}
      </div>
    </div>
  );
}
