import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowDown,
  BellRing,
  Check,
  Copy,
  ExternalLink,
  Layers,
  Loader2,
  Sparkles,
  Target,
} from 'lucide-react';
import { resolveMediaUrl } from '../api';
import { projectBotPureChat, type BotFeedEntry } from '../lib/botChatProjection';
import { copyTextToClipboard, handleCopyCodeButtonClick } from '../lib/clipboard';
import { fmtRelativeTime } from '../lib/format';
import { useI18n } from '../lib/i18n';
import { splitMessageSegments } from '../lib/liveUi';
import { renderMarkdownHtml } from '../lib/markdown';
import { hydrateRichContent } from '../lib/richRender';
import type { BotGoalDto, BotMessageDto, SessionSnapshot } from '../types';
import { AnixLiveUi } from './AnixLiveUi';

interface BotChatFeedProps {
  botName: string;
  botMessages: BotMessageDto[];
  goals: BotGoalDto[];
  snapshot: SessionSnapshot | null;
  activeNodeId: string | null;
  onInspectSession: (sessionId?: string) => void;
  onPrefillReply?: (text: string) => void;
}

function CopyMiniButton({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      className="anix-msg-action-btn"
      title={copied ? 'Copied' : 'Copy'}
      onClick={() => {
        void copyTextToClipboard(text).then((ok) => {
          if (!ok) return;
          setCopied(true);
          window.setTimeout(() => setCopied(false), 1400);
        });
      }}
    >
      {copied ? <Check size={13.5} /> : <Copy size={13.5} />}
    </button>
  );
}

const PureMarkdownSegment = memo(function PureMarkdownSegment({
  text,
  streaming,
  nodeId,
  sessionId,
}: {
  text: string;
  streaming: boolean;
  nodeId?: string | null;
  sessionId?: string | null;
}) {
  const html = useMemo(
    () => renderMarkdownHtml(text, streaming, { nodeId, sessionId }),
    [text, streaming, nodeId, sessionId],
  );
  const bodyRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    const el = bodyRef.current;
    if (!el) return;
    hydrateRichContent(el, streaming);
  }, [html, streaming]);

  return (
    <div
      ref={bodyRef}
      className={`anix-md${streaming ? ' anix-streaming' : ''}`}
      dangerouslySetInnerHTML={{ __html: html }}
    />
  );
});

const PureRichBody = memo(function PureRichBody({
  text,
  streaming,
  nodeId,
  sessionId,
  onPrefillReply,
}: {
  text: string;
  streaming: boolean;
  nodeId?: string | null;
  sessionId?: string | null;
  onPrefillReply?: (text: string) => void;
}) {
  const segments = useMemo(() => splitMessageSegments(text), [text]);
  return (
    <>
      {segments.map((seg, idx) =>
        seg.kind === 'ui' ? (
          <AnixLiveUi
            key={`ui-${seg.blockIndex}`}
            source={seg.source}
            streaming={streaming}
            closed={seg.closed}
            onPrefillReply={onPrefillReply}
          />
        ) : (
          <PureMarkdownSegment
            key={`md-${idx}`}
            text={seg.text}
            streaming={streaming}
            nodeId={nodeId}
            sessionId={sessionId}
          />
        ),
      )}
    </>
  );
});

