import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import {
  ArrowDown,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Layers,
  Lightbulb,
  Loader2,
  Terminal,
} from 'lucide-react';
import { resolveMediaUrl } from '../api';
import { copyTextToClipboard } from '../lib/clipboard';
import { fmtDuration, fmtTokens, shortModelLabel } from '../lib/format';
import { renderMarkdownHtml } from '../lib/markdown';
import { hydrateRichContent } from '../lib/richRender';
import type { SessionSnapshot, TimelineItem } from '../types';
import { FilePreviewModal, type FilePreviewTarget } from './FilePreviewModal';

interface TimelineProps {
  snapshot: SessionSnapshot;
  activeNodeId?: string | null;
  expandThinkingByDefault?: boolean;
  expandToolsByDefault?: boolean;
  loadingEarlier?: boolean;
  onInspectCompaction?: () => void;
  onLoadEarlier?: () => void | Promise<void>;
  onHydrateItem?: (itemId: string) => void | Promise<void>;
}

function fmtByteSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function CopyIconButton({ text, title = 'Copy' }: { text: string; title?: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      className="anix-msg-action-btn"
      title={copied ? 'Copied' : title}
      onClick={() => {
        void copyTextToClipboard(text).then((ok) => {
          if (!ok) return;
          setCopied(true);
          window.setTimeout(() => setCopied(false), 1400);
        });
      }}
    >
      {copied ? <Check size={14} /> : <Copy size={14} />}
    </button>
  );
}

const ReasoningRow = memo(function ReasoningRow({
  itemId,
  text,
  streaming,
  omittedBytes,
  open,
  onToggle,
  onHydrateItem,
}: {
  itemId: string;
  text: string;
  streaming: boolean;
  omittedBytes?: number | null;
  open: boolean;
  onToggle: () => void;
  onHydrateItem?: (id: string) => void | Promise<void>;
}) {
  const needsHydrate = !streaming && (omittedBytes ?? 0) > 0;
  useEffect(() => {
    if (open && needsHydrate) {
      onHydrateItem?.(itemId);
    }
  }, [open, needsHydrate, itemId, onHydrateItem]);

  const preview = useMemo(() => {
    const clean = text.replace(/\s+/g, ' ').trim();
    if (!clean) return '';
    if (streaming && clean.length > 160) {
      const tail = clean.slice(-160);
      const sp = tail.indexOf(' ');
      return sp > 0 && sp < 24 ? tail.slice(sp + 1) : tail;
    }
    return clean.length > 180 ? clean.slice(0, 180) : clean;
  }, [text, streaming]);

  return (
    <div className="anix-disclosure-root">
      <button
        type="button"
        className="anix-disclosure-row expandable"
        aria-expanded={open}
        onClick={onToggle}
      >
        <span className="anix-disclosure-leading">
          <span className="anix-disclosure-icon-idle">
            {streaming ? (
              <Loader2
                size={14}
                className="anix-spin"
                style={{ color: 'var(--dsw-alias-state-business-primary)' }}
              />
            ) : (
              <Lightbulb size={14} />
            )}
          </span>
          <span className="anix-disclosure-chevron">
            {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
          </span>
        </span>
        <span className={`anix-disclosure-title${streaming ? ' anix-shimmer-text' : ''}`}>
          {streaming ? 'Thinking' : 'Thought'}
        </span>
        {preview && !open && (
          <>
            <span className="anix-disclosure-dot" />
            <span className={`anix-disclosure-summary${streaming ? ' streaming' : ''}`}>
              {preview}
            </span>
          </>
        )}
      </button>
      {open && (
        <div className="anix-think-body">
          {text}
          {needsHydrate && (
            <div
              style={{
                display: 'inline-flex',
                alignItems: 'center',
                gap: 6,
                marginTop: 8,
                fontSize: 12,
                color: 'var(--dsw-alias-label-tertiary)',
              }}
            >
              <Loader2 size={12} className="anix-spin" />
              <span>Loading full reasoning ({fmtByteSize(omittedBytes ?? 0)})…</span>
            </div>
          )}
        </div>
      )}
    </div>
  );
});

const AssistantRow = memo(function AssistantRow({
  text,
  streaming,
  isLast,
  model,
  provider,
  inputTokens,
  outputTokens,
}: {
  text: string;
  streaming: boolean;
  isLast: boolean;
  model?: string | null;
  provider?: string | null;
  inputTokens?: number | null;
  outputTokens?: number | null;
}) {
  const html = useMemo(() => renderMarkdownHtml(text, streaming), [text, streaming]);
  const bodyRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    const el = bodyRef.current;
    if (!el) return;
    hydrateRichContent(el, streaming);
    if (streaming || !el.querySelector('[data-mermaid-src]')) return;
    // Re-theme Mermaid diagrams automatically when the user toggles Dark/Light mode.
    const mo = new MutationObserver(() => {
      if (bodyRef.current) hydrateRichContent(bodyRef.current, false);
    });
    mo.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] });
    return () => mo.disconnect();
  }, [html, streaming]);
  const modelLabel = model ? shortModelLabel(provider || '', model) : '';
  const hasUsage = (inputTokens ?? 0) > 0 || (outputTokens ?? 0) > 0;
  return (
    <div>
      <div
        ref={bodyRef}
        className="anix-assistant-body"
        dangerouslySetInnerHTML={{ __html: html }}
      />
      {!streaming && text.trim().length > 0 && (
        <div
          className={`anix-msg-actions${isLast ? ' visible' : ''}`}
          style={{ marginTop: 8, marginLeft: -5 }}
        >
          <CopyIconButton text={text} title="Copy response" />
          {(modelLabel || hasUsage) && (
            <span className="anix-turn-meta" title={model || undefined}>
              {modelLabel}
              {modelLabel && hasUsage ? ' · ' : ''}
              {hasUsage
                ? `${inputTokens ? `${fmtTokens(inputTokens)}→` : ''}${outputTokens ? fmtTokens(outputTokens) : ''}`
                : ''}
            </span>
          )}
        </div>
      )}
    </div>
  );
});

