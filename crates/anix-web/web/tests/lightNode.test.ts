import { describe, expect, test } from 'bun:test';
import {
  filterUserCapabilities,
  isLightNode,
  isOnlineWorkbenchGateway,
} from '../src/lib/lightNode';
import type { GlobalMeshNode } from '../src/types';

function node(overrides: Partial<GlobalMeshNode> = {}): GlobalMeshNode {
  return {
    id: 'node-1',
    kind: 'gateway',
    is_local: false,
    online: true,
    capabilities: [],
    labels: {},
    ...overrides,
  };
}

describe('lightNode.ts classification & capability filtering', () => {
  test('isLightNode classifies IoT/MCU nodes accurately while protecting desktop workbenches', () => {
    expect(isLightNode(null)).toBe(false);
    expect(isLightNode(node({ is_local: true, workbench_available: false }))).toBe(false);
    expect(isLightNode(node({ kind: 'agent', workbench_available: false }))).toBe(false);
    expect(isLightNode(node({ workbench_available: true, os: 'espidf' }))).toBe(false);
    expect(
      isLightNode(node({ capabilities: ['spawn.agent'], workbench_available: false })),
    ).toBe(false);
    expect(isLightNode(node({ capabilities: ['exec.shell'], os: 'iot' }))).toBe(false);

    expect(isLightNode(node({ workbench_available: false }))).toBe(true);
    for (const os of ['espidf', 'freertos', 'zephyr', 'embassy', 'wasm', 'mcu', 'iot', 'rtos']) {
      expect(isLightNode(node({ os }))).toBe(true);
    }
    expect(isLightNode(node({ labels: { runtime: 'esp32-s3' } }))).toBe(true);
    expect(isLightNode(node({ labels: { node_kind: 'edge' } }))).toBe(true);
    expect(isLightNode(node({ id: 'lamp', capabilities: ['describe.lamp'] }))).toBe(true);
    expect(isLightNode(node({ id: 'lamp', capabilities: ['tool.lamp'] }))).toBe(true);
    expect(isLightNode(node({ os: 'linux', capabilities: ['code.review'] }))).toBe(false);
  });

  test('isOnlineWorkbenchGateway enforces online + workbench_available + non-light', () => {
    expect(isOnlineWorkbenchGateway(node({ os: 'linux', online: true }))).toBe(true);
    expect(isOnlineWorkbenchGateway(node({ os: 'linux', online: false }))).toBe(false);
    expect(isOnlineWorkbenchGateway(node({ os: 'espidf', online: true }))).toBe(false);
    expect(
      isOnlineWorkbenchGateway(node({ os: 'linux', online: true, workbench_available: false })),
    ).toBe(false);
    expect(isOnlineWorkbenchGateway(null)).toBe(false);
  });

  test('filterUserCapabilities strips internal RPC prefixes and optional notify prefix', () => {
    const caps = [
      'ping.n1',
      'describe.n1',
      'tool.n1',
      'spawn.agent',
      'exec.n1',
      'notify.n1',
      'code.review',
      'gpu.cuda',
    ];
    expect(filterUserCapabilities(caps)).toEqual(['notify.n1', 'code.review', 'gpu.cuda']);
    expect(filterUserCapabilities(caps, { hideNotify: true })).toEqual([
      'code.review',
      'gpu.cuda',
    ]);
    expect(filterUserCapabilities(undefined)).toEqual([]);
  });
});
