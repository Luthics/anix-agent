import type { GlobalMeshNode } from '../types';

const LIGHT_OS_SET = new Set([
  'espidf',
  'freertos',
  'zephyr',
  'embassy',
  'wasm',
  'mcu',
  'iot',
  'rtos',
]);

/**
 * Returns true when a Hive node is a lightweight / IoT / capability-only node
 * (no desktop `workbench-host`), which should open in `LightNodeWorkspace`
 * instead of desktop Workbench HTTP/WS proxy.
 */
export function isLightNode(node: GlobalMeshNode | null | undefined): boolean {
  if (!node || node.is_local || node.kind !== 'gateway') return false;
  if (node.workbench_available === true) return false;
  if (
    node.capabilities.some(
      (c) => c === 'spawn.agent' || c.startsWith('spawn.') || c.startsWith('exec.'),
    )
  ) {
    return false;
  }
  if (node.workbench_available === false) return true;
  const os = (node.os ?? node.labels?.os ?? '').toLowerCase();
  if (LIGHT_OS_SET.has(os)) return true;
  const rt = (node.labels?.runtime ?? '').toLowerCase();
  if (
    rt.includes('esp32') ||
    rt.includes('iot') ||
    rt.includes('mcu') ||
    rt.includes('light')
  ) {
    return true;
  }
  const kind = (node.labels?.node_kind ?? node.labels?.kind ?? '').toLowerCase();
  if (kind === 'iot' || kind === 'light' || kind === 'edge' || kind === 'device') {
    return true;
  }
  return node.capabilities.some(
    (c) => c === `describe.${node.id}` || c === `tool.${node.id}`,
  );
}
