import { useCallback, useEffect, useMemo, useState } from 'react';
import { Activity, Loader2, Play, RefreshCw, Sliders } from 'lucide-react';
import { invokeHiveNodeTool, type HiveNodeToolResponseDto, type NodeCapabilityActionDto } from '../api';
import { allowAutoQuery } from '../lib/deviceTools';

interface JsonSchemaProperty {
  type?: string;
  description?: string;
  minimum?: number;
  maximum?: number;
  default?: unknown;
  enum?: unknown[];
}

function extractSchemaProperties(
  parameters?: Record<string, unknown>,
): { props: Record<string, JsonSchemaProperty>; required: Set<string> } {
  if (!parameters || typeof parameters !== 'object') {
    return { props: {}, required: new Set() };
  }
  const rawProps = parameters.properties;
  const props: Record<string, JsonSchemaProperty> =
    rawProps && typeof rawProps === 'object' && !Array.isArray(rawProps)
      ? (rawProps as Record<string, JsonSchemaProperty>)
      : {};
  const rawReq = parameters.required;
  const required = new Set<string>(
    Array.isArray(rawReq) ? rawReq.filter((x): x is string => typeof x === 'string') : [],
  );
  return { props, required };
}

function buildInitialArgs(action: NodeCapabilityActionDto): Record<string, unknown> {
  const { props } = extractSchemaProperties(action.parameters);
  const out: Record<string, unknown> = {};
  for (const [key, spec] of Object.entries(props)) {
    if (spec.default !== undefined) {
      out[key] = spec.default;
    } else if (Array.isArray(spec.enum) && spec.enum.length > 0) {
      out[key] = spec.enum[0];
    } else if (spec.type === 'boolean') {
      out[key] = false;
    } else if (spec.type === 'integer' || spec.type === 'number') {
      out[key] = typeof spec.minimum === 'number' ? spec.minimum : 0;
    } else if (spec.type === 'object' || spec.type === 'array') {
      out[key] = spec.type === 'array' ? '[]' : '{}';
    } else {
      out[key] = '';
    }
  }
  return out;
}

function coerceArgsForInvoke(
  action: NodeCapabilityActionDto,
  draft: Record<string, unknown>,
): Record<string, unknown> {
  const { props } = extractSchemaProperties(action.parameters);
  const out: Record<string, unknown> = {};
  for (const [key, spec] of Object.entries(props)) {
    const val = draft[key];
    if (val === undefined || val === '') continue;
    if (spec.type === 'integer') {
      const n = typeof val === 'number' ? val : Number.parseInt(String(val), 10);
      if (!Number.isNaN(n)) out[key] = Math.trunc(n);
    } else if (spec.type === 'number') {
      const n = typeof val === 'number' ? val : Number(val);
      if (!Number.isNaN(n)) out[key] = n;
    } else if (spec.type === 'boolean') {
      out[key] = Boolean(val);
    } else if (spec.type === 'object' || spec.type === 'array') {
      if (typeof val === 'string') {
        try {
          out[key] = JSON.parse(val);
        } catch {
          out[key] = val;
        }
      } else {
        out[key] = val;
      }
    } else {
      out[key] = val;
    }
  }
  return out;
}

export function fmtLatency(ms: number | undefined): string {
  if (ms == null) return '';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  return `${(ms / 1000).toFixed(2)}s`;
}

export function fmtClock(ts: number): string {
  return new Date(ts).toLocaleTimeString([], { hour12: false });
}

