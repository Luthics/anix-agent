import { useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowUp,
  Check,
  ChevronDown,
  Loader2,
  Minimize2,
  Plus,
  Shield,
  Square,
  X,
} from 'lucide-react';
import { fetchContext, uploadMedia } from '../api';
import { fmtCost, fmtTokens, shortModelLabel } from '../lib/format';
import type {
  ApprovalPolicy,
  ContextBreakdownDto,
  HostInfo,
  SessionSnapshot,
  UploadedMediaDto,
} from '../types';

interface ComposerProps {
  variant: 'hero' | 'docked';
  host: HostInfo | null;
  snapshot: SessionSnapshot | null;
  fallbackModel?: string | null;
  onSend: (text: string, mediaIds: string[]) => void;
  onInterrupt: () => void;
  onSetModel: (model: string, effort?: string) => void;
  onSetPolicy: (policy: ApprovalPolicy) => void;
  onCompact: () => void;
  onError: (msg: string) => void;
}

const POLICY_LABELS: Record<ApprovalPolicy, string> = {
  ask: 'Ask',
  auto: 'Auto',
  plan: 'Plan',
};

const POLICIES: ApprovalPolicy[] = ['ask', 'auto', 'plan'];

function ContextRingSvg({ pct }: { pct: number }) {
  const r = 5.5;
  const circ = 2 * Math.PI * r;
  const clamped = Math.max(0, Math.min(100, pct));
  const offset = circ * (1 - clamped / 100);
  return (
    <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
      <circle
        cx="7"
        cy="7"
        r={r}
        fill="none"
        stroke="var(--dsw-alias-border-l3)"
        strokeWidth="1.8"
      />
      <circle
        cx="7"
        cy="7"
        r={r}
        fill="none"
        stroke={
          clamped >= 85
            ? 'var(--dsw-alias-state-warn-primary)'
            : 'var(--dsw-alias-label-tertiary)'
        }
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeDasharray={circ}
        strokeDashoffset={offset}
        transform="rotate(-90 7 7)"
      />
    </svg>
  );
}