export function BotChatFeed({
  botName,
  botMessages,
  goals,
  snapshot,
  activeNodeId,
  onInspectSession,
  onPrefillReply,
}: BotChatFeedProps) {
  const { t } = useI18n();
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stickBottomRef = useRef(true);
  const [showJump, setShowJump] = useState(false);

  const projection = useMemo(
    () => projectBotPureChat(botMessages, snapshot),
    [botMessages, snapshot],
  );

  const goalById = useMemo(() => {
    const map = new Map<string, BotGoalDto>();
    for (const g of goals) map.set(g.id, g);
    return map;
  }, [goals]);

  const scrollToBottom = useCallback((behavior: ScrollBehavior = 'auto') => {
    const el = scrollRef.current;
    if (!el) return;
    el.scrollTo({ top: el.scrollHeight, behavior });
  }, []);

  const lastEntryKey = useMemo(() => {
    const last = projection.entries[projection.entries.length - 1];
    return `${projection.entries.length}:${last?.id ?? ''}:${last?.text.length ?? 0}:${projection.showWorkingIndicator ? 1 : 0}`;
  }, [projection]);

  useEffect(() => {
    if (stickBottomRef.current) {
      scrollToBottom('auto');
    }
  }, [lastEntryKey, scrollToBottom]);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    const atBottom = dist < 80;
    stickBottomRef.current = atBottom;
    setShowJump(!atBottom && dist > 180);
  }, []);

  const handleContainerClick = useCallback((e: React.MouseEvent<HTMLDivElement>) => {
    handleCopyCodeButtonClick(e.target);
  }, []);

  const renderEntry = (entry: BotFeedEntry) => {
    switch (entry.kind) {
      case 'user':
        return (
          <div key={entry.id} className="anix-bot-pure-row is-user">
            <div className="anix-user-row">
              <div className="anix-user-bubble">
                {entry.media && entry.media.length > 0 && (
                  <div className="anix-user-media-grid">
                    {entry.media.map((m) => {
                      const src = resolveMediaUrl(m.url, activeNodeId ?? null);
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
                {entry.text && <div style={{ whiteSpace: 'pre-wrap' }}>{entry.text}</div>}
              </div>
              <div className="anix-msg-actions">
                <CopyMiniButton text={entry.text} />
              </div>
            </div>
          </div>
        );

      case 'assistant':
        return (
          <div key={entry.id} className="anix-bot-pure-row is-assistant">
            <div className="anix-bot-pure-assistant-body">
              <PureRichBody
                text={entry.text}
                streaming={Boolean(entry.streaming)}
                nodeId={activeNodeId}
                sessionId={snapshot?.session_id ?? null}
                onPrefillReply={onPrefillReply}
              />
            </div>
            {!entry.streaming && (
              <div className="anix-bot-pure-actions">
                <CopyMiniButton text={entry.text} />
                {entry.ts && (
                  <span className="anix-bot-pure-ts">{fmtRelativeTime(entry.ts)}</span>
                )}
              </div>
            )}
          </div>
        );

      case 'proactive': {
        const linkedGoal = entry.goalId ? goalById.get(entry.goalId) : undefined;
        const isInterrupt = entry.level === 'interrupt';
        const isDigest = entry.level === 'digest';
        const badgeLabel = isInterrupt
          ? t('bots.proactive_interrupt')
          : isDigest
            ? t('bots.proactive_digest')
            : t('bots.proactive_badge');
        return (
          <div key={entry.id} className="anix-bot-pure-row is-proactive">
            <article
              className={`anix-bot-proactive-card${isInterrupt ? ' is-interrupt' : isDigest ? ' is-digest' : ''}`}
            >
              <div className="anix-bot-proactive-head">
                <span className="anix-bot-proactive-badge">
                  {isInterrupt ? <BellRing size={11.5} /> : <Sparkles size={11.5} />}
                  <span>{badgeLabel}</span>
                </span>
                {entry.title && <span className="anix-bot-proactive-title">{entry.title}</span>}
                {linkedGoal && (
                  <span className="anix-bot-proactive-goal" title={linkedGoal.title}>
                    <Target size={10.5} />
                    <span>{linkedGoal.title}</span>
                  </span>
                )}
                <span className="anix-bot-proactive-spacer" />
                {entry.ts && (
                  <span className="anix-bot-pure-ts">{fmtRelativeTime(entry.ts)}</span>
                )}
                <CopyMiniButton text={entry.text} />
              </div>
              <div className="anix-bot-proactive-body">
                <PureRichBody
                  text={entry.text}
                  streaming={false}
                  nodeId={activeNodeId}
                  sessionId={snapshot?.session_id ?? null}
                  onPrefillReply={onPrefillReply}
                />
              </div>
            </article>
          </div>
        );
      }

      case 'rollover':
        return (
          <div key={entry.id} className="anix-bot-rollover-divider" role="separator">
            <span className="anix-bot-rollover-line" />
            <span className="anix-bot-rollover-pill">
              <Layers size={11.5} />
              <span>{entry.text}</span>
              {entry.previousSessionId && (
                <button
                  type="button"
                  className="anix-bot-rollover-link"
                  onClick={() => onInspectSession(entry.previousSessionId ?? undefined)}
                >
                  <span>{t('bots.rollover_inspect_prev')}</span>
                  <ExternalLink size={10.5} />
                </button>
              )}
            </span>
            <span className="anix-bot-rollover-line" />
          </div>
        );
    }
  };

  return (
    <div className="anix-bot-pure-wrap">
      <div
        ref={scrollRef}
        className="anix-timeline-scroll anix-bot-pure-scroll"
        onScroll={handleScroll}
        onClick={handleContainerClick}
        aria-label={botName}
      >
        <div className="anix-chat-column anix-bot-pure-col">
          {projection.entries.map(renderEntry)}

          {projection.showWorkingIndicator && (
            <div className="anix-bot-working-bar" role="status" aria-live="polite">
              <Loader2 size={13.5} className="anix-spin anix-bot-working-ico" />
              <span className="anix-shimmer-text">
                {projection.workingInBackground
                  ? t('bots.working_bg')
                  : t('bots.working_direct')}
              </span>
              {snapshot?.session_id && (
                <button
                  type="button"
                  className="anix-bot-working-inspect"
                  onClick={() => onInspectSession(snapshot.session_id)}
                >
                  <span>{t('bots.view_progress_link')}</span>
                  <ExternalLink size={11} />
                </button>
              )}
            </div>
          )}
        </div>
      </div>

      {showJump && (
        <button
          type="button"
          className="anix-jump-btn"
          onClick={() => {
            stickBottomRef.current = true;
            scrollToBottom('smooth');
          }}
          title="Back to bottom"
        >
          <ArrowDown size={15} />
        </button>
      )}
    </div>
  );
}