function fmtBytesCompact(bytes: number): string {
  if (!Number.isFinite(bytes)) return String(bytes);
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function fmtDurationCompact(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return String(ms);
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const sec = Math.floor(ms / 1000);
  if (sec < 60) return `${(ms / 1000).toFixed(1)}s`;
  const min = Math.floor(sec / 60);
  const remS = sec % 60;
  if (min < 60) return remS > 0 ? `${min}m ${remS}s` : `${min}m`;
  const hr = Math.floor(min / 60);
  const remM = min % 60;
  return remM > 0 ? `${hr}h ${remM}m` : `${hr}h`;
}

function prettyMetricKey(raw: string): string {
  return raw
    .replace(/_(bytes|ms|dbm|pct|mv|c)$/i, '')
    .replace(/_/g, ' ')
    .trim();
}

function isRgbObject(v: unknown): v is { r: number; g: number; b: number } {
  if (!v || typeof v !== 'object' || Array.isArray(v)) return false;
  const o = v as Record<string, unknown>;
  return (
    typeof o.r === 'number' &&
    typeof o.g === 'number' &&
    typeof o.b === 'number' &&
    Object.keys(o).length <= 4
  );
}

function formatMetricValue(key: string, v: unknown): { display: string; title: string; swatch?: string } {
  if (isRgbObject(v)) {
    const color = `rgb(${v.r}, ${v.g}, ${v.b})`;
    return { display: `${v.r}, ${v.g}, ${v.b}`, title: color, swatch: color };
  }
  if (typeof v === 'number') {
    const lower = key.toLowerCase();
    if (lower.endsWith('_pct')) return { display: `${v}%`, title: `${v}%` };
    if (lower.endsWith('_temp_c')) return { display: `${v} °C`, title: `${v} °C` };
    if (lower.endsWith('_mv')) return { display: `${v} mV`, title: `${v} mV` };
    if (lower.endsWith('_bytes')) {
      return { display: fmtBytesCompact(v), title: `${v.toLocaleString()} bytes` };
    }
    if (lower.endsWith('_ms')) {
      return { display: fmtDurationCompact(v), title: `${v.toLocaleString()} ms` };
    }
    if (lower.endsWith('_dbm')) {
      return { display: `${v} dBm`, title: `${v} dBm` };
    }
    return { display: String(v), title: String(v) };
  }
  if (typeof v === 'string') {
    if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/.test(v)) {
      const parsed = Date.parse(v);
      if (!Number.isNaN(parsed)) {
        const d = new Date(parsed);
        const pad = (n: number) => String(n).padStart(2, '0');
        return {
          display: `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`,
          title: v,
        };
      }
    }
    return { display: v, title: v };
  }
  if (typeof v === 'boolean') {
    return { display: v ? 'true' : 'false', title: String(v) };
  }
  const json = JSON.stringify(v);
  return { display: json, title: json };
}

const RGB_PRESETS: Array<{ label: string; r: number; g: number; b: number }> = [
  { label: 'Off', r: 0, g: 0, b: 0 },
  { label: 'Warm', r: 64, g: 32, b: 8 },
  { label: 'White', r: 48, g: 48, b: 48 },
  { label: 'Red', r: 64, g: 0, b: 0 },
  { label: 'Green', r: 0, g: 64, b: 0 },
  { label: 'Blue', r: 0, g: 24, b: 72 },
  { label: 'Cyan', r: 0, g: 56, b: 56 },
];

