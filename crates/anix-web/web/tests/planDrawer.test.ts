import { describe, expect, test } from 'bun:test';
import {
  INITIAL_PLAN_DRAWER_STATE,
  buildPlanDrawerScopeKey,
  dismissPlanDrawer,
  isPlanDrawerVisible,
  planStepsSignature,
  reconcilePlanDrawer,
} from '../src/lib/planDrawer';
import type { PlanStep } from '../src/types';

const DONE_STEPS: PlanStep[] = [
  { title: 'Inspect', status: 'done' },
  { title: 'Verify', status: 'done' },
];

const ACTIVE_STEPS: PlanStep[] = [
  { title: 'Inspect', status: 'done' },
  { title: 'Verify', status: 'in_progress' },
];

const NEXT_ACTIVE_STEPS: PlanStep[] = [
  { title: 'Inspect', status: 'done' },
  { title: 'Verify', status: 'done' },
  { title: 'Deploy', status: 'in_progress' },
];

describe('planDrawer visibility lifecycle', () => {
  test('auto-hides already-completed idle plan when opening a historical session', () => {
    const scope = buildPlanDrawerScopeKey(undefined, 's-old', 'main');
    const sig = planStepsSignature(DONE_STEPS);
    const state = reconcilePlanDrawer(INITIAL_PLAN_DRAWER_STATE, {
      scopeKey: scope,
      planSig: sig,
      allDone: true,
      isBusy: false,
    });
    expect(isPlanDrawerVisible(state, scope, sig)).toBe(false);
  });

  test('keeps completed plan visible when it finishes live while user stays on the session', () => {
    const scope = buildPlanDrawerScopeKey('cdn-01', 's-live', 'main');
    const activeSig = planStepsSignature(ACTIVE_STEPS);
    const doneSig = planStepsSignature(DONE_STEPS);

    // 1. Arrive while run is active
    let state = reconcilePlanDrawer(INITIAL_PLAN_DRAWER_STATE, {
      scopeKey: scope,
      planSig: activeSig,
      allDone: false,
      isBusy: true,
    });
    expect(isPlanDrawerVisible(state, scope, activeSig)).toBe(true);

    // 2. Run finishes to 2/2 allDone while user stays in this session
    state = reconcilePlanDrawer(state, {
      scopeKey: scope,
      planSig: doneSig,
      allDone: true,
      isBusy: false,
    });
    expect(isPlanDrawerVisible(state, scope, doneSig)).toBe(true);

    // 3. Switching away to another session and returning auto-hides the completed plan
    const otherScope = buildPlanDrawerScopeKey('cdn-01', 's-other', 'main');
    state = reconcilePlanDrawer(state, {
      scopeKey: otherScope,
      planSig: '',
      allDone: false,
      isBusy: false,
    });
    state = reconcilePlanDrawer(state, {
      scopeKey: scope,
      planSig: doneSig,
      allDone: true,
      isBusy: false,
    });
    expect(isPlanDrawerVisible(state, scope, doneSig)).toBe(false);
  });

  test('shows live 1-turn completed plan when session arrived idle with no prior plan', () => {
    const scope = buildPlanDrawerScopeKey(undefined, 's-fresh', 'main');
    const doneSig = planStepsSignature(DONE_STEPS);

    let state = reconcilePlanDrawer(INITIAL_PLAN_DRAWER_STATE, {
      scopeKey: scope,
      planSig: '',
      allDone: false,
      isBusy: false,
    });
    state = reconcilePlanDrawer(state, {
      scopeKey: scope,
      planSig: doneSig,
      allDone: true,
      isBusy: false,
    });
    expect(isPlanDrawerVisible(state, scope, doneSig)).toBe(true);
  });

  test('manual dismiss hides active or done plan until a changed plan arrives or clears', () => {
    const scope = buildPlanDrawerScopeKey(undefined, 's-manual', 'main');
    const activeSig = planStepsSignature(ACTIVE_STEPS);
    const nextSig = planStepsSignature(NEXT_ACTIVE_STEPS);

    let state = reconcilePlanDrawer(INITIAL_PLAN_DRAWER_STATE, {
      scopeKey: scope,
      planSig: activeSig,
      allDone: false,
      isBusy: true,
    });
    expect(isPlanDrawerVisible(state, scope, activeSig)).toBe(true);

    // User clicks ×
    state = dismissPlanDrawer(state, scope, activeSig);
    expect(isPlanDrawerVisible(state, scope, activeSig)).toBe(false);

    // Switching away and returning to the exact same unchanged plan stays dismissed
    const other = buildPlanDrawerScopeKey(undefined, 's-b', 'main');
    state = reconcilePlanDrawer(state, {
      scopeKey: other,
      planSig: '',
      allDone: false,
      isBusy: false,
    });
    state = reconcilePlanDrawer(state, {
      scopeKey: scope,
      planSig: activeSig,
      allDone: false,
      isBusy: true,
    });
    expect(isPlanDrawerVisible(state, scope, activeSig)).toBe(false);

    // Updated plan arrives -> automatically reappears
    state = reconcilePlanDrawer(state, {
      scopeKey: scope,
      planSig: nextSig,
      allDone: false,
      isBusy: true,
    });
    expect(isPlanDrawerVisible(state, scope, nextSig)).toBe(true);

    // Clearing plan resets dismiss state so an identical plan later can show fresh
    state = dismissPlanDrawer(state, scope, nextSig);
    expect(isPlanDrawerVisible(state, scope, nextSig)).toBe(false);
    state = reconcilePlanDrawer(state, {
      scopeKey: scope,
      planSig: '',
      allDone: false,
      isBusy: false,
    });
    state = reconcilePlanDrawer(state, {
      scopeKey: scope,
      planSig: nextSig,
      allDone: false,
      isBusy: true,
    });
    expect(isPlanDrawerVisible(state, scope, nextSig)).toBe(true);
  });
});