const ToolCallRow = memo(function ToolCallRow({
  item,
  open,
  onToggle,
  onHydrateItem,
}: {
  item: Extract<TimelineItem, { kind: 'tool_call' }>;
  open: boolean;
  onToggle: () => void;
  onHydrateItem?: (id: string) => void | Promise<void>;
}) {
  const failed = item.exit_code != null && item.exit_code !== 0;
  const inputText = item.input?.trim() || item.cmd?.trim() || '';
  const needsHydrate = !item.running && (item.omitted_bytes ?? 0) > 0;
  const hasDetail = Boolean(
    inputText || (item.output && item.output.trim().length > 0) || needsHydrate,
  );
  useEffect(() => {
    if (open && needsHydrate) {
      onHydrateItem?.(item.id);
    }
  }, [open, needsHydrate, item.id, onHydrateItem]);
  const isShellCmd =
    /^(shell|bash|msh|execute|exec_command|run_command)$/i.test(item.name) &&
    !inputText.startsWith('{');

  return (
    <div className="anix-disclosure-root">
      <button
        type="button"
        className={`anix-disclosure-row${hasDetail ? ' expandable' : ''}`}
        aria-expanded={open}
        onClick={() => hasDetail && onToggle()}
      >
        <span className="anix-disclosure-leading">
          <span className="anix-disclosure-icon-idle">
            {item.running ? (
              <Loader2
                size={14}
                className="anix-spin"
                style={{ color: 'var(--dsw-alias-state-business-primary)' }}
              />
            ) : (
              <Terminal size={14} />
            )}
          </span>
          {hasDetail && (
            <span className="anix-disclosure-chevron">
              {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
            </span>
          )}
        </span>

        <span className={`anix-disclosure-title${item.running ? ' anix-shimmer-text' : ''}`}>
          {item.name}
        </span>

        {item.cmd && (
          <>
            <span className="anix-disclosure-dot" />
            <span
              className={`anix-disclosure-summary${failed ? ' error' : ''}`}
              title={item.cmd}
            >
              {item.cmd}
            </span>
          </>
        )}

        <span className="anix-disclosure-meta">
          {item.waiting && (
            <span style={{ color: 'var(--dsw-alias-state-warn-primary)' }}>
              waiting for input
            </span>
          )}
          {item.duration_ms != null && <span>{fmtDuration(item.duration_ms)}</span>}
          {failed && (
            <span style={{ color: 'var(--dsw-alias-state-error-primary)' }}>
              exit {item.exit_code}
            </span>
          )}
        </span>
      </button>

      {open && hasDetail && (
        <div className="anix-tool-io-card">
          {inputText && (
            <div className="anix-tool-io-section">
              <span className="anix-tool-io-label">{isShellCmd ? 'CMD' : 'ARGS'}</span>
              <pre className="anix-tool-io-pre">{isShellCmd ? `$ ${inputText}` : inputText}</pre>
            </div>
          )}
          {item.output && item.output.trim().length > 0 && (
            <div className="anix-tool-io-section">
              <span className="anix-tool-io-label">OUT</span>
              <pre className="anix-tool-io-pre">{item.output}</pre>
            </div>
          )}
          {needsHydrate && (
            <div
              className="anix-tool-io-section"
              style={{
                flexDirection: 'row',
                alignItems: 'center',
                gap: 6,
                fontSize: 12,
                color: 'var(--dsw-alias-label-tertiary)',
              }}
            >
              <Loader2 size={12} className="anix-spin" />
              <span>Loading full output ({fmtByteSize(item.omitted_bytes ?? 0)})…</span>
            </div>
          )}
        </div>
      )}
    </div>
  );
});

const TimelineRow = memo(function TimelineRow({
  item,
  isLast,
  expanded,
  onToggleExpanded,
  onInspectCompaction,
  onHydrateItem,
}: {
  item: TimelineItem;
  isLast: boolean;
  expanded: boolean;
  onToggleExpanded: (id: string) => void;
  onInspectCompaction?: () => void;
  onHydrateItem?: (id: string) => void | Promise<void>;
}) {
  switch (item.kind) {
    case 'user_message':
      return (
        <div className="anix-user-row">
          <div className="anix-user-bubble">
            {item.steering && <div className="anix-user-steer-tag">Steered / Queued</div>}
            {item.media && item.media.length > 0 && (
              <div className="anix-user-media-grid">
                {item.media.map((m) => {
                  const src = resolveMediaUrl(m.url);
                  return (
                    <a
                      key={m.id}
                      href={src}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="anix-user-media-link"
                      title={m.filename}
                    >
                      <img
                        src={src}
                        alt={m.filename}
                        className="anix-user-media-img"
                        loading="lazy"
                      />
                    </a>
                  );
                })}
              </div>
            )}
            {item.text && <div>{item.text}</div>}
          </div>
          <div className="anix-msg-actions">
            <CopyIconButton text={item.text} title="Copy message" />
          </div>
        </div>
      );
    case 'reasoning':
      return (
        <ReasoningRow
          itemId={item.id}
          text={item.text}
          streaming={Boolean(item.streaming)}
          omittedBytes={item.omitted_bytes}
          open={expanded}
          onToggle={() => onToggleExpanded(item.id)}
          onHydrateItem={onHydrateItem}
        />
      );
    case 'assistant_message':
      return (
        <AssistantRow
          text={item.text}
          streaming={Boolean(item.streaming)}
          isLast={isLast}
          model={item.model}
          provider={item.provider}
          inputTokens={item.input_tokens}
          outputTokens={item.output_tokens}
        />
      );
    case 'tool_call':
      return (
        <ToolCallRow
          item={item}
          open={expanded}
          onToggle={() => onToggleExpanded(item.id)}
          onHydrateItem={onHydrateItem}
        />
      );
    case 'notice': {
      const cls =
        item.severity === 'error'
          ? ' error'
          : item.severity === 'warning'
            ? ' warning'
            : item.severity === 'success'
              ? ' success'
              : '';
      return <div className={`anix-notice-row${cls}`}>{item.text}</div>;
    }
    case 'compact': {
      const details: string[] = [];
      if (item.checkpoint_turn > 0) details.push(`turn #${item.checkpoint_turn}`);
      if (item.ctx_pct != null) details.push(`${item.ctx_pct}% context`);
      const summary = details.length > 0 ? details.join(' · ') : 'Prior messages summarized';
      return (
        <div className="anix-disclosure-root">
          <button
            type="button"
            className={`anix-disclosure-row${onInspectCompaction ? ' expandable' : ''}`}
            onClick={onInspectCompaction}
            title="Inspect compaction in Tree"
          >
            <span className="anix-disclosure-leading">
              <span className="anix-disclosure-icon-idle">
                <Layers size={14} />
              </span>
              {onInspectCompaction && (
                <span className="anix-disclosure-chevron">
                  <ChevronRight size={14} />
                </span>
              )}
            </span>
            <span className="anix-disclosure-title">Context compacted</span>
            <span className="anix-disclosure-dot" />
            <span className="anix-disclosure-summary">{summary}</span>
          </button>
        </div>
      );
    }
    case 'fold':
      return (
        <div className="anix-inherited-divider">
          Folded turns {item.from_turn}–{item.to_turn}: {item.summary}
        </div>
      );
  }
});

export function Timeline({
  snapshot,
  activeNodeId = null,
  expandThinkingByDefault = false,
  expandToolsByDefault = false,
  loadingEarlier = false,
  onInspectCompaction,
  onLoadEarlier,
  onHydrateItem,
}: TimelineProps) {
  const [previewTarget, setPreviewTarget] = useState<FilePreviewTarget | null>(null);
  const [lightbox, setLightbox] = useState<
    | { kind: 'image'; src: string; alt?: string }
    | { kind: 'svg'; html: string }
    | { kind: 'table'; html: string; tsv: string }
    | null
  >(null);

  useEffect(() => {
    if (!lightbox) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setLightbox(null);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [lightbox]);
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stickBottomRef = useRef(true);
  const prevScrollTopRef = useRef(0);
  const anchorItemIdRef = useRef<string | null>(null);
  const [showJump, setShowJump] = useState(false);
  const [expandedIds, setExpandedIds] = useState<Set<string>>(() => new Set());

  const items = snapshot.timeline.items;
  const sessionId = snapshot.session_id;
  const focusedWorker = snapshot.workers.find((w) => w.worker_id === snapshot.focused_worker);
  const isBusy = Boolean(focusedWorker?.busy);
  const acpProfile =
    snapshot.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;

  const toggleExpanded = useCallback((id: string) => {
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: (i) => {
      const it = items[i];
      if (!it) return 60;
      if (it.kind === 'tool_call' || it.kind === 'reasoning') {
        return expandedIds.has(it.id) ? 180 : 28;
      }
      if (it.kind === 'notice' || it.kind === 'compact' || it.kind === 'fold') return 32;
      if (it.kind === 'user_message') return 68;
      return Math.min(440, Math.max(72, Math.ceil((it.text?.length || 120) / 3.5)));
    },
    overscan: 8,
    getItemKey: (i) => items[i]?.id ?? i,
  });

  const totalSize = virtualizer.getTotalSize();

  useEffect(() => {
    stickBottomRef.current = true;
    prevScrollTopRef.current = 0;
    anchorItemIdRef.current = null;
    setShowJump(false);
    setExpandedIds(new Set());
    if (items.length > 0) {
      virtualizer.scrollToIndex(items.length - 1, { align: 'end' });
      requestAnimationFrame(() => {
        const el = scrollRef.current;
        if (el) {
          el.scrollTop = el.scrollHeight;
          prevScrollTopRef.current = el.scrollTop;
        }
      });
    }
  }, [sessionId]);

  // Preserve reading position after "Show earlier history" prepends older turns.
  useEffect(() => {
    const anchorId = anchorItemIdRef.current;
    if (!anchorId) return;
    const idx = items.findIndex((it) => it.id === anchorId);
    if (idx > 0) {
      anchorItemIdRef.current = null;
      stickBottomRef.current = false;
      virtualizer.scrollToIndex(idx, { align: 'start' });
    }
  }, [items, virtualizer]);

  const lastSeq = snapshot.timeline.seq;
  useEffect(() => {
    if (!stickBottomRef.current || items.length === 0) return;
    requestAnimationFrame(() => {
      const el = scrollRef.current;
      if (stickBottomRef.current && el) {
        el.scrollTop = el.scrollHeight;
        prevScrollTopRef.current = el.scrollTop;
      }
    });
  }, [lastSeq, items.length, isBusy]);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const top = el.scrollTop;
    const scrolledUp = top < prevScrollTopRef.current - 4;
    prevScrollTopRef.current = top;
    const dist = el.scrollHeight - top - el.clientHeight;
    // Immediately honor any intentional upward scroll even when within 64px of bottom so
    // streaming tokens never fight the user's wheel/trackpad gesture.
    if (scrolledUp) {
      stickBottomRef.current = false;
      setShowJump(dist > 24 && items.length > 0);
      return;
    }
    const atBottom = dist < 48;
    stickBottomRef.current = atBottom;
    setShowJump(!atBottom && items.length > 0);
  }, [items.length]);

  const jumpToBottom = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    stickBottomRef.current = true;
    setShowJump(false);
    if (items.length > 0) {
      virtualizer.scrollToIndex(items.length - 1, { align: 'end' });
    }
    requestAnimationFrame(() => {
      const target = scrollRef.current;
      if (target) {
        target.scrollTop = target.scrollHeight;
        prevScrollTopRef.current = target.scrollTop;
      }
    });
  }, [items.length, virtualizer]);

  const handleContainerClick = useCallback((e: React.MouseEvent<HTMLDivElement>) => {
    const rawEl = e.target as HTMLElement | null;
    if (!rawEl) return;

    // 1. Copy code block button
    const copyBtn = rawEl.closest<HTMLButtonElement>('button[data-copy-code]');
    if (copyBtn) {
      const encoded = copyBtn.getAttribute('data-copy-code');
      if (!encoded) return;
      const raw = decodeURIComponent(encoded);
      void copyTextToClipboard(raw).then((ok) => {
        if (!ok) return;
        const prev = copyBtn.textContent;
        copyBtn.textContent = 'Copied';
        window.setTimeout(() => {
          copyBtn.textContent = prev || 'Copy';
        }, 1400);
      });
      return;
    }

    // 2. Local file / line chip (`file://` from AGY, `/Users/...:120` from Codex)
    const fileBtn = rawEl.closest<HTMLButtonElement>('button[data-file-path]');
    if (fileBtn) {
      const encoded = fileBtn.getAttribute('data-file-path');
      if (!encoded) return;
      let path = encoded;
      try {
        path = decodeURIComponent(encoded);
      } catch {
        // Keep raw
      }
      const ls = fileBtn.getAttribute('data-file-line-start');
      const le = fileBtn.getAttribute('data-file-line-end');
      setPreviewTarget({
        path,
        lineStart: ls ? Number.parseInt(ls, 10) : undefined,
        lineEnd: le ? Number.parseInt(le, 10) : undefined,
      });
      return;
    }

    // 3. Mermaid Diagram / Source toggle
    const mmdToggle = rawEl.closest<HTMLButtonElement>('button[data-mermaid-toggle]');
    if (mmdToggle) {
      const wrap = mmdToggle.closest<HTMLElement>('.dsw-mermaid-wrap');
      if (wrap) {
        const showSrc = wrap.classList.toggle('show-source');
        mmdToggle.textContent = showSrc ? 'Diagram' : 'Source';
      }
      return;
    }

    // 3b. Unicode QR / Text toggle
    const qrToggle = rawEl.closest<HTMLButtonElement>('button[data-qr-toggle]');
    if (qrToggle) {
      const wrap = qrToggle.closest<HTMLElement>('.dsw-qr-wrap');
      if (wrap) {
        const showSrc = wrap.classList.toggle('show-source');
        qrToggle.textContent = showSrc ? 'QR' : 'Text';
      }
      return;
    }

    // 4. Mermaid fullscreen zoom
    const mmdZoom = rawEl.closest<HTMLButtonElement>('button[data-mermaid-zoom]');
    if (mmdZoom) {
      const stage = mmdZoom
        .closest<HTMLElement>('.dsw-mermaid-wrap')
        ?.querySelector<HTMLElement>('.dsw-mermaid-stage');
      if (stage && stage.innerHTML.trim()) {
        setLightbox({ kind: 'svg', html: stage.innerHTML });
      }
      return;
    }

    // 5a. Expand wide table into lightbox
    const tableExpand = rawEl.closest<HTMLButtonElement>('button[data-expand-table]');
    if (tableExpand) {
      const table = tableExpand.closest('.anix-table-wrap')?.querySelector('table');
      if (table) {
        const tsv = Array.from(table.querySelectorAll('tr'))
          .map((tr) =>
            Array.from(tr.querySelectorAll('th, td'))
              .map((cell) => (cell.textContent || '').replace(/\s+/g, ' ').trim())
              .join('\t'),
          )
          .join('\n');
        setLightbox({ kind: 'table', html: table.outerHTML, tsv });
      }
      return;
    }

    // 5b. Table copy as TSV
    const tableCopy = rawEl.closest<HTMLButtonElement>('button[data-copy-table]');
    if (tableCopy) {
      const table = tableCopy.closest('.anix-table-wrap')?.querySelector('table');
      if (table) {
        const tsv = Array.from(table.querySelectorAll('tr'))
          .map((tr) =>
            Array.from(tr.querySelectorAll('th, td'))
              .map((cell) => (cell.textContent || '').replace(/\s+/g, ' ').trim())
              .join('\t'),
          )
          .join('\n');
        void copyTextToClipboard(tsv).then((ok) => {
          if (!ok) return;
          const prev = tableCopy.textContent;
          tableCopy.textContent = 'Copied';
          window.setTimeout(() => {
            tableCopy.textContent = prev || 'Copy';
          }, 1400);
        });
      }
      return;
    }

    // 6. Click inline image -> fullscreen lightbox
    const img = rawEl.closest<HTMLImageElement>('.anix-assistant-body img');
    if (img && img.src) {
      setLightbox({ kind: 'image', src: img.src, alt: img.alt || undefined });
    }
  }, []);

  return (
    <div className="anix-chat-frame">
      <div
        ref={scrollRef}
        className="anix-chat-scroll"
        onScroll={handleScroll}
        onClick={handleContainerClick}
      >
        <div className="anix-chat-column">
          {snapshot.timeline.truncated && onLoadEarlier && (
            <div
              style={{
                display: 'flex',
                justifyContent: 'center',
                marginBottom: 14,
              }}
            >
              <button
                type="button"
                className="anix-starter-pill"
                disabled={loadingEarlier}
                style={{
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 6,
                  opacity: loadingEarlier ? 0.72 : 1,
                }}
                onClick={() => {
                  anchorItemIdRef.current = items[0]?.id ?? null;
                  onLoadEarlier();
                }}
                title="Load earlier turns incrementally"
              >
                {loadingEarlier && <Loader2 size={12} className="anix-spin" />}
                <span>
                  {loadingEarlier ? 'Loading earlier history…' : 'Show earlier history'}
                  {!loadingEarlier &&
                  snapshot.timeline.total_items &&
                  snapshot.timeline.total_items > items.length
                    ? ` (+${snapshot.timeline.total_items - items.length} items)`
                    : ''}
                </span>
              </button>
            </div>
          )}
          {snapshot.acp_replay_pending && (
            <div
              className="anix-running-footer"
              style={{ marginTop: 0, marginBottom: 16, paddingTop: 0 }}
            >
              <Loader2 size={14} className="anix-spin" />
              <span className="anix-shimmer-text">
                Loading ACP {acpProfile} conversation history…
              </span>
            </div>
          )}

          <div
            style={{
              height: totalSize,
              width: '100%',
              position: 'relative',
            }}
          >
            {virtualizer.getVirtualItems().map((vRow) => {
              const item = items[vRow.index];
              const isProcess =
                item.kind === 'tool_call' ||
                item.kind === 'reasoning' ||
                item.kind === 'notice' ||
                item.kind === 'compact';
              return (
                <div
                  key={vRow.key}
                  data-index={vRow.index}
                  ref={virtualizer.measureElement}
                  className={`anix-flow-row ${isProcess ? 'gap-process' : 'gap-response'}`}
                  style={{
                    position: 'absolute',
                    top: 0,
                    left: 0,
                    width: '100%',
                    transform: `translateY(${vRow.start}px)`,
                  }}
                >
                  <TimelineRow
                    item={item}
                    isLast={vRow.index === items.length - 1}
                    expanded={
                      ((item.kind === 'reasoning' && expandThinkingByDefault) ||
                        (item.kind === 'tool_call' && expandToolsByDefault))
                        ? !expandedIds.has(item.id)
                        : expandedIds.has(item.id)
                    }
                    onToggleExpanded={toggleExpanded}
                    onHydrateItem={onHydrateItem}
                    onInspectCompaction={
                      snapshot.capabilities.supports_wal_tree ? onInspectCompaction : undefined
                    }
                  />
                </div>
              );
            })}
          </div>

          {isBusy && !snapshot.acp_replay_pending && (
            <div className="anix-running-footer">
              <Loader2 size={14} className="anix-spin" />
              <span className="anix-shimmer-text">
                {focusedWorker?.compacting
                  ? 'Compacting context…'
                  : focusedWorker?.receiving_reasoning
                    ? 'Thinking deeply…'
                    : focusedWorker?.active_tools.length
                      ? `Running ${focusedWorker.active_tools[0].name}…`
                      : 'Deep diving…'}
              </span>
            </div>
          )}
        </div>
      </div>

      {showJump && (
        <button
          type="button"
          className="anix-jump-btn"
          onClick={jumpToBottom}
          title="Back to bottom"
        >
          <ArrowDown size={15} />
        </button>
      )}

      <FilePreviewModal
        target={previewTarget}
        nodeId={activeNodeId}
        sessionId={snapshot.session_id}
        onClose={() => setPreviewTarget(null)}
        onNavigate={(next) => setPreviewTarget(next)}
      />

      {lightbox && (
        <div
          className="dsw-lightbox-backdrop"
          role="dialog"
          aria-modal="true"
          onClick={() => setLightbox(null)}
        >
          <div
            className={`dsw-lightbox-content${lightbox.kind === 'table' ? ' is-table' : ''}`}
            onClick={(e) => e.stopPropagation()}
          >
            {lightbox.kind === 'image' ? (
              <img src={lightbox.src} alt={lightbox.alt || 'Preview'} />
            ) : lightbox.kind === 'table' ? (
              <div className="anix-table-lightbox">
                <div className="anix-table-lightbox-head">
                  <span>Table Preview</span>
                  <div className="anix-table-lightbox-actions">
                    <button
                      type="button"
                      className="anix-table-btn"
                      onClick={(e) => {
                        const btn = e.currentTarget;
                        void copyTextToClipboard(lightbox.tsv).then((ok) => {
                          if (!ok) return;
                          btn.textContent = 'Copied';
                          window.setTimeout(() => {
                            btn.textContent = 'Copy TSV';
                          }, 1400);
                        });
                      }}
                    >
                      Copy TSV
                    </button>
                    <button
                      type="button"
                      className="anix-table-btn"
                      onClick={() => setLightbox(null)}
                    >
                      Close
                    </button>
                  </div>
                </div>
                <div
                  className="anix-table-lightbox-body"
                  dangerouslySetInnerHTML={{ __html: lightbox.html }}
                />
              </div>
            ) : (
              <div dangerouslySetInnerHTML={{ __html: lightbox.html }} />
            )}
          </div>
        </div>
      )}
    </div>
  );
}
