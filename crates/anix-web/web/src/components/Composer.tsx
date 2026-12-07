import { useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowUp,
  Check,
  ChevronDown,
  Cpu,
  Gauge,
  ImagePlus,
  Loader2,
  Minimize2,
  Shield,
  Square,
  X,
} from 'lucide-react';
import { uploadMedia } from '../api';
import { fmtCost, fmtTokens, shortModelLabel } from '../lib/format';
import type {
  ApprovalPolicy,
  HostInfo,
  SessionSnapshot,
  UploadedMediaDto,
} from '../types';

interface ComposerProps {
  host: HostInfo | null;
  snapshot: SessionSnapshot | null;
  onSend: (text: string, mediaIds: string[]) => void;
  onInterrupt: () => void;
  onSetModel: (model: string, effort?: string) => void;
  onSetPolicy: (policy: ApprovalPolicy) => void;
  onCompact: () => void;
  onError: (msg: string) => void;
}

const POLICIES: ApprovalPolicy[] = ['ask', 'auto', 'plan'];

export function Composer({
  host,
  snapshot,
  onSend,
  onInterrupt,
  onSetModel,
  onSetPolicy,
  onCompact,
  onError,
}: ComposerProps) {
  const [text, setText] = useState('');
  const [attachments, setAttachments] = useState<UploadedMediaDto[]>([]);
  const [uploading, setUploading] = useState(false);
  const [openMenu, setOpenMenu] = useState<'model' | 'effort' | null>(null);
  const [modelSearch, setModelSearch] = useState('');

  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);

  // Close popovers on outside click
  useEffect(() => {
    if (!openMenu) return;
    const onDocClick = (e: MouseEvent) => {
      if (menuRef.current && !menuRef.current.contains(e.target as Node)) {
        setOpenMenu(null);
      }
    };
    document.addEventListener('mousedown', onDocClick);
    return () => document.removeEventListener('mousedown', onDocClick);
  }, [openMenu]);

  // Auto-resize textarea
  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = 'auto';
    el.style.height = `${Math.min(200, Math.max(26, el.scrollHeight))}px`;
  }, [text]);

  const focusedWorker = useMemo(() => {
    if (!snapshot) return null;
    return (
      snapshot.workers.find((w) => w.worker_id === snapshot.focused_worker) ??
      snapshot.workers[0] ??
      null
    );
  }, [snapshot]);

  const isAcp = snapshot?.capabilities.kind.type === 'acp';
  const acpProfile =
    snapshot?.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;
  const isBusy = Boolean(focusedWorker?.busy);
  const isBootingAcp =
    Boolean(isAcp) &&
    isBusy &&
    (snapshot?.capabilities.available_models.length ?? 0) === 0 &&
    !focusedWorker?.model;

  // Strictly capability-driven model catalog: NEVER leak native models into ACP sessions!
  const selectableModels = useMemo(() => {
    if (!snapshot) return [];
    if (isAcp) {
      return snapshot.capabilities.available_models;
    }
    return host?.known_models ?? [];
  }, [snapshot, isAcp, host?.known_models]);

  const filteredModels = useMemo(() => {
    const q = modelSearch.trim().toLowerCase();
    if (!q) return selectableModels;
    return selectableModels.filter((m) => m.toLowerCase().includes(q));
  }, [selectableModels, modelSearch]);

  const currentModelRaw = focusedWorker?.model || '';
  const currentProvider = focusedWorker?.provider || '';
  const currentModelDisplay = isBootingAcp
    ? `Connecting ${acpProfile}…`
    : shortModelLabel(currentProvider, currentModelRaw);

  const effortSpec = snapshot?.capabilities.effort ?? null;
  const effortOptions = effortSpec?.available ?? [];
  const currentEffort = effortSpec?.current || 'default';

  const handleFiles = async (files: FileList | File[]) => {
    const imgs = Array.from(files).filter((f) => f.type.startsWith('image/'));
    if (imgs.length === 0) return;
    setUploading(true);
    try {
      const uploaded: UploadedMediaDto[] = [];
      for (const f of imgs) {
        uploaded.push(await uploadMedia(f));
      }
      setAttachments((prev) => [...prev, ...uploaded]);
    } catch (e) {
      onError(e instanceof Error ? e.message : 'Image upload failed');
    } finally {
      setUploading(false);
    }
  };

  const handleSend = () => {
    if (!snapshot) return;
    const trimmed = text.trim();
    if (!trimmed && attachments.length === 0) return;
    onSend(
      trimmed,
      attachments.map((a) => a.id),
    );
    setText('');
    setAttachments([]);
    if (textareaRef.current) textareaRef.current.style.height = 'auto';
  };

  const cyclePolicy = () => {
    if (!snapshot) return;
    const idx = POLICIES.indexOf(snapshot.policy);
    const next = POLICIES[(idx + 1) % POLICIES.length];
    onSetPolicy(next);
  };

  const ctx = focusedWorker?.context;
  const ctxPct =
    ctx && ctx.max_tokens > 0
      ? Math.min(100, Math.round((ctx.tokens / ctx.max_tokens) * 100))
      : null;
  const tps = focusedWorker?.live_tps;
  const costStr = fmtCost(focusedWorker?.session_cost_usd);
  const canSend = Boolean(snapshot && (text.trim().length > 0 || attachments.length > 0));

  const planSteps = focusedWorker?.plan_steps ?? [];
  const activeStep = planSteps.find((s) => s.status === 'in_progress');
  const doneSteps = planSteps.filter((s) => s.status === 'done').length;

  return (
    <div className="dsw-composer-outer">
      {planSteps.length > 0 && (
        <div className="dsw-dock-wrap" style={{ padding: 0, marginBottom: 8 }}>
          <div className="dsw-plan-bar">
            <strong>
              Plan {doneSteps}/{planSteps.length}
            </strong>
            {activeStep ? ` · ${activeStep.title}` : ''}
          </div>
        </div>
      )}

      <div
        className="dsw-composer-card"
        onDragOver={(e) => {
          if (e.dataTransfer.types.includes('Files')) e.preventDefault();
        }}
        onDrop={(e) => {
          if (e.dataTransfer.files?.length) {
            e.preventDefault();
            void handleFiles(e.dataTransfer.files);
          }
        }}
      >
        {attachments.length > 0 && (
          <div className="dsw-attachments">
            {attachments.map((att) => (
              <div key={att.id} className="dsw-attach-chip">
                <img src={att.url} alt={att.filename} className="dsw-attach-thumb" />
                <span style={{ maxWidth: 120, overflow: 'hidden', textOverflow: 'ellipsis' }}>
                  {att.filename}
                </span>
                <button
                  type="button"
                  onClick={() => setAttachments((prev) => prev.filter((x) => x.id !== att.id))}
                >
                  <X size={12} />
                </button>
              </div>
            ))}
          </div>
        )}

        <textarea
          ref={textareaRef}
          className="dsw-textarea"
          rows={1}
          value={text}
          placeholder={
            isBootingAcp
              ? `Connecting ${acpProfile}… type to queue your first prompt`
              : isBusy
                ? 'Type to steer or queue next message… (Enter to send)'
                : 'Message Anix… (Enter to send, Shift+Enter for newline)'
          }
          onChange={(e) => setText(e.target.value)}
          onPaste={(e) => {
            const files = Array.from(e.clipboardData.files || []);
            if (files.some((f) => f.type.startsWith('image/'))) {
              e.preventDefault();
              void handleFiles(files);
            }
          }}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
              e.preventDefault();
              handleSend();
            }
          }}
        />

        <div className="dsw-composer-bar" ref={menuRef}>
          <div className="dsw-composer-controls">
            {/* Model selector */}
            <div className="dsw-popover-anchor">
              <button
                type="button"
                className="dsw-ctrl-btn"
                disabled={!snapshot || selectableModels.length === 0}
                title={
                  isBootingAcp
                    ? 'Waiting for ACP RunStart model catalog'
                    : selectableModels.length === 0
                      ? 'No selectable models reported by backend'
                      : `Model: ${currentModelRaw || currentModelDisplay}`
                }
                onClick={() => {
                  setModelSearch('');
                  setOpenMenu((v) => (v === 'model' ? null : 'model'));
                }}
              >
                {isBootingAcp ? (
                  <Loader2 size={12} className="dsw-spin" style={{ color: 'var(--dsw-accent)' }} />
                ) : (
                  <Cpu size={12} />
                )}
                <span className="dsw-ctrl-btn-label">{currentModelDisplay}</span>
                {selectableModels.length > 0 && <ChevronDown size={11} />}
              </button>

              {openMenu === 'model' && selectableModels.length > 0 && (
                <div className="dsw-popover">
                  {selectableModels.length > 7 && (
                    <div className="dsw-popover-search">
                      <input
                        type="text"
                        className="dsw-search-input"
                        style={{ paddingLeft: 10 }}
                        placeholder="Search models…"
                        autoFocus
                        value={modelSearch}
                        onChange={(e) => setModelSearch(e.target.value)}
                      />
                    </div>
                  )}
                  <div className="dsw-popover-list">
                    {filteredModels.map((m) => {
                      const active =
                        m === currentModelRaw ||
                        m === `${currentProvider}/${currentModelRaw}` ||
                        shortModelLabel('', m) === currentModelRaw;
                      return (
                        <button
                          key={m}
                          type="button"
                          className={`dsw-popover-item${active ? ' active' : ''}`}
                          onClick={() => {
                            onSetModel(m, currentEffort === 'default' ? undefined : currentEffort);
                            setOpenMenu(null);
                          }}
                        >
                          <span
                            style={{
                              overflow: 'hidden',
                              textOverflow: 'ellipsis',
                              whiteSpace: 'nowrap',
                              fontFamily: 'var(--dsw-font-mono)',
                              fontSize: 12,
                            }}
                          >
                            {m}
                          </span>
                          {active && <Check size={13} style={{ flexShrink: 0 }} />}
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}
            </div>

            {/* Reasoning effort / thought level selector */}
            {effortOptions.length > 0 && (
              <div className="dsw-popover-anchor">
                <button
                  type="button"
                  className="dsw-ctrl-btn"
                  title="Reasoning effort / thought level"
                  onClick={() => setOpenMenu((v) => (v === 'effort' ? null : 'effort'))}
                >
                  <Gauge size={12} />
                  <span>{currentEffort}</span>
                  <ChevronDown size={11} />
                </button>

                {openMenu === 'effort' && (
                  <div className="dsw-popover" style={{ minWidth: 150 }}>
                    <div className="dsw-popover-list">
                      {effortOptions.map((lvl) => {
                        const active = lvl === currentEffort;
                        return (
                          <button
                            key={lvl}
                            type="button"
                            className={`dsw-popover-item${active ? ' active' : ''}`}
                            onClick={() => {
                              const targetModel = currentModelRaw || selectableModels[0] || '';
                              onSetModel(targetModel, lvl);
                              setOpenMenu(null);
                            }}
                          >
                            <span>{lvl}</span>
                            {active && <Check size={13} />}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}
              </div>
            )}

            {/* Approval policy cycle */}
            {snapshot && (
              <button
                type="button"
                className="dsw-ctrl-btn"
                onClick={cyclePolicy}
                title="Click to cycle approval policy (ask → auto → plan)"
              >
                <Shield size={12} />
                <span>{snapshot.policy}</span>
              </button>
            )}

            {/* Compact button (native only) */}
            {snapshot?.capabilities.supports_compact && (
              <button
                type="button"
                className="dsw-ctrl-btn"
                disabled={isBusy}
                onClick={onCompact}
                title="Compact conversation context"
              >
                <Minimize2 size={12} />
                <span>Compact</span>
              </button>
            )}

            {/* Image attachment button */}
            <input
              ref={fileInputRef}
              type="file"
              accept="image/*"
              multiple
              hidden
              onChange={(e) => {
                if (e.target.files) void handleFiles(e.target.files);
                e.target.value = '';
              }}
            />
            <button
              type="button"
              className="dsw-icon-btn"
              style={{ width: 26, height: 26 }}
              title="Attach image (or paste / drag-drop)"
              disabled={uploading}
              onClick={() => fileInputRef.current?.click()}
            >
              {uploading ? <Loader2 size={13} className="dsw-spin" /> : <ImagePlus size={14} />}
            </button>
          </div>

          <div className="dsw-composer-right">
            <div className="dsw-telemetry-inline">
              {ctxPct !== null && (
                <span title={`${fmtTokens(ctx?.tokens)} / ${fmtTokens(ctx?.max_tokens)} tokens`}>
                  ctx {ctxPct}%
                </span>
              )}
              {tps != null && tps > 0 && <span>{tps.toFixed(0)} tok/s</span>}
              {costStr && <span>{costStr}</span>}
            </div>

            {isBusy && !isBootingAcp && (
              <button
                type="button"
                className="dsw-stop-btn"
                onClick={onInterrupt}
                title="Interrupt worker (SIGINT)"
              >
                <Square size={10} fill="currentColor" />
                <span>Stop</span>
              </button>
            )}

            <button
              type="button"
              className="dsw-send-btn"
              disabled={!canSend}
              onClick={handleSend}
              title={isBusy ? 'Queue / Steer prompt' : 'Send message'}
            >
              <ArrowUp size={16} strokeWidth={2.2} />
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
