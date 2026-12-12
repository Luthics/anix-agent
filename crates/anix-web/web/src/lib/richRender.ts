import DOMPurify from 'dompurify';

interface KatexGlobal {
  renderToString(
    tex: string,
    opts?: {
      displayMode?: boolean;
      throwOnError?: boolean;
      strict?: string | boolean;
      trust?: boolean;
      output?: 'html' | 'mathml' | 'htmlAndMathml';
    },
  ): string;
}

interface MermaidGlobal {
  initialize(config: Record<string, unknown>): void;
  render(id: string, definition: string): Promise<{ svg: string }>;
}

declare global {
  interface Window {
    katex?: KatexGlobal;
    mermaid?: MermaidGlobal;
  }
}

const KATEX_VERSION = '0.16.21';
const MERMAID_VERSION = '11.6.0';

function getKatexBases(): string[] {
  try {
    const custom = window.localStorage.getItem('anix.cdn.katex')?.trim();
    if (custom) {
      return [custom.replace(/\/+$/, '')];
    }
  } catch {
    // Ignore storage restriction
  }
  return [
    `https://cdn.jsdelivr.net/npm/katex@${KATEX_VERSION}/dist`,
    `https://unpkg.com/katex@${KATEX_VERSION}/dist`,
    `https://cdnjs.cloudflare.com/ajax/libs/KaTeX/${KATEX_VERSION}`,
  ];
}

function getMermaidUrls(): string[] {
  try {
    const custom = window.localStorage.getItem('anix.cdn.mermaid')?.trim();
    if (custom) {
      return [custom];
    }
  } catch {
    // Ignore storage restriction
  }
  return [
    `https://cdn.jsdelivr.net/npm/mermaid@${MERMAID_VERSION}/dist/mermaid.min.js`,
    `https://unpkg.com/mermaid@${MERMAID_VERSION}/dist/mermaid.min.js`,
    `https://cdnjs.cloudflare.com/ajax/libs/mermaid/${MERMAID_VERSION}/mermaid.min.js`,
  ];
}

function loadStylesheet(href: string): Promise<void> {
  if (document.querySelector(`link[data-anix-cdn-css="${href}"]`)) {
    return Promise.resolve();
  }
  return new Promise((resolve, reject) => {
    const link = document.createElement('link');
    link.rel = 'stylesheet';
    link.href = href;
    link.crossOrigin = 'anonymous';
    link.dataset.anixCdnCss = href;
    link.onload = () => resolve();
    link.onerror = () => {
      link.remove();
      reject(new Error(`failed loading CSS ${href}`));
    };
    document.head.appendChild(link);
  });
}

function loadScript(src: string): Promise<void> {
  if (document.querySelector(`script[data-anix-cdn-js="${src}"]`)) {
    return Promise.resolve();
  }
  return new Promise((resolve, reject) => {
    const script = document.createElement('script');
    script.src = src;
    script.async = true;
    script.crossOrigin = 'anonymous';
    script.dataset.anixCdnJs = src;
    script.onload = () => resolve();
    script.onerror = () => {
      script.remove();
      reject(new Error(`failed loading script ${src}`));
    };
    document.head.appendChild(script);
  });
}

let katexPromise: Promise<KatexGlobal | null> | null = null;
let mermaidPromise: Promise<MermaidGlobal | null> | null = null;
let mermaidInitializedTheme: string | null = null;
let mermaidRenderSeq = 0;

/** Synchronously return KaTeX if it has already been lazy-loaded by a previous message. */
export function getLoadedKatex(): KatexGlobal | null {
  return typeof window !== 'undefined' && window.katex ? window.katex : null;
}

/**
 * Lazy-load KaTeX (JS + CSS + web fonts) from CDN only when a message actually contains math.
 * Returns `null` cleanly in offline/air-gapped environments so raw LaTeX fallback stays visible.
 */
export function loadKatex(): Promise<KatexGlobal | null> {
  if (typeof window === 'undefined') return Promise.resolve(null);
  if (window.katex) return Promise.resolve(window.katex);
  if (katexPromise) return katexPromise;

  katexPromise = (async () => {
    for (const base of getKatexBases()) {
      try {
        await Promise.all([
          loadStylesheet(`${base}/katex.min.css`),
          loadScript(`${base}/katex.min.js`),
        ]);
        if (window.katex) return window.katex;
      } catch {
        // Try next mirror
      }
    }
    // Allow retry later if connectivity returns.
    katexPromise = null;
    return null;
  })();
  return katexPromise;
}

/**
 * Lazy-load Mermaid from CDN only when a completed message contains a `mermaid` code block.
 */
export function loadMermaid(): Promise<MermaidGlobal | null> {
  if (typeof window === 'undefined') return Promise.resolve(null);
  if (window.mermaid) return Promise.resolve(window.mermaid);
  if (mermaidPromise) return mermaidPromise;

  mermaidPromise = (async () => {
    for (const url of getMermaidUrls()) {
      try {
        await loadScript(url);
        if (window.mermaid) return window.mermaid;
      } catch {
        // Try next mirror
      }
    }
    mermaidPromise = null;
    return null;
  })();
  return mermaidPromise;
}

export function renderKatexSync(tex: string, displayMode: boolean): string | null {
  const katex = getLoadedKatex();
  if (!katex) return null;
  try {
    return katex.renderToString(tex, {
      displayMode,
      throwOnError: false,
      strict: 'ignore',
      trust: false,
    });
  } catch {
    return null;
  }
}

