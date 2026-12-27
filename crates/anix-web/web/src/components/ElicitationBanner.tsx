import { useEffect, useMemo, useState } from 'react';
import { HelpCircle } from 'lucide-react';
import { useI18n } from '../lib/i18n';
import type { ElicitationDecision, ElicitationSummary } from '../types';
import { PromptCard, renderInlineCodeText } from './PromptCard';

interface ElicitationBannerProps {
  elicitations: ElicitationSummary[];
  onResolve: (elicitationId: string, decision: ElicitationDecision) => void;
}

interface ChoiceOption {
  value: string;
  label: string;
}

interface ParsedField {
  key: string;
  title: string;
  required: boolean;
  kind: 'single' | 'multi' | 'boolean' | 'text';
  options: ChoiceOption[];
  otherKey?: string;
}

function questionSortKey(key: string): [number, number, string] {
  const m = /^q(\d+)$/.exec(key);
  if (m) return [0, Number(m[1]), key];
  return [1, 0, key];
}

function extractChoiceOptions(obj: Record<string, unknown>): ChoiceOption[] {
  if (Array.isArray(obj.oneOf)) {
    const out: ChoiceOption[] = [];
    for (const item of obj.oneOf) {
      if (item && typeof item === 'object' && 'const' in item) {
        const val = String((item as Record<string, unknown>).const);
        const title =
          typeof (item as Record<string, unknown>).title === 'string'
            ? String((item as Record<string, unknown>).title)
            : val;
        out.push({ value: val, label: title });
      }
    }
    if (out.length > 0) return out;
  }
  if (Array.isArray(obj.enum)) {
    const names = Array.isArray(obj.enumNames) ? obj.enumNames : [];
    return obj.enum.map((v, idx) => ({
      value: String(v),
      label: typeof names[idx] === 'string' ? String(names[idx]) : String(v),
    }));
  }
  return [];
}

export function parseSchemaFields(summary: ElicitationSummary): ParsedField[] {
  if (summary.mode === 'url' || !summary.requested_schema) return [];
  const props = summary.requested_schema.properties;
  if (!props || typeof props !== 'object') return [];
  const propMap = props as Record<string, Record<string, unknown>>;
  const requiredList = Array.isArray(summary.requested_schema.required)
    ? summary.requested_schema.required.map(String)
    : [];

  const pairedOthers = new Set<string>();
  for (const key of Object.keys(propMap)) {
    if (key.endsWith('_other')) {
      const base = key.slice(0, -'_other'.length);
      if (base in propMap) pairedOthers.add(key);
    }
  }

  const keys = Object.keys(propMap)
    .filter((k) => !pairedOthers.has(k))
    .sort((a, b) => {
      const [ga, na, sa] = questionSortKey(a);
      const [gb, nb, sb] = questionSortKey(b);
      return ga - gb || na - nb || sa.localeCompare(sb);
    });

  return keys.map((key) => {
    const prop = propMap[key] ?? {};
    const title = typeof prop.title === 'string' && prop.title.trim() ? prop.title.trim() : key;
    const required = requiredList.includes(key);
    const otherCandidate = `${key}_other`;
    const otherKey = pairedOthers.has(otherCandidate) ? otherCandidate : undefined;
    const ty = typeof prop.type === 'string' ? prop.type : 'string';

    if (ty === 'boolean') {
      return { key, title, required, kind: 'boolean', options: [], otherKey };
    }
    if (ty === 'array' && prop.items && typeof prop.items === 'object') {
      const opts = extractChoiceOptions(prop.items as Record<string, unknown>);
      if (opts.length > 0) {
        return { key, title, required, kind: 'multi', options: opts, otherKey };
      }
    }
    const opts = extractChoiceOptions(prop);
    if (opts.length > 0) {
      return { key, title, required, kind: 'single', options: opts, otherKey };
    }
    return { key, title, required, kind: 'text', options: [], otherKey };
  });
}

