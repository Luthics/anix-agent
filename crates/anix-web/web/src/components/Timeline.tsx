import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import {
  AlertTriangle,
  ArrowDown,
  BellRing,
  Bot,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  ExternalLink,
  FilePenLine,
  FilePlus2,
  FileText,
  Folder,
  GitFork,
  Globe,
  HelpCircle,
  Image,
  Layers,
  Lightbulb,
  ListChecks,
  Loader2,
  Quote,
  RefreshCw,
  RotateCcw,
  Search,
  ShieldAlert,
  Target,
  Terminal,
  Wrench,
} from 'lucide-react';
import { resolveMediaUrl } from '../api';
import type { FoldedRepliesMode, TranscriptMode } from '../hooks/useDisplayPrefs';
import {
  computeBotWorkingState,
  isBotPureTimelineItem,
  summarizeBotErrorNotice,
} from '../lib/botChatProjection';
import { copyTextToClipboard, handleCopyCodeButtonClick, tableToTsv } from '../lib/clipboard';
import {
  fmtBytes,
  fmtDuration,
  fmtRelativeTime,
  fmtTokens,
  folderBaseName,
  shortModelLabel,
} from '../lib/format';
import { useI18n } from '../lib/i18n';
import { splitMessageSegments } from '../lib/liveUi';
import { renderMarkdownHtml, resolveMarkdownImageSrc } from '../lib/markdown';
import { AnixLiveUi } from './AnixLiveUi';
import { formatQuotedSelection } from '../lib/messageActions';
import { OPTIMISTIC_INDICATOR_DELAY_MS } from '../lib/optimisticTimeline';
import { hydrateRichContent } from '../lib/richRender';
import {
  extractToolImagePaths,
  isBoilerplateImageReadOutput,
  parseStructuredArgs,
} from '../lib/toolArgs';
import {
  findProjectedRowIndexForItem,
  liveLabelForCategory,
  projectTimelineRows,
  toolCategoryOf,
  type ProcessCategory,
  type ProjectedProcessGroupRow,
  type ProjectedTimelineRow,
  type ProjectedTurnSummaryRow,
} from '../lib/transcriptProjection';
import type {
  BotGoalDto,
  MessageSenderDto,
  SessionSnapshot,
  TimelineItem,
  TimelineMedia,
} from '../types';
import { FilePreviewModal, type FilePreviewTarget } from './FilePreviewModal';
import { PlanChecklist } from './PlanChecklist';
import { RunningTasksDrawer } from './RunningTasksDrawer';

export interface BotTimelineViewConfig {
  botId: string;
  botName: string;
  goals: BotGoalDto[];
  onInspectSession: (sessionId?: string) => void;
  recovering?: boolean;
  onRecoverBot?: () => void;
}

interface TimelineProps {
  snapshot: SessionSnapshot | null;
  botView?: BotTimelineViewConfig | null;
  activeNodeId?: string | null;
  transcriptMode?: TranscriptMode;
  foldedReplies?: FoldedRepliesMode;
  compactMetrics?: boolean;
  expandThinkingByDefault?: boolean;
  expandToolsByDefault?: boolean;
  loadingEarlier?: boolean;
  forkingSession?: boolean;
  onInspectCompaction?: () => void;
  onLoadEarlier?: () => void | Promise<void>;
  onHydrateItem?: (itemId: string) => void | Promise<void>;
  onFollowingBottomChange?: (following: boolean) => void;
  onQuoteText?: (quotedMarkdown: string) => void;
  onPrefillReply?: (text: string) => void;
  onForkFromMessage?: (humanIndex: number | null, messageText: string) => void;
  onRewindAndEditMessage?: (humanIndex: number | null, messageText: string) => void;
  onOpenTasksView?: () => void;
}

const PROCESS_TITLE_MINIMUM_MS = 150;

function streamingMarkdownIntervalMs(len: number): number {
  if (len < 4096) return 0;
  if (len < 16384) return 100;
  if (len < 40960) return 220;
  return 400;
}

/**
 * Adaptively throttles live markdown re-parsing for very long streaming assistant replies
 * (e.g. multi-hour persistent turns) while flushing immediately the moment streaming finishes.
 */
function useAdaptiveStreamingText(text: string, streaming: boolean): string {
  const [rendered, setRendered] = useState(text);
  const lastRenderedAtRef = useRef<number>(Date.now());
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    const interval = streaming ? streamingMarkdownIntervalMs(text.length) : 0;
    if (!streaming || interval === 0 || text === rendered) {
      if (text !== rendered) {
        setRendered(text);
        lastRenderedAtRef.current = Date.now();
      }
      return;
    }
    const elapsed = Date.now() - lastRenderedAtRef.current;
    if (elapsed >= interval) {
      setRendered(text);
      lastRenderedAtRef.current = Date.now();
      return;
    }
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      setRendered(text);
      lastRenderedAtRef.current = Date.now();
    }, interval - elapsed);
    return () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    };
  }, [text, streaming, rendered]);

  return streaming ? rendered : text;
}

function useStableLiveTitle(targetTitle: string, active: boolean): string {
  const [displayed, setDisplayed] = useState(targetTitle);
  const lastChangedAtRef = useRef<number>(Date.now());
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    if (!active || targetTitle === displayed) {
      if (targetTitle !== displayed) {
        setDisplayed(targetTitle);
        lastChangedAtRef.current = Date.now();
      }
      return;
    }
    const elapsed = Date.now() - lastChangedAtRef.current;
    if (elapsed >= PROCESS_TITLE_MINIMUM_MS) {
      setDisplayed(targetTitle);
      lastChangedAtRef.current = Date.now();
      return;
    }
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      setDisplayed(targetTitle);
      lastChangedAtRef.current = Date.now();
    }, PROCESS_TITLE_MINIMUM_MS - elapsed);

    return () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    };
  }, [targetTitle, active, displayed]);

  return displayed;
}

function ProcessCategoryIcon({ category, size = 14 }: { category: ProcessCategory; size?: number }) {
  switch (category) {
    case 'thinking':
      return <Lightbulb size={size} />;
    case 'read':
      return <FileText size={size} />;
    case 'read_image':
      return <Image size={size} />;
    case 'write':
      return <FilePlus2 size={size} />;
    case 'edit':
      return <FilePenLine size={size} />;
    case 'search':
      return <Search size={size} />;
    case 'commands':
      return <Terminal size={size} />;
    case 'web_search':
    case 'web_fetch':
      return <Globe size={size} />;
    case 'subagents':
      return <Bot size={size} />;
    case 'plan':
      return <ListChecks size={size} />;
    case 'questions':
      return <HelpCircle size={size} />;
    case 'tools':
      return <Wrench size={size} />;
  }
}

