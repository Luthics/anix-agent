import { describe, expect, test } from 'bun:test';
import { resolveMarkdownImageSrc } from '../src/lib/markdown';
import {
  extractToolImagePaths,
  isBoilerplateImageReadOutput,
  isInlineImagePath,
} from '../src/lib/toolArgs';
import { toolCategoryOf } from '../src/lib/transcriptProjection';
import type { TimelineItem } from '../src/types';

describe('resolveMarkdownImageSrc', () => {
  test('routes relative workspace image paths through authenticated /api/file with node and session', () => {
    const url = resolveMarkdownImageSrc('.playwright-cli/page-2026-12-13T12-13-47-651Z.png', {
      nodeId: 'luthics-yii',
      sessionId: 's-7eede0b7e3',
    });
    expect(url).toBe(
      '/api/nodes/luthics-yii/api/file?path=.playwright-cli%2Fpage-2026-12-13T12-13-47-651Z.png&raw=true&session_id=s-7eede0b7e3',
    );
  });

  test('resolves local Unix, Windows, and percent-encoded file:// image paths', () => {
    expect(
      resolveMarkdownImageSrc('/Users/wenl/chart.png', {
        nodeId: null,
        sessionId: 's-local',
      }),
    ).toBe('/api/file?path=%2FUsers%2Fwenl%2Fchart.png&raw=true&session_id=s-local');

    expect(
      resolveMarkdownImageSrc('file:///C:/Users/Luthics/%E8%BF%9B%E6%89%80.png', {
        nodeId: 'luthics-yii',
        sessionId: 's-win',
      }),
    ).toBe(
      '/api/nodes/luthics-yii/api/file?path=C%3A%2FUsers%2FLuthics%2F%E8%BF%9B%E6%89%80.png&raw=true&session_id=s-win',
    );
  });

  test('preserves web URLs, data:image URLs, and /api/media paths while rejecting unsafe schemes', () => {
    expect(resolveMarkdownImageSrc('https://example.com/a.png')).toBe('https://example.com/a.png');
    expect(resolveMarkdownImageSrc('data:image/png;base64,AAA=')).toBe(
      'data:image/png;base64,AAA=',
    );
    expect(resolveMarkdownImageSrc('/api/media/m-123', { nodeId: 'cdn-01' })).toBe(
      '/api/nodes/cdn-01/api/media/m-123',
    );
    expect(resolveMarkdownImageSrc('javascript:alert(1)')).toBe('');
  });
});

describe('extractToolImagePaths & tool image preview helpers', () => {
  test('extracts image path from read_file with binary image notice and upgrades category to read_image', () => {
    const item: Extract<TimelineItem, { kind: 'tool_call' }> = {
      kind: 'tool_call',
      id: 'tc-1',
      tool_call_id: 'call-1',
      worker_id: 'main',
      name: 'read_file',
      cmd: '/tmp/axen_landing_now.png',
      input: JSON.stringify({ Path: '/tmp/axen_landing_now.png' }),
      output: 'Showing binary file of type image/png',
      running: false,
      exit_code: 0,
      duration_ms: 52,
      meta: { category: 'read' },
    };

    const paths = extractToolImagePaths(item);
    expect(paths).toEqual(['/tmp/axen_landing_now.png']);
    expect(toolCategoryOf(item)).toBe('read_image');
    expect(isBoilerplateImageReadOutput(item.output)).toBe(true);
    expect(
      resolveMarkdownImageSrc(paths[0], { nodeId: 'cdn-01', sessionId: 's-123' }),
    ).toBe('/api/nodes/cdn-01/api/file?path=%2Ftmp%2Faxen_landing_now.png&raw=true&session_id=s-123');
  });

  test('supports relative, Windows, nested MCP args, and screenshot outputs while rejecting SVG/shell/failed calls', () => {
    expect(
      extractToolImagePaths({
        name: 'Read',
        input: JSON.stringify({ file_path: 'C:\\Users\\wenl\\shot.webp' }),
        meta: { category: 'read' },
      }),
    ).toEqual(['C:\\Users\\wenl\\shot.webp']);

    expect(
      extractToolImagePaths({
        name: 'mcp__playwright__browser_take_screenshot',
        input: JSON.stringify({ arguments: { filename: '.playwright-cli/home.avif' } }),
      }),
    ).toEqual(['.playwright-cli/home.avif']);

    expect(
      extractToolImagePaths({
        name: 'read_file',
        cmd: 'Read /tmp/diagram.svg',
        input: JSON.stringify({ Path: '/tmp/diagram.svg' }),
        output: 'Showing binary file of type image/svg+xml',
        meta: { category: 'read' },
      }),
    ).toEqual([]);

    expect(
      extractToolImagePaths({
        name: 'run_command',
        cmd: 'cp /tmp/a.png /tmp/b.png',
        meta: { category: 'commands' },
      }),
    ).toEqual([]);

    expect(
      extractToolImagePaths({
        name: 'read_file',
        cmd: '/tmp/missing.png',
        input: JSON.stringify({ Path: '/tmp/missing.png' }),
        exit_code: 1,
        meta: { category: 'read' },
      }),
    ).toEqual([]);

    expect(isInlineImagePath('/tmp/photo.jpeg')).toBe(true);
    expect(isInlineImagePath('/tmp/vector.svg')).toBe(false);
    expect(isBoilerplateImageReadOutput('Showing binary file of type image/png\nextra')).toBe(false);
  });
});
