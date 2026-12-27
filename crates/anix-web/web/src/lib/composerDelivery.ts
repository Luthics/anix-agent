import type { PromptDelivery } from '../types';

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
