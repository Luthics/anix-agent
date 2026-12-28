import type { PromptDelivery, QueuedPromptSnapshot } from '../types';

export interface ComposerDeliveryCaps {
  isBusy: boolean;
  isBootingAcp: boolean;
  supportsNativeSteer: boolean;
}

/**
 * Resolve the effective prompt delivery mode (`'steer'` vs `'queue'`) for a Composer send.
 *
 * - Regular chats default `defaultBusyDelivery` to `'queue'` (explicit `⌥M` can steer).
 * - Bot chats default `defaultBusyDelivery` to `'steer'` so messages guide the busy bot
 *   immediately without making the user toggle between steer and queue.
 * - Falls back to `'queue'` whenever the session is idle, booting ACP, or the backend does
 *   not support native mid-turn steer.
 */
export function resolveComposerDelivery(
  explicitDelivery: PromptDelivery | undefined,
  defaultBusyDelivery: PromptDelivery,
  caps: ComposerDeliveryCaps,
): PromptDelivery {
  const desired = explicitDelivery ?? defaultBusyDelivery;
  if (desired === 'steer' && caps.isBusy && !caps.isBootingAcp && caps.supportsNativeSteer) {
    return 'steer';
  }
  return 'queue';
}

/**
 * Filter queued prompts shown in the Composer queue drawer.
 * When `hideNonHumanQueuedItems` is enabled (Bot pure conversation view), internal Agent /
 * Subagent / Workflow queued turns stay hidden here and remain visible in the Process (`full`)
 * view so the pure chat UI stays completely clean.
 */
export function filterVisibleQueuedItems(
  items: readonly QueuedPromptSnapshot[],
  hideNonHumanQueuedItems: boolean,
): QueuedPromptSnapshot[] {
  const nonEmpty = items.filter((q) => q.text.trim().length > 0);
  if (!hideNonHumanQueuedItems) return nonEmpty;
  return nonEmpty.filter((q) => q.origin?.kind === 'human');
}

/**
 * Whether a queued prompt row can show the manual "Steer now" action.
 * Intentionally independent of `hideBusyDeliverySwitch` (which only hides the bottom delivery
 * toggle): queued internal `[Agent]` / `[Workflow]` items on Bot pages must still be manually
 * steerable in Process view.
 */
export function canSteerQueuedItem(opts: {
  supportsNativeSteer: boolean;
  isBusy: boolean;
  isBootingAcp: boolean;
  hasSteerHandler: boolean;
}): boolean {
  return Boolean(
    opts.supportsNativeSteer && opts.isBusy && !opts.isBootingAcp && opts.hasSteerHandler,
  );
}
