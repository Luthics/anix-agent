import { expect, test } from 'bun:test';
import { allowAutoQuery, chatStorageKey, hasDeviceTools, isDevice, pruneChatStorage } from '../src/lib/deviceTools';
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
  expect(allowAutoQuery({ ...query, auto_query: true }, true)).toBe(false);
  expect(allowAutoQuery({ ...query, safety: { auto_query: true } }, true)).toBe(false);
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

test('safety vetoes apply to flat, nested and conflicting hints even for opt-in telemetry', () => {
  const info = { kind: 'query', name: 'device_info', auto_query: true };
  for (const device of [true, false]) {
    for (const flag of [{ sensitivity: 'high' }, { sensitivity: 'sensitive' }, { approval: 'prompt_owner' },
      { approval: 'prompt' }, { requires_presence: true }, { side_effect: true }, { background_allowed: false }, { auto_query: false }]) {
      expect(allowAutoQuery({ ...info, safety: flag }, device)).toBe(false);
      expect(allowAutoQuery({ ...info, ...flag, safety: { auto_query: true, sensitivity: 'low', approval: 'allow' } }, device)).toBe(false);
    }
    for (const name of ['session_history', 'clipboard_read', ' clipboard_read ', 'custom']) {
      expect(allowAutoQuery({ ...info, name }, device)).toBe(false);
    }
  }
  for (const schema of [{ os: 'linux' }, { kind: 'phone' }, { os: 'iphoneos' }, {}]) {
    expect(isDevice(node, schema)).toBe(true);
    expect(chatStorageKey(node, { ...response, schema })).toBeNull();
    expect(allowAutoQuery({ ...info, auto_query: undefined }, isDevice(node, schema))).toBe(false);
  }
});

test('purges legacy and private chats and caps scoped entries by recency', () => {
  const data = new Map<string,string>();
  const storage = {
    get length() { return data.size; },
    key: (i: number) => [...data.keys()][i] ?? null,
    getItem: (k: string) => data.get(k) ?? null,
    setItem: (k: string,v: string) => data.set(k,v),
    removeItem: (k: string) => data.delete(k),
  };
  const key = (id: string) => chatStorageKey({ ...node, id }, { ...response,
    chat_scope: {cluster_fp:'a'.repeat(64), caller:'b'.repeat(64)} });
  data.set('unrelated', 'untouched');
  data.set('anix.lightChatRecency', '["unrelated"]');
  data.set('anix.lightChat.phone.with.dots', 'old chat');
  data.set(key('phone.with.dots'), 'private');
  pruneChatStorage(storage, null, 'phone.with.dots');
  expect(data.size).toBe(2);
  for (let i=0; i<12; i++) {
    pruneChatStorage(storage, key(String(i)));
    data.set(key(String(i)), 'chat');
  }
  pruneChatStorage(storage, key('0'));
  pruneChatStorage(storage, key('new'));
  data.set(key('new'), 'new chat');
  expect(data.get(key('0'))).toBe('chat');
  expect(data.has(key('1'))).toBe(false);
  expect(data.size).toBe(14);
  expect(data.get('unrelated')).toBe('untouched');
});
