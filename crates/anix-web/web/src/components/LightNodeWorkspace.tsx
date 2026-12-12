import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  History,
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
  invokeHiveNodeTool,
  pingHiveNode,
  sendHiveNodeChat,
  type HiveNodeToolResponseDto,
} from '../api';
import { chatStorageKey, isDevice, pruneChatStorage } from '../lib/deviceTools';
import { useNodeDescribe } from '../hooks/useNodeDescribe';
import { DeviceToolCards, fmtClock, fmtLatency } from './DeviceToolCards';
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

const MAX_CHAT_ITEMS = 50;

function loadChatHistory(key: string | null): LightChatEntry[] {
  if (!key) return [];
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.slice(-MAX_CHAT_ITEMS) as LightChatEntry[];
  } catch {
    return [];
  }
}

function saveChatHistory(key: string | null, entries: LightChatEntry[]) {
  if (!key) return;
  try {
    pruneChatStorage(window.localStorage, key);
    window.localStorage.setItem(
      key,
      JSON.stringify(entries.slice(-MAX_CHAT_ITEMS)),
    );
  } catch {
    // ignore storage quota errors
  }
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

export function LightNodeWorkspace(props: LightNodeWorkspaceProps) {
  const { node } = props;
  const description = useNodeDescribe(node.id, node.online);
  const scope = description.response?.chat_scope;
  const device = isDevice(node, description.response?.schema);
  // Drop drafts and late replies across identity changes, including in-memory device chat.
  return (
    <LightNodeView
      key={JSON.stringify([node.id, scope?.cluster_fp, scope?.caller, device])}
      {...props}
      description={description}
      device={device}
    />
  );
}

function LightNodeView({
  description,
  device,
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
}: LightNodeWorkspaceProps & {
  description: ReturnType<typeof useNodeDescribe>;
  device: boolean;
}) {
  const { response: describeResp, loading: describing, error, refresh: loadDescribe } = description;
  const schema = describeResp?.schema;
  const cacheKey = chatStorageKey(node, describeResp);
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
    loadChatHistory(cacheKey),
  );
  const [chatInput, setChatInput] = useState('');
  const [chatTargetCap, setChatTargetCap] = useState<string>('');
  const [chatSending, setChatSending] = useState(false);
  const chatScrollRef = useRef<HTMLDivElement | null>(null);
  const composerRef = useRef<HTMLTextAreaElement | null>(null);
  const onToastRef = useRef(onToast);
  onToastRef.current = onToast;
  const activeScopeRef = useRef(cacheKey);
  activeScopeRef.current = cacheKey;
  const chatAbortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    return () => {
      chatAbortRef.current?.abort();
      chatAbortRef.current = null;
    };
  }, [node.id, cacheKey]);
  const direct = Boolean(
    schema?.supports_history || schema?.supports_tool_direct || node.capabilities.includes(`tool.${node.id}`),
  );

  const loadDeviceHistory = useCallback(async () => {
    if (!node.online) return;
    setSyncingHistory(true);
    try {
      const res = await invokeHiveNodeTool(node.id, 'session_history', { limit: 40 }, 12);
      if (!res.ok || !res.result || typeof res.result !== 'object') {
        throw new Error(res.error || 'Session history unavailable');
      }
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
      if (obj.ok === false || !Array.isArray(obj.messages)) {
        throw new Error('Session history unavailable');
      }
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
      saveChatHistory(cacheKey, mapped);
      setHistorySource('device');
    } catch (err) {
      onToastRef.current((err as Error).message, 'error');
    } finally {
      setSyncingHistory(false);
    }
  }, [node.id, node.online, cacheKey]);

  useEffect(() => {
    if (error) onToastRef.current(error, 'error');
  }, [error]);

  useEffect(() => {
    if (schema?.model?.trim()) setDeviceModel(schema.model.trim());
    if (schema?.dialect?.trim()) setDeviceDialect(schema.dialect.trim());
  }, [schema]);

  useEffect(() => {
    if (!describeResp) return;
    try {
      pruneChatStorage(window.localStorage, cacheKey, device ? node.id : undefined);
    } catch {
      // Storage can be disabled by the browser.
    }
  }, [describeResp, device, node.id, cacheKey]);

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
        saveChatHistory(cacheKey, []);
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
    const reqScope = cacheKey;
    const withUser = [...chatEntries, userEntry].slice(-MAX_CHAT_ITEMS);
    setChatEntries(withUser);
    saveChatHistory(reqScope, withUser);
    setChatInput('');
    setChatSending(true);
    chatAbortRef.current?.abort();
    const controller = new AbortController();
    chatAbortRef.current = controller;
    try {
      const res = await sendHiveNodeChat(
        node.id,
        text,
        chatTargetCap || null,
        90,
        controller.signal,
      );
      if (controller.signal.aborted || activeScopeRef.current !== reqScope) return;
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
      saveChatHistory(reqScope, next);
    } catch (err) {
      if (controller.signal.aborted || activeScopeRef.current !== reqScope) return;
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
      saveChatHistory(reqScope, next);
    } finally {
      if (chatAbortRef.current === controller) {
        chatAbortRef.current = null;
      }
      if (!controller.signal.aborted && activeScopeRef.current === reqScope) {
        setChatSending(false);
      }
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
  const probing = !describeResp && !error;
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
                title="Refresh device controls"
              >
                <RefreshCw
                  size={14}
                  className={describing || syncingHistory ? 'anix-spin' : undefined}
                />
              </button>
              {direct && (
                <button
                  type="button"
                  className="anix-icon-btn"
                  disabled={!node.online || syncingHistory || chatSending || probing}
                  onClick={() => void loadDeviceHistory()}
                  title="Load session history from device"
                  aria-label="Load session history from device"
                >
                  <History size={14} />
                </button>
              )}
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
                disabled={!node.online || chatSending || probing}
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
                        saveChatHistory(cacheKey, []);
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
                {node.id} · {historySource === 'device' ? 'Device WAL' : cacheKey ? 'Local cache' : 'In memory'} ·{' '}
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
                  title="Refresh device schema"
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
                <DeviceToolCards
                  nodeId={node.id}
                  actions={actions}
                  device={device}
                  online={node.online}
                  onToast={onToast}
                  onSuccess={(name) => {
                    if (name === 'reset_session') {
                      setChatEntries([]);
                      saveChatHistory(cacheKey, []);
                    }
                  }}
                />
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
