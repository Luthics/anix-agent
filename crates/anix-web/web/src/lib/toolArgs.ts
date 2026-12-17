export interface StructuredArgChip {
  key: string;
  label: string;
}

export interface StructuredArgBlock {
  key: string;
  text: string;
}

export interface ParsedStructuredArgs {
  chips: StructuredArgChip[];
  blocks: StructuredArgBlock[];
}

const MAX_CHIP_STRING_LEN = 72;
const MAX_OBJECT_DEPTH = 3;

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function collectEntries(
  obj: Record<string, unknown>,
  prefix: string,
  depth: number,
  chips: StructuredArgChip[],
  blocks: StructuredArgBlock[],
): void {
  for (const [rawKey, val] of Object.entries(obj)) {
    if (val === undefined || val === null) continue;
    const key = prefix ? `${prefix}.${rawKey}` : rawKey;

    if (typeof val === 'boolean' || typeof val === 'number') {
      chips.push({ key, label: `${key}: ${String(val)}` });
      continue;
    }

    if (typeof val === 'string') {
      if (val.length === 0) continue;
      if (!val.includes('\n') && val.length <= MAX_CHIP_STRING_LEN) {
        chips.push({ key, label: `${key}: ${val}` });
      } else {
        blocks.push({ key, text: val });
      }
      continue;
    }

    if (isPlainObject(val)) {
      const entries = Object.keys(val);
      if (entries.length === 0) continue;
      if (depth < MAX_OBJECT_DEPTH) {
        collectEntries(val, key, depth + 1, chips, blocks);
      } else {
        blocks.push({ key, text: JSON.stringify(val, null, 2) });
      }
      continue;
    }

    if (Array.isArray(val)) {
      if (val.length === 0) continue;
      const allSimple = val.every(
        (el) =>
          typeof el === 'number' ||
          typeof el === 'boolean' ||
          (typeof el === 'string' && !el.includes('\n')),
      );
      if (allSimple) {
        const joined = val.map((el) => String(el)).join(', ');
        if (joined.length <= MAX_CHIP_STRING_LEN) {
          chips.push({ key, label: `${key}: [${joined}]` });
          continue;
        }
      }
      blocks.push({ key, text: JSON.stringify(val, null, 2) });
    }
  }
}

/**
 * Parse a JSON-object tool input string into full-fidelity display chips (short scalars)
 * and unescaped multiline blocks (long/multiline strings, arrays, deep objects).
 * Returns null for non-JSON or empty objects so callers fall back to raw `<pre>` rendering.
 */
export function parseStructuredArgs(raw: string | null | undefined): ParsedStructuredArgs | null {
  const trimmed = raw?.trim();
  if (!trimmed || !trimmed.startsWith('{')) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (!isPlainObject(parsed)) return null;

  const chips: StructuredArgChip[] = [];
  const blocks: StructuredArgBlock[] = [];
  collectEntries(parsed, '', 0, chips, blocks);
  if (chips.length === 0 && blocks.length === 0) return null;
  return { chips, blocks };
}

