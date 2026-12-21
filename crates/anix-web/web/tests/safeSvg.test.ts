import { describe, expect, test } from 'bun:test';
import { evalExpr, evaluateDocumentVars, parseLiveUi } from '../src/lib/liveUi';
import { parseDataSetActions, parseSafeSvg, type SafeSvgElement } from '../src/lib/safeSvg';

function collectTags(el: SafeSvgElement, out: string[] = []): string[] {
  out.push(el.tag);
  for (const ch of el.children) {
    if (ch.kind === 'element') collectTags(ch, out);
  }
  return out;
}

function collectAllAttrs(el: SafeSvgElement, out: Array<[string, string]> = []): Array<[string, string]> {
  for (const [k, v] of Object.entries(el.attrs)) out.push([k, v]);
  for (const ch of el.children) {
    if (ch.kind === 'element') collectAllAttrs(ch, out);
  }
  return out;
}

describe('parseSafeSvg security & vector fidelity', () => {
  test('preserves gradients, filters, paths, and namespaces local IDs + url(#id) references', () => {
    const raw = `
      <svg viewBox="0 0 320 200">
        <defs>
          <linearGradient id="metal" x1="0" y1="0" x2="1" y2="0">
            <stop offset="0%" stop-color="#64748b"/>
            <stop offset="50%" stop-color="#f8fafc"/>
            <stop offset="100%" stop-color="#475569"/>
          </linearGradient>
          <filter id="drop">
            <feDropShadow dx="0" dy="4" stdDeviation="6" flood-color="#000000" flood-opacity="0.45"/>
          </filter>
        </defs>
        <g data-set="focus=wing; wing=toggle" data-tip="Rear Wing" data-active="true">
          <rect x="10" y="10" width="100" height="40" rx="6" fill="url(#metal)" filter="url(#drop)"/>
          <path d="M 20 30 L 80 30 Z" stroke="#ffffff" stroke-width="1.5"/>
          <text x="60" y="34" font-style="italic" font-weight="700">SPORT</text>
        </g>
      </svg>
    `;

    const svg = parseSafeSvg(raw, 'ns1');
    expect(svg).not.toBeNull();
    const tags = collectTags(svg!);
    expect(tags).toEqual([
      'svg',
      'defs',
      'linearGradient',
      'stop',
      'stop',
      'stop',
      'filter',
      'feDropShadow',
      'g',
      'rect',
      'path',
      'text',
    ]);

    const attrs = collectAllAttrs(svg!);
    expect(attrs).toContainEqual(['id', 'ns1_metal']);
    expect(attrs).toContainEqual(['id', 'ns1_drop']);
    expect(attrs).toContainEqual(['fill', 'url(#ns1_metal)']);
    expect(attrs).toContainEqual(['filter', 'url(#ns1_drop)']);

    const group = svg!.children.find((c) => c.kind === 'element' && c.tag === 'g') as SafeSvgElement;
    expect(group.dataSet).toBe('focus=wing; wing=toggle');
    expect(group.dataTip).toBe('Rear Wing');
    expect(group.dataActive).toBe(true);
  });

  test('strips scripts, foreignObject, event handlers, style tags, and external/javascript URLs', () => {
    const hostile = `
      <svg viewBox="0 0 100 100" onload="alert(1)">
        <script>alert("xss")</script>
        <style>body { background: red; }</style>
        <foreignObject width="100" height="100"><div>injected</div></foreignObject>
        <image href="https://evil.example/tracker.png" width="10" height="10"/>
        <a href="javascript:alert(2)"><rect x="0" y="0" width="50" height="50"/></a>
        <rect
          x="5"
          y="5"
          width="40"
          height="40"
          onclick="alert(3)"
          fill="url(https://evil.example/a.svg#x)"
          filter="url(javascript:alert(4))"
          style="background: url(https://evil.example/x); font-style: italic"
        />
        <use href="https://evil.example/sprite.svg#icon"/>
        <path d="M 0 0 L 10 10; alert(5)" stroke="#fff"/>
      </svg>
    `;

    const svg = parseSafeSvg(hostile, 'sec');
    expect(svg).not.toBeNull();
    const tags = collectTags(svg!);
    expect(tags).not.toContain('script');
    expect(tags).not.toContain('style');
    expect(tags).not.toContain('foreignObject');
    expect(tags).not.toContain('image');
    expect(tags).not.toContain('a');

    const attrs = collectAllAttrs(svg!);
    for (const [k, v] of attrs) {
      expect(k.toLowerCase().startsWith('on')).toBe(false);
      expect(v.toLowerCase()).not.toContain('javascript:');
      expect(v.toLowerCase()).not.toContain('evil.example');
    }

    const rect = svg!.children.find((c) => c.kind === 'element' && c.tag === 'rect') as SafeSvgElement;
    expect(rect.attrs.fill).toBeUndefined();
    expect(rect.attrs.filter).toBeUndefined();
    expect(rect.style).toEqual({ fontStyle: 'italic' });

    const path = svg!.children.find((c) => c.kind === 'element' && c.tag === 'path') as SafeSvgElement;
    expect(path.attrs.d).toBeUndefined();
  });

  test('tolerates truncated streaming SVG cleanly without crashing', () => {
    const partial = '<svg viewBox="0 0 200 100"><rect x="10" y="10" width="50" height="30" fill="#334155"/><path d="M 0 0 L 20';
    const svg = parseSafeSvg(partial, 'st');
    expect(svg).not.toBeNull();
    expect(collectTags(svg!)).toEqual(['svg', 'rect']);
  });
});

