import type { PlanStep } from '../types';

const PLAN_TOOL_RE =
  /^(update_steps|update_plan|todowrite|todo_write|write_todos|manage_todo)$/i;

function normalizeToolBasename(name: string): string {
  const low = name.trim().toLowerCase();
  const tail = low.split(/[:./]/).pop() ?? low;
  return tail.startsWith('run ') ? tail.slice(4).trim() : tail;
}

export function isPlanToolName(name: string): boolean {
  return PLAN_TOOL_RE.test(normalizeToolBasename(name));
}

function normalizeStatus(raw: unknown): PlanStep['status'] {
  const s = typeof raw === 'string' ? raw.trim().toLowerCase() : '';
  switch (s) {
    case 'completed':
    case 'done':
    case 'finished':
      return 'done';
    case 'in_progress':
    case 'inprogress':
    case 'running':
    case 'active':
      return 'in_progress';
    case 'skipped':
    case 'cancelled':
    case 'canceled':
      return 'skipped';
    case 'failed':
    case 'error':
      return 'failed';
    default:
      return 'pending';
  }
}

export interface ParsedPlanTool {
  steps: PlanStep[];
  doneCount: number;
  failedCount: number;
  allDone: boolean;
  activeStep?: PlanStep;
  headline: string;
  summary: string;
}

export function summarizePlanSteps(steps: PlanStep[]): Omit<ParsedPlanTool, 'steps'> {
  const doneCount = steps.filter((s) => s.status === 'done').length;
  const failedCount = steps.filter((s) => s.status === 'failed').length;
  const activeStep = steps.find((s) => s.status === 'in_progress');
  const allDone =
    steps.length > 0 &&
    steps.every((s) => s.status === 'done' || s.status === 'skipped');

  let headline: string;
  let summary: string;
  if (activeStep) {
    headline = activeStep.title;
    summary = `${activeStep.title} (${doneCount}/${steps.length})`;
  } else if (allDone) {
    headline = 'All steps completed';
    summary = `All ${steps.length} steps completed`;
  } else if (failedCount > 0) {
    const failedStep = steps.find((s) => s.status === 'failed');
    headline = failedStep ? failedStep.title : `${failedCount} failed`;
    summary = failedStep
      ? `${failedStep.title} (${doneCount}/${steps.length})`
      : `${doneCount}/${steps.length} (${failedCount} failed)`;
  } else {
    const nextPending = steps.find((s) => s.status === 'pending');
    headline = nextPending ? nextPending.title : 'Plan';
    summary = nextPending
      ? `${nextPending.title} (${doneCount}/${steps.length})`
      : `${doneCount}/${steps.length}`;
  }

  return { doneCount, failedCount, allDone, activeStep, headline, summary };
}

/**
 * Parse a checklist/plan tool call (`update_steps`, `TodoWrite`, `update_plan`) from its
 * JSON `input` into structured `PlanStep[]` for clean rendering in Timeline cards.
 */
export function parsePlanToolCall(
  name: string,
  input?: string | null,
  cmd?: string | null,
): ParsedPlanTool | null {
  const named = isPlanToolName(name) || Boolean(cmd && isPlanToolName(cmd));
  const genericTool = /^(other|tool)$/i.test(name.trim());
  if (!named && !genericTool) return null;

  const trimmed = input?.trim();
  if (!trimmed || !trimmed.startsWith('{')) return null;

  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null;
  const obj = parsed as Record<string, unknown>;
  const rawArr = named ? (obj.steps ?? obj.todos ?? obj.plan) : (obj.steps ?? obj.todos);
  if (!Array.isArray(rawArr)) return null;
  if (
    !named &&
    !rawArr.some(
      (entry) =>
        Boolean(entry) &&
        typeof entry === 'object' &&
        typeof (entry as Record<string, unknown>).status === 'string',
    )
  ) {
    return null;
  }

  const steps: PlanStep[] = [];
  for (const entry of rawArr) {
    if (!entry || typeof entry !== 'object') continue;
    const e = entry as Record<string, unknown>;
    const rawTitle = e.title ?? e.content ?? e.step ?? e.text ?? e.task;
    const title = typeof rawTitle === 'string' ? rawTitle.trim() : '';
    if (!title) continue;
    steps.push({
      title,
      status: normalizeStatus(e.status),
    });
  }
  if (steps.length === 0) return null;

  return {
    steps,
    ...summarizePlanSteps(steps),
  };
}