const TurnSummaryRow = memo(function TurnSummaryRow({
  row,
  onToggle,
}: {
  row: ProjectedTurnSummaryRow;
  onToggle: (turnKey: string) => void;
}) {
  const stepLabel =
    row.toolCount > 0
      ? `${row.toolCount} ${row.toolCount === 1 ? 'step' : 'steps'}`
      : `${row.reasoningCount} ${row.reasoningCount === 1 ? 'thought' : 'thoughts'}`;

  return (
    <div className="anix-disclosure-root">
      <button
        type="button"
        className={`anix-disclosure-row anix-turn-summary-row expandable${row.open ? ' open' : ''}`}
        aria-expanded={row.open}
        onClick={() => onToggle(row.turnKey)}
      >
        <span className="anix-disclosure-leading">
          <ProcessCategoryIcon category={row.category} />
        </span>
        <span className="anix-disclosure-title">{row.title}</span>
        <span className="anix-disclosure-meta">
          <span>{stepLabel}</span>
          {row.durationMs > 0 && <span>{fmtDuration(row.durationMs)}</span>}
          {row.failedCount > 0 && (
            <span style={{ color: 'var(--anix-alias-state-error-primary)' }}>
              {row.failedCount} failed
            </span>
          )}
        </span>
        <span className="anix-turn-summary-caret" aria-hidden="true">
          {row.open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
        </span>
      </button>
    </div>
  );
});

const ProcessGroupRow = memo(function ProcessGroupRow({
  row,
  transcriptMode,
  onToggle,
}: {
  row: ProjectedProcessGroupRow;
  transcriptMode: TranscriptMode;
  onToggle: (groupKey: string) => void;
}) {
  const rawTitle = row.running ? row.liveTitle : row.closedTitle;
  const stableTitle = useStableLiveTitle(rawTitle, row.running);
  const showDetail =
    transcriptMode === 'standard' &&
    !row.open &&
    Boolean(row.running ? row.liveDetail : row.reasoningPreview);
  const detailText = row.running ? row.liveDetail : row.reasoningPreview;

  return (
    <div className="anix-disclosure-root">
      <button
        type="button"
        className={`anix-disclosure-row anix-process-group-row expandable${row.open ? ' open' : ''}`}
        aria-expanded={row.open}
        onClick={() => onToggle(row.groupKey)}
      >
        <span className="anix-disclosure-leading">
          <span className="anix-disclosure-icon-idle">
            {row.running ? (
              <Loader2
                size={14}
                className="anix-spin"
                style={{ color: 'var(--anix-alias-state-business-primary)' }}
              />
            ) : (
              <ProcessCategoryIcon category={row.category} />
            )}
          </span>
          <span className="anix-disclosure-chevron">
            {row.open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
          </span>
        </span>

        <span className={`anix-disclosure-title${row.running ? ' anix-shimmer-text' : ''}`}>
          {stableTitle}
        </span>

        {showDetail && detailText && (
          <>
            <span className="anix-disclosure-dot" />
            <span className={`anix-disclosure-summary${row.running ? ' streaming' : ''}`}>
              {detailText}
            </span>
          </>
        )}

        <span className="anix-disclosure-meta">
          {row.waiting && (
            <span style={{ color: 'var(--anix-alias-state-warn-primary)' }}>waiting for input</span>
          )}
          {row.toolCount > 1 && <span>{row.toolCount} steps</span>}
          {!row.running && row.durationMs > 0 && <span>{fmtDuration(row.durationMs)}</span>}
          {row.failedCount > 0 && (
            <span style={{ color: 'var(--anix-alias-state-error-primary)' }}>
              {row.failedCount} failed
            </span>
          )}
        </span>
      </button>
    </div>
  );
});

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
                style={{ color: 'var(--anix-alias-state-business-primary)' }}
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
                color: 'var(--anix-alias-label-tertiary)',
              }}
            >
              <Loader2 size={12} className="anix-spin" />
              <span>Loading full reasoning ({fmtBytes(omittedBytes ?? 0)})…</span>
            </div>
          )}
        </div>
      )}
    </div>
  );
});

const MarkdownSegment = memo(function MarkdownSegment({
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
    if (streaming || !el.querySelector('[data-mermaid-src]')) return;
    // Re-theme Mermaid diagrams automatically when the user toggles Dark/Light mode.
    const mo = new MutationObserver(() => {
      if (bodyRef.current) hydrateRichContent(bodyRef.current, false);
    });
    mo.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] });
    return () => mo.disconnect();
  }, [html, streaming]);
  return <div ref={bodyRef} dangerouslySetInnerHTML={{ __html: html }} />;
});

const RichMessageContent = memo(function RichMessageContent({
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
  const displayText = useAdaptiveStreamingText(text, streaming);
  const segments = useMemo(() => {
    if (displayText.indexOf(':::') === -1) return null;
    const parsed = splitMessageSegments(displayText);
    return parsed.some((s) => s.kind === 'ui') ? parsed : null;
  }, [displayText]);

  if (segments) {
    return (
      <div className="anix-assistant-body">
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
            <MarkdownSegment
              key={`md-${idx}`}
              text={seg.text}
              streaming={streaming}
              nodeId={nodeId}
              sessionId={sessionId}
            />
          ),
        )}
      </div>
    );
  }
  return (
    <div className="anix-assistant-body">
      <MarkdownSegment
        text={displayText}
        streaming={streaming}
        nodeId={nodeId}
        sessionId={sessionId}
      />
    </div>
  );
});

