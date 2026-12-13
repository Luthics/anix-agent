import type { FoldedRepliesMode, TranscriptMode } from '../hooks/useDisplayPrefs';
import type { TimelineItem } from '../types';
import { parsePlanToolCall } from './planTool';
import { compactToolSummary, extractToolSummary, parseShellToolCall } from './shellTool';

export type ProcessCategory =
  | 'thinking'
  | 'read'
  | 'read_image'
  | 'write'
  | 'edit'
  | 'search'
  | 'commands'
  | 'web_search'
  | 'web_fetch'
  | 'subagents'
  | 'plan'
  | 'questions'
  | 'tools';

export type ProcessTimelineItem = Extract<TimelineItem, { kind: 'reasoning' | 'tool_call' }>;

export interface ProjectedItemRow {
  kind: 'item';
  key: string;
  item: TimelineItem;
  /** True when nested under an expanded turn summary (for subtle visual alignment). */
  nested?: boolean;
}

export interface ProjectedTurnSummaryRow {
  kind: 'turn_summary';
  key: string;
  turnKey: string;
  anchorItemId: string;
  /** Original item IDs folded inside this turn (for scroll-anchor lookup). */
  memberItemIds: string[];
  /** Composed human-readable summary of the turn's work (e.g. "Read files and edited files"). */
  title: string;
  /** Primary semantic category for icon selection. */
  category: ProcessCategory;
  /** Number of tool calls in this turn. */
  toolCount: number;
  /** Number of reasoning blocks in this turn. */
  reasoningCount: number;
  /** Total process items (`toolCount + reasoningCount`). */
  stepCount: number;
  /** Sum of recorded tool durations in ms (0 if none reported). */
  durationMs: number;
  /** Number of tool calls that exited with non-zero exit code. */
  failedCount: number;
  /** Whether this turn's process steps are currently expanded. */
  open: boolean;
}

export interface ProjectedProcessGroupRow {
  kind: 'process_group';
  key: string;
  groupKey: string;
  items: ProcessTimelineItem[];
  /** True while this group represents actively executing work. */
  running: boolean;
  /** Semantic category of the active step (when running) or dominant tool category (when closed). */
  category: ProcessCategory;
  /** Present-tense activity label when running (e.g. "Running commands"). */
  liveTitle: string;
  /** Optional concise command/snippet detail (shown only in `standard` mode, hidden in `compact`). */
  liveDetail: string | null;
  /** Past-tense closed summary (e.g. "Searched code and read files"). */
  closedTitle: string;
  /** Settled first-line reasoning preview when group is reasoning-only (shown only in `standard`). */
  reasoningPreview: string | null;
  toolCount: number;
  reasoningCount: number;
  durationMs: number;
  failedCount: number;
  waiting: boolean;
  open: boolean;
  /** True when nested inside an expanded completed turn. */
  nested?: boolean;
}

export type ProjectedTimelineRow =
  | ProjectedItemRow
  | ProjectedTurnSummaryRow
  | ProjectedProcessGroupRow;

export interface ProjectTimelineOptions {
  items: TimelineItem[];
  isBusy: boolean;
  mode: TranscriptMode;
  foldedReplies: FoldedRepliesMode;
  expandedTurnIds: ReadonlySet<string>;
  expandedGroupIds: ReadonlySet<string>;
}

const LIVE_LABELS: Record<ProcessCategory, string> = {
  thinking: 'Thinking',
  read: 'Reading files',
  read_image: 'Viewing images',
  write: 'Writing files',
  edit: 'Editing files',
  search: 'Searching code',
  commands: 'Running commands',
  web_search: 'Searching the web',
  web_fetch: 'Reading web pages',
  subagents: 'Coordinating subagents',
  plan: 'Updating plan',
  questions: 'Waiting for input',
  tools: 'Running tools',
};