export function ElicitationBanner({ elicitations, onResolve }: ElicitationBannerProps) {
  const { t } = useI18n();
  const front = elicitations[0];
  const fields = useMemo(() => (front ? parseSchemaFields(front) : []), [front]);

  const [values, setValues] = useState<Record<string, unknown>>({});
  const [otherValues, setOtherValues] = useState<Record<string, string>>({});

  useEffect(() => {
    if (!front) return;
    const initial: Record<string, unknown> = {};
    for (const f of fields) {
      if (f.kind === 'single' && f.options.length > 0) {
        initial[f.key] = f.options[0].value;
      } else if (f.kind === 'multi') {
        initial[f.key] = [];
      } else if (f.kind === 'boolean') {
        initial[f.key] = true;
      } else {
        initial[f.key] = '';
      }
    }
    setValues(initial);
    setOtherValues({});
  }, [front?.elicitation_id, fields]);

  if (!front) return null;

  const handleSubmit = () => {
    const content: Record<string, unknown> = {};
    for (const f of fields) {
      const val = values[f.key];
      if (val !== undefined) {
        content[f.key] = val;
      }
      if (f.otherKey) {
        const other = (otherValues[f.otherKey] ?? '').trim();
        if (other) {
          content[f.otherKey] = other;
        }
      }
    }
    onResolve(front.elicitation_id, { action: 'accept', content });
  };

  return (
    <div className="anix-approval-outer">
      <PromptCard
        tone="question"
        icon={<HelpCircle size={15} style={{ flex: 'none' }} />}
        title={
          <>
            Agent question [{front.worker_id}]
            {elicitations.length > 1 ? ` · +${elicitations.length - 1} queued` : ''}
          </>
        }
        body={
          <div className="anix-prompt-stack">
            {front.message && (
              <div className="anix-prompt-message">{renderInlineCodeText(front.message)}</div>
            )}

            {front.mode === 'url' && front.url && (
              <a
                href={front.url}
                target="_blank"
                rel="noreferrer"
                style={{ fontSize: 12.5, wordBreak: 'break-all' }}
              >
                {front.url}
              </a>
            )}

            {fields.map((field) => (
              <div key={field.key} className="anix-prompt-field">
                <div className="anix-prompt-field-title">
                  {field.title}
                  {field.required ? ' *' : ''}
                </div>

                {field.kind === 'single' && (
                  <div className="anix-prompt-options">
                    {field.options.map((opt) => {
                      const selected = values[field.key] === opt.value;
                      return (
                        <label
                          key={opt.value}
                          className={`anix-prompt-option${selected ? ' is-selected' : ''}`}
                        >
                          <input
                            type="radio"
                            name={`elc-${front.elicitation_id}-${field.key}`}
                            checked={selected}
                            onChange={() =>
                              setValues((prev) => ({ ...prev, [field.key]: opt.value }))
                            }
                          />
                          <span>{opt.label}</span>
                        </label>
                      );
                    })}
                    {field.otherKey && (
                      <input
                        type="text"
                        className="anix-modal-input anix-prompt-text-input"
                        placeholder={t('elicitation.other_placeholder')}
                        value={otherValues[field.otherKey] ?? ''}
                        onChange={(e) => {
                          const ok = field.otherKey!;
                          setOtherValues((prev) => ({ ...prev, [ok]: e.target.value }));
                        }}
                      />
                    )}
                  </div>
                )}

                {field.kind === 'multi' && (
                  <div className="anix-prompt-options">
                    {field.options.map((opt) => {
                      const arr = Array.isArray(values[field.key])
                        ? (values[field.key] as string[])
                        : [];
                      const checked = arr.includes(opt.value);
                      return (
                        <label
                          key={opt.value}
                          className={`anix-prompt-option${checked ? ' is-selected' : ''}`}
                        >
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={() => {
                              const next = checked
                                ? arr.filter((v) => v !== opt.value)
                                : [...arr, opt.value];
                              setValues((prev) => ({ ...prev, [field.key]: next }));
                            }}
                          />
                          <span>{opt.label}</span>
                        </label>
                      );
                    })}
                    {field.otherKey && (
                      <input
                        type="text"
                        className="anix-modal-input anix-prompt-text-input"
                        placeholder={t('elicitation.other_placeholder')}
                        value={otherValues[field.otherKey] ?? ''}
                        onChange={(e) => {
                          const ok = field.otherKey!;
                          setOtherValues((prev) => ({ ...prev, [ok]: e.target.value }));
                        }}
                      />
                    )}
                  </div>
                )}

                {field.kind === 'boolean' && (
                  <label
                    className={`anix-prompt-option${values[field.key] ? ' is-selected' : ''}`}
                  >
                    <input
                      type="checkbox"
                      checked={Boolean(values[field.key])}
                      onChange={(e) =>
                        setValues((prev) => ({ ...prev, [field.key]: e.target.checked }))
                      }
                    />
                    <span>{values[field.key] ? t('common.yes') : t('common.no')}</span>
                  </label>
                )}

                {field.kind === 'text' && (
                  <input
                    type="text"
                    className="anix-modal-input anix-prompt-text-input"
                    value={String(values[field.key] ?? '')}
                    onChange={(e) =>
                      setValues((prev) => ({ ...prev, [field.key]: e.target.value }))
                    }
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') handleSubmit();
                    }}
                  />
                )}
              </div>
            ))}
          </div>
        }
        actions={
          <>
            <button
              type="button"
              className="anix-btn-ghost"
              onClick={() => onResolve(front.elicitation_id, { action: 'cancel' })}
            >
              {t('common.cancel')}
            </button>
            <button
              type="button"
              className="anix-btn-ghost danger"
              onClick={() => onResolve(front.elicitation_id, { action: 'decline' })}
            >
              {t('elicitation.decline')}
            </button>
            <button type="button" className="anix-btn-primary" onClick={handleSubmit}>
              {t('elicitation.submit')}
            </button>
          </>
        }
      />
    </div>
  );
}
