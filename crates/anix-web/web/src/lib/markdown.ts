import DOMPurify from 'dompurify';
import hljs from 'highlight.js/lib/core';
import bash from 'highlight.js/lib/languages/bash';
import c from 'highlight.js/lib/languages/c';
import cpp from 'highlight.js/lib/languages/cpp';
import css from 'highlight.js/lib/languages/css';
import diff from 'highlight.js/lib/languages/diff';
import go from 'highlight.js/lib/languages/go';
import ini from 'highlight.js/lib/languages/ini';
import java from 'highlight.js/lib/languages/java';
import javascript from 'highlight.js/lib/languages/javascript';
import json from 'highlight.js/lib/languages/json';
import markdown from 'highlight.js/lib/languages/markdown';
import python from 'highlight.js/lib/languages/python';
import rust from 'highlight.js/lib/languages/rust';
import sql from 'highlight.js/lib/languages/sql';
import typescript from 'highlight.js/lib/languages/typescript';
import xml from 'highlight.js/lib/languages/xml';
import yaml from 'highlight.js/lib/languages/yaml';
import { Marked, Renderer, type Tokens } from 'marked';

hljs.registerLanguage('bash', bash);
hljs.registerLanguage('sh', bash);
hljs.registerLanguage('shell', bash);
hljs.registerLanguage('zsh', bash);
hljs.registerLanguage('c', c);
hljs.registerLanguage('cpp', cpp);
hljs.registerLanguage('css', css);
hljs.registerLanguage('diff', diff);
hljs.registerLanguage('go', go);
hljs.registerLanguage('ini', ini);
hljs.registerLanguage('toml', ini);
hljs.registerLanguage('java', java);
hljs.registerLanguage('javascript', javascript);
hljs.registerLanguage('js', javascript);
hljs.registerLanguage('jsx', javascript);
hljs.registerLanguage('json', json);
hljs.registerLanguage('markdown', markdown);
hljs.registerLanguage('md', markdown);
hljs.registerLanguage('python', python);
hljs.registerLanguage('py', python);
hljs.registerLanguage('rust', rust);
hljs.registerLanguage('rs', rust);
hljs.registerLanguage('sql', sql);
hljs.registerLanguage('typescript', typescript);
hljs.registerLanguage('ts', typescript);
hljs.registerLanguage('tsx', typescript);
hljs.registerLanguage('xml', xml);
hljs.registerLanguage('html', xml);
hljs.registerLanguage('yaml', yaml);
hljs.registerLanguage('yml', yaml);

function escapeHtml(s: string): string {
  return s
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

const markedInstance = new Marked({
  gfm: true,
  breaks: true,
  renderer: {
    code({ text, lang }: { text: string; lang?: string }) {
      const cleanLang = (lang || '').trim().split(/\s+/)[0]?.toLowerCase() || '';
      let highlighted: string;
      if (cleanLang && hljs.getLanguage(cleanLang)) {
        try {
          highlighted = hljs.highlight(text, { language: cleanLang, ignoreIllegals: true }).value;
        } catch {
          highlighted = escapeHtml(text);
        }
      } else {
        highlighted = escapeHtml(text);
      }
      const label = cleanLang || 'text';
      const encoded = encodeURIComponent(text);
      return (
        `<div class="dsw-codeblock">` +
        `<div class="dsw-codeblock-head">` +
        `<span class="dsw-codeblock-lang">${escapeHtml(label)}</span>` +
        `<button type="button" class="dsw-codeblock-copy" data-copy-code="${encoded}">Copy</button>` +
        `</div>` +
        `<pre><code class="hljs language-${escapeHtml(label)}">${highlighted}</code></pre>` +
        `</div>`
      );
    },
    link({ href, title, text }: { href: string; title?: string | null; text: string }) {
      const safeHref = escapeHtml(href || '');
      const titleAttr = title ? ` title="${escapeHtml(title)}"` : '';
      return `<a href="${safeHref}"${titleAttr} target="_blank" rel="noopener noreferrer">${text}</a>`;
    },
    table(this: Renderer, token: Tokens.Table) {
      const inner = Renderer.prototype.table.call(this, token);
      return `<div class="dsh-table-wrap">${inner}</div>`;
    },
  },
});

const CACHE_LIMIT = 400;
const htmlCache = new Map<string, string>();

export function renderMarkdownHtml(source: string, isStreaming = false): string {
  if (!source) return '';
  if (!isStreaming) {
    const cached = htmlCache.get(source);
    if (cached !== undefined) return cached;
  }
  const raw = markedInstance.parse(source, { async: false }) as string;
  const clean = DOMPurify.sanitize(raw, {
    ADD_ATTR: ['target', 'rel', 'data-copy-code'],
  });
  if (!isStreaming) {
    if (htmlCache.size >= CACHE_LIMIT) {
      const firstKey = htmlCache.keys().next().value;
      if (firstKey !== undefined) htmlCache.delete(firstKey);
    }
    htmlCache.set(source, clean);
  }
  return clean;
}