const CLOSED_PHRASES: Record<ProcessCategory, string> = {
  thinking: 'thought',
  read: 'read files',
  read_image: 'viewed images',
  write: 'wrote files',
  edit: 'edited files',
  search: 'searched code',
  commands: 'ran commands',
  web_search: 'searched the web',
  web_fetch: 'read web pages',
  subagents: 'coordinated subagents',
  plan: 'updated plan',
  questions: 'asked for input',
  tools: 'used tools',
};

function normalizeToolLeaf(rawName: string): string {
  const lower = rawName.trim().toLowerCase();
  if (!lower) return '';
  // Strip namespace prefixes like `default_api:read_file`, `functions.exec_command`, `mcp__srv__tool`
  const colonIdx = lower.lastIndexOf(':');
  const slashIdx = lower.lastIndexOf('/');
  const dotIdx = lower.lastIndexOf('.');
  const sep = Math.max(colonIdx, slashIdx, dotIdx);
  let leaf = sep >= 0 ? lower.slice(sep + 1) : lower;
  const dunderIdx = leaf.lastIndexOf('__');
  if (dunderIdx >= 0) {
    leaf = leaf.slice(dunderIdx + 2);
  }
  return leaf;
}

export function classifyToolName(rawName: string, waiting = false): ProcessCategory {
  if (waiting) return 'questions';
  const leaf = normalizeToolLeaf(rawName);
  const full = rawName.trim().toLowerCase();
  if (!leaf) return 'tools';

  if (
    /^(ask_question|ask_user|ask_user_question|ask_followup_question|elicitation|request_user_input)$/.test(
      leaf,
    ) ||
    leaf.includes('ask_user')
  ) {
    return 'questions';
  }
  if (
    /^(update_steps|update_plan|todo_write|todowrite|task_boundary|write_todos|manage_todo)$/.test(
      leaf,
    )
  ) {
    return 'plan';
  }
  if (
    /^(invoke_subagent|define_subagent|manage_subagents|send_message|delegate|swarm|spawn_agent|spawn_worker|subagent|agent|list_agents|wait_agent|run_workflow)$/.test(
      leaf,
    ) ||
    full.includes('subagent')
  ) {
    return 'subagents';
  }
  if (/^(search_web|web_search|google_search|brave_search|tavily_search)$/.test(leaf)) {
    return 'web_search';
  }
  if (
    /^(web_fetch|fetch_url|read_url_content|fetch_webpage|open_url|browser|navigate|click_element)$/.test(
      leaf,
    ) ||
    leaf.startsWith('browser_')
  ) {
    return 'web_fetch';
  }
  if (/^(view_image|read_image|inspect_image|generate_image)$/.test(leaf)) {
    return 'read_image';
  }
  if (
    /^(edit|edit_file|replace_file_content|multi_replace_file_content|apply_patch|patch|patch_file|str_replace|str_replace_editor|update_file|notebook_edit)$/.test(
      leaf,
    )
  ) {
    return 'edit';
  }
  if (/^(write|write_file|write_to_file|create_file|save_file|new_file)$/.test(leaf)) {
    return 'write';
  }
  if (
    /^(grep|grep_search|ripgrep|rg|glob|find|find_by_name|find_files|search|search_files|codebase_search|semantic_search|symbol_search)$/.test(
      leaf,
    )
  ) {
    return 'search';
  }
  if (
    /^(read|read_file|view_file|view_file_outline|view_code_item|open_file|cat|list_dir|list_directory|ls|stat|read_resource|list_resources|read_terminal)$/.test(
      leaf,
    )
  ) {
    return 'read';
  }
  if (
    /^(shell|bash|sh|zsh|msh|run_command|exec_command|execute|execute_command|command_status|send_command_input|run_shell|terminal|cmd)$/.test(
      leaf,
    )
  ) {
    return 'commands';
  }
  return 'tools';
}

export function liveLabelForCategory(cat: ProcessCategory): string {
  return LIVE_LABELS[cat];
}

