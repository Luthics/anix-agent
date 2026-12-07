import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import {
  ArrowDown,
  ChevronDown,
  ChevronRight,
  Loader2,
  Sparkles,
  Terminal,
} from 'lucide-react';
import { fmtDuration } from '../lib/format';
import { renderMarkdownHtml } from '../lib/markdown';
import type { SessionSnapshot, TimelineItem } from '../types';

interface TimelineProps {
  snapshot: SessionSnapshot | null;
  onQuickPrompt: (text: string) => void;
}

const ReasoningRow = memo(function ReasoningRow({
  text,
  streaming,
}: {
  text: string;
  streaming: boolean;
}) {
  const [open, setOpen] = useState(streaming);
  const userToggledRef = useRef(false);

  useEffect(() => {
    if (!userToggledRef.current) {
      setOpen(streaming);
    }
  }, [streaming]);

  const chars = text.trim().length;
  return (
    <div className="dsw-thought">
      <button
        type="button"
        className="dsw-thought-trigger"
        onClick={() => {
          userToggledRef.current = true;
          setOpen((v) => !v);
        }}
      >
        {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
        {streaming ? (
          <>
            <Loader2 size={12} className="dsw-spin" style={{ color: 'var(--dsw-accent)' }} />
            <span>Thinking…</span>
          </>
        ) : (
          <span>Thought · {chars > 999 ? `${(chars / 1000).toFixed(1)}k` : chars} chars</span>
        )}
      </button>
      {open && <div className="dsw-thought-body">{text}</div>}
    </div>
  );
});

const AssistantRow = memo(function AssistantRow({
  text,
  streaming,
}: {
  text: string;
  streaming: boolean;
}) {
  const html = useMemo(() => renderMarkdownHtml(text, streaming), [text, streaming]);
  return (
    <div
      className={`dsw-msg-assistant${streaming ? ' dsw-streaming-cursor' : ''}`}
      dangerouslySetInnerHTML={{ __html: html }}
    />
  );
});

const ToolCallRow = memo(function ToolCallRow({
  item,
}: {
  item: Extract<TimelineItem, { kind: 'tool_call' }>;
}) {
  const [open, setOpen] = useState(false);
  const ok = item.exit_code === 0;
  const hasOutput = Boolean(item.output && item.output.trim().length > 0);

  return (
    <div className="dsw-tool">
      <button
        type="button"
        className="dsw-tool-head"
        onClick={() => hasOutput && setOpen((v) => !v)}
        style={{ cursor: hasOutput ? 'pointer' : 'default' }}
      >
        {hasOutput ? (
          open ? (
            <ChevronDown size={13} style={{ color: 'var(--dsw-text-muted)', flexShrink: 0 }} />
          ) : (
            <ChevronRight size={13} style={{ color: 'var(--dsw-text-muted)', flexShrink: 0 }} />
          )
        ) : (
          <Terminal size={13} style={{ color: 'var(--dsw-text-muted)', flexShrink: 0 }} />
        )}

        <span className="dsw-tool-name">{item.name}</span>
        <span className="dsw-tool-cmd" title={item.cmd}>
          {item.cmd}
        </span>

        <span className="dsw-tool-meta">
          {item.duration_ms != null && <span>{fmtDuration(item.duration_ms)}</span>}
          {item.running ? (
            <span className="dsw-tool-badge run">
              <Loader2 size={10} className="dsw-spin" style={{ verticalAlign: -1, marginRight: 3 }} />
              running
            </span>
          ) : item.exit_code != null ? (
            <span className={`dsw-tool-badge ${ok ? 'ok' : 'err'}`}>
              {ok ? 'ok' : `exit ${item.exit_code}`}
            </span>
          ) : null}
        </span>
      </button>

      {open && hasOutput && (
        <div className="dsw-tool-output-wrap">
          <pre className="dsw-tool-output">{item.output}</pre>
        </div>
      )}
    </div>
  );
});

const TimelineRow = memo(function TimelineRow({ item }: { item: TimelineItem }) {
  switch (item.kind) {
    case 'user_message':
      return (
        <div className="dsw-msg-user">
          <div className="dsw-msg-user-bubble">
            {item.steering && <div className="dsw-msg-user-tag">Steered / Queued</div>}
            <div>{item.text}</div>
          </div>
        </div>
      );
    case 'reasoning':
      return <ReasoningRow text={item.text} streaming={Boolean(item.streaming)} />;
    case 'assistant_message':
      return <AssistantRow text={item.text} streaming={Boolean(item.streaming)} />;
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
      return <div className={`dsw-notice${cls}`}>{item.text}</div>;
    }
    case 'compact':
      return (
        <div className="dsw-divider">
          Compacted context · {item.reason} (turn #{item.checkpoint_turn}
          {item.ctx_pct != null ? ` · ${item.ctx_pct}%` : ''})
        </div>
      );
    case 'fold':
      return (
        <div className="dsw-divider">
          Folded turns {item.from_turn}–{item.to_turn}: {item.summary}
        </div>
      );
  }
});

