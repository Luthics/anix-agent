import type { BotDetailDto } from '../types';

const MAX_BOT_DETAIL_CACHE = 32;

const cache = new Map<string, BotDetailDto>();

export function botDetailCacheKey(nodeId: string | null, botId: string): string {
  return `${nodeId ?? '__local__'}:${botId}`;
}

export function getCachedBotDetail(
  nodeId: string | null,
  botId: string,
): BotDetailDto | null {
  const key = botDetailCacheKey(nodeId, botId);
  const hit = cache.get(key);
  if (!hit) return null;
  // Touch LRU order.
  cache.delete(key);
  cache.set(key, hit);
  return hit;
}

export function setCachedBotDetail(
  nodeId: string | null,
  botId: string,
  detail: BotDetailDto,
): void {
  const key = botDetailCacheKey(nodeId, botId);
  cache.delete(key);
  cache.set(key, detail);
  while (cache.size > MAX_BOT_DETAIL_CACHE) {
    const oldest = cache.keys().next().value;
    if (oldest === undefined) break;
    cache.delete(oldest);
  }
}

export function updateCachedBotDetail(
  nodeId: string | null,
  botId: string,
  updater: (prev: BotDetailDto) => BotDetailDto,
): void {
  const prev = getCachedBotDetail(nodeId, botId);
  if (!prev) return;
  setCachedBotDetail(nodeId, botId, updater(prev));
}

export function evictCachedBotDetail(nodeId: string | null, botId: string): void {
  cache.delete(botDetailCacheKey(nodeId, botId));
}

export function clearBotDetailCache(): void {
  cache.clear();
}
