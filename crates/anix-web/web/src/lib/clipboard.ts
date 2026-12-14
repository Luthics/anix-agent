/**
 * Copy text to the clipboard, gracefully falling back to a hidden `<textarea>` +
 * `document.execCommand('copy')` on non-HTTPS LAN / Tailscale HTTP origins where
 * `navigator.clipboard` is undefined.
 */
export async function copyTextToClipboard(text: string): Promise<boolean> {
  try {
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fall through to legacy execCommand fallback below.
  }
  try {
    const el = document.createElement('textarea');
    el.value = text;
    el.setAttribute('readonly', '');
    el.style.position = 'fixed';
    el.style.top = '-9999px';
    el.style.left = '-9999px';
    el.style.opacity = '0';
    document.body.appendChild(el);
    el.select();
    el.setSelectionRange(0, el.value.length);
    const ok = document.execCommand('copy');
    document.body.removeChild(el);
    return ok;
  } catch {
    return false;
  }
}

/**
 * Delegated click handler for `button[data-copy-code]` buttons inside rendered Markdown blocks.
 * Returns `true` when the click targeted a code-copy button.
 */
export function handleCopyCodeButtonClick(target: EventTarget | null): boolean {
  const copyBtn = (target as HTMLElement | null)?.closest<HTMLButtonElement>(
    'button[data-copy-code]',
  );
  if (!copyBtn) return false;
  const encoded = copyBtn.getAttribute('data-copy-code');
  if (!encoded) return true;
  void copyTextToClipboard(decodeURIComponent(encoded)).then((ok) => {
    if (!ok) return;
    const prev = copyBtn.textContent;
    copyBtn.textContent = 'Copied';
    globalThis.setTimeout(() => {
      copyBtn.textContent = prev || 'Copy';
    }, 1400);
  });
  return true;
}

/**
 * Serialize an HTML `<table>` element into tab-separated plain text (TSV) for spreadsheet copy.
 */
export function tableToTsv(table: Element): string {
  return Array.from(table.querySelectorAll('tr'))
    .map((tr) =>
      Array.from(tr.querySelectorAll('th,td'))
        .map((cell) => (cell.textContent ?? '').trim().replace(/\s+/g, ' '))
        .join('\t'),
    )
    .join('\n');
}