function isDarkThemeActive(): boolean {
  if (typeof document === 'undefined') return false;
  return (
    document.documentElement.dataset.theme === 'dark' ||
    document.body.hasAttribute('data-ds-dark-theme')
  );
}

function updateTableOverflowState(wrap: HTMLElement, scroller: HTMLElement): void {
  const maxScroll = Math.max(0, scroller.scrollWidth - scroller.clientWidth);
  const overflows = maxScroll > 4;
  if (overflows) {
    wrap.dataset.overflow = '1';
  } else {
    delete wrap.dataset.overflow;
  }
  if (overflows && scroller.scrollLeft > 4) {
    wrap.dataset.scrollLeft = '1';
  } else {
    delete wrap.dataset.scrollLeft;
  }
  if (overflows && scroller.scrollLeft < maxScroll - 4) {
    wrap.dataset.scrollRight = '1';
  } else {
    delete wrap.dataset.scrollRight;
  }
}

function hydrateTables(container: HTMLElement): void {
  const wraps = container.querySelectorAll<HTMLElement>('.anix-table-wrap');
  for (const wrap of wraps) {
    const scroller = wrap.querySelector<HTMLElement>('.anix-table-scroll');
    if (!scroller) continue;
    updateTableOverflowState(wrap, scroller);
    if (scroller.dataset.scrollBound === '1') continue;
    scroller.dataset.scrollBound = '1';
    scroller.addEventListener(
      'scroll',
      () => updateTableOverflowState(wrap, scroller),
      { passive: true },
    );
    if (typeof ResizeObserver !== 'undefined') {
      const ro = new ResizeObserver(() => {
        if (!wrap.isConnected) {
          ro.disconnect();
          return;
        }
        updateTableOverflowState(wrap, scroller);
      });
      ro.observe(scroller);
      const table = scroller.querySelector('table');
      if (table) ro.observe(table);
    }
  }
}

/**
 * Hydrate any unrendered LaTeX math spans, Mermaid diagrams, and horizontal-scroll table cues
 * inside a rendered assistant message container. Performs zero network requests when the container
 * contains neither math nor diagrams.
 */
export function hydrateRichContent(container: HTMLElement, isStreaming: boolean): void {
  hydrateTables(container);

  const mathNodes = Array.from(
    container.querySelectorAll<HTMLElement>('[data-math-src]:not([data-math-rendered="1"])'),
  );
  if (mathNodes.length > 0) {
    void loadKatex().then((katex) => {
      if (!katex || !container.isConnected) return;
      for (const el of mathNodes) {
        if (!el.isConnected || el.dataset.mathRendered === '1') continue;
        const rawEncoded = el.dataset.mathSrc;
        if (!rawEncoded) continue;
        let tex = rawEncoded;
        try {
          tex = decodeURIComponent(rawEncoded);
        } catch {
          // Keep raw
        }
        const displayMode = el.dataset.mathDisplay === 'block';
        try {
          const rendered = katex.renderToString(tex, {
            displayMode,
            throwOnError: false,
            strict: 'ignore',
            trust: false,
          });
          el.innerHTML = DOMPurify.sanitize(rendered, {
            USE_PROFILES: { html: true, mathMl: true, svg: true },
          });
          el.dataset.mathRendered = '1';
        } catch {
          // Keep readable LaTeX fallback
        }
      }
    });
  }

  if (isStreaming) return;

  const currentTheme = isDarkThemeActive() ? 'dark' : 'default';
  const mermaidNodes = Array.from(container.querySelectorAll<HTMLElement>('[data-mermaid-src]')).filter(
    (el) => el.dataset.mermaidTheme !== currentTheme,
  );
  if (mermaidNodes.length === 0) return;

  void loadMermaid().then(async (mermaid) => {
    if (!mermaid || !container.isConnected) return;
    if (mermaidInitializedTheme !== currentTheme) {
      mermaid.initialize({
        startOnLoad: false,
        securityLevel: 'strict',
        theme: currentTheme,
        fontFamily: 'inherit',
      });
      mermaidInitializedTheme = currentTheme;
    }
    for (const wrap of mermaidNodes) {
      if (!wrap.isConnected || wrap.dataset.mermaidTheme === currentTheme) continue;
      const rawEncoded = wrap.dataset.mermaidSrc;
      const stage = wrap.querySelector<HTMLElement>('.dsw-mermaid-stage');
      if (!rawEncoded || !stage) continue;
      let def = rawEncoded;
      try {
        def = decodeURIComponent(rawEncoded);
      } catch {
        // Keep raw
      }
      const id = `anix-mmd-${++mermaidRenderSeq}`;
      try {
        const { svg } = await mermaid.render(id, def);
        if (!wrap.isConnected) return;
        const safeSvg = DOMPurify.sanitize(svg, {
          USE_PROFILES: { svg: true, svgFilters: true, html: true },
          ADD_TAGS: ['foreignObject'],
        });
        stage.innerHTML = safeSvg;
        wrap.dataset.mermaidTheme = currentTheme;
        wrap.classList.add('is-rendered');
      } catch {
        // Remove any stray error node Mermaid may attach to document.body and keep code fallback.
        document.getElementById(id)?.remove();
        document.getElementById(`d${id}`)?.remove();
      }
    }
  });
}
