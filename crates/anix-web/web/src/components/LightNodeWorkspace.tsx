import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  ArrowUp,
  Bell,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Cpu,
  Loader2,
  Menu,
  Network,
  PanelRight,
  Play,
  RefreshCw,
  Search,
  Settings,
  ShieldCheck,
  Sliders,
  Trash2,
  Wrench,
  X,
  Zap,
} from 'lucide-react';
import {
  fetchHiveNodeDescribe,
  invokeHiveNodeTool,
  pingHiveNode,
  sendHiveNodeChat,
  type HiveNodeDescribeResponseDto,
  type HiveNodeToolResponseDto,
  type NodeCapabilityActionDto,
} from '../api';
import { copyTextToClipboard } from '../lib/clipboard';
import { renderMarkdownHtml } from '../lib/markdown';
import { hydrateRichContent } from '../lib/richRender';
import type { GlobalMeshNode } from '../types';

interface LightNodeWorkspaceProps {
  node: GlobalMeshNode;
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  onBackToLocal: () => void;
  onOpenHiveTopology: (nodeId: string) => void;
  onOpenCommandPalette?: () => void;
  unreadNotifications?: number;
  onOpenNotifications?: () => void;
  onOpenSecurity?: () => void;
  onOpenSettings?: () => void;
  suggestedModels?: string[];
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

interface LightChatEntry {
  id: string;
  role: 'user' | 'assistant';
  text: string;
  ts: number;
  target?: string;
  latencyMs?: number;
  exitCode?: number;
  error?: boolean;
}

interface JsonSchemaProperty {
  type?: string;
  description?: string;
  minimum?: number;
  maximum?: number;
  default?: unknown;
  enum?: unknown[];
}

const MAX_CHAT_ITEMS = 50;

function chatStorageKey(nodeId: string): string {
  return `anix.lightChat.${nodeId}`;
}

function loadChatHistory(nodeId: string): LightChatEntry[] {
  try {
    const raw = window.localStorage.getItem(chatStorageKey(nodeId));
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.slice(-MAX_CHAT_ITEMS) as LightChatEntry[];
  } catch {
    return [];
  }
}

function saveChatHistory(nodeId: string, entries: LightChatEntry[]) {
  try {
    window.localStorage.setItem(
      chatStorageKey(nodeId),
      JSON.stringify(entries.slice(-MAX_CHAT_ITEMS)),
    );
  } catch {
    // ignore storage quota errors
  }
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

function fmtLatency(ms: number | undefined): string {
  if (ms == null) return '';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  return `${(ms / 1000).toFixed(2)}s`;
}

function fmtClock(ts: number): string {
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
    .replace(/_(bytes|ms|dbm)$/i, '')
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
  nodeId: string;
  action: NodeCapabilityActionDto;
  online: boolean;
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

function QueryCard({ nodeId, action, online, onToast }: QueryCardProps) {
  const { props } = useMemo(() => extractSchemaProperties(action.parameters), [action.parameters]);
  const hasParams = Object.keys(props).length > 0;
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
    if (!hasParams && online) {
      void runQuery(true);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [nodeId, action.name, online]);

  // Optional auto-refresh interval (paused when tab is hidden)
  useEffect(() => {
    if (!autoRefresh || !online) return;
    const ms = Math.max(2000, action.ui?.auto_refresh_ms ?? 5000);
    const id = window.setInterval(() => {
      if (document.visibilityState === 'visible') {
        void runQuery(true);
      }
    }, ms);
    return () => window.clearInterval(id);
  }, [autoRefresh, online, action.ui?.auto_refresh_ms, runQuery]);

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
          {!hasParams && (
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

function recentModelsKey(nodeId: string): string {
  return `anix.lightRecentModels.${nodeId}`;
}

function loadRecentModels(nodeId: string): string[] {
  try {
    const raw = window.localStorage.getItem(recentModelsKey(nodeId));
    if (!raw) return [];
    const arr = JSON.parse(raw);
    return Array.isArray(arr) ? arr.filter((x): x is string => typeof x === 'string' && x.trim().length > 0) : [];
  } catch {
    return [];
  }
}

function saveRecentModel(nodeId: string, model: string): string[] {
  const clean = model.trim();
  if (!clean) return loadRecentModels(nodeId);
  const next = [clean, ...loadRecentModels(nodeId).filter((m) => m !== clean)].slice(0, 8);
  try {
    window.localStorage.setItem(recentModelsKey(nodeId), JSON.stringify(next));
  } catch {
    // ignore
  }
  return next;
}

function cleanDeviceHistoryText(raw: string): string {
  const trimmed = raw.trim();
  const bodyMarker = /\n\n([\s\S]+)$/.exec(trimmed);
  if (/^(?:From:|\[Hive Envelope|To:|Reply-To:)/i.test(trimmed) && bodyMarker?.[1]) {
    return bodyMarker[1].trim();
  }
  return trimmed;
}

function LightAssistantMarkdown({ text }: { text: string }) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const html = useMemo(() => renderMarkdownHtml(text, false), [text]);
  useEffect(() => {
    if (hostRef.current) {
      hydrateRichContent(hostRef.current, false);
    }
  }, [html]);
  return (
    <div
      ref={hostRef}
      className="anix-assistant-body"
      dangerouslySetInnerHTML={{ __html: html }}
    />
  );
}

function LightCopyBtn({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      className="anix-msg-action-btn"
      title={copied ? 'Copied' : 'Copy reply'}
      onClick={() => {
        void copyTextToClipboard(text).then((ok) => {
          if (!ok) return;
          setCopied(true);
          window.setTimeout(() => setCopied(false), 1400);
        });
      }}
    >
      {copied ? <Check size={13} /> : <Copy size={13} />}
    </button>
  );
}

export function LightNodeWorkspace({
  node,
  isMobile,
  onOpenMobileMenu,
  onOpenHiveTopology,
  onOpenCommandPalette,
  unreadNotifications = 0,
  onOpenNotifications,
  onOpenSecurity,
  onOpenSettings,
  suggestedModels = [],
  onToast,
}: LightNodeWorkspaceProps) {
  const [describeResp, setDescribeResp] = useState<HiveNodeDescribeResponseDto | null>(null);
  const [describing, setDescribing] = useState(false);
  const [inspectorOpen, setInspectorOpen] = useState(!isMobile);
  const [historySource, setHistorySource] = useState<'device' | 'local'>('local');
  const [syncingHistory, setSyncingHistory] = useState(false);
  const [deviceSessionId, setDeviceSessionId] = useState<string>(
    () => node.labels?.session_id || `${node.id} · main`,
  );

  // Generic model / endpoint switcher (backed by `describe.model` + 0-LLM `set_model`)
  const [deviceModel, setDeviceModel] = useState<string>('');
  const [deviceDialect, setDeviceDialect] = useState<string>('');
  const [modelMenuOpen, setModelMenuOpen] = useState(false);
  const [modelDraft, setModelDraft] = useState('');
  const [showEndpointOpts, setShowEndpointOpts] = useState(false);
  const [dialectDraft, setDialectDraft] = useState('');
  const [baseUrlDraft, setBaseUrlDraft] = useState('');
  const [apiKeyDraft, setApiKeyDraft] = useState('');
  const [savingModel, setSavingModel] = useState(false);
  const [recentDeviceModels, setRecentDeviceModels] = useState<string[]>(() =>
    loadRecentModels(node.id),
  );
  const modelMenuRef = useRef<HTMLDivElement | null>(null);

  const [pinging, setPinging] = useState(false);
  const [lastPingMs, setLastPingMs] = useState<number | null>(null);

  // Raw direct tool caller (handy for ad-hoc testing)
  const [rawToolOpen, setRawToolOpen] = useState(false);
  const [rawToolName, setRawToolName] = useState('');
  const [rawToolArgs, setRawToolArgs] = useState('{}');
  const [rawToolRunning, setRawToolRunning] = useState(false);
  const [rawToolResp, setRawToolResp] = useState<HiveNodeToolResponseDto | null>(null);

  // Unified conversation stream
  const [chatEntries, setChatEntries] = useState<LightChatEntry[]>(() =>
    loadChatHistory(node.id),
  );
  const [chatInput, setChatInput] = useState('');
  const [chatTargetCap, setChatTargetCap] = useState<string>('');
  const [chatSending, setChatSending] = useState(false);
  const chatScrollRef = useRef<HTMLDivElement | null>(null);
  const composerRef = useRef<HTMLTextAreaElement | null>(null);
  const nodeOnlineRef = useRef(node.online);
  nodeOnlineRef.current = node.online;
  const nodeCapsRef = useRef(node.capabilities);
  nodeCapsRef.current = node.capabilities;
  const onToastRef = useRef(onToast);
  onToastRef.current = onToast;
  const prevOnlineRef = useRef(node.online);

  const loadDeviceHistory = useCallback(async () => {
    if (!nodeOnlineRef.current) return;
    setSyncingHistory(true);
    try {
      const res = await invokeHiveNodeTool(node.id, 'session_history', { limit: 40 }, 12);
      if (!res.ok || !res.result || typeof res.result !== 'object') return;
      const obj = res.result as {
        ok?: boolean;
        session_id?: string;
        messages?: Array<{
          id?: number | string;
          role?: string;
          text?: string;
          ts?: string;
          from?: string;
        }>;
      };
      if (obj.ok === false || !Array.isArray(obj.messages)) return;
      if (obj.session_id && obj.session_id.trim()) {
        setDeviceSessionId(obj.session_id.trim());
      }
      const mapped: LightChatEntry[] = obj.messages
        .filter(
          (m) =>
            (m.role === 'user' || m.role === 'assistant') &&
            typeof m.text === 'string' &&
            m.text.trim(),
        )
        .map((m, idx) => {
          const parsedTs = m.ts ? Date.parse(m.ts) : Number.NaN;
          return {
            id: `wal-${m.id ?? idx}`,
            role: m.role === 'user' ? 'user' : 'assistant',
            text:
              m.role === 'user' ? cleanDeviceHistoryText(m.text || '') : (m.text || '').trim(),
            ts: Number.isNaN(parsedTs) ? Date.now() : parsedTs,
            target: m.from ? `from ${m.from}` : undefined,
          };
        });
      setChatEntries(mapped);
      saveChatHistory(node.id, mapped);
      setHistorySource('device');
    } catch {
      // Older firmware without `session_history` silently keeps local cache.
    } finally {
      setSyncingHistory(false);
    }
  }, [node.id]);

  const loadDescribe = useCallback(
    async (force = false) => {
      setDescribing(true);
      try {
        const res = await fetchHiveNodeDescribe(node.id, force);
        setDescribeResp(res);
        if (res.schema?.model && res.schema.model.trim()) {
          setDeviceModel(res.schema.model.trim());
        }
        if (res.schema?.dialect && res.schema.dialect.trim()) {
          setDeviceDialect(res.schema.dialect.trim());
        }
        const hasToolDirect =
          Boolean(res.schema?.supports_history) ||
          Boolean(res.schema?.supports_tool_direct) ||
          nodeCapsRef.current.includes(`tool.${node.id}`);
        if (hasToolDirect && nodeOnlineRef.current) {
          void loadDeviceHistory();
        }
        if (force && res.source === 'describe') {
          onToastRef.current(`Synced ${node.id} (${fmtLatency(res.latency_ms)})`, 'success');
        }
      } catch (err) {
        onToastRef.current((err as Error).message, 'error');
      } finally {
        setDescribing(false);
      }
    },
    [node.id, loadDeviceHistory],
  );

  // Only reset view state and trigger initial probe when switching to a different IoT node.
  useEffect(() => {
    setChatEntries(loadChatHistory(node.id));
    setHistorySource('local');
    setDeviceSessionId(node.labels?.session_id || `${node.id} · main`);
    setDeviceModel('');
    setDeviceDialect('');
    setModelMenuOpen(false);
    setRecentDeviceModels(loadRecentModels(node.id));
    setChatTargetCap('');
    setLastPingMs(null);
    setRawToolResp(null);
    prevOnlineRef.current = nodeOnlineRef.current;
    void loadDescribe(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [node.id]);

  useEffect(() => {
    if (!modelMenuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (modelMenuRef.current && !modelMenuRef.current.contains(e.target as Node)) {
        setModelMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setModelMenuOpen(false);
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [modelMenuOpen]);

  // If the same device reconnects (offline -> online), re-sync once without resetting UI state.
  useEffect(() => {
    const wasOnline = prevOnlineRef.current;
    prevOnlineRef.current = node.online;
    if (!wasOnline && node.online) {
      void loadDescribe(false);
    }
  }, [node.online, loadDescribe]);

  useEffect(() => {
    const el = chatScrollRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
  }, [chatEntries, chatSending]);

  useEffect(() => {
    const ta = composerRef.current;
    if (!ta) return;
    ta.style.height = 'auto';
    ta.style.height = `${Math.min(180, Math.max(42, ta.scrollHeight))}px`;
  }, [chatInput]);

  const handlePing = async () => {
    setPinging(true);
    try {
      const res = await pingHiveNode(node.id);
      if (res.ok) {
        setLastPingMs(res.latency_ms);
        onToast(`Pong from ${node.id} · ${fmtLatency(res.latency_ms)}`, 'success');
      } else {
        onToast(res.error || res.reply || 'Ping failed', 'error');
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setPinging(false);
    }
  };

  const handleRawToolInvoke = async () => {
    const tool = rawToolName.trim();
    if (!tool) return;
    let parsedArgs: Record<string, unknown> = {};
    if (rawToolArgs.trim()) {
      try {
        const v = JSON.parse(rawToolArgs);
        if (v && typeof v === 'object' && !Array.isArray(v)) {
          parsedArgs = v as Record<string, unknown>;
        } else {
          onToast('Tool args must be a JSON object', 'error');
          return;
        }
      } catch (err) {
        onToast(`Invalid JSON args: ${(err as Error).message}`, 'error');
        return;
      }
    }
    setRawToolRunning(true);
    try {
      const res = await invokeHiveNodeTool(node.id, tool, parsedArgs, 15);
      setRawToolResp(res);
      if (res.ok && tool === 'reset_session') {
        setChatEntries([]);
        saveChatHistory(node.id, []);
      }
      if (!res.ok) {
        onToast(res.error || res.raw || 'Tool invoke failed', 'error');
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setRawToolRunning(false);
    }
  };

  const handleSendChat = async () => {
    const text = chatInput.trim();
    if (!text || chatSending || !node.online) return;
    const targetLabel = chatTargetCap ? `cap://${chatTargetCap}` : `peer://${node.id}`;
    const userEntry: LightChatEntry = {
      id: `u-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
      role: 'user',
      text,
      ts: Date.now(),
      target: targetLabel,
    };
    const withUser = [...chatEntries, userEntry].slice(-MAX_CHAT_ITEMS);
    setChatEntries(withUser);
    saveChatHistory(node.id, withUser);
    setChatInput('');
    setChatSending(true);
    try {
      const res = await sendHiveNodeChat(node.id, text, chatTargetCap || null, 90);
      const replyEntry: LightChatEntry = {
        id: `a-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
        role: 'assistant',
        text: res.ok
          ? res.reply || '(empty reply)'
          : res.error || res.reply || `exit ${res.exit_code ?? 1}`,
        ts: Date.now(),
        target: res.target || targetLabel,
        latencyMs: res.latency_ms,
        exitCode: res.exit_code,
        error: !res.ok,
      };
      const next = [...withUser, replyEntry].slice(-MAX_CHAT_ITEMS);
      setChatEntries(next);
      saveChatHistory(node.id, next);
    } catch (err) {
      const errEntry: LightChatEntry = {
        id: `e-${Date.now()}`,
        role: 'assistant',
        text: (err as Error).message,
        ts: Date.now(),
        target: targetLabel,
        error: true,
      };
      const next = [...withUser, errEntry].slice(-MAX_CHAT_ITEMS);
      setChatEntries(next);
      saveChatHistory(node.id, next);
    } finally {
      setChatSending(false);
    }
  };

  const handleStreamClick = useCallback((e: React.MouseEvent<HTMLDivElement>) => {
    const copyBtn = (e.target as HTMLElement | null)?.closest<HTMLButtonElement>(
      'button[data-copy-code]',
    );
    if (!copyBtn) return;
    const encoded = copyBtn.getAttribute('data-copy-code');
    if (!encoded) return;
    void copyTextToClipboard(decodeURIComponent(encoded)).then((ok) => {
      if (!ok) return;
      const prev = copyBtn.textContent;
      copyBtn.textContent = 'Copied';
      window.setTimeout(() => {
        copyBtn.textContent = prev || 'Copy';
      }, 1400);
    });
  }, []);

  const handleApplyModel = async (
    nextModel: string,
    extra?: { dialect?: string; baseUrl?: string; apiKey?: string },
  ) => {
    const clean = nextModel.trim();
    if (!clean || !node.online || savingModel) return;
    setSavingModel(true);
    try {
      const payload: Record<string, unknown> = { model: clean };
      if (extra?.dialect?.trim()) payload.dialect = extra.dialect.trim();
      if (extra?.baseUrl?.trim()) payload.base_url = extra.baseUrl.trim();
      if (extra?.apiKey?.trim()) payload.api_key = extra.apiKey.trim();
      const res = await invokeHiveNodeTool(node.id, 'set_model', payload, 12);
      const r = (res.result && typeof res.result === 'object' ? res.result : null) as {
        ok?: boolean;
        model?: string;
        dialect?: string;
        error?: string;
      } | null;
      if (res.ok && r?.ok !== false) {
        const applied = (r?.model || clean).trim();
        setDeviceModel(applied);
        if (r?.dialect) setDeviceDialect(r.dialect);
        setRecentDeviceModels(saveRecentModel(node.id, applied));
        setModelDraft('');
        setApiKeyDraft('');
        setModelMenuOpen(false);
        onToast(`Switched ${node.id} model to ${applied}`, 'success');
      } else {
        onToast(r?.error || res.error || res.raw || 'Failed to switch model', 'error');
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setSavingModel(false);
    }
  };

  const schema = describeResp?.schema;
  const supportsSetModel = Boolean(schema?.supports_set_model);
  const candidateModels = useMemo(() => {
    const seen = new Set<string>();
    const list: string[] = [];
    const push = (raw: string | null | undefined) => {
      const s = (raw || '').trim();
      if (!s) return;
      const bare = s.includes('/') ? s.slice(s.lastIndexOf('/') + 1) : s;
      if (bare && !seen.has(bare)) {
        seen.add(bare);
        list.push(bare);
      }
    };
    push(deviceModel);
    for (const m of schema?.models ?? []) push(m);
    for (const m of recentDeviceModels) push(m);
    for (const m of suggestedModels) {
      if (!m.startsWith('acp:')) push(m);
    }
    return list;
  }, [deviceModel, schema?.models, recentDeviceModels, suggestedModels]);
  const actions = schema?.actions ?? [];
  const queryActions = useMemo(
    () => actions.filter((a) => a.kind === 'query'),
    [actions],
  );
  const invokeActions = useMemo(
    () => actions.filter((a) => a.kind !== 'query'),
    [actions],
  );

  const visibleCaps = useMemo(() => {
    const raw = schema?.capabilities?.length ? schema.capabilities : node.capabilities;
    return raw.filter(
      (c) =>
        !c.startsWith('ping.') &&
        !c.startsWith('describe.') &&
        !c.startsWith('tool.') &&
        !c.startsWith('spawn.') &&
        !c.startsWith('exec.'),
    );
  }, [schema?.capabilities, node.capabilities]);

  const chipLabel = schema?.labels?.chip || node.labels?.chip;
  const osArch = [schema?.os || node.os, schema?.arch || node.arch].filter(Boolean).join('/');
  const supportsChat = schema?.supports_chat ?? true;
  const deviceMetaTitle = [
    osArch,
    chipLabel,
    lastPingMs != null ? `ping ${fmtLatency(lastPingMs)}` : null,
  ]
    .filter(Boolean)
    .join(' · ');

  return (
    <>
      <main className="anix-center">
        {/* Unified Top Header (matches main Header.tsx chrome) */}
        <header className="anix-header">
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
            <span className="anix-crumb-ws" title={deviceMetaTitle || node.id}>
              <Cpu size={13} className="anix-crumb-ws-ico" />
              <span className="anix-crumb-ws-name">{node.id}</span>
            </span>
            <ChevronRight size={13} className="anix-crumb-sep" aria-hidden="true" />
            <span className="anix-crumb-current" style={{ cursor: 'default' }}>
              {deviceSessionId}
            </span>
            <span
              className={`anix-header-badge${node.online ? '' : ' warn'}`}
              title={deviceMetaTitle || (node.online ? 'Online via Hive Relay' : 'Offline')}
            >
              <span
                className="anix-header-badge-dot"
                style={{
                  background: node.online
                    ? 'var(--dsw-alias-state-success-primary)'
                    : 'var(--dsw-alias-state-warn-primary)',
                }}
              />
              <span>{(schema?.kind || 'iot').toLowerCase()}</span>
            </span>
            {historySource === 'device' && !isMobile && (
              <span className="anix-light-sync-hint" title="Synced from device /wal/session.wal.jsonl">
                WAL synced
              </span>
            )}
          </div>

          <div className="anix-header-utils">
            {onOpenCommandPalette &&
              (isMobile ? (
                <button
                  type="button"
                  className="anix-icon-btn"
                  onClick={onOpenCommandPalette}
                  title="Command Palette (⌘K)"
                >
                  <Search size={15} />
                </button>
              ) : (
                <button
                  type="button"
                  className="anix-cmdk-trigger"
                  onClick={onOpenCommandPalette}
                  title="Cross-node Command Palette (⌘K / Ctrl+K)"
                >
                  <span className="anix-cmdk-trigger-left">
                    <Search size={13} />
                    <span>Search…</span>
                  </span>
                  <kbd className="anix-cmdk-kbd">⌘K</kbd>
                </button>
              ))}

            {!isMobile && <span className="anix-header-divider" aria-hidden="true" />}

            <div className="anix-header-group">
              <button
                type="button"
                className="anix-icon-btn"
                disabled={describing || syncingHistory || !node.online}
                onClick={() => void loadDescribe(true)}
                title="Refresh device controls & WAL history"
              >
                <RefreshCw
                  size={14}
                  className={describing || syncingHistory ? 'anix-spin' : undefined}
                />
              </button>
              {onOpenSettings && (
                <button
                  type="button"
                  className="anix-icon-btn"
                  onClick={onOpenSettings}
                  title="Display & Node Settings"
                >
                  <Settings size={15} />
                </button>
              )}
              {onOpenSecurity && !isMobile && (
                <button
                  type="button"
                  className="anix-icon-btn"
                  onClick={onOpenSecurity}
                  title="Cluster Security"
                >
                  <ShieldCheck size={15} />
                </button>
              )}
              {onOpenNotifications && (
                <button
                  type="button"
                  className="anix-icon-btn anix-bell-btn"
                  onClick={onOpenNotifications}
                  title="Hive Reports & Notifications"
                >
                  <Bell size={15} />
                  {unreadNotifications > 0 && (
                    <span className="anix-bell-badge">
                      {unreadNotifications > 9 ? '9+' : unreadNotifications}
                    </span>
                  )}
                </button>
              )}
            </div>

            {!isMobile && <span className="anix-header-divider" aria-hidden="true" />}

            <button
              type="button"
              className="anix-icon-btn"
              onClick={() => onOpenHiveTopology(node.id)}
              title="Show in Hive Topology"
            >
              <Network size={15} />
            </button>
            <button
              type="button"
              className={`anix-icon-btn${inspectorOpen ? ' active' : ''}`}
              onClick={() => setInspectorOpen((v) => !v)}
              title="Toggle Device Controls & Raw Tool"
            >
              <PanelRight size={15} />
            </button>
          </div>
        </header>

        {!node.online && (
          <div className="anix-light-offline-banner">
            Node <strong>{node.id}</strong> is currently offline. Direct controls and chat will
            resume automatically once it reconnects to the Hive Relay.
          </div>
        )}

        {/* Unified Centered Markdown Chat Stream */}
        <div className="anix-chat-frame">
          <div className="anix-chat-scroll" ref={chatScrollRef} onClick={handleStreamClick}>
            <div className="anix-chat-column anix-light-stream-inner">
              {chatEntries.length === 0 ? (
                <div className="anix-light-empty-hero">
                  <div className="anix-light-empty-icon">
                    <Cpu size={22} />
                  </div>
                  <div className="anix-light-empty-title">{node.id}</div>
                  <div className="anix-light-empty-sub">
                    {deviceMetaTitle || 'Post-Quantum Blind-E2E Edge Agent'}
                  </div>
                  {visibleCaps.length > 0 && (
                    <div className="anix-light-empty-caps">
                      {visibleCaps.map((cap) => (
                        <span key={cap} className="anix-acp-chip">
                          {cap}
                        </span>
                      ))}
                    </div>
                  )}
                </div>
              ) : (
                chatEntries.map((entry) =>
                  entry.role === 'user' ? (
                    <div key={entry.id} className="anix-flow-row gap-response">
                      <div className="anix-user-row">
                        <div className="anix-user-bubble">{entry.text}</div>
                      </div>
                    </div>
                  ) : (
                    <div
                      key={entry.id}
                      className={`anix-flow-row gap-response${entry.error ? ' anix-light-turn-error' : ''}`}
                    >
                      <LightAssistantMarkdown text={entry.text} />
                      <div className="anix-light-turn-foot">
                        <span className="anix-light-turn-meta">
                          {node.id}
                          {entry.latencyMs != null ? ` · ${fmtLatency(entry.latencyMs)}` : ''}
                          {entry.exitCode != null && entry.exitCode !== 0
                            ? ` · exit ${entry.exitCode}`
                            : ''}
                          {` · ${fmtClock(entry.ts)}`}
                        </span>
                        <LightCopyBtn text={entry.text} />
                      </div>
                    </div>
                  ),
                )
              )}

              {chatSending && (
                <div className="anix-running-footer">
                  <Loader2 size={14} className="anix-spin" />
                  <span className="anix-shimmer-text">Waiting for {node.id}…</span>
                </div>
              )}
            </div>
          </div>
        </div>

        {/* Unified Rounded Main Composer (identical chrome to Composer.tsx) */}
        {supportsChat && (
          <div className="anix-composer-wrap">
            <div className="anix-composer-card">
              <textarea
                ref={composerRef}
                rows={1}
                className="anix-composer-textarea"
                placeholder={
                  node.online
                    ? `Message ${node.id}… (Enter to send, Shift+Enter for newline)`
                    : `${node.id} is offline`
                }
                value={chatInput}
                disabled={!node.online || chatSending}
                onChange={(e) => setChatInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
                    e.preventDefault();
                    void handleSendChat();
                  }
                }}
              />
              <div className="anix-composer-toolbar">
                <div className="anix-toolbar-left">
                  <select
                    className="anix-light-route-pill"
                    value={chatTargetCap}
                    onChange={(e) => setChatTargetCap(e.target.value)}
                    title="Target Hive envelope route"
                  >
                    <option value="">peer://{node.id}</option>
                    {visibleCaps.map((cap) => (
                      <option key={cap} value={cap}>
                        cap://{cap}
                      </option>
                    ))}
                  </select>
                  <button
                    type="button"
                    className="anix-ghost-trigger"
                    aria-expanded={inspectorOpen}
                    onClick={() => setInspectorOpen((v) => !v)}
                    title="Toggle Device Controls & Raw Tool"
                  >
                    <Sliders size={13} />
                    <span>
                      Controls{actions.length > 0 ? ` (${actions.length})` : ''}
                    </span>
                  </button>
                  {chatEntries.length > 0 && (
                    <button
                      type="button"
                      className="anix-icon-btn"
                      title="Clear browser cache view"
                      onClick={() => {
                        setChatEntries([]);
                        saveChatHistory(node.id, []);
                      }}
                    >
                      <Trash2 size={13} />
                    </button>
                  )}
                </div>
                <div className="anix-toolbar-right">
                  {(supportsSetModel || deviceModel) && (
                    <div className="anix-popover-anchor" ref={modelMenuRef}>
                      <button
                        type="button"
                        className="anix-ghost-trigger"
                        disabled={!node.online || !supportsSetModel}
                        aria-expanded={modelMenuOpen}
                        onClick={() => {
                          if (!supportsSetModel) return;
                          setModelDraft(deviceModel);
                          setDialectDraft(deviceDialect);
                          setModelMenuOpen((v) => !v);
                        }}
                        title={
                          supportsSetModel
                            ? `Switch model on ${node.id}${deviceDialect ? ` (${deviceDialect})` : ''}`
                            : `Current model: ${deviceModel}`
                        }
                      >
                        {savingModel && <Loader2 size={12} className="anix-spin" />}
                        <span className="anix-ghost-trigger-label">
                          {deviceModel || 'Select model'}
                        </span>
                        {supportsSetModel && (
                          <ChevronDown
                            size={12}
                            style={{ color: 'var(--dsw-alias-label-caption)' }}
                          />
                        )}
                      </button>

                      {modelMenuOpen && supportsSetModel && (
                        <div className="anix-menu-surface" style={{ minWidth: 268 }}>
                          <div className="anix-menu-section-label">
                            Device Model{deviceDialect ? ` · ${deviceDialect}` : ''}
                          </div>
                          <div className="anix-light-model-input-row">
                            <input
                              type="text"
                              className="anix-search-input"
                              style={{ paddingLeft: 9, paddingRight: 8 }}
                              placeholder="Enter model ID…"
                              value={modelDraft}
                              autoFocus
                              onChange={(e) => setModelDraft(e.target.value)}
                              onKeyDown={(e) => {
                                if (e.key === 'Enter' && modelDraft.trim()) {
                                  e.preventDefault();
                                  void handleApplyModel(modelDraft, {
                                    dialect: dialectDraft,
                                    baseUrl: baseUrlDraft,
                                    apiKey: apiKeyDraft,
                                  });
                                }
                              }}
                            />
                            <button
                              type="button"
                              className="anix-light-invoke-btn"
                              disabled={savingModel || !modelDraft.trim()}
                              onClick={() =>
                                void handleApplyModel(modelDraft, {
                                  dialect: dialectDraft,
                                  baseUrl: baseUrlDraft,
                                  apiKey: apiKeyDraft,
                                })
                              }
                            >
                              {savingModel ? <Loader2 size={11} className="anix-spin" /> : 'Apply'}
                            </button>
                          </div>

                          {candidateModels.length > 0 && (
                            <div className="anix-menu-list" style={{ maxHeight: 190 }}>
                              {candidateModels.map((m) => {
                                const active = m === deviceModel;
                                return (
                                  <button
                                    key={m}
                                    type="button"
                                    className={`anix-menu-item${active ? ' active' : ''}`}
                                    disabled={savingModel}
                                    onClick={() => void handleApplyModel(m)}
                                  >
                                    <span
                                      style={{
                                        overflow: 'hidden',
                                        textOverflow: 'ellipsis',
                                        whiteSpace: 'nowrap',
                                        fontFamily: 'var(--ds-font-family-code)',
                                        fontSize: 12,
                                      }}
                                    >
                                      {m}
                                    </span>
                                    {active && <Check size={13} />}
                                  </button>
                                );
                              })}
                            </div>
                          )}

                          <div className="anix-light-model-ep-wrap">
                            <button
                              type="button"
                              className="anix-light-raw-toggle"
                              style={{ fontSize: 11.5, padding: '3px 6px' }}
                              onClick={() => setShowEndpointOpts((v) => !v)}
                            >
                              <span>{showEndpointOpts ? 'Hide endpoint options' : 'Endpoint / API key…'}</span>
                            </button>
                            {showEndpointOpts && (
                              <div className="anix-light-model-ep-fields">
                                <select
                                  className="anix-modal-input anix-light-input"
                                  value={dialectDraft}
                                  onChange={(e) => setDialectDraft(e.target.value)}
                                >
                                  <option value="">Keep dialect ({deviceDialect || 'current'})</option>
                                  <option value="openai-compat">openai-compat</option>
                                  <option value="openai-responses">openai-responses</option>
                                  <option value="anthropic">anthropic</option>
                                </select>
                                <input
                                  type="text"
                                  className="anix-modal-input anix-light-input"
                                  placeholder="Optional base_url (https://...)"
                                  value={baseUrlDraft}
                                  onChange={(e) => setBaseUrlDraft(e.target.value)}
                                />
                                <input
                                  type="password"
                                  className="anix-modal-input anix-light-input"
                                  placeholder="Optional API key (write-only)"
                                  value={apiKeyDraft}
                                  onChange={(e) => setApiKeyDraft(e.target.value)}
                                />
                              </div>
                            )}
                          </div>
                        </div>
                      )}
                    </div>
                  )}

                  <button
                    type="button"
                    className="anix-circle-send"
                    disabled={!node.online || chatSending || !chatInput.trim()}
                    onClick={() => void handleSendChat()}
                    title="Send message (Enter)"
                    aria-label="Send message"
                  >
                    {chatSending ? (
                      <Loader2 size={15} className="anix-spin" />
                    ) : (
                      <ArrowUp size={16} />
                    )}
                  </button>
                </div>
              </div>
            </div>
            <div className="anix-composer-dock">
              <span>
                {node.id} · {historySource === 'device' ? 'Device WAL' : 'Local cache'} ·{' '}
                {chatEntries.length} msg{chatEntries.length === 1 ? '' : 's'}
              </span>
            </div>
          </div>
        )}
      </main>

      {/* Collapsible Right-Side Device Controls Inspector */}
      {inspectorOpen && (
        <>
          {isMobile && (
            <div
              className="anix-mobile-backdrop"
              onClick={() => setInspectorOpen(false)}
              aria-hidden="true"
            />
          )}
          <aside
            className={`anix-right-panel anix-light-inspector${isMobile ? ' mobile-sheet' : ''}`}
            style={isMobile ? undefined : { width: 356 }}
          >
            <div className="anix-light-insp-head">
              <div className="anix-light-insp-title">
                <Cpu size={14} />
                <span>Device Controls</span>
              </div>
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                <button
                  type="button"
                  className="anix-icon-btn"
                  disabled={pinging || !node.online}
                  onClick={() => void handlePing()}
                  title={`Ping cap://ping.${node.id}`}
                >
                  {pinging ? <Loader2 size={13} className="anix-spin" /> : <Zap size={13} />}
                </button>
                <button
                  type="button"
                  className="anix-icon-btn"
                  disabled={describing || !node.online}
                  onClick={() => void loadDescribe(true)}
                  title="Refresh device schema & WAL history"
                >
                  <RefreshCw size={13} className={describing ? 'anix-spin' : undefined} />
                </button>
                <button
                  type="button"
                  className="anix-icon-btn"
                  onClick={() => setInspectorOpen(false)}
                  title="Close panel"
                >
                  <X size={14} />
                </button>
              </div>
            </div>

            <div className="anix-light-insp-body">
              {deviceMetaTitle && (
                <div className="anix-light-insp-meta">{deviceMetaTitle}</div>
              )}

              {actions.length > 0 ? (
                <div className="anix-light-insp-cards">
                  {queryActions.map((a) => (
                    <QueryCard
                      key={a.name}
                      nodeId={node.id}
                      action={a}
                      online={node.online}
                      onToast={onToast}
                    />
                  ))}
                  {invokeActions.map((a) => (
                    <ActionCard
                      key={a.name}
                      nodeId={node.id}
                      action={a}
                      online={node.online}
                      onSuccess={(name) => {
                        if (name === 'reset_session') {
                          setChatEntries([]);
                          saveChatHistory(node.id, []);
                        }
                      }}
                      onToast={onToast}
                    />
                  ))}
                </div>
              ) : (
                <div className="anix-light-insp-caps">
                  <div className="anix-light-fallback-title">
                    Capabilities ({visibleCaps.length})
                  </div>
                  {visibleCaps.length === 0 ? (
                    <div className="anix-hive-muted">No advertised capabilities yet.</div>
                  ) : (
                    <div className="anix-light-cap-chips">
                      {visibleCaps.map((cap) => (
                        <button
                          key={cap}
                          type="button"
                          className={`anix-hive-cap-pill${chatTargetCap === cap ? ' active' : ''}`}
                          onClick={() => {
                            setChatTargetCap((prev) => (prev === cap ? '' : cap));
                            if (!rawToolName) setRawToolName(cap);
                          }}
                          title={`Route chat to cap://${cap}`}
                        >
                          {cap}
                        </button>
                      ))}
                    </div>
                  )}
                </div>
              )}

              {/* Collapsible Raw Direct Tool Caller (0-LLM) */}
              <div className="anix-light-insp-raw-wrap">
                <button
                  type="button"
                  className="anix-light-raw-toggle"
                  onClick={() => setRawToolOpen((v) => !v)}
                >
                  <Wrench size={12.5} />
                  <span>Raw Tool (0-LLM)</span>
                </button>
                {rawToolOpen && (
                  <div className="anix-light-raw-tool">
                    <div className="anix-light-raw-tool-row">
                      <input
                        type="text"
                        className="anix-modal-input anix-light-input"
                        placeholder="rgb_led, device_info, session_history"
                        value={rawToolName}
                        onChange={(e) => setRawToolName(e.target.value)}
                      />
                      <button
                        type="button"
                        className="anix-light-invoke-btn"
                        disabled={rawToolRunning || !rawToolName.trim() || !node.online}
                        onClick={() => void handleRawToolInvoke()}
                      >
                        {rawToolRunning ? (
                          <Loader2 size={11} className="anix-spin" />
                        ) : (
                          <Play size={10.5} />
                        )}
                        <span>Run</span>
                      </button>
                    </div>
                    <textarea
                      rows={2}
                      className="anix-modal-input anix-light-textarea"
                      placeholder='{"r": 64, "g": 20, "b": 0}'
                      value={rawToolArgs}
                      onChange={(e) => setRawToolArgs(e.target.value)}
                    />
                    {rawToolResp && (
                      <div className="anix-light-result-box">
                        <div className="anix-light-result-meta">
                          <span className={`anix-light-status-pill ${rawToolResp.ok ? 'ok' : 'err'}`}>
                            {rawToolResp.ok ? 'OK' : `exit ${rawToolResp.exit_code ?? 1}`}
                          </span>
                          <span>{fmtLatency(rawToolResp.latency_ms)}</span>
                        </div>
                        <pre className="anix-light-raw-out">
                          {rawToolResp.result != null
                            ? JSON.stringify(rawToolResp.result, null, 2)
                            : rawToolResp.raw || rawToolResp.error || '(empty)'}
                        </pre>
                      </div>
                    )}
                  </div>
                )}
              </div>
            </div>
          </aside>
        </>
      )}
    </>
  );
}