const STARTERS = [
  'Summarize this repository architecture and key modules.',
  'Check git status and review any uncommitted changes.',
  'Find potential bugs or edge cases in the recent commits.',
  'Run the test suite and diagnose any failures.',
];

export function Timeline({ snapshot, onQuickPrompt }: TimelineProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stickBottomRef = useRef(true);
  const [showJump, setShowJump] = useState(false);

  const items = snapshot?.timeline.items ?? [];
  const sessionId = snapshot?.session_id ?? '';

  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: (i) => {
      const it = items[i];
      if (!it) return 80;
      if (it.kind === 'tool_call') return 46;
      if (it.kind === 'notice' || it.kind === 'compact' || it.kind === 'fold') return 42;
      if (it.kind === 'user_message') return 68;
      return Math.min(480, Math.max(96, Math.ceil((it.text?.length || 120) / 3.5)));
    },
    overscan: 8,
    getItemKey: (i) => items[i]?.id ?? i,
  });

  // Reset stick-to-bottom when switching sessions
  useEffect(() => {
    stickBottomRef.current = true;
    setShowJump(false);
    if (items.length > 0) {
      requestAnimationFrame(() => {
        const el = scrollRef.current;
        if (el) el.scrollTop = el.scrollHeight;
      });
    }
  }, [sessionId]);

  // Auto-scroll smoothly when new content arrives while stuck to bottom
  const lastSeq = snapshot?.timeline.seq ?? 0;
  useEffect(() => {
    if (!stickBottomRef.current || items.length === 0) return;
    const el = scrollRef.current;
    if (!el) return;
    requestAnimationFrame(() => {
      if (stickBottomRef.current && scrollRef.current) {
        scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
      }
    });
  }, [lastSeq, items.length]);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    const atBottom = dist < 72;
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

  // Delegated Copy handler for rendered code blocks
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

  if (!snapshot) {
    return (
      <div className="dsw-thread-wrap">
        <div className="dsw-empty">
          <Loader2 size={20} className="dsw-spin" style={{ color: 'var(--dsw-text-muted)' }} />
          <div className="dsw-empty-sub" style={{ marginTop: 12 }}>
            Connecting to workbench…
          </div>
        </div>
      </div>
    );
  }

  const isAcp = snapshot.capabilities.kind.type === 'acp';
  const acpProfile =
    snapshot.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;
  const focusedWorker = snapshot.workers.find((w) => w.worker_id === snapshot.focused_worker);
  const acpBooting =
    isAcp &&
    Boolean(focusedWorker?.busy) &&
    snapshot.capabilities.available_models.length === 0 &&
    items.length === 0;

  return (
    <div className="dsw-thread-wrap">
      <div
        ref={scrollRef}
        className="dsw-thread-scroll"
        onScroll={handleScroll}
        onClick={handleContainerClick}
      >
        <div className="dsw-thread-inner">
          {snapshot.acp_replay_pending && (
            <div className="dsw-replay-banner">
              <Loader2 size={15} className="dsw-spin" style={{ color: 'var(--dsw-accent)' }} />
              <span>
                Loading history from ACP <code>{acpProfile}</code> via <code>session/load</code>…
              </span>
            </div>
          )}

          {items.length === 0 && !snapshot.acp_replay_pending ? (
            <div className="dsw-empty">
              <div
                className="dsw-brand-mark"
                style={{ width: 38, height: 38, borderRadius: 11, fontSize: 18 }}
              >
                <Sparkles size={18} />
              </div>
              <div className="dsw-empty-title">
                {isAcp ? `ACP · ${acpProfile}` : 'Anix Workbench'}
              </div>
              <p className="dsw-empty-sub">
                {acpBooting
                  ? `Initializing ${acpProfile} ACP bridge — you can type and queue a prompt right away.`
                  : 'Ask a question, inspect code, or run tasks across your workspace.'}
              </p>
              <div className="dsw-starter-grid">
                {STARTERS.map((s) => (
                  <button
                    key={s}
                    type="button"
                    className="dsw-starter-card"
                    onClick={() => onQuickPrompt(s)}
                  >
                    {s}
                  </button>
                ))}
              </div>
            </div>
          ) : (
            <div
              style={{
                height: virtualizer.getTotalSize(),
                width: '100%',
                position: 'relative',
              }}
            >
              {virtualizer.getVirtualItems().map((vRow) => {
                const item = items[vRow.index];
                return (
                  <div
                    key={vRow.key}
                    data-index={vRow.index}
                    ref={virtualizer.measureElement}
                    className="dsw-row-wrap"
                    style={{
                      position: 'absolute',
                      top: 0,
                      left: 0,
                      width: '100%',
                      transform: `translateY(${vRow.start}px)`,
                    }}
                  >
                    <TimelineRow item={item} />
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </div>

      {showJump && (
        <button type="button" className="dsw-jump-bottom" onClick={jumpToBottom}>
          <ArrowDown size={13} />
          <span>Jump to latest</span>
        </button>
      )}
    </div>
  );
}
