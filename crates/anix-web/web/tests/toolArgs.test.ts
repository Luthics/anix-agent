import { describe, expect, test } from 'bun:test';
import { parseStructuredArgs } from '../src/lib/toolArgs';

describe('parseStructuredArgs', () => {
  test('flattens nested MCP arguments without dropping values or collapsing to key names', () => {
    const raw = JSON.stringify({
      server: 'cua_repl',
      tool: 'js',
      arguments: {
        title: '确认放大后的画布范围',
        code: 'const app = await cua.getApp("SlayTheSpire2");\nawait g.getAXStateAndScreenshot();',
      },
    });
    const res = parseStructuredArgs(raw);
    expect(res).not.toBeNull();
    expect(res!.chips).toEqual([
      { key: 'server', label: 'server: cua_repl' },
      { key: 'tool', label: 'tool: js' },
      { key: 'arguments.title', label: 'arguments.title: 确认放大后的画布范围' },
    ]);
    expect(res!.blocks).toEqual([
      {
        key: 'arguments.code',
        text: 'const app = await cua.getApp("SlayTheSpire2");\nawait g.getAXStateAndScreenshot();',
      },
    ]);
  });

  test('keeps short single-line nested values fully visible in chips', () => {
    const raw = JSON.stringify({
      server: 'cua_repl',
      tool: 'js',
      arguments: {
        code: 'await g.getAXStateAndScreenshot()',
        title: '确认放大后的画布范围',
      },
    });
    const res = parseStructuredArgs(raw);
    expect(res).not.toBeNull();
    expect(res!.chips.map((c) => c.label)).toEqual([
      'server: cua_repl',
      'tool: js',
      'arguments.code: await g.getAXStateAndScreenshot()',
      'arguments.title: 确认放大后的画布范围',
    ]);
    expect(res!.blocks).toEqual([]);
  });

  test('returns null for non-JSON or empty objects so raw pre fallback applies', () => {
    expect(parseStructuredArgs('plain text args')).toBeNull();
    expect(parseStructuredArgs('{}')).toBeNull();
    expect(parseStructuredArgs('[1, 2, 3]')).toBeNull();
  });
});
