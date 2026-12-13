import { Check, Circle, Minus, X } from 'lucide-react';
import type { PlanStep } from '../types';

export interface PlanSummary {
  doneCount: number;
  failedCount: number;
  allDone: boolean;
  activeStep?: PlanStep;
  headline: string;
}

export function summarizePlanSteps(steps: PlanStep[]): PlanSummary {
  const doneCount = steps.filter((s) => s.status === 'done').length;
  const failedCount = steps.filter((s) => s.status === 'failed').length;
  const activeStep = steps.find((s) => s.status === 'in_progress');
  const allDone =
    steps.length > 0 && steps.every((s) => s.status === 'done' || s.status === 'skipped');

  let headline: string;
  if (activeStep) {
    headline = activeStep.title;
  } else if (allDone) {
    headline = 'All steps completed';
  } else if (failedCount > 0) {
    headline = steps.find((s) => s.status === 'failed')?.title ?? `${failedCount} failed`;
  } else {
    headline = steps.find((s) => s.status === 'pending')?.title ?? 'Plan';
  }

  return { doneCount, failedCount, allDone, activeStep, headline };
}

interface PlanChecklistProps {
  steps: PlanStep[];
  compact?: boolean;
}

function StepIcon({ status }: { status: PlanStep['status'] }) {
  switch (status) {
    case 'done':
      return <Check size={13} strokeWidth={2.2} />;
    case 'in_progress':
      return <span className="anix-plan-active-dot" aria-hidden="true" />;
    case 'skipped':
      return <Minus size={12} strokeWidth={2} />;
    case 'failed':
      return <X size={13} strokeWidth={2.2} />;
    case 'pending':
    default:
      return <Circle size={11.5} strokeWidth={1.7} />;
  }
}

export function PlanChecklist({ steps, compact = false }: PlanChecklistProps) {
  return (
    <ul className={`anix-plan-list${compact ? ' compact' : ''}`} role="list">
      {steps.map((step, idx) => (
        <li key={`${idx}-${step.title}`} className={`anix-plan-step is-${step.status}`}>
          <span className="anix-plan-step-icon" aria-hidden="true">
            <StepIcon status={step.status} />
          </span>
          <span className="anix-plan-step-title">{step.title}</span>
        </li>
      ))}
    </ul>
  );
}