function capitalize(s: string): string {
  return s ? s[0].toUpperCase() + s.slice(1) : s;
}

export function composeClosedSummary(items: readonly ProcessTimelineItem[]): {
  title: string;
  category: ProcessCategory;
} {
  const orderedToolCategories: ProcessCategory[] = [];
  const seen = new Set<ProcessCategory>();

  for (const it of items) {
    if (it.kind !== 'tool_call') continue;
    const cat = parsePlanToolCall(it.name, it.input, it.cmd)
      ? 'plan'
      : classifyToolName(it.name, false);
    if (!seen.has(cat)) {
      seen.add(cat);
      orderedToolCategories.push(cat);
    }
  }

  if (orderedToolCategories.length === 0) {
    return { title: 'Thought', category: 'thinking' };
  }

  const primary = orderedToolCategories[0];
  const phrases = orderedToolCategories.map((c) => CLOSED_PHRASES[c]);

  if (phrases.length === 1) {
    return { title: capitalize(phrases[0]), category: primary };
  }
  if (phrases.length === 2) {
    return { title: capitalize(`${phrases[0]} and ${phrases[1]}`), category: primary };
  }
  if (phrases.length === 3) {
    return {
      title: capitalize(`${phrases[0]}, ${phrases[1]}, and ${phrases[2]}`),
      category: primary,
    };
  }
  return {
    title: capitalize(`${phrases[0]}, ${phrases[1]}, and more`),
    category: primary,
  };
}

function extractReasoningPreview(text: string, streaming: boolean): string | null {
  const clean = text.replace(/\s+/g, ' ').trim();
  if (!clean) return null;
  if (streaming && clean.length > 140) {
    const tail = clean.slice(-140);
    const sp = tail.indexOf(' ');
    return sp > 0 && sp < 24 ? tail.slice(sp + 1) : tail;
  }
  return clean.length > 140 ? `${clean.slice(0, 140)}…` : clean;
}

function extractToolDetail(item: Extract<TimelineItem, { kind: 'tool_call' }>): string | null {
  const cmd = item.cmd?.replace(/\s+/g, ' ').trim();
  if (cmd) {
    return cmd.length > 120 ? `${cmd.slice(0, 120)}…` : cmd;
  }
  return null;
}

function isProcessItem(item: TimelineItem): item is ProcessTimelineItem {
  return item.kind === 'reasoning' || item.kind === 'tool_call';
}

function isItemActive(item: TimelineItem): boolean {
  if (item.kind === 'reasoning' || item.kind === 'assistant_message') {
    return Boolean(item.streaming);
  }
  if (item.kind === 'tool_call') {
    return Boolean(item.running || item.waiting);
  }
  return false;
}

