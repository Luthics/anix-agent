import { describe, expect, test } from 'bun:test';
import {
  highlightCodeHtml,
  isBlockArtCode,
  parseLocalFileHref,
  preprocessFootnotes,
  renderUnicodeQrSvg,
} from '../src/lib/markdown';

describe('markdown.ts pure helpers', () => {
  test('parseLocalFileHref resolves file://, Unix, Windows, and line ranges while rejecting web URLs', () => {
    expect(parseLocalFileHref('file:///Users/me/src/app.ts#L10-L25')).toEqual({
      path: '/Users/me/src/app.ts',
      lineStart: 10,
      lineEnd: 25,
    });
    expect(parseLocalFileHref('file://localhost/tmp/my%20file.rs#L42')).toEqual({
      path: '/tmp/my file.rs',
      lineStart: 42,
      lineEnd: undefined,
    });
    expect(parseLocalFileHref('file:///C:/Users/dev/main.rs#L7')).toEqual({
      path: 'C:/Users/dev/main.rs',
      lineStart: 7,
      lineEnd: undefined,
    });
    expect(parseLocalFileHref('/Users/me/app.rs:120:4')).toEqual({
      path: '/Users/me/app.rs',
      lineStart: 120,
      lineEnd: undefined,
    });
    expect(parseLocalFileHref('C:\\Users\\dev\\a.ts:5-12')).toEqual({
      path: 'C:\\Users\\dev\\a.ts',
      lineStart: 5,
      lineEnd: 12,
    });
    expect(parseLocalFileHref('https://example.com/a.rs#L1')).toBeNull();
    expect(parseLocalFileHref('javascript:alert(1)')).toBeNull();
    expect(parseLocalFileHref('relative/path.ts')).toBeNull();
  });

  test('highlightCodeHtml highlights registered aliases and safely escapes unknown languages', () => {
    const tsHtml = highlightCodeHtml('const x: number = 1;', 'ts');
    expect(tsHtml).toContain('hljs-keyword');
    const escaped = highlightCodeHtml('<script>alert("x")</script>', 'nonexistent-lang');
    expect(escaped).toBe('&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;');
  });

  test('preprocessFootnotes resolves references and ignores definitions inside fenced code blocks', () => {
    const md = [
      'Claim one[^a] and claim two[^b].',
      '```md',
      '[^a]: ignored inside fence',
      '```',
      '[^a]: First note',
      '[^b]: Second note',
    ].join('\n');
    const { body, footnotesHtml } = preprocessFootnotes(md);
    expect(body).toContain('class="dsw-fn-ref"');
    expect(body).toContain('[1]');
    expect(body).toContain('[2]');
    expect(body).toContain('[^a]: ignored inside fence');
    expect(footnotesHtml).toContain('First note');
    expect(footnotesHtml).toContain('Second note');
    expect(footnotesHtml).not.toContain('ignored inside fence');
  });

  test('isBlockArtCode and renderUnicodeQrSvg detect block art and convert half-block QR to SVG', () => {
    const qrRow = '█ ▀▄█ ▀▄█ ▀▄█ ▀▄█ ▀▄█ ▀▄█';
    const qrText = Array.from({ length: 12 }, () => qrRow).join('\n');
    expect(isBlockArtCode(qrText)).toBe(true);
    expect(isBlockArtCode('fn main() {\n  println!("hi");\n}\n')).toBe(false);

    const svg = renderUnicodeQrSvg(qrText);
    expect(svg).not.toBeNull();
    expect(svg).toContain('<svg ');
    expect(svg).toContain('<rect ');
    expect(renderUnicodeQrSvg('too short\n██')).toBeNull();
  });
});