export function Composer({
  variant,
  host,
  snapshot,
  fallbackModel,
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
  const [openMenu, setOpenMenu] = useState<'model' | 'effort' | 'policy' | 'context' | null>(null);
  const [modelSearch, setModelSearch] = useState('');
  const [ctxBreakdown, setCtxBreakdown] = useState<ContextBreakdownDto | null>(null);

  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!openMenu) return;
    const onDocClick = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setOpenMenu(null);
      }
    };
    document.addEventListener('mousedown', onDocClick);
    return () => document.removeEventListener('mousedown', onDocClick);
  }, [openMenu]);

  useEffect(() => {
    if (openMenu !== 'context' || !snapshot) return;
    fetchContext(snapshot.session_id)
      .then((res) => setCtxBreakdown(res))
      .catch(() => {});
  }, [openMenu, snapshot]);

  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = 'auto';
    const floor = variant === 'hero' ? 52 : 36;
    el.style.height = `${Math.min(280, Math.max(floor, el.scrollHeight))}px`;
  }, [text, variant]);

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

  // Strictly capability-driven model catalog: never leak native models into ACP sessions!
  const selectableModels = useMemo(() => {
    if (!snapshot) return [];
    if (isAcp) return snapshot.capabilities.available_models;
    return host?.known_models ?? [];
  }, [snapshot, isAcp, host?.known_models]);

  const filteredModels = useMemo(() => {
    const q = modelSearch.trim().toLowerCase();
    if (!q) return selectableModels;
    return selectableModels.filter((m) => m.toLowerCase().includes(q));
  }, [selectableModels, modelSearch]);

  const currentModelRaw = focusedWorker?.model || (!isAcp ? fallbackModel || '' : '');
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
    <div ref={rootRef} className={`dsh-composer-wrap${variant === 'hero' ? ' hero' : ''}`}>
      {planSteps.length > 0 && (
        <div className="dsh-plan-dock">
          <strong style={{ color: 'var(--dsw-alias-label-primary)' }}>
            Plan {doneSteps}/{planSteps.length}
          </strong>
          {activeStep && <span>· {activeStep.title}</span>}
        </div>
      )}

      <div
        className="dsh-composer-card"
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
          <div className="dsh-composer-attachments">
            {attachments.map((att) => (
              <div key={att.id} className="dsh-attach-pill">
                <img src={att.url} alt={att.filename} className="dsh-attach-thumb" />
                <span style={{ maxWidth: 130, overflow: 'hidden', textOverflow: 'ellipsis' }}>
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
          className="dsh-composer-textarea"
          rows={1}
          value={text}
          placeholder={
            isBootingAcp
              ? `Initializing ${acpProfile} ACP bridge — type to queue your first prompt…`
              : isBusy
                ? 'Type to steer or queue next message…'
                : 'Ask anything, inspect files, or run a task…'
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

        <div className="dsh-composer-toolbar">
          <div className="dsh-toolbar-left">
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
              className="dsh-circle-add"
              title="Attach image (or paste / drag-drop)"
              disabled={uploading}
              onClick={() => fileInputRef.current?.click()}
            >
              {uploading ? (
                <Loader2 size={15} className="dsh-spin" />
              ) : (
                <Plus size={16} strokeWidth={2} />
              )}
            </button>

            {/* Approval policy ghost trigger */}
            {snapshot && (
              <div className="dsh-popover-anchor">
                <button
                  type="button"
                  className="dsh-ghost-trigger"
                  aria-expanded={openMenu === 'policy'}
                  onClick={() => setOpenMenu((v) => (v === 'policy' ? null : 'policy'))}
                  title="Approval policy"
                >
                  <Shield size={13} />
                  <span>{POLICY_LABELS[snapshot.policy]}</span>
                  <ChevronDown size={12} style={{ color: 'var(--dsw-alias-label-caption)' }} />
                </button>
                {openMenu === 'policy' && (
                  <div className="dsh-menu-surface align-left" style={{ minWidth: 170 }}>
                    <div className="dsh-menu-list">
                      {POLICIES.map((p) => (
                        <button
                          key={p}
                          type="button"
                          className={`dsh-menu-item${snapshot.policy === p ? ' active' : ''}`}
                          onClick={() => {
                            onSetPolicy(p);
                            setOpenMenu(null);
                          }}
                        >
                          <span>
                            {p === 'ask'
                              ? 'Ask before commands'
                              : p === 'auto'
                                ? 'Auto approve'
                                : 'Plan (Read-only)'}
                          </span>
                          {snapshot.policy === p && <Check size={14} />}
                        </button>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}

            {/* Compact trigger (native only) */}
            {snapshot?.capabilities.supports_compact && variant === 'docked' && (
              <button
                type="button"
                className="dsh-ghost-trigger"
                disabled={isBusy}
                onClick={onCompact}
                title="Compact conversation context"
              >
                <Minimize2 size={13} />
                <span>Compact</span>
              </button>
            )}
          </div>

          <div className="dsh-toolbar-right">
            {/* Effort / thought level ghost trigger */}
            {effortOptions.length > 0 && (
              <div className="dsh-popover-anchor">
                <button
                  type="button"
                  className="dsh-ghost-trigger"
                  aria-expanded={openMenu === 'effort'}
                  onClick={() => setOpenMenu((v) => (v === 'effort' ? null : 'effort'))}
                  title="Reasoning effort"
                >
                  <span>{currentEffort}</span>
                  <ChevronDown size={12} style={{ color: 'var(--dsw-alias-label-caption)' }} />
                </button>
                {openMenu === 'effort' && (
                  <div className="dsh-menu-surface" style={{ minWidth: 140 }}>
                    <div className="dsh-menu-list">
                      {effortOptions.map((lvl) => (
                        <button
                          key={lvl}
                          type="button"
                          className={`dsh-menu-item${lvl === currentEffort ? ' active' : ''}`}
                          onClick={() => {
                            const targetModel = currentModelRaw || selectableModels[0] || '';
                            onSetModel(targetModel, lvl);
                            setOpenMenu(null);
                          }}
                        >
                          <span>{lvl}</span>
                          {lvl === currentEffort && <Check size={14} />}
                        </button>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}

            {/* Model ghost trigger */}
            <div className="dsh-popover-anchor">
              <button
                type="button"
                className="dsh-ghost-trigger"
                disabled={!snapshot || selectableModels.length === 0}
                aria-expanded={openMenu === 'model'}
                onClick={() => {
                  setModelSearch('');
                  setOpenMenu((v) => (v === 'model' ? null : 'model'));
                }}
                title={currentModelRaw || currentModelDisplay}
              >
                {isBootingAcp && (
                  <Loader2
                    size={12}
                    className="dsh-spin"
                    style={{ color: 'var(--dsw-alias-state-business-primary)' }}
                  />
                )}
                <span className="dsh-ghost-trigger-label">{currentModelDisplay}</span>
                {selectableModels.length > 0 && (
                  <ChevronDown size={12} style={{ color: 'var(--dsw-alias-label-caption)' }} />
                )}
              </button>
              {openMenu === 'model' && selectableModels.length > 0 && (
                <div className="dsh-menu-surface">
                  {selectableModels.length > 7 && (
                    <div className="dsh-menu-search">
                      <input
                        type="text"
                        className="dsh-search-input"
                        style={{ paddingLeft: 10 }}
                        placeholder="Search models…"
                        autoFocus
                        value={modelSearch}
                        onChange={(e) => setModelSearch(e.target.value)}
                      />
                    </div>
                  )}
                  <div className="dsh-menu-list">
                    {filteredModels.map((m) => {
                      const active =
                        m === currentModelRaw ||
                        m === `${currentProvider}/${currentModelRaw}` ||
                        shortModelLabel('', m) === currentModelRaw;
                      return (
                        <button
                          key={m}
                          type="button"
                          className={`dsh-menu-item${active ? ' active' : ''}`}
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
                              fontFamily: 'var(--ds-font-family-code)',
                              fontSize: 12,
                            }}
                          >
                            {m}
                          </span>
                          {active && <Check size={14} style={{ flexShrink: 0 }} />}
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}
            </div>

            {isBusy && !isBootingAcp && (
              <button
                type="button"
                className="dsh-circle-stop"
                onClick={onInterrupt}
                title="Stop generation (SIGINT)"
              >
                <Square size={11} fill="currentColor" />
              </button>
            )}

            <button
              type="button"
              className="dsh-circle-send"
              disabled={!canSend}
              onClick={handleSend}
              title={isBusy ? 'Queue / Steer prompt' : 'Send message (Enter)'}
            >
              <ArrowUp size={17} strokeWidth={2.3} />
            </button>
          </div>
        </div>
      </div>

      {/* Bottom Dock: DSH ContextMeter SVG Ring + Stats Pills */}
      {variant === 'docked' && (
        <div className="dsh-composer-dock">
          {ctxPct !== null && (
            <div className="dsh-popover-anchor">
              <button
                type="button"
                className="dsh-stat-pill"
                aria-expanded={openMenu === 'context'}
                onClick={() => setOpenMenu((v) => (v === 'context' ? null : 'context'))}
                title="Context window occupancy"
              >
                <ContextRingSvg pct={ctxPct} />
                <span>{ctxPct}%</span>
              </button>

              {openMenu === 'context' && (
                <div className="dsh-menu-surface center dsh-ctx-panel">
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                    <span
                      style={{
                        fontWeight: 500,
                        color: 'var(--dsw-alias-label-primary)',
                      }}
                    >
                      Context Window
                    </span>
                    <span
                      style={{
                        marginLeft: 'auto',
                        fontWeight: 500,
                        color: 'var(--dsw-alias-label-primary)',
                        fontVariantNumeric: 'tabular-nums',
                      }}
                    >
                      {fmtTokens(ctx?.tokens)} / {fmtTokens(ctx?.max_tokens)}
                    </span>
                  </div>

                  {ctxBreakdown && ctxBreakdown.max_tokens > 0 && (
                    <>
                      <div className="dsh-ctx-bar">
                        {[
                          ['var(--dsw-alias-chart-system)', ctxBreakdown.system_tokens],
                          [
                            'var(--dsw-alias-chart-messages)',
                            ctxBreakdown.user_tokens + ctxBreakdown.assistant_tokens,
                          ],
                          [
                            'var(--dsw-alias-chart-tools)',
                            ctxBreakdown.tool_call_tokens + ctxBreakdown.tool_output_tokens,
                          ],
                        ].map(([color, val], i) => {
                          const w = Math.min(100, ((val as number) / ctxBreakdown.max_tokens) * 100);
                          if (w <= 0) return null;
                          return (
                            <div
                              key={i}
                              style={{ width: `${w}%`, background: color as string, minWidth: 2 }}
                            />
                          );
                        })}
                      </div>
                      <div className="dsh-ctx-row">
                        <span>
                          <span
                            className="dsh-ctx-swatch"
                            style={{ background: 'var(--dsw-alias-chart-system)' }}
                          />
                          System
                        </span>
                        <span>{fmtTokens(ctxBreakdown.system_tokens)}</span>
                      </div>
                      <div className="dsh-ctx-row">
                        <span>
                          <span
                            className="dsh-ctx-swatch"
                            style={{ background: 'var(--dsw-alias-chart-messages)' }}
                          />
                          Messages
                        </span>
                        <span>
                          {fmtTokens(ctxBreakdown.user_tokens + ctxBreakdown.assistant_tokens)}
                        </span>
                      </div>
                      <div className="dsh-ctx-row">
                        <span>
                          <span
                            className="dsh-ctx-swatch"
                            style={{ background: 'var(--dsw-alias-chart-tools)' }}
                          />
                          Tools
                        </span>
                        <span>
                          {fmtTokens(
                            ctxBreakdown.tool_call_tokens + ctxBreakdown.tool_output_tokens,
                          )}
                        </span>
                      </div>
                      {ctxBreakdown.cache_read_tokens > 0 && (
                        <div className="dsh-ctx-row">
                          <span>Cached reads</span>
                          <span>{fmtTokens(ctxBreakdown.cache_read_tokens)}</span>
                        </div>
                      )}
                    </>
                  )}
                </div>
              )}
            </div>
          )}

          {tps != null && tps > 0 && <span className="dsh-stat-pill">{tps.toFixed(0)} tok/s</span>}
          {costStr && <span className="dsh-stat-pill">{costStr}</span>}
          {focusedWorker && focusedWorker.total_turns > 0 && (
            <span className="dsh-stat-pill">
              {focusedWorker.total_turns} turn{focusedWorker.total_turns === 1 ? '' : 's'}
            </span>
          )}
        </div>
      )}
    </div>
  );
}
