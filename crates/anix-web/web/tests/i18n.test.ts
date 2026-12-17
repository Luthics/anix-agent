import { describe, expect, test } from 'bun:test';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { EN_MESSAGES } from '../src/lib/locales/en';
import { formatMessage, parseLocalePackJson, resolveAutoLocale } from '../src/lib/i18n';

function walkTsFiles(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    const p = join(dir, entry);
    const st = statSync(p);
    if (st.isDirectory()) {
      walkTsFiles(p, out);
    } else if (p.endsWith('.ts') || p.endsWith('.tsx')) {
      out.push(p);
    }
  }
  return out;
}

function extractPlaceholders(s: string): string[] {
  const found = new Set<string>();
  for (const m of s.matchAll(/\{([a-zA-Z0-9_]+)\}/g)) {
    if (m[1]) found.add(m[1]);
  }
  return [...found].sort();
}

describe('Zero-bloat external locale pack system', () => {
  test('built-in WebUI source (`src/`) contains zero hardcoded CJK strings', () => {
    const srcRoot = resolve(import.meta.dir, '../src');
    const cjkRe = /[\u4e00-\u9fff]/;
    const offenders: string[] = [];
    for (const file of walkTsFiles(srcRoot)) {
      const lines = readFileSync(file, 'utf8').split('\n');
      for (let i = 0; i < lines.length; i += 1) {
        const line = lines[i]!.trim();
        if (line.startsWith('//') || line.startsWith('*') || line.startsWith('/*')) continue;
        if (cjkRe.test(line)) {
          offenders.push(`${file.slice(srcRoot.length + 1)}:${i + 1}: ${line.slice(0, 80)}`);
        }
      }
    }
    expect(offenders).toEqual([]);
  });

  test('external repo `locales/zh-CN.json` has 100% key and placeholder parity with EN_MESSAGES', () => {
    const zhPath = resolve(import.meta.dir, '../../../../locales/zh-CN.json');
    const raw = readFileSync(zhPath, 'utf8');
    const pack = parseLocalePackJson(raw);
    expect(pack.code).toBe('zh-CN');
    expect(pack.name).toBe('简体中文');

    const enKeys = Object.keys(EN_MESSAGES).sort();
    const zhKeys = Object.keys(pack.messages).sort();
    expect(zhKeys).toEqual(enKeys);

    for (const key of enKeys) {
      const enText = EN_MESSAGES[key as keyof typeof EN_MESSAGES];
      const zhText = pack.messages[key]!;
      expect(zhText.trim().length).toBeGreaterThan(0);
      expect(extractPlaceholders(zhText)).toEqual(extractPlaceholders(enText));
    }
  });

  test('parseLocalePackJson supports structured envelope, bare map, and rejects unsafe codes', () => {
    const structured = parseLocalePackJson(
      JSON.stringify({ code: 'ja', name: '日本語', version: 2, messages: { 'nav.chat': 'チャット' } }),
    );
    expect(structured).toEqual({
      code: 'ja',
      name: '日本語',
      version: 2,
      messages: { 'nav.chat': 'チャット' },
    });

    const bare = parseLocalePackJson(JSON.stringify({ 'nav.chat': '채팅', _note: 'ignored' }), 'ko');
    expect(bare).toEqual({
      code: 'ko',
      name: 'ko',
      version: 1,
      messages: { 'nav.chat': '채팅' },
    });

    expect(() => parseLocalePackJson('{"nav.chat":"x"}', 'en')).toThrow();
    expect(() => parseLocalePackJson('{"nav.chat":"x"}', 'auto')).toThrow();
    expect(() => parseLocalePackJson('{"nav.chat":"x"}', '../evil')).toThrow();
    expect(() => parseLocalePackJson('{}', 'fr')).toThrow();
  });

  test('resolveAutoLocale and formatMessage match browser locale and interpolate cleanly', () => {
    const installed = [{ code: 'zh-CN' }, { code: 'ja' }];
    expect(resolveAutoLocale(['zh-CN', 'en-US'], installed)).toBe('zh-CN');
    expect(resolveAutoLocale(['zh-Hans-CN'], installed)).toBe('zh-CN');
    expect(resolveAutoLocale(['ja-JP'], installed)).toBe('ja');
    expect(resolveAutoLocale(['en-US', 'zh-CN'], installed)).toBe('en');
    expect(resolveAutoLocale(['fr-FR'], installed)).toBe('en');

    expect(formatMessage('All nodes ({count} online)', { count: 6 })).toBe('All nodes (6 online)');
    expect(formatMessage('Keep {missing}', {})).toBe('Keep {missing}');
  });
});