function buildProcessGroup(
  groupItems: ProcessTimelineItem[],
  isLiveGroup: boolean,
  open: boolean,
  nested: boolean,
): ProjectedProcessGroupRow {
  const first = groupItems[0];
  const groupKey = `group:${first.id}`;

  let toolCount = 0;
  let reasoningCount = 0;
  let durationMs = 0;
  let failedCount = 0;
  let waiting = false;
  let hasActiveItem = false;

  for (const it of groupItems) {
    if (it.kind === 'tool_call') {
      toolCount++;
      if (it.duration_ms && it.duration_ms > 0) durationMs += it.duration_ms;
      if (it.exit_code != null && it.exit_code !== 0) failedCount++;
      if (it.waiting) waiting = true;
      if (it.running || it.waiting) hasActiveItem = true;
    } else {
      reasoningCount++;
      if (it.streaming) hasActiveItem = true;
    }
  }

  const running = isLiveGroup || hasActiveItem;
  const closed = composeClosedSummary(groupItems);

  // Pick the most informative live item (prefer currently waiting/running tool, then streaming reasoning, then latest item).
  let activeItem: ProcessTimelineItem = groupItems[groupItems.length - 1];
  for (let i = groupItems.length - 1; i >= 0; i--) {
    const it = groupItems[i];
    if (it.kind === 'tool_call' && (it.waiting || it.running)) {
      activeItem = it;
      break;
    }
    if (it.kind === 'reasoning' && it.streaming) {
      activeItem = it;
      break;
    }
  }

  let liveCategory: ProcessCategory;
  let liveTitle: string;
  let liveDetail: string | null = null;
  if (activeItem.kind === 'tool_call') {
    const shellParsed = parseShellToolCall(activeItem.name, activeItem.cmd, activeItem.input);
    const planParsed = parsePlanToolCall(activeItem.name, activeItem.input, activeItem.cmd);
    const rawSummary = shellParsed?.summary
      ? compactToolSummary(shellParsed.summary)
      : extractToolSummary(activeItem.input);
    liveCategory = activeItem.waiting
      ? 'questions'
      : planParsed
        ? 'plan'
        : shellParsed
          ? 'commands'
          : classifyToolName(activeItem.name, false);
    if (activeItem.waiting) {
      liveTitle = LIVE_LABELS.questions;
      liveDetail = rawSummary || extractToolDetail(activeItem);
    } else if (rawSummary) {
      liveTitle = rawSummary;
      const detail = shellParsed ? shellParsed.commandFirstLine : extractToolDetail(activeItem);
      liveDetail = detail && detail !== rawSummary ? detail : null;
    } else if (planParsed) {
      liveTitle = LIVE_LABELS.plan;
      liveDetail = planParsed.summary;
    } else {
      liveTitle = LIVE_LABELS[liveCategory];
      liveDetail = shellParsed ? shellParsed.commandFirstLine : extractToolDetail(activeItem);
    }
  } else {
    liveCategory = 'thinking';
    liveTitle = LIVE_LABELS.thinking;
    liveDetail = extractReasoningPreview(activeItem.text, Boolean(activeItem.streaming));
  }

  let closedTitle = closed.title;
  if (toolCount === 1) {
    const singleTool = groupItems.find(
      (it): it is Extract<TimelineItem, { kind: 'tool_call' }> => it.kind === 'tool_call',
    );
    if (singleTool) {
      const shellParsed = parseShellToolCall(singleTool.name, singleTool.cmd, singleTool.input);
      const summary = shellParsed?.summary
        ? compactToolSummary(shellParsed.summary)
        : extractToolSummary(singleTool.input);
      if (summary) {
        closedTitle = summary;
      }
    }
  }

  let reasoningPreview: string | null = null;
  if (toolCount === 0 && reasoningCount > 0) {
    for (let i = groupItems.length - 1; i >= 0; i--) {
      const it = groupItems[i];
      if (it.kind === 'reasoning') {
        const preview = extractReasoningPreview(it.text, Boolean(it.streaming));
        if (preview) {
          reasoningPreview = preview;
          break;
        }
      }
    }
  }

  return {
    kind: 'process_group',
    key: groupKey,
    groupKey,
    items: groupItems,
    running,
    category: running ? liveCategory : closed.category,
    liveTitle,
    liveDetail,
    closedTitle,
    reasoningPreview,
    toolCount,
    reasoningCount,
    durationMs,
    failedCount,
    waiting,
    open,
    nested,
  };
}

interface TurnSegment {
  turnKey: string;
  anchorItemId: string;
  items: TimelineItem[];
  isActive: boolean;
  processItems: ProcessTimelineItem[];
  assistantIds: string[];
  hasErrorNotice: boolean;
}