const AssistantRow = memo(function AssistantRow({
  text,
  streaming,
  isLast,
  compactMetrics = false,
  nodeId,
  sessionId,
  model,
  provider,
  inputTokens,
  outputTokens,
  onPrefillReply,
}: {
  text: string;
  streaming: boolean;
  isLast: boolean;
  compactMetrics?: boolean;
  nodeId?: string | null;
  sessionId?: string | null;
  model?: string | null;
  provider?: string | null;
  inputTokens?: number | null;
  outputTokens?: number | null;
  onPrefillReply?: (text: string) => void;
}) {
  const modelLabel = model ? shortModelLabel(provider || '', model) : '';
  const hasUsage = (inputTokens ?? 0) > 0 || (outputTokens ?? 0) > 0;
  return (
    <div>
      <RichMessageContent
        text={text}
        streaming={streaming}
        nodeId={nodeId}
        sessionId={sessionId}
        onPrefillReply={onPrefillReply}
      />
      {!streaming && text.trim().length > 0 && (
        <div
          className={`anix-msg-actions${isLast ? ' visible' : ''}`}
          style={{ marginTop: 8, marginLeft: -5 }}
        >
          <CopyIconButton text={text} title="Copy response" />
          {!compactMetrics && (modelLabel || hasUsage) && (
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
  nodeId,
  sessionId,
  open,
  onToggle,
  onHydrateItem,
}: {
  item: Extract<TimelineItem, { kind: 'tool_call' }>;
  nodeId?: string | null;
  sessionId?: string | null;
  open: boolean;
  onToggle: () => void;
  onHydrateItem?: (id: string) => void | Promise<void>;
}) {
  const { t } = useI18n();
  const failed = item.exit_code != null && item.exit_code !== 0;
  const meta = item.meta ?? null;
  const shellDetail = meta?.detail?.type === 'shell' ? meta.detail : null;
  const planDetail = meta?.detail?.type === 'plan' ? meta.detail : null;
  const toolSummary = meta?.summary?.trim() || null;
  const toolCategory = toolCategoryOf(item);
  const displayName = toolSummary
    ? toolSummary
    : planDetail && /^(other|tool)$/i.test(item.name.trim())
      ? 'update_steps'
      : item.name;
  const inputText = item.input?.trim() || item.cmd?.trim() || '';
  const displayOutput = item.output ?? '';
  const rawHeaderCmd = shellDetail
    ? shellDetail.command_first_line
    : planDetail
      ? planDetail.summary
      : item.cmd;
  const headerCmd = rawHeaderCmd && rawHeaderCmd !== displayName ? rawHeaderCmd : undefined;
  const shellChips = shellDetail?.chips ?? [];
  const structuredArgs = useMemo(
    () => (open && !planDetail && !shellDetail ? parseStructuredArgs(item.input) : null),
    [open, planDetail, shellDetail, item.input],
  );
  const imagePaths = useMemo(
    () =>
      open && !item.running && !planDetail && !shellDetail ? extractToolImagePaths(item) : [],
    [open, item, planDetail, shellDetail],
  );
  const resolvedImages = useMemo(
    () =>
      imagePaths
        .map((path) => ({
          path,
          src: resolveMarkdownImageSrc(path, { nodeId, sessionId }),
        }))
        .filter((entry) => entry.src.length > 0),
    [imagePaths, nodeId, sessionId],
  );
  const [failedImageSrcs, setFailedImageSrcs] = useState<Set<string>>(() => new Set());
  useEffect(() => {
    setFailedImageSrcs(new Set());
  }, [item.id, nodeId, sessionId]);
  const hasVisibleImage = resolvedImages.some((img) => !failedImageSrcs.has(img.src));
  const hideBoilerplateOut = hasVisibleImage && isBoilerplateImageReadOutput(displayOutput);
  const needsHydrate = !item.running && (item.omitted_bytes ?? 0) > 0;
  const hasDetail = Boolean(
    shellDetail || planDetail || inputText || displayOutput.trim().length > 0 || needsHydrate,
  );
  useEffect(() => {
    if (open && needsHydrate) {
      onHydrateItem?.(item.id);
    }
  }, [open, needsHydrate, item.id, onHydrateItem]);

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
                style={{ color: 'var(--anix-alias-state-business-primary)' }}
              />
            ) : (
              <ProcessCategoryIcon category={toolCategory} size={14} />
            )}
          </span>
          {hasDetail && (
            <span className="anix-disclosure-chevron">
              {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
            </span>
          )}
        </span>

        <span
          className={`anix-disclosure-title${item.running ? ' anix-shimmer-text' : ''}`}
          title={toolSummary ? item.name : undefined}
        >
          {displayName}
        </span>

        {headerCmd && (
          <>
            <span className="anix-disclosure-dot" />
            <span
              className={`anix-disclosure-summary${failed ? ' error' : ''}`}
              title={shellDetail?.command || planDetail?.summary || item.cmd}
            >
              {headerCmd}
            </span>
          </>
        )}

        <span className="anix-disclosure-meta">
          {shellDetail?.unsandboxed && (
            <span className="anix-tool-inline-flag warn" title="Executed outside sandbox">
              unsandboxed
            </span>
          )}
          {shellDetail?.background_label && (
            <span className="anix-tool-inline-flag accent">{shellDetail.background_label}</span>
          )}
          {item.waiting && (
            <span style={{ color: 'var(--anix-alias-state-warn-primary)' }}>
              waiting for input
            </span>
          )}
          {item.duration_ms != null && <span>{fmtDuration(item.duration_ms)}</span>}
          {failed && (
            <span style={{ color: 'var(--anix-alias-state-error-primary)' }}>
              exit {item.exit_code}
            </span>
          )}
        </span>
      </button>

      {open && hasDetail && (
        <div className="anix-tool-io-card">
          {shellDetail && shellChips.length > 0 && (
            <div className="anix-tool-meta-bar">
              <div className="anix-tool-meta-chips">
                {shellChips.map((chip) => (
                  <span
                    key={chip.key}
                    className={`anix-tool-param-chip${chip.tone && chip.tone !== 'default' ? ` ${chip.tone}` : ''}`}
                    title={chip.title ?? undefined}
                  >
                    {chip.key === 'cwd' && <Folder size={11} style={{ flexShrink: 0 }} />}
                    {chip.key === 'unsandboxed' && (
                      <ShieldAlert size={11} style={{ flexShrink: 0 }} />
                    )}
                    <span>{chip.label}</span>
                  </span>
                ))}
              </div>
            </div>
          )}
          {structuredArgs && structuredArgs.chips.length > 0 && (
            <div className="anix-tool-meta-bar">
              <div className="anix-tool-meta-chips">
                {structuredArgs.chips.map((chip) => (
                  <span key={chip.key} className="anix-tool-param-chip" title={chip.label}>
                    <span>{chip.label}</span>
                  </span>
                ))}
              </div>
            </div>
          )}
          {planDetail ? (
            <div className="anix-tool-plan-body">
              <PlanChecklist steps={planDetail.steps} compact />
            </div>
          ) : shellDetail ? (
            <div className="anix-tool-io-section">
              <span className="anix-tool-io-label">CMD</span>
              <pre className="anix-tool-io-pre">{`$ ${shellDetail.command}`}</pre>
            </div>
          ) : structuredArgs ? (
            structuredArgs.blocks.length > 0 && (
              <div className="anix-tool-io-section">
                <span className="anix-tool-io-label">ARGS</span>
                <div className="anix-tool-arg-blocks">
                  {structuredArgs.blocks.map((blk) => (
                    <div key={blk.key} className="anix-tool-arg-block">
                      <div className="anix-tool-arg-key">{blk.key}</div>
                      <pre className="anix-tool-io-pre">{blk.text}</pre>
                    </div>
                  ))}
                </div>
              </div>
            )
          ) : (
            inputText && (
              <div className="anix-tool-io-section">
                <span className="anix-tool-io-label">ARGS</span>
                <pre className="anix-tool-io-pre">{inputText}</pre>
              </div>
            )
          )}
          {resolvedImages.length > 0 && (
            <div className="anix-tool-io-section anix-tool-media-section">
              <span className="anix-tool-io-label">IMG</span>
              <div className="anix-tool-media-grid">
                {resolvedImages.map((img) => {
                  const isMissing = failedImageSrcs.has(img.src);
                  const base = folderBaseName(img.path) || img.path;
                  return (
                    <div key={img.src} className="anix-tool-media-item">
                      {isMissing ? (
                        <div className="anix-tool-media-missing">
                          <Image size={13} style={{ flexShrink: 0 }} />
                          <span>{t('timeline.image_unavailable', { path: img.path })}</span>
                        </div>
                      ) : (
                        <>
                          <img
                            src={img.src}
                            alt={base}
                            className="anix-tool-media-img"
                            loading="lazy"
                            onError={() => {
                              setFailedImageSrcs((prev) => {
                                if (prev.has(img.src)) return prev;
                                const next = new Set(prev);
                                next.add(img.src);
                                return next;
                              });
                            }}
                          />
                          <button
                            type="button"
                            className="anix-tool-media-caption"
                            data-file-path={encodeURIComponent(img.path)}
                            title={img.path}
                          >
                            {base}
                          </button>
                        </>
                      )}
                    </div>
                  );
                })}
              </div>
            </div>
          )}
          {displayOutput.trim().length > 0 && (!planDetail || failed) && !hideBoilerplateOut && (
            <div className="anix-tool-io-section">
              <span className="anix-tool-io-label">OUT</span>
              <pre className="anix-tool-io-pre">{displayOutput}</pre>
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
                color: 'var(--anix-alias-label-tertiary)',
              }}
            >
              <Loader2 size={12} className="anix-spin" />
              <span>Loading full output ({fmtBytes(item.omitted_bytes ?? 0)})…</span>
            </div>
          )}
        </div>
      )}
    </div>
  );
});

function partyAvatarMonogram(sender: MessageSenderDto): string {
  const explicit = sender.avatar_text?.trim();
  if (explicit) return explicit.slice(0, 2);
  const name = sender.name.trim();
  if (!name) return '?';
  const words = name.split(/\s+/).filter(Boolean);
  if (words.length >= 2) {
    return `${Array.from(words[0])[0] ?? ''}${Array.from(words[1])[0] ?? ''}`.toUpperCase();
  }
  return Array.from(name).slice(0, 2).join('').toUpperCase();
}

