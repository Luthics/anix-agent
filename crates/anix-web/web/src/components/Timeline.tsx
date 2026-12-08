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
import { fmtDuration, fmtTokens, shortModelLabel } from '../lib/format';
import { renderMarkdownHtml } from '../lib/markdown';
import type { SessionSnapshot, TimelineItem } from '../types';

interface TimelineProps {
  snapshot: SessionSnapshot;
  onInspectCompaction?: () => void;
  onLoadEarlier?: () => void;
}

function CopyIconButton({ text, title = 'Copy' }: { text: string; title?: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      className="dsh-msg-action-btn"
      title={copied ? 'Copied' : title}
      onClick={() => {
        void navigator.clipboard.writeText(text).then(() => {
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
  text,
  streaming,
}: {
  text: string;
  streaming: boolean;
}) {
  const [open, setOpen] = useState(false);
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
    <div className="dsh-disclosure-root">
      <button
        type="button"
        className="dsh-disclosure-row expandable"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
      >
        <span className="dsh-disclosure-leading">
          <span className="dsh-disclosure-icon-idle">
            {streaming ? (
              <Loader2
                size={14}
                className="dsh-spin"
                style={{ color: 'var(--dsw-alias-state-business-primary)' }}
              />
            ) : (
              <Lightbulb size={14} />
            )}
          </span>
          <span className="dsh-disclosure-chevron">
            {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
          </span>
        </span>
        <span className={`dsh-disclosure-title${streaming ? ' dsh-shimmer-text' : ''}`}>
          {streaming ? 'Thinking' : 'Thought'}
        </span>
        {preview && !open && (
          <>
            <span className="dsh-disclosure-dot" />
            <span className={`dsh-disclosure-summary${streaming ? ' streaming' : ''}`}>
              {preview}
            </span>
          </>
        )}
      </button>
      {open && <div className="dsh-think-body">{text}</div>}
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
  const modelLabel = model ? shortModelLabel(provider || '', model) : '';
  const hasUsage = (inputTokens ?? 0) > 0 || (outputTokens ?? 0) > 0;
  return (
    <div>
      <div className="dsh-assistant-body" dangerouslySetInnerHTML={{ __html: html }} />
      {!streaming && text.trim().length > 0 && (
        <div
          className={`dsh-msg-actions${isLast ? ' visible' : ''}`}
          style={{ marginTop: 8, marginLeft: -5 }}
        >
          <CopyIconButton text={text} title="Copy response" />
          {(modelLabel || hasUsage) && (
            <span className="dsh-turn-meta" title={model || undefined}>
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
}: {
  item: Extract<TimelineItem, { kind: 'tool_call' }>;
}) {
  const [open, setOpen] = useState(false);
  const failed = item.exit_code != null && item.exit_code !== 0;
  const hasDetail = Boolean(item.cmd || (item.output && item.output.trim().length > 0));

  return (
    <div className="dsh-disclosure-root">
      <button
        type="button"
        className={`dsh-disclosure-row${hasDetail ? ' expandable' : ''}`}
        aria-expanded={open}
        onClick={() => hasDetail && setOpen((v) => !v)}
      >
        <span className="dsh-disclosure-leading">
          <span className="dsh-disclosure-icon-idle">
            {item.running ? (
              <Loader2
                size={14}
                className="dsh-spin"
                style={{ color: 'var(--dsw-alias-state-business-primary)' }}
              />
            ) : (
              <Terminal size={14} />
            )}
          </span>
          {hasDetail && (
            <span className="dsh-disclosure-chevron">
              {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
            </span>
          )}
        </span>

        <span className={`dsh-disclosure-title${item.running ? ' dsh-shimmer-text' : ''}`}>
          {item.name}
        </span>

        {item.cmd && (
          <>
            <span className="dsh-disclosure-dot" />
            <span
              className={`dsh-disclosure-summary${failed ? ' error' : ''}`}
              title={item.cmd}
            >
              {item.cmd}
            </span>
          </>
        )}

        <span className="dsh-disclosure-meta">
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
        <div className="dsh-tool-io-card">
          {item.cmd && (
            <div className="dsh-tool-io-section">
              <span className="dsh-tool-io-label">IN</span>
              <pre className="dsh-tool-io-pre">$ {item.cmd}</pre>
            </div>
          )}
          {item.output && item.output.trim().length > 0 && (
            <div className="dsh-tool-io-section">
              <span className="dsh-tool-io-label">OUT</span>
              <pre className="dsh-tool-io-pre">{item.output}</pre>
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
  onInspectCompaction,
}: {
  item: TimelineItem;
  isLast: boolean;
  onInspectCompaction?: () => void;
}) {
  switch (item.kind) {
    case 'user_message':
      return (
        <div className="dsh-user-row">
          <div className="dsh-user-bubble">
            {item.steering && <div className="dsh-user-steer-tag">Steered / Queued</div>}
            {item.media && item.media.length > 0 && (
              <div className="dsh-user-media-grid">
                {item.media.map((m) => {
                  const src = resolveMediaUrl(m.url);
                  return (
                    <a
                      key={m.id}
                      href={src}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="dsh-user-media-link"
                      title={m.filename}
                    >
                      <img
                        src={src}
                        alt={m.filename}
                        className="dsh-user-media-img"
                        loading="lazy"
                      />
                    </a>
                  );
                })}
              </div>
            )}
            {item.text && <div>{item.text}</div>}
          </div>
          <div className="dsh-msg-actions">
            <CopyIconButton text={item.text} title="Copy message" />
          </div>
        </div>
      );
    case 'reasoning':
      return <ReasoningRow text={item.text} streaming={Boolean(item.streaming)} />;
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
      return <ToolCallRow item={item} />;
    case 'notice': {
      const cls =
        item.severity === 'error'
          ? ' error'
          : item.severity === 'warning'
            ? ' warning'
            : item.severity === 'success'
              ? ' success'
              : '';
      return <div className={`dsh-notice-row${cls}`}>{item.text}</div>;
    }
    case 'compact': {
      const details: string[] = [];
      if (item.checkpoint_turn > 0) details.push(`turn #${item.checkpoint_turn}`);
      if (item.ctx_pct != null) details.push(`${item.ctx_pct}% context`);
      const summary = details.length > 0 ? details.join(' · ') : 'Prior messages summarized';
      return (
        <div className="dsh-disclosure-root">
          <button
            type="button"
            className={`dsh-disclosure-row${onInspectCompaction ? ' expandable' : ''}`}
            onClick={onInspectCompaction}
            title="Inspect compaction in Tree"
          >
            <span className="dsh-disclosure-leading">
              <span className="dsh-disclosure-icon-idle">
                <Layers size={14} />
              </span>
              {onInspectCompaction && (
                <span className="dsh-disclosure-chevron">
                  <ChevronRight size={14} />
                </span>
              )}
            </span>
            <span className="dsh-disclosure-title">Context compacted</span>
            <span className="dsh-disclosure-dot" />
            <span className="dsh-disclosure-summary">{summary}</span>
          </button>
        </div>
      );
    }
    case 'fold':
      return (
        <div className="dsh-inherited-divider">
          Folded turns {item.from_turn}–{item.to_turn}: {item.summary}
        </div>
      );
  }
});

export function Timeline({ snapshot, onInspectCompaction, onLoadEarlier }: TimelineProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stickBottomRef = useRef(true);
  const [showJump, setShowJump] = useState(false);

  const items = snapshot.timeline.items;
  const sessionId = snapshot.session_id;
  const focusedWorker = snapshot.workers.find((w) => w.worker_id === snapshot.focused_worker);
  const isBusy = Boolean(focusedWorker?.busy);
  const acpProfile =
    snapshot.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;

  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: (i) => {
      const it = items[i];
      if (!it) return 60;
      if (it.kind === 'tool_call' || it.kind === 'reasoning') return 28;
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
    setShowJump(false);
    if (items.length > 0) {
      virtualizer.scrollToIndex(items.length - 1, { align: 'end' });
      requestAnimationFrame(() => {
        const el = scrollRef.current;
        if (el) el.scrollTop = el.scrollHeight;
      });
    }
  }, [sessionId]);

  const lastSeq = snapshot.timeline.seq;
  useEffect(() => {
    if (!stickBottomRef.current || items.length === 0) return;
    requestAnimationFrame(() => {
      const el = scrollRef.current;
      if (stickBottomRef.current && el) {
        el.scrollTop = el.scrollHeight;
      }
    });
  }, [lastSeq, items.length, isBusy, totalSize]);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    const atBottom = dist < 64;
    stickBottomRef.current = atBottom;
    setShowJump(!atBottom && items.length > 0);
  }, [items.length]);

  const jumpToBottom = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    stickBottomRef.current = true;
    setShowJump(false);
    el.scrollTo({ top: el.scrollHeight, behavior: 'smooth' });
  }, []);

  const handleContainerClick = useCallback((e: React.MouseEvent<HTMLDivElement>) => {
    const target = (e.target as HTMLElement | null)?.closest<HTMLButtonElement>(
      'button[data-copy-code]',
    );
    if (!target) return;
    const encoded = target.getAttribute('data-copy-code');
    if (!encoded) return;
    const raw = decodeURIComponent(encoded);
    void navigator.clipboard.writeText(raw).then(() => {
      const prev = target.textContent;
      target.textContent = 'Copied';
      window.setTimeout(() => {
        target.textContent = prev || 'Copy';
      }, 1400);
    });
  }, []);

  return (
    <div className="dsh-chat-frame">
      <div
        ref={scrollRef}
        className="dsh-chat-scroll"
        onScroll={handleScroll}
        onClick={handleContainerClick}
      >
        <div className="dsh-chat-column">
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
                className="dsh-starter-pill"
                onClick={onLoadEarlier}
                title="Load full retained session history"
              >
                Show earlier history
                {snapshot.timeline.total_items && snapshot.timeline.total_items > items.length
                  ? ` (+${snapshot.timeline.total_items - items.length} items)`
                  : ''}
              </button>
            </div>
          )}
          {snapshot.acp_replay_pending && (
            <div
              className="dsh-running-footer"
              style={{ marginTop: 0, marginBottom: 16, paddingTop: 0 }}
            >
              <Loader2 size={14} className="dsh-spin" />
              <span className="dsh-shimmer-text">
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
                  className={`dsh-flow-row ${isProcess ? 'gap-process' : 'gap-response'}`}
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
                    onInspectCompaction={
                      snapshot.capabilities.supports_wal_tree ? onInspectCompaction : undefined
                    }
                  />
                </div>
              );
            })}
          </div>

          {isBusy && !snapshot.acp_replay_pending && (
            <div className="dsh-running-footer">
              <Loader2 size={14} className="dsh-spin" />
              <span className="dsh-shimmer-text">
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
          className="dsh-jump-btn"
          onClick={jumpToBottom}
          title="Back to bottom"
        >
          <ArrowDown size={15} />
        </button>
      )}
    </div>
  );
}
