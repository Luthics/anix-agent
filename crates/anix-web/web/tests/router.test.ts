import { describe, expect, test } from 'bun:test';
import { formatAppRoute, parseAppRoute, type AppRoute } from '../src/lib/router';

describe('parseAppRoute & formatAppRoute', () => {
  test('parses root and local/remote chat session routes', () => {
    expect(parseAppRoute('/')).toEqual({ view: 'chat', nodeId: null, sessionId: null });
    expect(parseAppRoute('/s/s-abc123')).toEqual({
      view: 'chat',
      nodeId: null,
      sessionId: 's-abc123',
    });
    expect(parseAppRoute('/nodes/laptop-1')).toEqual({
      view: 'chat',
      nodeId: 'laptop-1',
      sessionId: null,
    });
    expect(parseAppRoute('/nodes/laptop-1/s/s-999')).toEqual({
      view: 'chat',
      nodeId: 'laptop-1',
      sessionId: 's-999',
    });
  });

  test('parses hive, usage, iot, and legacy #/hive hash routes', () => {
    expect(parseAppRoute('/bots')).toEqual({ view: 'bots', nodeId: null, botId: null });
    expect(parseAppRoute('/bots/ops-watchdog')).toEqual({
      view: 'bots',
      nodeId: null,
      botId: 'ops-watchdog',
    });
    expect(parseAppRoute('/nodes/cdn-01/bots')).toEqual({
      view: 'bots',
      nodeId: 'cdn-01',
      botId: null,
    });
    expect(parseAppRoute('/nodes/cdn-01/bots/ops-watchdog')).toEqual({
      view: 'bots',
      nodeId: 'cdn-01',
      botId: 'ops-watchdog',
    });
    expect(parseAppRoute('/schedules')).toEqual({ view: 'schedules', scheduleNodeId: null });
    expect(parseAppRoute('/schedules/debian-dev')).toEqual({
      view: 'schedules',
      scheduleNodeId: 'debian-dev',
    });
    expect(parseAppRoute('/triggers')).toEqual({ view: 'schedules', scheduleNodeId: null });
    expect(parseAppRoute('/hive')).toEqual({ view: 'hive', selectedHiveNodeId: null });
    expect(parseAppRoute('/hive/cdn-01')).toEqual({
      view: 'hive',
      selectedHiveNodeId: 'cdn-01',
    });
    expect(parseAppRoute('/', '#/hive')).toEqual({ view: 'hive', selectedHiveNodeId: null });
    expect(parseAppRoute('/s/ignored', '#/hive/vm-0-2-centos/extra')).toEqual({
      view: 'hive',
      selectedHiveNodeId: 'vm-0-2-centos',
    });
    expect(parseAppRoute('/usage')).toEqual({ view: 'usage', usageNodeId: null });
    expect(parseAppRoute('/usage/mac-pro')).toEqual({
      view: 'usage',
      usageNodeId: 'mac-pro',
    });
    expect(parseAppRoute('/workflows')).toEqual({ view: 'workflows', workflowRunId: null });
    expect(parseAppRoute('/workflows/wfr-3a9b')).toEqual({
      view: 'workflows',
      workflowRunId: 'wfr-3a9b',
    });
    expect(parseAppRoute('/tasks')).toEqual({ view: 'tasks', tasksNodeId: null });
    expect(parseAppRoute('/tasks/luthics-yii')).toEqual({
      view: 'tasks',
      tasksNodeId: 'luthics-yii',
    });
    expect(parseAppRoute('/p/tech-tree')).toEqual({
      view: 'plugin',
      pluginId: 'tech-tree',
      menuId: null,
      subpath: null,
    });
    expect(parseAppRoute('/p/eidren/im')).toEqual({
      view: 'plugin',
      pluginId: 'eidren',
      menuId: 'im',
      subpath: null,
    });
    expect(parseAppRoute('/p/eidren/tickets/T-42/comments')).toEqual({
      view: 'plugin',
      pluginId: 'eidren',
      menuId: 'tickets',
      subpath: 'T-42/comments',
    });
    expect(parseAppRoute('/iot/esp32-s3-desk')).toEqual({
      view: 'iot',
      lightNodeId: 'esp32-s3-desk',
    });
  });

  test('round-trips every route variant including URL-encoded IDs', () => {
    const routes: AppRoute[] = [
      { view: 'chat', nodeId: null, sessionId: null },
      { view: 'chat', nodeId: null, sessionId: 's-local-1' },
      { view: 'chat', nodeId: 'node with space', sessionId: null },
      { view: 'chat', nodeId: 'node/a', sessionId: 's-1' },
      { view: 'bots', nodeId: null, botId: null },
      { view: 'bots', nodeId: null, botId: 'ops-watchdog' },
      { view: 'bots', nodeId: 'cdn-01', botId: null },
      { view: 'bots', nodeId: 'cdn-01', botId: 'ops-watchdog' },
      { view: 'schedules', scheduleNodeId: null },
      { view: 'schedules', scheduleNodeId: 'debian-dev' },
      { view: 'hive', selectedHiveNodeId: null },
      { view: 'hive', selectedHiveNodeId: 'cdn-01' },
      { view: 'usage', usageNodeId: null },
      { view: 'usage', usageNodeId: 'luthics-yii' },
      { view: 'plugin', pluginId: 'tech-tree', menuId: null, subpath: null },
      { view: 'plugin', pluginId: 'eidren', menuId: 'im', subpath: null },
      { view: 'plugin', pluginId: 'eidren', menuId: 'tickets', subpath: 'T-42/review' },
      { view: 'workflows', workflowRunId: null },
      { view: 'workflows', workflowRunId: 'wfr-abc123' },
      { view: 'tasks', tasksNodeId: null },
      { view: 'tasks', tasksNodeId: 'luthics-yii' },
      { view: 'iot', lightNodeId: 'esp32-lamp#1' },
    ];
    for (const r of routes) {
      const formatted = formatAppRoute(r);
      expect(parseAppRoute(formatted)).toEqual(r);
    }
  });

  test('falls back safely on malformed percent-encoding and incomplete paths', () => {
    expect(parseAppRoute('/s/%E0%A4%A')).toEqual({
      view: 'chat',
      nodeId: null,
      sessionId: '%E0%A4%A',
    });
    expect(parseAppRoute('/iot')).toEqual({ view: 'chat', nodeId: null, sessionId: null });
    expect(parseAppRoute('/nodes')).toEqual({ view: 'chat', nodeId: null, sessionId: null });
    expect(parseAppRoute('/unknown/foo/bar')).toEqual({
      view: 'chat',
      nodeId: null,
      sessionId: null,
    });
  });
});