interface QueryCardProps {
  device: boolean;
  nodeId: string;
  action: NodeCapabilityActionDto;
  online: boolean;
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

function QueryCard({ device, nodeId, action, online, onToast }: QueryCardProps) {
  const { props } = useMemo(() => extractSchemaProperties(action.parameters), [action.parameters]);
  const hasParams = Object.keys(props).length > 0;
  const automatic = !hasParams && allowAutoQuery(action, device);
  const [draft, setDraft] = useState<Record<string, unknown>>(() => buildInitialArgs(action));
  const [loading, setLoading] = useState(false);
  const [res, setRes] = useState<HiveNodeToolResponseDto | null>(null);
  const [updatedAt, setUpdatedAt] = useState<number | null>(null);
  const [autoRefresh, setAutoRefresh] = useState(false);

  const runQuery = useCallback(
    async (silent = false) => {
      if (!online) return;
      setLoading(true);
      try {
        const args = coerceArgsForInvoke(action, draft);
        const out = await invokeHiveNodeTool(nodeId, action.name, args, 15);
        setRes(out);
        setUpdatedAt(Date.now());
        if (!out.ok && !silent) {
          onToast(out.error || out.raw || `${action.name} failed`, 'error');
        }
      } catch (err) {
        if (!silent) onToast((err as Error).message, 'error');
      } finally {
        setLoading(false);
      }
    },
    [action, draft, nodeId, online, onToast],
  );

  // Auto-run parameterless query once on mount when node is online
  useEffect(() => {
    if (automatic && online) {
      void runQuery(true);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [nodeId, action.name, online, automatic]);

  // Optional auto-refresh interval (paused when tab is hidden)
  useEffect(() => {
    if (!automatic || !autoRefresh || !online) return;
    const ms = Math.max(2000, action.ui?.auto_refresh_ms ?? 5000);
    const id = window.setInterval(() => {
      if (document.visibilityState === 'visible') {
        void runQuery(true);
      }
    }, ms);
    return () => window.clearInterval(id);
  }, [automatic, autoRefresh, online, action.ui?.auto_refresh_ms, runQuery]);

  const structuredObj =
    res?.result && typeof res.result === 'object' && !Array.isArray(res.result)
      ? (res.result as Record<string, unknown>)
      : null;

  return (
    <div className="anix-light-card">
      <div className="anix-light-card-head">
        <div className="anix-light-card-title-group">
          <Activity size={13} className="anix-light-card-ico" />
          <span className="anix-light-card-name">{action.name}</span>
          <span className="anix-light-kind-tag query">query</span>
        </div>
        <div className="anix-light-card-actions">
          {automatic && (
            <label className="anix-light-autorefresh" title="Auto refresh telemetry">
              <input
                type="checkbox"
                checked={autoRefresh}
                onChange={(e) => setAutoRefresh(e.target.checked)}
                disabled={!online}
              />
              <span>Auto</span>
            </label>
          )}
          <button
            type="button"
            className="anix-hive-btn"
            disabled={loading || !online}
            onClick={() => void runQuery(false)}
          >
            {loading ? <Loader2 size={11} className="anix-spin" /> : <RefreshCw size={11} />}
            <span>Read</span>
          </button>
        </div>
      </div>

      {action.description && <div className="anix-light-card-desc">{action.description}</div>}

      {hasParams && (
        <div className="anix-light-form-grid">
          {Object.entries(props).map(([key, spec]) => (
            <label key={key} className="anix-light-field">
              <span className="anix-light-field-label">{key}</span>
              <input
                type={spec.type === 'integer' || spec.type === 'number' ? 'number' : 'text'}
                className="anix-modal-input anix-light-input"
                value={String(draft[key] ?? '')}
                min={spec.minimum}
                max={spec.maximum}
                placeholder={spec.description || key}
                onChange={(e) => setDraft((prev) => ({ ...prev, [key]: e.target.value }))}
              />
            </label>
          ))}
        </div>
      )}

      {res && (
        <div className="anix-light-result-box">
          <div className="anix-light-result-meta">
            <span className={`anix-light-status-pill ${res.ok ? 'ok' : 'err'}`}>
              {res.ok ? 'OK' : `exit ${res.exit_code ?? 1}`}
            </span>
            <span>{fmtLatency(res.latency_ms)}</span>
            {updatedAt && <span>{fmtClock(updatedAt)}</span>}
          </div>
          {structuredObj ? (
            <div className="anix-light-kv-grid">
              {Object.entries(structuredObj).map(([k, v]) => {
                const formatted = formatMetricValue(k, v);
                return (
                  <div key={k} className="anix-light-kv-item" title={`${k}: ${formatted.title}`}>
                    <span className="k">{prettyMetricKey(k)}</span>
                    <span className="v">
                      {formatted.swatch && (
                        <span
                          className="anix-light-kv-swatch"
                          style={{ backgroundColor: formatted.swatch }}
                        />
                      )}
                      <span className="v-txt">{formatted.display}</span>
                    </span>
                  </div>
                );
              })}
            </div>
          ) : (
            <pre className="anix-light-raw-out">{res.raw || res.error || '(empty)'}</pre>
          )}
        </div>
      )}
    </div>
  );
}

interface ActionCardProps {
  nodeId: string;
  action: NodeCapabilityActionDto;
  online: boolean;
  onSuccess?: (actionName: string) => void;
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

function ActionCard({ nodeId, action, online, onSuccess, onToast }: ActionCardProps) {
  const { props, required } = useMemo(
    () => extractSchemaProperties(action.parameters),
    [action.parameters],
  );
  const [draft, setDraft] = useState<Record<string, unknown>>(() => buildInitialArgs(action));
  const [running, setRunning] = useState(false);
  const [confirmPending, setConfirmPending] = useState(false);
  const [res, setRes] = useState<HiveNodeToolResponseDto | null>(null);

  const isRgbWidget = action.ui?.widget === 'rgb_sliders';

  const execute = async (overrideArgs?: Record<string, unknown>) => {
    if (!online) return;
    const missing = [...required].find(key => {
      const value = (overrideArgs ?? draft)[key];
      return value == null || (typeof value === 'string' && !value.trim());
    });
    if (missing) {
      onToast(`${missing} is required`, 'error');
      return;
    }
    if (action.ui?.confirm && !confirmPending && !overrideArgs) {
      setConfirmPending(true);
      return;
    }
    setConfirmPending(false);
    setRunning(true);
    try {
      const args = overrideArgs ?? coerceArgsForInvoke(action, draft);
      const out = await invokeHiveNodeTool(nodeId, action.name, args, 15);
      setRes(out);
      if (out.ok) {
        onToast(`${action.name} ok (${fmtLatency(out.latency_ms)})`, 'success');
        onSuccess?.(action.name);
      } else {
        onToast(out.error || out.raw || `${action.name} failed`, 'error');
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setRunning(false);
    }
  };

  const rVal = Number(draft.r ?? 0);
  const gVal = Number(draft.g ?? 0);
  const bVal = Number(draft.b ?? 0);

  return (
    <div className="anix-light-card">
      <div className="anix-light-card-head">
        <div className="anix-light-card-title-group">
          <Sliders size={13} className="anix-light-card-ico" />
          <span className="anix-light-card-name">{action.name}</span>
          <span className={`anix-light-kind-tag ${action.kind === 'control' ? 'control' : 'action'}`}>
            {action.kind}
          </span>
        </div>
        <button
          type="button"
          className={`anix-light-invoke-btn${confirmPending ? ' danger' : ''}`}
          disabled={running || !online}
          onClick={() => void execute()}
        >
          {running ? <Loader2 size={11} className="anix-spin" /> : <Play size={10.5} />}
          <span>{confirmPending ? 'Confirm' : 'Run'}</span>
        </button>
      </div>

      {action.description && <div className="anix-light-card-desc">{action.description}</div>}

      {isRgbWidget ? (
        <div className="anix-light-rgb-box">
          <div className="anix-light-rgb-top">
            <span
              className="anix-light-rgb-swatch"
              style={{ backgroundColor: `rgb(${rVal}, ${gVal}, ${bVal})` }}
              title={`rgb(${rVal}, ${gVal}, ${bVal})`}
            />
            <div className="anix-light-rgb-presets">
              {RGB_PRESETS.map((p) => (
                <button
                  key={p.label}
                  type="button"
                  className="anix-light-rgb-preset"
                  disabled={!online || running}
                  onClick={() => {
                    setDraft({ r: p.r, g: p.g, b: p.b });
                    void execute({ r: p.r, g: p.g, b: p.b });
                  }}
                >
                  <span
                    className="anix-light-rgb-dot"
                    style={{ backgroundColor: `rgb(${p.r}, ${p.g}, ${p.b})` }}
                  />
                  <span>{p.label}</span>
                </button>
              ))}
            </div>
          </div>
          {(['r', 'g', 'b'] as const).map((ch) => {
            const val = Number(draft[ch] ?? 0);
            const accent = ch === 'r' ? '#ef4444' : ch === 'g' ? '#22c55e' : '#3b82f6';
            return (
              <div key={ch} className="anix-light-slider-row">
                <span className="anix-light-slider-ch" style={{ color: accent }}>
                  {ch.toUpperCase()}
                </span>
                <input
                  type="range"
                  min={0}
                  max={255}
                  value={val}
                  style={{ accentColor: accent }}
                  className="anix-light-slider"
                  onChange={(e) =>
                    setDraft((prev) => ({ ...prev, [ch]: Number(e.target.value) }))
                  }
                />
                <span className="anix-light-slider-num">{val}</span>
              </div>
            );
          })}
        </div>
      ) : Object.keys(props).length > 0 ? (
        <div className="anix-light-form-grid">
          {Object.entries(props).map(([key, spec]) => {
            const val = draft[key];
            const isReq = required.has(key);
            const isNum = spec.type === 'integer' || spec.type === 'number';
            const boundedSlider =
              isNum &&
              typeof spec.minimum === 'number' &&
              typeof spec.maximum === 'number' &&
              spec.maximum - spec.minimum <= 255 &&
              !Array.isArray(spec.enum);

            return (
              <div key={key} className="anix-light-field">
                <span className="anix-light-field-label">
                  {key}
                  {isReq ? ' *' : ''}
                  {spec.description ? (
                    <span className="anix-light-field-hint"> · {spec.description}</span>
                  ) : null}
                </span>

                {Array.isArray(spec.enum) && spec.enum.length > 0 ? (
                  <select
                    className="anix-modal-input anix-light-input"
                    value={String(val ?? '')}
                    onChange={(e) => setDraft((prev) => ({ ...prev, [key]: e.target.value }))}
                  >
                    {spec.enum.map((opt) => (
                      <option key={String(opt)} value={String(opt)}>
                        {String(opt)}
                      </option>
                    ))}
                  </select>
                ) : spec.type === 'boolean' ? (
                  <label className="anix-light-bool-toggle">
                    <input
                      type="checkbox"
                      checked={Boolean(val)}
                      onChange={(e) =>
                        setDraft((prev) => ({ ...prev, [key]: e.target.checked }))
                      }
                    />
                    <span>{Boolean(val) ? 'true' : 'false'}</span>
                  </label>
                ) : boundedSlider ? (
                  <div className="anix-light-slider-row">
                    <input
                      type="range"
                      min={spec.minimum}
                      max={spec.maximum}
                      value={Number(val ?? spec.minimum ?? 0)}
                      className="anix-light-slider"
                      onChange={(e) =>
                        setDraft((prev) => ({ ...prev, [key]: Number(e.target.value) }))
                      }
                    />
                    <span className="anix-light-slider-num">{Number(val ?? 0)}</span>
                  </div>
                ) : spec.type === 'object' || spec.type === 'array' ? (
                  <textarea
                    rows={2}
                    className="anix-modal-input anix-light-textarea"
                    value={typeof val === 'string' ? val : JSON.stringify(val ?? {})}
                    onChange={(e) => setDraft((prev) => ({ ...prev, [key]: e.target.value }))}
                  />
                ) : (
                  <input
                    type={isNum ? 'number' : 'text'}
                    className="anix-modal-input anix-light-input"
                    min={spec.minimum}
                    max={spec.maximum}
                    value={String(val ?? '')}
                    onChange={(e) => setDraft((prev) => ({ ...prev, [key]: e.target.value }))}
                  />
                )}
              </div>
            );
          })}
        </div>
      ) : null}

      {res && (
        <div className="anix-light-result-box">
          <div className="anix-light-result-meta">
            <span className={`anix-light-status-pill ${res.ok ? 'ok' : 'err'}`}>
              {res.ok ? 'OK' : `exit ${res.exit_code ?? 1}`}
            </span>
            <span>{fmtLatency(res.latency_ms)}</span>
          </div>
          <pre className="anix-light-raw-out">
            {res.result != null
              ? JSON.stringify(res.result, null, 2)
              : res.raw || res.error || '(ok)'}
          </pre>
        </div>
      )}
    </div>
  );
}

interface DeviceToolCardsProps extends Omit<ActionCardProps, 'action'> {
  actions: NodeCapabilityActionDto[];
  device: boolean;
}

export function DeviceToolCards({ actions, device, onSuccess, ...props }: DeviceToolCardsProps) {
  // Keep the common Android controls together above the remaining schema forms.
  const priority = (action: NodeCapabilityActionDto) => {
    if (device && action.name === 'device_info') return 0;
    if (device && action.name === 'notify_owner') return 1;
    return action.kind === 'query' ? 2 : 3;
  };
  const ordered = [...actions].sort((a, b) => priority(a) - priority(b));
  return (
    <div className="anix-light-insp-cards">
      {ordered.map((action, idx) => action.kind === 'query' ? (
        <QueryCard key={`${action.kind}:${action.name}:${idx}`} {...props} action={action} device={device} />
      ) : (
        <ActionCard key={`${action.kind}:${action.name}:${idx}`} {...props} action={action} onSuccess={onSuccess} />
      ))}
    </div>
  );
}