describe('parseDataSetActions', () => {
  test('parses semicolon pairs, toggle booleans, numbers, and JSON objects safely', () => {
    const env = { wing: false, sport: true };
    expect(parseDataSetActions('focus=wing; wing=toggle; count=3', env)).toEqual([
      ['focus', 'wing'],
      ['wing', true],
      ['count', 3],
    ]);
    expect(parseDataSetActions('{"focus":"sport","sport":"toggle","__proto__":"bad"}', env)).toEqual([
      ['focus', 'sport'],
      ['sport', false],
    ]);
  });

  test('end-to-end DSL backtick multiline Svg with #hex colors and {$var} reactive interpolation', () => {
    const dsl = `
      $focus = "wing"
      $wing = false
      root = Svg(\`
        <svg viewBox="0 0 240 160">
          <defs>
            <linearGradient id="trim" x1="0" y1="0" x2="1" y2="0">
              <stop offset="0%" stop-color="#94a3b8"/>
              <stop offset="100%" stop-color="#e2e8f0"/>
            </linearGradient>
          </defs>
          <g data-set="focus=wing; wing=toggle">
            <rect x="20" y="20" width="80" height="40" rx="6" fill="url(#trim)" stroke="{$focus == 'wing' ? '#f59e0b' : '#334155'}"/>
          </g>
        </svg>
      \`, bg="dots")
    `;
    const doc = parseLiveUi(dsl, false);
    expect(doc.errors).toEqual([]);
    const env = evaluateDocumentVars(doc, {});
    const rootNode = doc.nodes.get('root');
    expect(rootNode?.kind).toBe('call');
    if (rootNode?.kind === 'call') {
      const evaluatedSvg = String(evalExpr(rootNode.args[0].value, env));
      const parsed = parseSafeSvg(evaluatedSvg, 'e2e');
      expect(parsed).not.toBeNull();
      const g = parsed!.children.find((c) => c.kind === 'element' && c.tag === 'g') as SafeSvgElement;
      const rect = g.children[0] as SafeSvgElement;
      expect(rect.attrs.fill).toBe('url(#e2e_trim)');
      expect(rect.attrs.stroke).toBe('#f59e0b');
    }
  });
});
