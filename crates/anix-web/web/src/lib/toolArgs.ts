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