const PartyMessageRow = memo(function PartyMessageRow({
  sender,
  text,
  ts,
  media,
  isLast,
  nodeId,
  sessionId,
  onPrefillReply,
}: {
  sender: MessageSenderDto;
  text: string;
  ts?: string;
  media?: TimelineMedia[];
  isLast: boolean;
  nodeId?: string | null;
  sessionId?: string | null;
  onPrefillReply?: (text: string) => void;
}) {
  const { t } = useI18n();
  const kind = (sender.kind ?? 'human').toLowerCase();
  const isBotKind = kind === 'external_bot' || kind === 'bot';
  const badgeText =
    sender.badge?.trim() ||
    (kind === 'external_bot'
      ? t('conv.badge_external_bot')
      : kind === 'bridge'
        ? t('conv.badge_bridge')
        : null);

  return (
    <div
      className={`anix-party-row kind-${isBotKind ? 'bot' : kind === 'bridge' ? 'bridge' : 'human'}`}
      data-testid="timeline-party-msg"
      data-sender-id={sender.id}
      data-sender-kind={kind}
    >
      <span
        className={`anix-party-avatar kind-${isBotKind ? 'bot' : kind === 'bridge' ? 'bridge' : 'human'}`}
        aria-hidden="true"
      >
        {isBotKind && !sender.avatar_text?.trim() ? (
          <Bot size={13.5} strokeWidth={1.85} />
        ) : (
          <span>{partyAvatarMonogram(sender)}</span>
        )}
      </span>
      <div className="anix-party-main">
        <div className="anix-party-hdr">
          <span className="anix-party-name">{sender.name}</span>
          {badgeText && <span className="anix-party-badge">{badgeText}</span>}
          {ts && <span className="anix-party-ts">{fmtRelativeTime(ts)}</span>}
        </div>
        <div className="anix-party-body">
          {media && media.length > 0 && (
            <div className="anix-user-media-grid" style={{ marginBottom: text.trim() ? 6 : 0 }}>
              {media.map((m) => {
                const src = resolveMediaUrl(m.url, nodeId ?? null);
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
          <RichMessageContent
            text={text}
            streaming={false}
            nodeId={nodeId}
            sessionId={sessionId}
            onPrefillReply={onPrefillReply}
          />
        </div>
        {text.trim().length > 0 && (
          <div className={`anix-msg-actions${isLast ? ' visible' : ''}`} style={{ marginTop: 4 }}>
            <CopyIconButton text={text} title={t('timeline.copy_message')} />
          </div>
        )}
      </div>
    </div>
  );
});

function OptimisticSendingGlyph({ sentAtMs }: { sentAtMs: number }) {
  const { t } = useI18n();
  const [visible, setVisible] = useState(
    () => Date.now() - sentAtMs >= OPTIMISTIC_INDICATOR_DELAY_MS,
  );
  useEffect(() => {
    if (visible) return;
    const remaining = Math.max(0, OPTIMISTIC_INDICATOR_DELAY_MS - (Date.now() - sentAtMs));
    const timer = window.setTimeout(() => setVisible(true), remaining);
    return () => window.clearTimeout(timer);
  }, [sentAtMs, visible]);
  if (!visible) return null;
  return (
    <span
      className="anix-user-sending-indicator"
      data-testid="optimistic-sending-indicator"
      title={t('timeline.sending')}
      aria-label={t('timeline.sending')}
    >
      <Loader2 size={12} className="anix-spin" />
    </span>
  );
}

const TimelineRow = memo(function TimelineRow({
  item,
  isLast,
  compactMetrics,
  nodeId,
  sessionId,
  expanded,
  onToggleExpanded,
  onInspectCompaction,
  onHydrateItem,
  humanTurnIndex,
  canRewindMessage,
  canForkMessage,
  forkingSession,
  onRewindMessage,
  onForkMessage,
  onPrefillReply,
  botContext,
}: {
  item: TimelineItem;
  isLast: boolean;
  compactMetrics?: boolean;
  nodeId?: string | null;
  sessionId?: string | null;
  expanded: boolean;
  onToggleExpanded: (id: string) => void;
  onInspectCompaction?: () => void;
  onHydrateItem?: (id: string) => void | Promise<void>;
  humanTurnIndex?: number | null;
  canRewindMessage?: boolean;
  canForkMessage?: boolean;
  forkingSession?: boolean;
  onRewindMessage?: (humanIndex: number | null, messageText: string) => void;
  onForkMessage?: (humanIndex: number | null, messageText: string) => void;
  onPrefillReply?: (text: string) => void;
  botContext?: {
    goalTitles: Map<string, string>;
    onInspectSession: (sessionId?: string) => void;
    recovering?: boolean;
    onRecoverBot?: () => void;
    isBusy?: boolean;
    latestErrorNoticeId?: string | null;
  } | null;
}) {
  const { t } = useI18n();
  switch (item.kind) {
    case 'user_message': {
      if (item.sender && item.sender.is_self === false) {
        return (
          <PartyMessageRow
            sender={item.sender}
            text={item.text}
            ts={item.ts}
            media={item.media}
            isLast={isLast}
            nodeId={nodeId}
            sessionId={sessionId}
            onPrefillReply={onPrefillReply}
          />
        );
      }
      const origin = item.origin;
      if (origin && origin.kind === 'agent') {
        const refParts = [origin.node_id, origin.session_id].filter(Boolean).join(':');
        const label = refParts ? `${t('timeline.badge_agent')} · ${refParts}` : t('timeline.badge_agent');
        return (
          <div className="anix-origin-row">
            <div className="anix-origin-card agent">
              <div className="anix-origin-head">
                <span className="anix-origin-badge agent">
                  <Bot size={12.5} />
                  <span>{label}</span>
                </span>
                {item.steering && <span className="anix-origin-pill">{t('timeline.steered')}</span>}
                <div className="anix-origin-spacer" />
                <CopyIconButton text={item.text} title={t('timeline.copy_agent_message')} />
              </div>
              {item.text && <div className="anix-origin-body">{item.text}</div>}
            </div>
          </div>
        );
      }
      if (origin && origin.kind === 'workflow') {
        const isBotOrigin = origin.run_id.startsWith('bot:');
        if (isBotOrigin) {
          // Parse clean Bot wakeup / request-reply metadata instead of dumping raw plumbing headers
          const raw = item.text ?? '';
          const lines = raw.split('\n');
          const first = lines[0]?.trim() ?? '';
          const isReqReply = first === '[Bot Request Response]';
          const isBotWake = first === '[Bot Wakeup Event]' || isReqReply;
          let source = '';
          let body = raw;
          if (isBotWake) {
            let i = 1;
            while (i < lines.length && lines[i].trim().startsWith('- ')) {
              const kv = lines[i].trim().slice(2);
              if (kv.startsWith('source:')) {
                source = kv.slice('source:'.length).trim();
              }
              i++;
            }
            while (i < lines.length && lines[i].trim() === '') i++;
            let rest = lines.slice(i).join('\n').trim();
            // Strip trailing machine JSON block on Bot Request Response
            const jsonFence = rest.indexOf('\n```json');
            if (jsonFence >= 0) {
              rest = rest.slice(0, jsonFence).trim();
            }
            body = rest || raw;
          }
          const badgeBase = isReqReply
            ? t('timeline.badge_bot_reply')
            : t('timeline.badge_bot_wake');
          const label = source ? `${badgeBase} · ${source}` : badgeBase;
          return (
            <div className="anix-origin-row">
              <div className="anix-origin-card agent">
                <div className="anix-origin-head">
                  <span className="anix-origin-badge agent">
                    <Bot size={12.5} />
                    <span>{label}</span>
                  </span>
                  {item.steering && (
                    <span className="anix-origin-pill">{t('timeline.steered')}</span>
                  )}
                  <div className="anix-origin-spacer" />
                  <CopyIconButton text={body} title={t('timeline.copy_agent_message')} />
                </div>
                {body && <div className="anix-origin-body">{body}</div>}
              </div>
            </div>
          );
        }
        const refParts = [origin.run_id, origin.step].filter(Boolean).join('/');
        const label = refParts
          ? `${t('timeline.badge_workflow')} · ${refParts}`
          : t('timeline.badge_workflow');
        return (
          <div className="anix-origin-row">
            <div className="anix-origin-card agent">
              <div className="anix-origin-head">
                <span className="anix-origin-badge agent">
                  <Bot size={12.5} />
                  <span>{label}</span>
                </span>
                {item.steering && <span className="anix-origin-pill">{t('timeline.steered')}</span>}
                <div className="anix-origin-spacer" />
                <CopyIconButton text={item.text} title={t('timeline.copy_agent_message')} />
              </div>
              {item.text && <div className="anix-origin-body">{item.text}</div>}
            </div>
          </div>
        );
      }
      if (origin && origin.kind === 'subagent') {
        const childRef = origin.node_id ? `${origin.node_id}:${origin.session_id}` : origin.session_id;
        const isApproval =
          origin.event === 'approval_required' ||
          origin.event === 'workflow_paused' ||
          origin.event === 'workflow_failed';
        const isWorkflowEv =
          origin.event === 'workflow_paused' ||
          origin.event === 'workflow_finished' ||
          origin.event === 'workflow_failed';
        const firstLine =
          item.text
            .split('\n')
            .map((l) => l.trim())
            .find((l) => l && !l.startsWith('[Subagent ') && !l.startsWith('[Workflow ')) || '';
        const showBody = isApproval || expanded;
        return (
          <div className="anix-origin-row">
            <div className={`anix-origin-card ${isApproval ? 'approval' : 'subagent'}`}>
              <div className="anix-origin-head">
                <button
                  type="button"
                  className="anix-origin-toggle"
                  onClick={() => onToggleExpanded(item.id)}
                  aria-expanded={showBody}
                >
                  {showBody ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                  <span className={`anix-origin-badge ${isApproval ? 'approval' : 'subagent'}`}>
                    {isApproval ? <ShieldAlert size={12.5} /> : <Check size={12.5} />}
                    <span>
                      {isWorkflowEv
                        ? `${t('timeline.badge_workflow')} · ${childRef}`
                        : isApproval
                          ? `${t('timeline.badge_approval')} · ${childRef}`
                          : `${t('timeline.badge_subagent')} · ${childRef}`}
                    </span>
                  </span>
                </button>
                {item.steering && <span className="anix-origin-pill">{t('timeline.steered')}</span>}
                {!showBody && firstLine && (
                  <span className="anix-origin-preview" title={firstLine}>
                    {firstLine}
                  </span>
                )}
                <div className="anix-origin-spacer" />
                <CopyIconButton text={item.text} title={t('timeline.copy_subagent_event')} />
              </div>
              {showBody && item.text && <div className="anix-origin-body">{item.text}</div>}
            </div>
          </div>
        );
      }
      const isOptimistic = Boolean(item.optimistic);
      return (
        <div
          className={`anix-user-row${isOptimistic ? ' is-optimistic' : ''}`}
          data-optimistic={isOptimistic ? 'true' : undefined}
          data-message-id={item.id}
        >
          <div className="anix-user-bubble-wrap">
            {isOptimistic && (
              <OptimisticSendingGlyph sentAtMs={item.optimistic_sent_at ?? Date.now()} />
            )}
            <div className="anix-user-bubble">
              {item.steering && <div className="anix-user-steer-tag">{t('timeline.steered')}</div>}
              {item.media && item.media.length > 0 && (
                <div className="anix-user-media-grid">
                  {item.media.map((m) => {
                    const src = resolveMediaUrl(m.url, nodeId ?? null);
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
          </div>
          {!isOptimistic && (
            <div className="anix-msg-actions">
              {canRewindMessage && onRewindMessage && (
                <button
                  type="button"
                  className="anix-msg-action-btn"
                  title={t('timeline.rewind_and_edit')}
                  onClick={() => onRewindMessage(humanTurnIndex ?? null, item.text)}
                >
                  <RotateCcw size={13} />
                </button>
              )}
              {canForkMessage && onForkMessage && (
                <button
                  type="button"
                  className="anix-msg-action-btn"
                  disabled={Boolean(forkingSession)}
                  title={t('timeline.fork_from_here')}
                  onClick={() => onForkMessage(humanTurnIndex ?? null, item.text)}
                >
                  {forkingSession ? (
                    <Loader2 size={13} className="anix-spin" />
                  ) : (
                    <GitFork size={13} />
                  )}
                </button>
              )}
              <CopyIconButton text={item.text} title={t('timeline.copy_message')} />
            </div>
          )}
        </div>
      );
    }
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
          compactMetrics={compactMetrics}
          nodeId={nodeId}
          sessionId={sessionId}
          model={item.model}
          provider={item.provider}
          inputTokens={item.input_tokens}
          outputTokens={item.output_tokens}
          onPrefillReply={onPrefillReply}
        />
      );
    case 'tool_call':
      return (
        <ToolCallRow
          item={item}
          nodeId={nodeId}
          sessionId={sessionId}
          open={expanded}
          onToggle={() => onToggleExpanded(item.id)}
          onHydrateItem={onHydrateItem}
        />
      );
    case 'notice': {
      if (botContext && item.severity === 'error') {
        const parsed = summarizeBotErrorNotice(item.text);
        const headline =
          parsed.kind === 'model_init'
            ? t('bots.error_card_model_title')
            : parsed.kind === 'worker_crash'
              ? t('bots.error_card_crash_title')
              : t('bots.error_card_title');
        const bodyText =
          parsed.kind === 'model_init'
            ? t('bots.error_card_model_hint')
            : parsed.kind === 'worker_crash'
              ? t('bots.error_card_crash_hint')
              : parsed.compactMessage;
        const rawDetails =
          parsed.kind === 'generic'
            ? parsed.technicalDetail
            : parsed.technicalDetail || parsed.compactMessage;
        const showRecover =
          Boolean(botContext.onRecoverBot) &&
          (item.id === botContext.latestErrorNoticeId || !botContext.isBusy);
        return (
          <article
            className="anix-bot-error-card"
            role="alert"
            data-testid="bot-error-recovery-card"
          >
            <div className="anix-bot-error-head">
              <span className="anix-bot-error-ico" aria-hidden="true">
                <AlertTriangle size={13.5} />
              </span>
              <span className="anix-bot-error-title">{headline}</span>
              {item.ts && (
                <span className="anix-bot-error-ts">{fmtRelativeTime(item.ts)}</span>
              )}
            </div>
            <p className="anix-bot-error-body">{bodyText}</p>
            {rawDetails && (
              <details className="anix-bot-error-details">
                <summary>
                  <ChevronRight size={12} className="anix-bot-error-chevron" aria-hidden="true" />
                  <span>{t('bots.error_card_details')}</span>
                </summary>
                <pre className="anix-bot-error-pre">{rawDetails}</pre>
              </details>
            )}
            <div className="anix-bot-error-actions">
              {showRecover && (
                <button
                  type="button"
                  className="anix-bot-error-recover-btn"
                  data-testid="bot-error-recover-btn"
                  disabled={Boolean(botContext.recovering)}
                  onClick={() => botContext.onRecoverBot?.()}
                >
                  {botContext.recovering ? (
                    <Loader2 size={12.5} className="anix-spin" />
                  ) : (
                    <RefreshCw size={12.5} />
                  )}
                  <span>
                    {botContext.recovering
                      ? t('bots.error_recovering')
                      : t('bots.error_recover_btn')}
                  </span>
                </button>
              )}
              <button
                type="button"
                className="anix-bot-error-inspect-btn"
                data-testid="bot-error-inspect-btn"
                onClick={() => botContext.onInspectSession()}
              >
                <span>{t('bots.error_inspect_process')}</span>
                <ExternalLink size={11} />
              </button>
            </div>
          </article>
        );
      }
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
    case 'bot_say': {
      if (item.sender && item.sender.is_self === false) {
        return (
          <PartyMessageRow
            sender={item.sender}
            text={item.text}
            ts={item.ts}
            isLast={isLast}
            nodeId={nodeId}
            sessionId={sessionId}
            onPrefillReply={onPrefillReply}
          />
        );
      }
      if (botContext) {
        const level = item.level || 'ambient';
        const goalTitle = item.goal_id ? botContext.goalTitles.get(item.goal_id) : undefined;
        // Plain everyday `bot say` replies (default ambient without title/goal) render as sleek
        // conversational prose; titled, goal-tagged, digest, or interrupt messages render as cards.
        if (level === 'ambient' && !item.title && !goalTitle) {
          return (
            <AssistantRow
              text={item.text}
              streaming={false}
              isLast={isLast}
              compactMetrics
              nodeId={nodeId}
              sessionId={sessionId}
              onPrefillReply={onPrefillReply}
            />
          );
        }
        return (
          <article className={`anix-bot-proactive is-${level}`}>
            <div className="anix-bot-proactive-meta">
              <span className="anix-bot-proactive-kind">
                {level === 'interrupt' ? (
                  <BellRing size={11.5} className="anix-bot-proactive-ico" />
                ) : (
                  <span className="anix-bot-proactive-dot" aria-hidden="true" />
                )}
                <span>
                  {level === 'interrupt'
                    ? t('bots.proactive_interrupt')
                    : level === 'digest'
                      ? t('bots.proactive_digest')
                      : t('bots.proactive_badge')}
                </span>
              </span>
              {goalTitle && (
                <>
                  <span className="anix-bot-proactive-sep" aria-hidden="true">
                    ·
                  </span>
                  <span className="anix-bot-proactive-goal" title={goalTitle}>
                    <Target size={11} />
                    <span>{goalTitle}</span>
                  </span>
                </>
              )}
              {item.ts && (
                <>
                  <span className="anix-bot-proactive-sep" aria-hidden="true">
                    ·
                  </span>
                  <span className="anix-bot-proactive-ts">{fmtRelativeTime(item.ts)}</span>
                </>
              )}
            </div>
            {item.title && <h3 className="anix-bot-proactive-title">{item.title}</h3>}
            <div className="anix-bot-proactive-body">
              <RichMessageContent
                text={item.text}
                streaming={false}
                nodeId={nodeId}
                sessionId={sessionId}
                onPrefillReply={onPrefillReply}
              />
            </div>
            {item.text.trim().length > 0 && (
              <div
                className={`anix-msg-actions${isLast ? ' visible' : ''}`}
                style={{ marginTop: 8, marginLeft: -5 }}
              >
                <CopyIconButton text={item.text} title={t('timeline.copy_message')} />
              </div>
            )}
          </article>
        );
      }
      return (
        <div className="anix-origin-row">
          <div className="anix-origin-card agent">
            <div className="anix-origin-head">
              <span className="anix-origin-badge agent">
                <Bot size={12.5} />
                <span>{item.title || 'bot say'}</span>
              </span>
              {item.level && item.level !== 'ambient' && (
                <span className="anix-origin-pill">{item.level}</span>
              )}
              <div className="anix-origin-spacer" />
              <CopyIconButton text={item.text} title={t('timeline.copy_message')} />
            </div>
            {item.text && <div className="anix-origin-body">{item.text}</div>}
          </div>
        </div>
      );
    }
    case 'bot_rollover':
      return (
        <div className="anix-bot-rollover-divider" role="separator">
          <span className="anix-bot-rollover-line" />
          <span className="anix-bot-rollover-pill">
            <Layers size={11.5} />
            <span>{item.note || t('bots.rollover_btn')}</span>
            {botContext && item.from_session_id && (
              <button
                type="button"
                className="anix-bot-rollover-link"
                onClick={() => botContext.onInspectSession(item.from_session_id)}
                title={item.from_session_id}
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
});

export function Timeline({
  snapshot,
  botView = null,
  activeNodeId = null,
  transcriptMode = 'standard',
  foldedReplies = 'all',
  compactMetrics = false,
  expandThinkingByDefault = false,
  expandToolsByDefault = false,
  loadingEarlier = false,
  forkingSession = false,
  onInspectCompaction,
  onLoadEarlier,
  onHydrateItem,
  onFollowingBottomChange,
  onQuoteText,
  onPrefillReply,
  onForkFromMessage,
  onRewindAndEditMessage,
  onOpenTasksView,
}: TimelineProps) {
  const { t } = useI18n();
  const [previewTarget, setPreviewTarget] = useState<FilePreviewTarget | null>(null);
  const [quotePopup, setQuotePopup] = useState<{
    text: string;
    x: number;
    y: number;
  } | null>(null);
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
  const programmaticScrollRef = useRef(false);
  const programmaticRafRef = useRef<number | null>(null);
  const prevScrollTopRef = useRef(0);
  const prevScrollHeightRef = useRef(0);
  const anchorItemIdRef = useRef<string | null>(null);
  const [showJump, setShowJump] = useState(false);
  const [expandedIds, setExpandedIds] = useState<Set<string>>(() => new Set());
  const [expandedTurnIds, setExpandedTurnIds] = useState<Set<string>>(() => new Set());
  const [expandedGroupIds, setExpandedGroupIds] = useState<Set<string>>(() => new Set());

  const items = snapshot?.timeline.items ?? [];
  const sessionId = snapshot?.session_id ?? '';
  const focusedWorker = snapshot?.workers.find((w) => w.worker_id === snapshot.focused_worker);
  const isBusy = Boolean(focusedWorker?.busy);
  const acpProfile =
    snapshot?.capabilities.kind.type === 'acp' ? snapshot.capabilities.kind.profile : null;
  const resetScopeId = botView ? `bot:${botView.botId}` : sessionId;

  const botGoalTitles = useMemo(() => {
    const map = new Map<string, string>();
    if (!botView) return map;
    for (const g of botView.goals) {
      map.set(g.id, g.title);
    }
    return map;
  }, [botView]);

  const { humanUserIndexByItemId, lastHumanUserItemId } = useMemo(() => {
    const map = new Map<string, number>();
    let idx = 0;
    let lastId: string | null = null;
    for (const it of items) {
      if (it.kind === 'user_message' && (!it.origin || it.origin.kind === 'human')) {
        map.set(it.id, idx);
        lastId = it.id;
        idx += 1;
      }
    }
    return { humanUserIndexByItemId: map, lastHumanUserItemId: lastId };
  }, [items]);

  // Floating "Quote" popover whenever the user highlights text inside the timeline.
  useEffect(() => {
    if (!onQuoteText) {
      setQuotePopup(null);
      return;
    }
    const updateSelectionPopup = () => {
      const root = scrollRef.current;
      const sel = window.getSelection();
      if (!root || !sel || sel.isCollapsed || sel.rangeCount === 0) {
        setQuotePopup(null);
        return;
      }
      const raw = sel.toString();
      if (raw.trim().length < 2) {
        setQuotePopup(null);
        return;
      }
      if (!root.contains(sel.anchorNode) || !root.contains(sel.focusNode)) {
        setQuotePopup(null);
        return;
      }
      const rect = sel.getRangeAt(0).getBoundingClientRect();
      if (rect.width === 0 && rect.height === 0) {
        setQuotePopup(null);
        return;
      }
      const x = Math.min(window.innerWidth - 72, Math.max(72, rect.left + rect.width / 2));
      const y = Math.max(54, rect.top - 38);
      setQuotePopup({ text: raw, x, y });
    };
    const clearIfCollapsed = () => {
      const sel = window.getSelection();
      if (!sel || sel.isCollapsed) setQuotePopup(null);
    };
    const onScrollHide = () => setQuotePopup(null);
    const el = scrollRef.current;
    document.addEventListener('mouseup', updateSelectionPopup);
    document.addEventListener('keyup', updateSelectionPopup);
    document.addEventListener('selectionchange', clearIfCollapsed);
    el?.addEventListener('scroll', onScrollHide, { passive: true });
    return () => {
      document.removeEventListener('mouseup', updateSelectionPopup);
      document.removeEventListener('keyup', updateSelectionPopup);
      document.removeEventListener('selectionchange', clearIfCollapsed);
      el?.removeEventListener('scroll', onScrollHide);
    };
  }, [onQuoteText, resetScopeId]);

  const toggleExpanded = useCallback((id: string) => {
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  const toggleTurnExpanded = useCallback((turnKey: string) => {
    setExpandedTurnIds((prev) => {
      const next = new Set(prev);
      if (next.has(turnKey)) next.delete(turnKey);
      else next.add(turnKey);
      return next;
    });
  }, []);

  const toggleGroupExpanded = useCallback((groupKey: string) => {
    setExpandedGroupIds((prev) => {
      const next = new Set(prev);
      if (next.has(groupKey)) next.delete(groupKey);
      else next.add(groupKey);
      return next;
    });
  }, []);

  const botPureItems = useMemo(
    () => (botView ? items.filter(isBotPureTimelineItem) : []),
    [botView, items],
  );

  const latestBotErrorNoticeId = useMemo(() => {
    if (!botView) return null;
    for (let i = botPureItems.length - 1; i >= 0; i -= 1) {
      const it = botPureItems[i];
      if (it.kind === 'notice' && it.severity === 'error') {
        return it.id;
      }
    }
    return null;
  }, [botView, botPureItems]);

  const botContext = useMemo(
    () =>
      botView
        ? {
            goalTitles: botGoalTitles,
            onInspectSession: botView.onInspectSession,
            recovering: Boolean(botView.recovering),
            onRecoverBot: botView.onRecoverBot,
            isBusy,
            latestErrorNoticeId: latestBotErrorNoticeId,
          }
        : null,
    [botView, botGoalTitles, isBusy, latestBotErrorNoticeId],
  );

  const projectedRows = useMemo<ProjectedTimelineRow[]>(
    () =>
      botView
        ? botPureItems.map((item) => ({ kind: 'item' as const, key: item.id, item }))
        : projectTimelineRows({
            items,
            isBusy,
            mode: transcriptMode,
            foldedReplies,
            expandedTurnIds,
            expandedGroupIds,
          }),
    [botView, botPureItems, items, isBusy, transcriptMode, foldedReplies, expandedTurnIds, expandedGroupIds],
  );

  const botWorking = useMemo(
    () => (botView ? computeBotWorkingState(snapshot, botPureItems) : null),
    [botView, snapshot, botPureItems],
  );

  const rowCount = projectedRows.length;

  const virtualizer = useVirtualizer({
    count: rowCount,
    getScrollElement: () => scrollRef.current,
    estimateSize: (i) => {
      const row = projectedRows[i];
      if (!row) return 60;
      if (row.kind === 'turn_summary' || row.kind === 'process_group') return 30;
      const it = row.item;
      if (it.kind === 'tool_call' || it.kind === 'reasoning') {
        return expandedIds.has(it.id) ? 180 : 28;
      }
      if (it.kind === 'notice') {
        return botView && it.severity === 'error' ? 148 : 34;
      }
      if (it.kind === 'compact' || it.kind === 'fold' || it.kind === 'bot_rollover') return 34;
      if (it.kind === 'user_message') return 68;
      if (it.kind === 'bot_say') {
        return Math.min(360, Math.max(88, Math.ceil((it.text.length || 120) / 3.2)));
      }
      return Math.min(440, Math.max(72, Math.ceil((it.text?.length || 120) / 3.5)));
    },
    overscan: 8,
    getItemKey: (i) => projectedRows[i]?.key ?? i,
  });

  const totalSize = virtualizer.getTotalSize();

  const pinScrollToBottom = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    if (programmaticRafRef.current !== null) {
      window.cancelAnimationFrame(programmaticRafRef.current);
      programmaticRafRef.current = null;
    }
    programmaticScrollRef.current = true;
    el.scrollTop = el.scrollHeight;
    prevScrollTopRef.current = el.scrollTop;
    prevScrollHeightRef.current = el.scrollHeight;
    programmaticRafRef.current = window.requestAnimationFrame(() => {
      programmaticRafRef.current = null;
      const target = scrollRef.current;
      if (stickBottomRef.current && target) {
        if (target.scrollHeight - target.scrollTop - target.clientHeight > 2) {
          target.scrollTop = target.scrollHeight;
        }
        prevScrollTopRef.current = target.scrollTop;
        prevScrollHeightRef.current = target.scrollHeight;
      }
      programmaticScrollRef.current = false;
    });
  }, []);

  useEffect(() => {
    return () => {
      if (programmaticRafRef.current !== null) {
        window.cancelAnimationFrame(programmaticRafRef.current);
      }
    };
  }, []);

  useLayoutEffect(() => {
    stickBottomRef.current = true;
    onFollowingBottomChange?.(true);
    programmaticScrollRef.current = true;
    prevScrollTopRef.current = 0;
    prevScrollHeightRef.current = 0;
    anchorItemIdRef.current = null;
    setShowJump(false);
    setExpandedIds(new Set());
    setExpandedTurnIds(new Set());
    setExpandedGroupIds(new Set());
    if (rowCount > 0) {
      virtualizer.scrollToIndex(rowCount - 1, { align: 'end' });
      pinScrollToBottom();
    } else {
      programmaticScrollRef.current = false;
    }
  }, [resetScopeId, activeNodeId]);

  // Preserve reading position after "Show earlier history" prepends older turns (single-track full & bot_pure).
  useEffect(() => {
    const anchorId = anchorItemIdRef.current;
    if (!anchorId) return;
    const idx = findProjectedRowIndexForItem(projectedRows, anchorId);
    if (idx > 0) {
      anchorItemIdRef.current = null;
      stickBottomRef.current = false;
      virtualizer.scrollToIndex(idx, { align: 'start' });
    }
  }, [projectedRows, virtualizer]);

  const lastSeq = snapshot?.timeline.seq ?? 0;
  const latestOptimisticId = useMemo(() => {
    const items = snapshot?.timeline.items;
    if (!items || items.length === 0) return null;
    for (let i = items.length - 1; i >= 0; i -= 1) {
      const it = items[i];
      if (it.kind === 'user_message' && it.optimistic) return it.id;
    }
    return null;
  }, [snapshot?.timeline.items]);
  const lastScrolledOptimisticRef = useRef<string | null>(null);

  // Immediately scroll to bottom when the user sends a new optimistic message (even if scrolled up).
  useLayoutEffect(() => {
    if (!latestOptimisticId || latestOptimisticId === lastScrolledOptimisticRef.current) return;
    lastScrolledOptimisticRef.current = latestOptimisticId;
    stickBottomRef.current = true;
    onFollowingBottomChange?.(true);
    setShowJump(false);
    if (rowCount > 0) {
      virtualizer.scrollToIndex(rowCount - 1, { align: 'end' });
      pinScrollToBottom();
    }
  }, [latestOptimisticId, rowCount, virtualizer, pinScrollToBottom, onFollowingBottomChange]);

  // Keep viewport pinned to the exact bottom as dynamic rows measure (`totalSize`), streaming
  // tokens arrive (`lastSeq`), or a newly opened session finishes hydrating.
  useLayoutEffect(() => {
    if (!stickBottomRef.current || anchorItemIdRef.current || rowCount === 0) return;
    pinScrollToBottom();
  }, [resetScopeId, activeNodeId, totalSize, rowCount, lastSeq, isBusy, pinScrollToBottom]);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const top = el.scrollTop;
    const height = el.scrollHeight;
    if (programmaticScrollRef.current) {
      prevScrollTopRef.current = top;
      prevScrollHeightRef.current = height;
      return;
    }
    const heightShrank = height < prevScrollHeightRef.current - 2;
    const scrolledUp = !heightShrank && top < prevScrollTopRef.current - 4;
    prevScrollTopRef.current = top;
    prevScrollHeightRef.current = height;
    const dist = height - top - el.clientHeight;
    // Immediately honor any intentional upward scroll even when within 64px of bottom so
    // streaming tokens never fight the user's wheel/trackpad gesture.
    if (scrolledUp) {
      if (stickBottomRef.current) {
        stickBottomRef.current = false;
        onFollowingBottomChange?.(false);
      }
      setShowJump(dist > 24 && rowCount > 0);
      return;
    }
    const atBottom = dist < 48;
    if (atBottom) {
      if (!stickBottomRef.current) {
        stickBottomRef.current = true;
        onFollowingBottomChange?.(true);
      }
      setShowJump(false);
    } else if (!stickBottomRef.current) {
      setShowJump(rowCount > 0);
    }
  }, [rowCount, onFollowingBottomChange]);

  const handleMediaLoadCapture = useCallback(
    (e: React.SyntheticEvent<HTMLDivElement>) => {
      if (!stickBottomRef.current || anchorItemIdRef.current) return;
      if ((e.target as HTMLElement | null)?.tagName === 'IMG') {
        pinScrollToBottom();
      }
    },
    [pinScrollToBottom],
  );

  const jumpToBottom = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    stickBottomRef.current = true;
    onFollowingBottomChange?.(true);
    setShowJump(false);
    if (rowCount > 0) {
      virtualizer.scrollToIndex(rowCount - 1, { align: 'end' });
    }
    pinScrollToBottom();
  }, [rowCount, virtualizer, pinScrollToBottom, onFollowingBottomChange]);

  const handleContainerClick = useCallback((e: React.MouseEvent<HTMLDivElement>) => {
    const rawEl = e.target as HTMLElement | null;
    if (!rawEl) return;

    // 1. Copy code block button
    if (handleCopyCodeButtonClick(rawEl)) return;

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
        setLightbox({ kind: 'table', html: table.outerHTML, tsv: tableToTsv(table) });
      }
      return;
    }

    // 5b. Table copy as TSV
    const tableCopy = rawEl.closest<HTMLButtonElement>('button[data-copy-table]');
    if (tableCopy) {
      const table = tableCopy.closest('.anix-table-wrap')?.querySelector('table');
      if (table) {
        const tsv = tableToTsv(table);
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
    const img = rawEl.closest<HTMLImageElement>('.anix-assistant-body img, .anix-tool-media-img');
    if (img && img.src) {
      setLightbox({ kind: 'image', src: img.src, alt: img.alt || undefined });
    }
  }, []);

  return (
    <div className={`anix-chat-frame${botView ? ' is-bot-pure' : ''}`}>
      <div
        ref={scrollRef}
        className="anix-chat-scroll"
        onScroll={handleScroll}
        onWheel={(e) => {
          if (e.deltaY < 0) {
            programmaticScrollRef.current = false;
            stickBottomRef.current = false;
          }
        }}
        onTouchStart={() => {
          programmaticScrollRef.current = false;
        }}
        onLoadCapture={handleMediaLoadCapture}
        onClick={handleContainerClick}
      >
        <div className="anix-chat-column">
          {snapshot?.timeline.truncated &&
            onLoadEarlier &&
            (!botView || snapshot.timeline.view === 'bot_pure') && (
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
                  stickBottomRef.current = false;
                  const firstRow = projectedRows[0];
                  anchorItemIdRef.current =
                    firstRow?.kind === 'item'
                      ? firstRow.item.id
                      : (items[0]?.id ?? null);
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
          {!botView && snapshot?.acp_replay_pending && (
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
            {snapshot &&
              virtualizer.getVirtualItems().map((vRow) => {
                const row = projectedRows[vRow.index];
                if (!row) return null;
                const isBotErrorCard =
                  Boolean(botView) &&
                  row.kind === 'item' &&
                  row.item.kind === 'notice' &&
                  row.item.severity === 'error';
                const isProcess =
                  !isBotErrorCard &&
                  (row.kind === 'turn_summary' ||
                    row.kind === 'process_group' ||
                    row.item.kind === 'tool_call' ||
                    row.item.kind === 'reasoning' ||
                    row.item.kind === 'notice' ||
                    row.item.kind === 'compact');
                const gapClass =
                  row.kind === 'turn_summary' && !row.open
                    ? 'gap-turn-summary'
                    : isProcess
                      ? 'gap-process'
                      : 'gap-response';
                const nestedClass =
                  (row.kind === 'item' || row.kind === 'process_group') && row.nested
                    ? ' nested'
                    : '';

                return (
                  <div
                    key={vRow.key}
                    data-index={vRow.index}
                    ref={virtualizer.measureElement}
                    className={`anix-flow-row ${gapClass}${nestedClass}`}
                    style={{
                      position: 'absolute',
                      top: 0,
                      left: 0,
                      width: '100%',
                      transform: `translateY(${vRow.start}px)`,
                    }}
                  >
                    {row.kind === 'turn_summary' ? (
                      <TurnSummaryRow row={row} onToggle={toggleTurnExpanded} />
                    ) : row.kind === 'process_group' ? (
                      <ProcessGroupRow
                        row={row}
                        transcriptMode={transcriptMode}
                        onToggle={toggleGroupExpanded}
                      />
                    ) : (
                      <TimelineRow
                        item={row.item}
                        isLast={vRow.index === projectedRows.length - 1}
                        compactMetrics={compactMetrics}
                        nodeId={activeNodeId}
                        sessionId={sessionId}
                        botContext={botContext}
                        expanded={
                          (row.item.kind === 'reasoning' && expandThinkingByDefault) ||
                          (row.item.kind === 'tool_call' && expandToolsByDefault)
                            ? !expandedIds.has(row.item.id)
                            : expandedIds.has(row.item.id)
                        }
                        onToggleExpanded={toggleExpanded}
                        onHydrateItem={onHydrateItem}
                        onInspectCompaction={
                          !botView && snapshot.capabilities.supports_wal_tree
                            ? onInspectCompaction
                            : undefined
                        }
                        humanTurnIndex={
                          botView || snapshot.timeline.truncated
                            ? null
                            : (humanUserIndexByItemId.get(row.item.id) ?? null)
                        }
                        canRewindMessage={Boolean(
                          !botView &&
                            onRewindAndEditMessage &&
                            snapshot.capabilities.supports_wal_tree &&
                            snapshot.capabilities.supports_rewind &&
                            !isBusy &&
                            humanUserIndexByItemId.has(row.item.id),
                        )}
                        canForkMessage={Boolean(
                          !botView &&
                            onForkFromMessage &&
                            snapshot.capabilities.supports_fork &&
                            !isBusy &&
                            humanUserIndexByItemId.has(row.item.id) &&
                            (snapshot.capabilities.supports_wal_tree ||
                              row.item.id === lastHumanUserItemId),
                        )}
                        forkingSession={forkingSession}
                        onRewindMessage={onRewindAndEditMessage}
                        onForkMessage={onForkFromMessage}
                        onPrefillReply={onPrefillReply}
                      />
                    )}
                  </div>
                );
              })}
          </div>

          {botView && botWorking ? (
            botWorking.showWorkingIndicator ? (
              <div className="anix-bot-working-bar" role="status" aria-live="polite">
                <Loader2 size={14} className="anix-spin anix-bot-working-ico" />
                <span>
                  {botWorking.workingInBackground ? t('bots.working_bg') : t('bots.working_direct')}
                </span>
              </div>
            ) : null
          ) : (
            snapshot &&
            (() => {
              const lastProjected = projectedRows[projectedRows.length - 1];
              const hasTrailingLiveGroup =
                transcriptMode !== 'detailed' &&
                lastProjected?.kind === 'process_group' &&
                lastProjected.running;
              const hasBackgroundOrSubagent = Boolean(
                (focusedWorker?.background_tasks?.length ?? 0) > 0 ||
                  (focusedWorker?.active_subagents?.length ?? 0) > 0,
              );
              const showFooter =
                (isBusy || hasBackgroundOrSubagent) &&
                !snapshot.acp_replay_pending &&
                (!hasTrailingLiveGroup ||
                  Boolean(focusedWorker?.compacting) ||
                  hasBackgroundOrSubagent);
              if (!showFooter) return null;
              const footerLabel = focusedWorker?.compacting
                ? 'Compacting context…'
                : focusedWorker?.receiving_reasoning
                  ? transcriptMode === 'compact'
                    ? 'Thinking…'
                    : 'Thinking deeply…'
                  : focusedWorker?.active_tools.length
                    ? transcriptMode === 'compact'
                      ? `${liveLabelForCategory(focusedWorker.active_tools[0].category ?? 'tools')}…`
                      : `Running ${focusedWorker.active_tools[0].name}…`
                    : focusedWorker?.background_tasks?.length
                      ? `Background: ${focusedWorker.background_tasks[0].title || focusedWorker.background_tasks[0].kind}…`
                      : transcriptMode === 'compact'
                        ? 'Working…'
                        : 'Deep diving…';
              return (
                <RunningTasksDrawer
                  sessionId={sessionId}
                  activeNodeId={activeNodeId}
                  focusedWorker={focusedWorker}
                  footerLabel={footerLabel}
                  isBusy={isBusy}
                  onOpenTasksView={onOpenTasksView}
                />
              );
            })()
          )}
        </div>
      </div>

      {quotePopup && onQuoteText && (
        <button
          type="button"
          className="anix-quote-popover"
          style={{ left: quotePopup.x, top: quotePopup.y }}
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => {
            const formatted = formatQuotedSelection(quotePopup.text);
            if (formatted) onQuoteText(formatted);
            window.getSelection()?.removeAllRanges();
            setQuotePopup(null);
          }}
        >
          <Quote size={12.5} />
          <span>{t('timeline.quote_selection')}</span>
        </button>
      )}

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
        sessionId={sessionId || null}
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
