import { describe, expect, test } from 'bun:test';
import {
  evalExpr,
  evaluateDocumentVars,
  extractBoundVarName,
  interpolateString,
  parseExpression,
  parseLiveUi,
  splitMessageSegments,
} from '../src/lib/liveUi';

describe('splitMessageSegments', () => {
  test('fast-path returns plain markdown unchanged', () => {
    const segs = splitMessageSegments('Hello **world**\n\nNo widgets here.');
    expect(segs).toEqual([{ kind: 'markdown', text: 'Hello **world**\n\nNo widgets here.' }]);
  });

  test('splits prose + closed :::ui block + trailing prose', () => {
    const msg = [
      'Here is an interactive calculator:',
      ':::ui',
      '$a = 10',
      'root = Metric("A", "{$a}")',
      ':::',
      'Adjust the slider above to explore.',
    ].join('\n');

    const segs = splitMessageSegments(msg);
    expect(segs).toHaveLength(3);
    expect(segs[0]).toEqual({ kind: 'markdown', text: 'Here is an interactive calculator:' });
    expect(segs[1]).toEqual({
      kind: 'ui',
      source: '$a = 10\nroot = Metric("A", "{$a}")',
      closed: true,
      blockIndex: 0,
    });
    expect(segs[2]).toEqual({ kind: 'markdown', text: 'Adjust the slider above to explore.' });
  });

  test('ignores :::ui inside fenced markdown code blocks', () => {
    const msg = [
      'Example syntax:',
      '```markdown',
      ':::ui',
      'root = Text("literal code")',
      ':::',
      '```',
      'End of example.',
    ].join('\n');

    const segs = splitMessageSegments(msg);
    expect(segs).toHaveLength(1);
    expect(segs[0].kind).toBe('markdown');
    expect(segs[0].kind === 'markdown' && segs[0].text).toContain(':::ui');
  });

  test('handles unclosed :::ui block during live streaming', () => {
    const msg = 'Intro\n:::ui\nroot = Stack([hdr])\nhdr = Heading("Streaming';
    const segs = splitMessageSegments(msg);
    expect(segs).toHaveLength(2);
    expect(segs[1]).toEqual({
      kind: 'ui',
      source: 'root = Stack([hdr])\nhdr = Heading("Streaming',
      closed: false,
      blockIndex: 0,
    });
  });
});

describe('parseLiveUi & streaming resilience', () => {
  test('parses reactive vars, forward references, and multiline calls', () => {
    const src = `
      # Mortgage calculator
      $loan = 500_000
      $rate = 3.6
      $years = 30
      $r = $rate / 100 / 12
      $n = $years * 12
      $monthly = round(($loan * $r) / (1 - pow(1 + $r, -$n)), 2)

      root = Card(
        title="Mortgage Estimator",
        body=[controls, summary]
      )
      controls = Row([
        Slider("Loan", bind=$loan, min=100000, max=2000000, step=50000, unit="¥"),
        Slider("Rate", bind=$rate, min=1, max=8, step=0.1, unit="%")
      ])
      summary = Metric("Monthly", "¥{fmt($monthly)}", tone="accent")
    `;

    const doc = parseLiveUi(src, false);
    expect(doc.errors).toEqual([]);
    expect(doc.rootIds).toEqual(['root']);
    expect(doc.nodes.has('controls')).toBe(true);
    expect(doc.nodes.has('summary')).toBe(true);

    const env = evaluateDocumentVars(doc, {});
    expect(env.loan).toBe(500000);
    expect(env.monthly).toBe(2273.23);

    // Interactive override recomputes derived formulas live
    const updated = evaluateDocumentVars(doc, { loan: 1_000_000 });
    expect(updated.monthly).toBe(4546.45);
  });

  test('ignores incomplete trailing line while streaming without dropping valid prefix', () => {
    const partial = [
      'root = Stack([hdr, m1])',
      'hdr = Heading("Trip Budget", level=2)',
      'm1 = Metric("Total", "$1,200")',
      'm2 = Slider("Days", bind=$days, min=1, max=',
    ].join('\n');

    const doc = parseLiveUi(partial, true);
    expect(doc.incompleteTail).toBe(true);
    expect(doc.errors).toEqual([]);
    expect(doc.rootIds).toEqual(['root']);
    expect(doc.nodes.has('hdr')).toBe(true);
    expect(doc.nodes.has('m1')).toBe(true);
    expect(doc.nodes.has('m2')).toBe(false);
  });

  test('auto-collects multiple top-level nodes when explicit root is omitted', () => {
    const src = [
      'a = Heading("Overview")',
      'b = Text("Details")',
    ].join('\n');
    const doc = parseLiveUi(src, false);
    expect(doc.rootIds).toEqual(['a', 'b']);
  });
});

describe('safe evaluator & string interpolation', () => {
  test('preserves currency $ before {expr} and supports JS ${var} habit', () => {
    const env = { total: 600, pctVal: 42 };
    expect(interpolateString('¥{fmt($total)}', env)).toBe('¥600');
    expect(interpolateString('${fmt($total)}', env)).toBe('$600');
    expect(interpolateString('${$total}', env)).toBe('$600');
    expect(interpolateString('Total: ${total}', env)).toBe('Total: 600');
    expect(interpolateString('{$pctVal}% done', env)).toBe('42% done');
    expect(interpolateString('Escaped \\{$total\\}', env)).toBe('Escaped {$total}');
  });

  test('pure math, logic, ternary, division-by-zero guard, and pure functions', () => {
    const env = { a: 10, b: 0, arr: [10, 20, 30] };
    expect(evalExpr(parseExpression('$a / $b'), env)).toBe(0);
    expect(evalExpr(parseExpression('$b == 0 ? "free" : "paid"'), env)).toBe('free');
    expect(evalExpr(parseExpression('sum($arr)'), env)).toBe(60);
    expect(evalExpr(parseExpression('avg($arr)'), env)).toBe(20);
    expect(evalExpr(parseExpression('clamp(150, 0, 100)'), env)).toBe(100);
    expect(evalExpr(parseExpression('pct(3, 8, 1)'), env)).toBe('37.5%');
    expect(evalExpr(parseExpression('$arr[1]'), env)).toBe(20);
    expect(evalExpr(parseExpression('$arr.length'), env)).toBe(3);
  });

  test('blocks prototype pollution / forbidden property access', () => {
    const env = { obj: { safe: 42 } };
    expect(evalExpr(parseExpression('$obj.safe'), env)).toBe(42);
    expect(evalExpr(parseExpression('$obj.__proto__'), env)).toBeUndefined();
    expect(evalExpr(parseExpression('$obj.constructor'), env)).toBeUndefined();
    expect(evalExpr(parseExpression('$obj["prototype"]'), env)).toBeUndefined();
    expect(extractBoundVarName(parseExpression('$__proto__'))).toBeNull();
    expect(extractBoundVarName(parseExpression('$loan'))).toBe('loan');
  });
});