function segmentTurns(items: TimelineItem[], isBusy: boolean): TurnSegment[] {
  if (items.length === 0) return [];
  const rawTurns: TimelineItem[][] = [];
  let current: TimelineItem[] = [];

  for (const item of items) {
    if (item.kind === 'user_message' && !item.steering && current.length > 0) {
      rawTurns.push(current);
      current = [item];
    } else {
      current.push(item);
    }
  }
  if (current.length > 0) {
    rawTurns.push(current);
  }

  return rawTurns.map((turnItems, idx) => {
    const isLastTurn = idx === rawTurns.length - 1;
    const anchor = turnItems[0];
    const processItems: ProcessTimelineItem[] = [];
    const assistantIds: string[] = [];
    let anyActive = false;
    let hasErrorNotice = false;

    for (const it of turnItems) {
      if (isItemActive(it)) anyActive = true;
      if (isProcessItem(it)) processItems.push(it);
      if (it.kind === 'assistant_message' && it.text.trim().length > 0) {
        assistantIds.push(it.id);
      }
      if (it.kind === 'notice' && it.severity === 'error') {
        hasErrorNotice = true;
      }
    }

    return {
      turnKey: `turn:${anchor.id}`,
      anchorItemId: anchor.id,
      items: turnItems,
      isActive: anyActive || (isLastTurn && isBusy),
      processItems,
      assistantIds,
      hasErrorNotice,
    };
  });
}

function emitGroupedSequence(
  turnItems: TimelineItem[],
  isActiveTurn: boolean,
  nested: boolean,
  expandedGroupIds: ReadonlySet<string>,
  out: ProjectedTimelineRow[],
): void {
  // Count contiguous process runs so single-run expanded turns avoid double-click nesting.
  let runCount = 0;
  let inRun = false;
  for (const it of turnItems) {
    if (isProcessItem(it)) {
      if (!inRun) {
        runCount++;
        inRun = true;
      }
    } else {
      inRun = false;
    }
  }

  let i = 0;
  while (i < turnItems.length) {
    const it = turnItems[i];
    if (!isProcessItem(it)) {
      out.push({ kind: 'item', key: it.id, item: it });
      i++;
      continue;
    }

    const groupItems: ProcessTimelineItem[] = [];
    while (i < turnItems.length && isProcessItem(turnItems[i])) {
      groupItems.push(turnItems[i] as ProcessTimelineItem);
      i++;
    }

    // Inside an expanded completed turn, if this is the ONLY process burst (or a 1-item burst),
    // expose its steps directly so the user doesn't have to click twice to read them.
    if (nested && (runCount === 1 || groupItems.length === 1)) {
      for (const proc of groupItems) {
        out.push({ kind: 'item', key: proc.id, item: proc, nested: true });
      }
      continue;
    }

    const isTrailingRun = i === turnItems.length;
    const isLiveGroup = isActiveTurn && isTrailingRun;
    const groupKey = `group:${groupItems[0].id}`;
    const open = expandedGroupIds.has(groupKey);
    out.push(buildProcessGroup(groupItems, isLiveGroup, open, nested));
    if (open) {
      // Emit individual items as virtualized rows so expanding large bursts never creates huge non-virtualized DOM subtrees.
      for (const proc of groupItems) {
        out.push({ kind: 'item', key: proc.id, item: proc, nested: true });
      }
    }
  }
}

/**
 * Pure projection from flat `TimelineItem[]` into virtualizer rows according to
 * `transcriptMode` (`compact` | `standard` | `detailed`) and `foldedReplies` (`all` | `final`).
 *
 * Collapsed completed turns and collapsed process groups do not emit their inner items,
 * keeping DOM & virtualizer row counts minimal until the user expands them.
 */
