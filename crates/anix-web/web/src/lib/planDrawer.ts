import type { PlanStep } from '../types';

export interface PlanDrawerState {
  /** Scope key (`node::session::worker`) currently observed by the Composer drawer. */
  scopeKey: string | null;
  /** Map from `scopeKey` -> plan signature hidden via auto-hide on arrival or manual dismiss. */
  hiddenSigByScope: Record<string, string>;
}

export const INITIAL_PLAN_DRAWER_STATE: PlanDrawerState = {
  scopeKey: null,
  hiddenSigByScope: {},
};

export interface PlanDrawerInput {
  scopeKey: string | null;
  planSig: string;
  allDone: boolean;
  isBusy: boolean;
}

export function buildPlanDrawerScopeKey(
  activeNodeId: string | null | undefined,
  sessionId: string | null | undefined,
  workerId: string | null | undefined,
): string | null {
  if (!sessionId) return null;
  return `${activeNodeId || 'local'}::${sessionId}::${workerId || 'main'}`;
}

export function planStepsSignature(steps: readonly PlanStep[]): string {
  if (steps.length === 0) return '';
  return steps.map((s) => `${s.status}\x1f${s.title}`).join('\x1e');
}

/**
 * Pure state-machine step for Composer Plan Drawer visibility:
 * - Opening / switching back into a session that is already idle and `allDone` auto-hides that
 *   completed plan immediately (history remains in the Timeline checklist card).
 * - Staying in a session while a live run finishes to `allDone` keeps the `N/N` summary visible
 *   for closure until the user starts the next turn, switches away, or clicks dismiss (`×`).
 * - Any new/updated plan signature automatically overrides a previous auto-hide or manual dismiss.
 * - Clearing `planSteps` (`planSig === ''`) forgets the hidden signature for that scope.
 */
export function reconcilePlanDrawer(
  prev: PlanDrawerState,
  input: PlanDrawerInput,
): PlanDrawerState {
  const { scopeKey, planSig, allDone, isBusy } = input;
  if (!scopeKey) {
    return prev.scopeKey === null ? prev : { ...prev, scopeKey: null };
  }

  const prevHidden = prev.hiddenSigByScope[scopeKey];

  if (!planSig) {
    if (prev.scopeKey === scopeKey && prevHidden === undefined) return prev;
    if (prevHidden === undefined) return { ...prev, scopeKey };
    const nextHidden = { ...prev.hiddenSigByScope };
    delete nextHidden[scopeKey];
    return { scopeKey, hiddenSigByScope: nextHidden };
  }

  const arrivedAtScope = prev.scopeKey !== scopeKey;
  if (arrivedAtScope) {
    if (allDone && !isBusy) {
      if (prevHidden === planSig) return { ...prev, scopeKey };
      return {
        scopeKey,
        hiddenSigByScope: { ...prev.hiddenSigByScope, [scopeKey]: planSig },
      };
    }
    if (prevHidden !== undefined && prevHidden !== planSig) {
      const nextHidden = { ...prev.hiddenSigByScope };
      delete nextHidden[scopeKey];
      return { scopeKey, hiddenSigByScope: nextHidden };
    }
    return { ...prev, scopeKey };
  }

  if (prevHidden !== undefined && prevHidden !== planSig) {
    const nextHidden = { ...prev.hiddenSigByScope };
    delete nextHidden[scopeKey];
    return { scopeKey, hiddenSigByScope: nextHidden };
  }

  return prev;
}

export function dismissPlanDrawer(
  prev: PlanDrawerState,
  scopeKey: string | null,
  planSig: string,
): PlanDrawerState {
  if (!scopeKey || !planSig) return prev;
  if (prev.hiddenSigByScope[scopeKey] === planSig && prev.scopeKey === scopeKey) {
    return prev;
  }
  return {
    scopeKey,
    hiddenSigByScope: { ...prev.hiddenSigByScope, [scopeKey]: planSig },
  };
}

export function isPlanDrawerVisible(
  state: PlanDrawerState,
  scopeKey: string | null,
  planSig: string,
): boolean {
  if (!scopeKey || !planSig) return false;
  return state.hiddenSigByScope[scopeKey] !== planSig;
}
