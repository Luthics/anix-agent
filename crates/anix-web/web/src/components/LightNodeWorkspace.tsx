import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  ArrowLeft,
  ChevronDown,
  ChevronUp,
  Cpu,
  Loader2,
  Menu,
  Network,
  Play,
  RefreshCw,
  Send,
  Sliders,
  Trash2,
  Wrench,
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
import type { GlobalMeshNode } from '../types';

interface LightNodeWorkspaceProps {
  node: GlobalMeshNode;
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  onBackToLocal: () => void;
  onOpenHiveTopology: (nodeId: string) => void;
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
    <div className="dsh-light-card">
      <div className="dsh-light-card-head">
        <div className="dsh-light-card-title-group">
          <Activity size={13} className="dsh-light-card-ico" />
          <span className="dsh-light-card-name">{action.name}</span>
          <span className="dsh-light-kind-tag query">query</span>
        </div>
        <div className="dsh-light-card-actions">
          {!hasParams && (
            <label className="dsh-light-autorefresh" title="Auto refresh telemetry">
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
            className="dsh-hive-btn"
            disabled={loading || !online}
            onClick={() => void runQuery(false)}
          >
            {loading ? <Loader2 size={11} className="dsh-spin" /> : <RefreshCw size={11} />}
            <span>Read</span>
          </button>
        </div>
      </div>

      {action.description && <div className="dsh-light-card-desc">{action.description}</div>}

      {hasParams && (
        <div className="dsh-light-form-grid">
          {Object.entries(props).map(([key, spec]) => (
            <label key={key} className="dsh-light-field">
              <span className="dsh-light-field-label">{key}</span>
              <input
                type={spec.type === 'integer' || spec.type === 'number' ? 'number' : 'text'}
                className="dsh-modal-input dsh-light-input"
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
        <div className="dsh-light-result-box">
          <div className="dsh-light-result-meta">
            <span className={`dsh-light-status-pill ${res.ok ? 'ok' : 'err'}`}>
              {res.ok ? 'OK' : `exit ${res.exit_code ?? 1}`}
            </span>
            <span>{fmtLatency(res.latency_ms)}</span>
            {updatedAt && <span>{fmtClock(updatedAt)}</span>}
          </div>
          {structuredObj ? (
            <div className="dsh-light-kv-grid">
              {Object.entries(structuredObj).map(([k, v]) => (
                <div key={k} className="dsh-light-kv-item">
                  <span className="k">{k}</span>
                  <span className="v">
                    {typeof v === 'object' && v !== null ? JSON.stringify(v) : String(v)}
                  </span>
                </div>
              ))}
            </div>
          ) : (
            <pre className="dsh-light-raw-out">{res.raw || res.error || '(empty)'}</pre>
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
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

function ActionCard({ nodeId, action, online, onToast }: ActionCardProps) {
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
    <div className="dsh-light-card">
      <div className="dsh-light-card-head">
        <div className="dsh-light-card-title-group">
          <Sliders size={13} className="dsh-light-card-ico" />
          <span className="dsh-light-card-name">{action.name}</span>
          <span className={`dsh-light-kind-tag ${action.kind === 'control' ? 'control' : 'action'}`}>
            {action.kind}
          </span>
        </div>
        <button
          type="button"
          className={`dsh-hive-btn ${confirmPending ? 'danger' : 'primary'}`}
          disabled={running || !online}
          onClick={() => void execute()}
        >
          {running ? <Loader2 size={11} className="dsh-spin" /> : <Play size={11} />}
          <span>{confirmPending ? 'Confirm Run' : 'Invoke'}</span>
        </button>
      </div>

      {action.description && <div className="dsh-light-card-desc">{action.description}</div>}

      {isRgbWidget ? (
        <div className="dsh-light-rgb-box">
          <div className="dsh-light-rgb-top">
            <span
              className="dsh-light-rgb-swatch"
              style={{ backgroundColor: `rgb(${rVal}, ${gVal}, ${bVal})` }}
              title={`rgb(${rVal}, ${gVal}, ${bVal})`}
            />
            <div className="dsh-light-rgb-presets">
              {RGB_PRESETS.map((p) => (
                <button
                  key={p.label}
                  type="button"
                  className="dsh-light-rgb-preset"
                  disabled={!online || running}
                  onClick={() => {
                    setDraft({ r: p.r, g: p.g, b: p.b });
                    void execute({ r: p.r, g: p.g, b: p.b });
                  }}
                >
                  <span
                    className="dsh-light-rgb-dot"
                    style={{ backgroundColor: `rgb(${p.r}, ${p.g}, ${p.b})` }}
                  />
                  <span>{p.label}</span>
                </button>
              ))}
            </div>
          </div>
          {(['r', 'g', 'b'] as const).map((ch) => {
            const val = Number(draft[ch] ?? 0);
            return (
              <div key={ch} className="dsh-light-slider-row">
                <span className="dsh-light-slider-ch">{ch.toUpperCase()}</span>
                <input
                  type="range"
                  min={0}
                  max={255}
                  value={val}
                  className="dsh-light-slider"
                  onChange={(e) =>
                    setDraft((prev) => ({ ...prev, [ch]: Number(e.target.value) }))
                  }
                />
                <span className="dsh-light-slider-num">{val}</span>
              </div>
            );
          })}
        </div>
      ) : Object.keys(props).length > 0 ? (
        <div className="dsh-light-form-grid">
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
              <div key={key} className="dsh-light-field">
                <span className="dsh-light-field-label">
                  {key}
                  {isReq ? ' *' : ''}
                  {spec.description ? (
                    <span className="dsh-light-field-hint"> · {spec.description}</span>
                  ) : null}
                </span>

                {Array.isArray(spec.enum) && spec.enum.length > 0 ? (
                  <select
                    className="dsh-modal-input dsh-light-input"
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
                  <label className="dsh-light-bool-toggle">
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
                  <div className="dsh-light-slider-row">
                    <input
                      type="range"
                      min={spec.minimum}
                      max={spec.maximum}
                      value={Number(val ?? spec.minimum ?? 0)}
                      className="dsh-light-slider"
                      onChange={(e) =>
                        setDraft((prev) => ({ ...prev, [key]: Number(e.target.value) }))
                      }
                    />
                    <span className="dsh-light-slider-num">{Number(val ?? 0)}</span>
                  </div>
                ) : spec.type === 'object' || spec.type === 'array' ? (
                  <textarea
                    rows={2}
                    className="dsh-modal-input dsh-light-textarea"
                    value={typeof val === 'string' ? val : JSON.stringify(val ?? {})}
                    onChange={(e) => setDraft((prev) => ({ ...prev, [key]: e.target.value }))}
                  />
                ) : (
                  <input
                    type={isNum ? 'number' : 'text'}
                    className="dsh-modal-input dsh-light-input"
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
        <div className="dsh-light-result-box">
          <div className="dsh-light-result-meta">
            <span className={`dsh-light-status-pill ${res.ok ? 'ok' : 'err'}`}>
              {res.ok ? 'OK' : `exit ${res.exit_code ?? 1}`}
            </span>
            <span>{fmtLatency(res.latency_ms)}</span>
          </div>
          <pre className="dsh-light-raw-out">
            {res.result != null
              ? JSON.stringify(res.result, null, 2)
              : res.raw || res.error || '(ok)'}
          </pre>
        </div>
      )}
    </div>
  );
}

export function LightNodeWorkspace({
  node,
  isMobile,
  onOpenMobileMenu,
  onBackToLocal,
  onOpenHiveTopology,
  onToast,
}: LightNodeWorkspaceProps) {
  const [describeResp, setDescribeResp] = useState<HiveNodeDescribeResponseDto | null>(null);
  const [describing, setDescribing] = useState(false);
  const [capsExpanded, setCapsExpanded] = useState(true);

  const [pinging, setPinging] = useState(false);
  const [lastPingMs, setLastPingMs] = useState<number | null>(null);

  // Raw direct tool caller (handy in fallback mode or for ad-hoc testing)
  const [rawToolOpen, setRawToolOpen] = useState(false);
  const [rawToolName, setRawToolName] = useState('');
  const [rawToolArgs, setRawToolArgs] = useState('{}');
  const [rawToolRunning, setRawToolRunning] = useState(false);
  const [rawToolResp, setRawToolResp] = useState<HiveNodeToolResponseDto | null>(null);

  // Lightweight natural-language chat
  const [chatEntries, setChatEntries] = useState<LightChatEntry[]>(() =>
    loadChatHistory(node.id),
  );
  const [chatInput, setChatInput] = useState('');
  const [chatTargetCap, setChatTargetCap] = useState<string>('');
  const [chatSending, setChatSending] = useState(false);
  const chatScrollRef = useRef<HTMLDivElement | null>(null);

  const loadDescribe = useCallback(
    async (force = false) => {
      setDescribing(true);
      try {
        const res = await fetchHiveNodeDescribe(node.id, force);
        setDescribeResp(res);
        if (force && res.source === 'describe') {
          onToast(`Loaded schema from ${node.id} (${fmtLatency(res.latency_ms)})`, 'success');
        } else if (force && res.describe_error) {
          onToast(`Describe fallback: ${res.describe_error}`, 'info');
        }
      } catch (err) {
        onToast((err as Error).message, 'error');
      } finally {
        setDescribing(false);
      }
    },
    [node.id, onToast],
  );

  useEffect(() => {
    setChatEntries(loadChatHistory(node.id));
    setChatTargetCap('');
    setLastPingMs(null);
    setRawToolResp(null);
    void loadDescribe(false);
  }, [node.id, loadDescribe]);

  useEffect(() => {
    const el = chatScrollRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
  }, [chatEntries]);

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

  const schema = describeResp?.schema;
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
  const runtimeLabel = schema?.runtime || node.labels?.runtime;
  const osArch = [schema?.os || node.os, schema?.arch || node.arch].filter(Boolean).join('/');
  const supportsChat = schema?.supports_chat ?? true;

  return (
    <div className="dsh-light-root">
      {/* Header */}
      <header className="dsh-light-header">
        <div className="dsh-light-header-left">
          {isMobile && (
            <button
              type="button"
              className="dsh-icon-btn"
              onClick={onOpenMobileMenu}
              title="Menu"
            >
              <Menu size={17} />
            </button>
          )}
          <button
            type="button"
            className="dsh-icon-btn"
            onClick={onBackToLocal}
            title="Back to local Workbench"
          >
            <ArrowLeft size={16} />
          </button>
          <div className="dsh-light-title-wrap">
            <div className="dsh-light-title-row">
              <Cpu size={15} className="dsh-light-node-ico" />
              <span className="dsh-light-node-name">{node.id}</span>
              <span className={`dsh-hive-badge ${node.online ? 'ok' : 'err'}`}>
                {node.online ? 'ONLINE' : 'OFFLINE'}
              </span>
              <span className="dsh-light-iot-pill">
                {(schema?.kind || 'iot').toUpperCase()}
              </span>
            </div>
            <div className="dsh-light-subtitle">
              {osArch && <span>{osArch}</span>}
              {chipLabel && <span>· {chipLabel}</span>}
              {runtimeLabel && <span>· {runtimeLabel}</span>}
              {lastPingMs != null ? (
                <span>· ping {fmtLatency(lastPingMs)}</span>
              ) : node.ewma_latency_ms != null && node.online ? (
                <span>· ~{Math.round(node.ewma_latency_ms)}ms</span>
              ) : null}
            </div>
          </div>
        </div>

        <div className="dsh-light-header-right">
          <button
            type="button"
            className="dsh-hive-btn"
            disabled={pinging || !node.online}
            onClick={() => void handlePing()}
            title={`Ping cap://ping.${node.id}`}
          >
            {pinging ? <Loader2 size={12} className="dsh-spin" /> : <Zap size={12} />}
            <span>Ping</span>
          </button>
          <button
            type="button"
            className="dsh-hive-btn"
            disabled={describing || !node.online}
            onClick={() => void loadDescribe(true)}
            title={`Probe cap://describe.${node.id}`}
          >
            {describing ? <Loader2 size={12} className="dsh-spin" /> : <RefreshCw size={12} />}
            <span>{isMobile ? '' : 'Schema'}</span>
          </button>
          <button
            type="button"
            className="dsh-hive-btn"
            onClick={() => onOpenHiveTopology(node.id)}
            title="Show in Hive Topology"
          >
            <Network size={12} />
            {!isMobile && <span>Hive</span>}
          </button>
        </div>
      </header>

      {!node.online && (
        <div className="dsh-light-offline-banner">
          Node <strong>{node.id}</strong> is currently offline. Direct tools and chat will resume
          automatically once it reconnects to the Hive Relay.
        </div>
      )}

      {/* Body: Upper Capabilities & Telemetry + Lower Lightweight Chat */}
      <div className="dsh-light-body">
        {/* Section 1: Capabilities & 0-LLM Direct Tool Panel */}
        <section className="dsh-light-section">
          <div className="dsh-light-sec-head">
            <button
              type="button"
              className="dsh-light-sec-toggle"
              onClick={() => setCapsExpanded((v) => !v)}
            >
              {capsExpanded ? <ChevronDown size={14} /> : <ChevronUp size={14} />}
              <span>Capabilities &amp; Direct Controls</span>
              <span className="dsh-light-mode-pill">
                {describeResp?.source === 'describe'
                  ? `0-LLM Schema · ${fmtLatency(describeResp.latency_ms)}`
                  : 'Fallback Mode'}
              </span>
            </button>

            <button
              type="button"
              className="dsh-hive-btn"
              onClick={() => setRawToolOpen((v) => !v)}
              title="Invoke cap://tool directly with custom JSON"
            >
              <Wrench size={11} />
              <span>Raw Tool</span>
            </button>
          </div>

          {capsExpanded && (
            <div className="dsh-light-caps-content">
              {describeResp?.describe_error && (
                <div className="dsh-light-hint-note">
                  <code>cap://describe.{node.id}</code> unavailable ({describeResp.describe_error})
                  — showing advertised capabilities.
                </div>
              )}

              {/* Live Describe Schema Cards */}
              {actions.length > 0 ? (
                <div className="dsh-light-cards-grid">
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
                      onToast={onToast}
                    />
                  ))}
                </div>
              ) : (
                <div className="dsh-light-fallback-box">
                  <div className="dsh-light-fallback-title">
                    Advertised Capabilities ({visibleCaps.length})
                  </div>
                  {visibleCaps.length === 0 ? (
                    <div className="dsh-hive-muted">
                      No capabilities advertised yet. You can still send natural-language messages
                      below or probe <code>cap://describe.{node.id}</code>.
                    </div>
                  ) : (
                    <div className="dsh-light-cap-chips">
                      {visibleCaps.map((cap) => (
                        <button
                          key={cap}
                          type="button"
                          className={`dsh-hive-cap-pill${chatTargetCap === cap ? ' active' : ''}`}
                          onClick={() => {
                            setChatTargetCap((prev) => (prev === cap ? '' : cap));
                            if (!rawToolName) setRawToolName(cap);
                          }}
                          title={`Click to route chat to cap://${cap}`}
                        >
                          {cap}
                        </button>
                      ))}
                    </div>
                  )}
                </div>
              )}

              {/* Optional Raw Direct Tool Caller (cap://tool.<node_id>) */}
              {rawToolOpen && (
                <div className="dsh-light-raw-tool">
                  <div className="dsh-light-raw-tool-head">
                    <span>
                      Direct 0-LLM Invoke → <code>cap://tool.{node.id}</code>
                    </span>
                  </div>
                  <div className="dsh-light-raw-tool-row">
                    <input
                      type="text"
                      className="dsh-modal-input dsh-light-input"
                      placeholder="Tool name (e.g. rgb_led, device_info, gpio_read)"
                      value={rawToolName}
                      onChange={(e) => setRawToolName(e.target.value)}
                    />
                    <button
                      type="button"
                      className="dsh-hive-btn primary"
                      disabled={rawToolRunning || !rawToolName.trim() || !node.online}
                      onClick={() => void handleRawToolInvoke()}
                    >
                      {rawToolRunning ? (
                        <Loader2 size={11} className="dsh-spin" />
                      ) : (
                        <Play size={11} />
                      )}
                      <span>Run</span>
                    </button>
                  </div>
                  <textarea
                    rows={2}
                    className="dsh-modal-input dsh-light-textarea"
                    placeholder='JSON args, e.g. {"r": 64, "g": 20, "b": 0}'
                    value={rawToolArgs}
                    onChange={(e) => setRawToolArgs(e.target.value)}
                  />
                  {rawToolResp && (
                    <div className="dsh-light-result-box">
                      <div className="dsh-light-result-meta">
                        <span className={`dsh-light-status-pill ${rawToolResp.ok ? 'ok' : 'err'}`}>
                          {rawToolResp.ok ? 'OK' : `exit ${rawToolResp.exit_code ?? 1}`}
                        </span>
                        <span>{fmtLatency(rawToolResp.latency_ms)}</span>
                      </div>
                      <pre className="dsh-light-raw-out">
                        {rawToolResp.result != null
                          ? JSON.stringify(rawToolResp.result, null, 2)
                          : rawToolResp.raw || rawToolResp.error || '(empty)'}
                      </pre>
                    </div>
                  )}
                </div>
              )}
            </div>
          )}
        </section>

        {/* Section 2: Lightweight Natural-Language Chat (SealedDeliver -> SealedReply) */}
        {supportsChat && (
          <section className="dsh-light-chat-section">
            <div className="dsh-light-sec-head">
              <div className="dsh-light-sec-toggle" style={{ cursor: 'default' }}>
                <span>Envelope Chat</span>
                <span className="dsh-light-mode-pill">
                  {chatTargetCap ? `cap://${chatTargetCap}` : `peer://${node.id}`}
                </span>
              </div>
              <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                {visibleCaps.length > 0 && (
                  <select
                    className="dsh-light-route-select"
                    value={chatTargetCap}
                    onChange={(e) => setChatTargetCap(e.target.value)}
                    title="Target envelope route"
                  >
                    <option value="">peer://{node.id}</option>
                    {visibleCaps.map((cap) => (
                      <option key={cap} value={cap}>
                        cap://{cap}
                      </option>
                    ))}
                  </select>
                )}
                {chatEntries.length > 0 && (
                  <button
                    type="button"
                    className="dsh-hive-btn"
                    title="Clear local chat history"
                    onClick={() => {
                      setChatEntries([]);
                      saveChatHistory(node.id, []);
                    }}
                  >
                    <Trash2 size={11} />
                  </button>
                )}
              </div>
            </div>

            <div className="dsh-light-chat-feed" ref={chatScrollRef}>
              {chatEntries.length === 0 ? (
                <div className="dsh-light-chat-empty">
                  Send a natural-language instruction directly to <code>{node.id}</code> via
                  end-to-end encrypted Hive envelope (<code>SealedDeliver</code> /{' '}
                  <code>SealedReply</code>).
                </div>
              ) : (
                chatEntries.map((entry) => (
                  <div
                    key={entry.id}
                    className={`dsh-light-msg ${entry.role}${entry.error ? ' error' : ''}`}
                  >
                    <div className="dsh-light-msg-meta">
                      <span>{entry.role === 'user' ? 'You' : node.id}</span>
                      {entry.target && <span>{entry.target}</span>}
                      {entry.latencyMs != null && <span>{fmtLatency(entry.latencyMs)}</span>}
                      {entry.exitCode != null && entry.exitCode !== 0 && (
                        <span>exit {entry.exitCode}</span>
                      )}
                      <span>{fmtClock(entry.ts)}</span>
                    </div>
                    <div className="dsh-light-msg-body">{entry.text}</div>
                  </div>
                ))
              )}
              {chatSending && (
                <div className="dsh-light-msg assistant pending">
                  <Loader2 size={13} className="dsh-spin" />
                  <span>Waiting for reply from {node.id}…</span>
                </div>
              )}
            </div>

            <div className="dsh-light-chat-composer">
              <textarea
                rows={2}
                className="dsh-light-chat-input"
                placeholder={
                  node.online
                    ? `Message ${node.id}… (Enter for newline, Ctrl+Enter to send)`
                    : `${node.id} is offline`
                }
                value={chatInput}
                disabled={!node.online || chatSending}
                onChange={(e) => setChatInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
                    e.preventDefault();
                    void handleSendChat();
                  }
                }}
              />
              <button
                type="button"
                className="dsh-hive-btn primary dsh-light-send-btn"
                disabled={!node.online || chatSending || !chatInput.trim()}
                onClick={() => void handleSendChat()}
                title="Send (Ctrl+Enter)"
              >
                {chatSending ? <Loader2 size={14} className="dsh-spin" /> : <Send size={14} />}
                <span>Send</span>
              </button>
            </div>
          </section>
        )}
      </div>
    </div>
  );
}