export function projectTimelineRows(options: ProjectTimelineOptions): ProjectedTimelineRow[] {
  const { items, isBusy, mode, foldedReplies, expandedTurnIds, expandedGroupIds } = options;

  if (items.length === 0) return [];

  if (mode === 'detailed') {
    return items.map((item) => ({
      kind: 'item',
      key: item.id,
      item,
    }));
  }

  const turns = segmentTurns(items, isBusy);
  const out: ProjectedTimelineRow[] = [];

  for (const turn of turns) {
    // Active turns or turns without process items (or error-only turns without any reply) stay unfolded as step groups.
    const canFoldTurn =
      !turn.isActive &&
      turn.processItems.length > 0 &&
      !(turn.hasErrorNotice && turn.assistantIds.length === 0);

    if (!canFoldTurn) {
      emitGroupedSequence(turn.items, turn.isActive, false, expandedGroupIds, out);
      continue;
    }

    let toolCount = 0;
    let reasoningCount = 0;
    let durationMs = 0;
    let failedCount = 0;
    for (const proc of turn.processItems) {
      if (proc.kind === 'tool_call') {
        toolCount++;
        if (proc.duration_ms && proc.duration_ms > 0) durationMs += proc.duration_ms;
        if (proc.exit_code != null && proc.exit_code !== 0) failedCount++;
      } else {
        reasoningCount++;
      }
    }

    const summary = composeClosedSummary(turn.processItems);
    const turnOpen = expandedTurnIds.has(turn.turnKey);

    const summaryRow: ProjectedTurnSummaryRow = {
      kind: 'turn_summary',
      key: turn.turnKey,
      turnKey: turn.turnKey,
      anchorItemId: turn.anchorItemId,
      memberItemIds: turn.processItems.map((p) => p.id),
      title: summary.title,
      category: summary.category,
      toolCount,
      reasoningCount,
      stepCount: toolCount > 0 ? toolCount : reasoningCount,
      durationMs,
      failedCount,
      open: turnOpen,
    };

    if (turnOpen) {
      // Place leading non-steering user message first, then the open turn toggle, then grouped steps + replies in exact order.
      let idx = 0;
      if (turn.items[0]?.kind === 'user_message' && !turn.items[0].steering) {
        out.push({ kind: 'item', key: turn.items[0].id, item: turn.items[0] });
        idx = 1;
      }
      out.push(summaryRow);
      emitGroupedSequence(turn.items.slice(idx), false, true, expandedGroupIds, out);
      continue;
    }

    // Folded completed turn: keep user message(s), non-process notices/compacts/folds,
    // insert ONE turn_summary right where work began, and keep assistant replies according to `foldedReplies`.
    const finalAssistantId =
      turn.assistantIds.length > 0 ? turn.assistantIds[turn.assistantIds.length - 1] : null;
    let emittedSummary = false;

    for (const it of turn.items) {
      if (isProcessItem(it)) {
        if (!emittedSummary) {
          out.push(summaryRow);
          emittedSummary = true;
        }
        continue;
      }

      if (it.kind === 'assistant_message') {
        if (!emittedSummary && turn.processItems.length > 0) {
          // Preserve ordering if assistant text preceded process items.
          if (foldedReplies === 'all' || it.id === finalAssistantId) {
            out.push({ kind: 'item', key: it.id, item: it });
          }
          continue;
        }
        if (foldedReplies === 'all' || it.id === finalAssistantId) {
          out.push({ kind: 'item', key: it.id, item: it });
        }
        continue;
      }

      out.push({ kind: 'item', key: it.id, item: it });
    }

    if (!emittedSummary) {
      out.push(summaryRow);
    }
  }

  return out;
}

/**
 * Find the projected row index corresponding to an original `TimelineItem.id`
 * (used to anchor scroll position when prepending earlier history).
 */
export function findProjectedRowIndexForItem(
  rows: readonly ProjectedTimelineRow[],
  itemId: string,
): number {
  for (let i = 0; i < rows.length; i++) {
    const row = rows[i];
    if (row.kind === 'item' && row.item.id === itemId) return i;
    if (
      row.kind === 'turn_summary' &&
      (row.anchorItemId === itemId || row.memberItemIds.includes(itemId))
    ) {
      return i;
    }
    if (row.kind === 'process_group' && row.items.some((it) => it.id === itemId)) return i;
  }
  return -1;
}
