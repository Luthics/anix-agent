import type { HiveNodeDescribeResponseDto, NodeCapabilityActionDto, NodeDescribeSchemaDto } from '../api';
import type { GlobalMeshNode } from '../types';

export function hasDeviceTools(node?: GlobalMeshNode): node is GlobalMeshNode {
  return node?.workbench_available === true &&
    node.capabilities.includes(`describe.${node.id}`) &&
    node.capabilities.includes(`tool.${node.id}`);
}

export function isDevice(node: GlobalMeshNode, schema?: NodeDescribeSchemaDto): boolean {
  const hints = [node.node_kind, node.os, schema?.os, schema?.kind, schema?.runtime];
  for (const labels of [node.labels, schema?.labels]) {
    hints.push(labels?.node_kind, labels?.kind, labels?.os, labels?.runtime);
  }
  // Only known ESP firmware gets legacy telemetry and local chat caching.
  return (
    !hints.some(h => h && /^(espidf|esp-idf|anix-esp32-hive)$/i.test(h)) ||
    hints.some(h => h && /(^|[^a-z])(device|mobile|android|ios|ipados|phone|iphoneos|darwin)([^a-z]|$)/i.test(h)) ||
    /^(android|ios|mobile)[-_]/i.test(node.id) ||
    node.capabilities.some(cap => /^android(\.|$)/i.test(cap))
  );
}

export function allowAutoQuery(action: NodeCapabilityActionDto, device: boolean): boolean {
  if (action.kind !== 'query' || action.name !== 'device_info' || action.ui?.confirm) return false;
  // Flat and Android metadata are independent vetoes, even when they disagree.
  for (const meta of [action, action.safety]) {
    if (!meta) continue;
    if (meta.auto_query === false || meta.background_allowed === false || meta.side_effect || meta.requires_presence ||
        (meta.sensitivity !== undefined && meta.sensitivity !== 'low') ||
        (meta.approval !== undefined && meta.approval !== 'allow')) return false;
  }
  return !device || action.auto_query === true || action.safety?.auto_query === true;
}

// Never look up an unscoped key, including while describe is pending.
export function chatStorageKey(node: GlobalMeshNode, response: HiveNodeDescribeResponseDto | null) {
  const scope = response?.chat_scope;
  if (!scope?.cluster_fp || !scope.caller || response?.describe_error || isDevice(node, response?.schema)) {
    return null;
  }
  return `anix.lightChat.${scope.cluster_fp}.${scope.caller}.${node.id}`;
}

const CHAT_PREFIX = 'anix.lightChat.';
const RECENCY = 'anix.lightChatRecency';
const MAX_SCOPES = 12;

// Both scope components are SHA-256 hex. Node IDs may themselves contain dots.
// Only ever remove keys in the chat namespace, never keys supplied by the index.
export function pruneChatStorage(storage: Storage, active: string | null, privateNode?: string) {
  const scoped = new Set<string>();
  for (let i = storage.length - 1; i >= 0; i--) {
    const key = storage.key(i);
    if (!key?.startsWith(CHAT_PREFIX)) continue;
    const match = /^[0-9a-f]{64}\.[0-9a-f]{64}\.(.+)$/.exec(key.slice(CHAT_PREFIX.length));
    if (!match || match[1] === privateNode) storage.removeItem(key);
    else scoped.add(key);
  }
  let previous: unknown;
  try {
    previous = JSON.parse(storage.getItem(RECENCY) ?? '[]');
  } catch {
    // Rebuild a corrupt index from the remaining scoped keys.
  }
  const ordered = new Set<string>();
  if (active) ordered.add(active);
  if (Array.isArray(previous)) {
    for (const key of previous) if (scoped.has(key)) ordered.add(key);
  }
  for (const key of scoped) ordered.add(key);
  const keys = [...ordered];
  for (const key of keys.slice(MAX_SCOPES)) storage.removeItem(key);
  storage.setItem(RECENCY, JSON.stringify(keys.slice(0, MAX_SCOPES)));
}
