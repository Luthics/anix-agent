import { expect, test } from 'bun:test';
import { allowAutoQuery, chatStorageKey, hasDeviceTools, isDevice } from '../src/lib/deviceTools';
import { isLightNode } from '../src/lib/lightNode';

const node = { id: 'peer', kind: 'gateway', capabilities: ['tool.peer', 'describe.peer'] };
const query = { kind: 'query', name: 'clipboard_read' };
const response = {
  schema: { kind: 'iot', os: 'espidf' },
  chat_scope: { cluster_fp: 'alpha', caller: 'admin' },
};

test('mobile hints require explicit opt-in, even when topology and schema disagree', () => {
  expect(isDevice(node, { kind: 'device' })).toBe(true);
  expect(isDevice({ ...node, labels: { node_kind: 'mobile' } }, response.schema)).toBe(true);
  expect(isDevice(node, { os: 'Android' })).toBe(true);
  expect(isDevice({ ...node, capabilities: ['android'] })).toBe(true);
  expect(isDevice({ ...node, node_kind: 'device' })).toBe(true);
  expect(allowAutoQuery(query, true)).toBe(false);
  expect(allowAutoQuery({ ...query, auto_query: true }, true)).toBe(true);
  expect(allowAutoQuery({ ...query, safety: { auto_query: true } }, true)).toBe(true);
  expect(allowAutoQuery({ ...query, name: 'session_history', auto_query: true }, true)).toBe(false);
  expect(allowAutoQuery({ ...query, name: 'session_history ', auto_query: true }, true)).toBe(false);
  expect(allowAutoQuery({ ...query, kind: 'action', auto_query: true }, true)).toBe(false);
});

test('legacy ESP queries remain automatic and chat keys isolate cluster and caller', () => {
  expect(isDevice(node, response.schema)).toBe(false);
  expect(allowAutoQuery({ kind: 'query', name: 'device_info' }, false)).toBe(true);
  const key = chatStorageKey(node, response);
  expect(key).toBe('anix.lightChat.alpha.admin.peer');
  for (const change of [{ caller: 'worker' }, { cluster_fp: 'beta' }]) {
    expect(chatStorageKey(node, { ...response, chat_scope: { ...response.chat_scope, ...change } })).not.toBe(key);
  }
  expect(chatStorageKey(node, null)).toBeNull();
  expect(chatStorageKey(node, { ...response, chat_scope: null })).toBeNull();
  expect(chatStorageKey(node, { ...response, schema: { kind: 'device' } })).toBeNull();
  expect(chatStorageKey({ ...node, os: 'android' }, response)).toBeNull();
});

test('only a Workbench with both exact capabilities gets the extra tab', () => {
  const workbench = { ...node, workbench_available: true };
  expect(isLightNode(node)).toBe(true);
  expect(isLightNode(workbench)).toBe(false);
  expect(hasDeviceTools(node)).toBe(false);
  expect(hasDeviceTools(workbench)).toBe(true);
  expect(hasDeviceTools({ ...workbench, capabilities: ['tool.other', 'describe.peer'] })).toBe(false);
});

test('the shared cards surface telemetry, notification fields and explicit private reads', async () => {
  const { renderToStaticMarkup } = await import('react-dom/server');
  const { createElement } = await import('react');
  const { DeviceToolCards } = await import('../src/components/DeviceToolCards');
  const markup = renderToStaticMarkup(createElement(DeviceToolCards, {
    nodeId: 'phone', device: true, online: true, onToast: () => {},
    actions: [
      query,
      { kind: 'action', name: 'notify_owner', parameters: {
        properties: { body: { type: 'string' }, severity: { enum: ['info', 'warn'] } },
        required: ['body'],
      } },
      { kind: 'query', name: 'device_info', safety: { auto_query: true } },
    ],
  }));
  expect(markup.indexOf('device_info')).toBeLessThan(markup.indexOf('notify_owner'));
  expect(markup).toContain('body *');
  expect(markup).toContain('<option value="warn">');
  expect(markup.match(/Auto refresh telemetry/g)).toHaveLength(1);
  expect(markup.split('clipboard_read')[1]).toContain('Read');
});
