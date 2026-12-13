import { describe, expect, test } from 'bun:test';
import { resolveMarkdownImageSrc } from '../src/lib/markdown';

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