const INLINE_RASTER_EXT_RE = /\.(?:png|jpe?g|gif|webp|avif|bmp|ico)$/i;
const SAFE_DATA_IMAGE_RE = /^data:image\/(?:png|jpe?g|gif|webp|avif|bmp|x-icon);/i;
const IMAGE_CAPABLE_TOOL_LEAVES = new Set([
  'read',
  'read_file',
  'view_file',
  'open_file',
  'view_image',
  'read_image',
  'inspect_image',
  'generate_image',
  'edit_image',
  'image_gen',
  'screenshot',
  'take_screenshot',
  'browser_take_screenshot',
  'capture_screenshot',
]);
const IMAGE_PATH_KEYS = new Set([
  'path',
  'file_path',
  'filepath',
  'absolute_path',
  'absolutepath',
  'target_file',
  'file',
  'filename',
  'image_path',
  'imagepath',
  'output_path',
  'save_path',
  'uri',
  'paths',
  'files',
  'images',
]);
const BINARY_IMAGE_NOTICE_RE = /showing binary file of type image\//i;
const BOILERPLATE_BINARY_IMAGE_RE = /^showing binary file of type image\/[a-z0-9.+-]+$/i;
const OUTPUT_IMAGE_PATH_RE =
  /(?:file:\/\/[^\s"'`<>|]+|(?:~\/|\/|[A-Za-z]:[\\/])[^\s"'`<>|]+)\.(?:png|jpe?g|gif|webp|avif|bmp|ico)(?=$|[\s"'`<>|,;)\]])/gi;

function normalizeToolLeaf(rawName: string): string {
  const lower = (rawName || '').trim().toLowerCase();
  if (!lower) return '';
  const tailParts = lower.split(/[:/.]/);
  let tail = tailParts[tailParts.length - 1] ?? lower;
  if (tail.startsWith('run ')) tail = tail.slice(4).trim();
  const mcpParts = tail.split('__');
  return mcpParts[mcpParts.length - 1] ?? tail;
}

function cleanPathToken(raw: string): string {
  let s = (raw || '').trim();
  if (
    s.length >= 2 &&
    ((s.startsWith('"') && s.endsWith('"')) ||
      (s.startsWith("'") && s.endsWith("'")) ||
      (s.startsWith('`') && s.endsWith('`')))
  ) {
    s = s.slice(1, -1).trim();
  }
  return s;
}

/**
 * True when `raw` points to a safe inline raster image (excludes SVG / active schemes so it
 * matches backend `/api/file?raw=true` inline rules).
 */
export function isInlineImagePath(raw: string): boolean {
  const s = cleanPathToken(raw);
  if (!s) return false;
  if (SAFE_DATA_IMAGE_RE.test(s)) return true;
  if (s.startsWith('/api/media/')) return true;
  if (/^(?:javascript|vbscript|data|mailto):/i.test(s)) return false;
  const noQuery = s.split(/[?#]/, 1)[0] ?? s;
  if (!INLINE_RASTER_EXT_RE.test(noQuery)) return false;
  const base = noQuery.split(/[\\/]/).pop() ?? noQuery;
  return base.indexOf('.') > 0;
}

function collectImagePathsFromObj(
  obj: Record<string, unknown>,
  depth: number,
  out: string[],
  seen: Set<string>,
): void {
  const push = (val: string) => {
    const cleaned = cleanPathToken(val);
    if (!cleaned || seen.has(cleaned) || !isInlineImagePath(cleaned)) return;
    seen.add(cleaned);
    out.push(cleaned);
  };

  for (const [k, v] of Object.entries(obj)) {
    if (out.length >= 8) return;
    const lk = k.toLowerCase();
    if (IMAGE_PATH_KEYS.has(lk)) {
      if (typeof v === 'string') {
        push(v);
      } else if (Array.isArray(v)) {
        for (const el of v) {
          if (out.length >= 8) return;
          if (typeof el === 'string') push(el);
        }
      }
      continue;
    }
    if (depth < 2 && isPlainObject(v)) {
      collectImagePathsFromObj(v, depth + 1, out, seen);
    }
  }
}

export interface ToolImageCandidateItem {
  name: string;
  cmd?: string | null;
  input?: string | null;
  output?: string | null;
  exit_code?: number | null;
  meta?: { category?: string | null } | null;
}

/**
 * Extract safe inline raster image paths from file-reading / image-viewing tool calls
 * (e.g. `read_file` / `Read` / `view_file` / `view_image` / screenshot tools) so the Timeline
 * can render them through the same `/api/file?raw=true` + lightbox pipeline as Markdown images.
 */
export function extractToolImagePaths(item: ToolImageCandidateItem): string[] {
  if (item.exit_code != null && item.exit_code !== 0) return [];

  const cat = item.meta?.category ?? null;
  const leaf = normalizeToolLeaf(item.name);
  const hasBinaryNotice = BINARY_IMAGE_NOTICE_RE.test(item.output ?? '');
  const isImageCapable =
    cat === 'read' ||
    cat === 'read_image' ||
    IMAGE_CAPABLE_TOOL_LEAVES.has(leaf) ||
    hasBinaryNotice;
  if (!isImageCapable) return [];

  const out: string[] = [];
  const seen = new Set<string>();
  const push = (raw: string) => {
    if (out.length >= 8) return;
    const cleaned = cleanPathToken(raw);
    if (!cleaned || seen.has(cleaned) || !isInlineImagePath(cleaned)) return;
    seen.add(cleaned);
    out.push(cleaned);
  };

  const trimmedInput = item.input?.trim();
  if (trimmedInput && trimmedInput.startsWith('{')) {
    try {
      const parsed: unknown = JSON.parse(trimmedInput);
      if (isPlainObject(parsed)) {
        collectImagePathsFromObj(parsed, 0, out, seen);
      }
    } catch {
      // Ignore malformed JSON input
    }
  }

  const trimmedCmd = item.cmd?.trim();
  if (trimmedCmd) {
    if (isInlineImagePath(trimmedCmd)) {
      push(trimmedCmd);
    } else {
      const verbMatch = /^(?:read|view|open|inspect|show)\s+(.+)$/i.exec(trimmedCmd);
      if (verbMatch?.[1] && isInlineImagePath(verbMatch[1])) {
        push(verbMatch[1]);
      }
    }
  }

  if (
    out.length === 0 &&
    item.output &&
    (cat === 'read_image' || hasBinaryNotice || /image|screenshot/i.test(leaf))
  ) {
    for (const m of item.output.matchAll(OUTPUT_IMAGE_PATH_RE)) {
      if (m[0]) push(m[0]);
    }
  }

  return out;
}

/** True when tool output is solely a placeholder notice for an image file we can render inline. */
export function isBoilerplateImageReadOutput(output: string | null | undefined): boolean {
  const trimmed = (output ?? '').trim();
  return Boolean(trimmed) && BOILERPLATE_BINARY_IMAGE_RE.test(trimmed);
}
