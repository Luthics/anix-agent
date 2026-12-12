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
  return (
    hints.some(h => h && /(^|[^a-z])(device|mobile|android|ios|ipados)([^a-z]|$)/i.test(h)) ||
    /^(android|ios|mobile)[-_]/i.test(node.id) ||
    node.capabilities.some(cap => /^android(\.|$)/i.test(cap))
  );
}

export function allowAutoQuery(action: NodeCapabilityActionDto, device: boolean): boolean {
  if (action.kind !== 'query') return false;
  if (device && action.name.trim() === 'session_history') return false;
  const flags = [action.auto_query, action.safety?.auto_query];
  return !flags.includes(false) && (!device || flags.includes(true));
}

// Never look up an unscoped key, including while describe is pending.
export function chatStorageKey(node: GlobalMeshNode, response: HiveNodeDescribeResponseDto | null) {
  const scope = response?.chat_scope;
  if (!scope?.cluster_fp || !scope.caller || response?.describe_error || isDevice(node, response?.schema)) {
    return null;
  }
  return `anix.lightChat.${scope.cluster_fp}.${scope.caller}.${node.id}`;
}
