import type { BackendCapabilities, CustomSlashCommandDto } from '../types';
import { ACP_PROFILE_ARGS_HINT, KNOWN_ACP_PROFILES } from './acpProfiles';

export interface SlashCommandDef {
  name: string;
  argsHint: string;
  description: string;
  executeOnEnter: boolean;
  nativeOnly?: boolean;
  acpRequired?: boolean;
  badge?: string;
}

export const BUILTIN_SLASH_COMMANDS: SlashCommandDef[] = [
  {
    name: '/new',
    argsHint: '',
    description: 'Start a fresh session',
    executeOnEnter: true,
  },
  {
    name: '/clear',
    argsHint: '',
    description: 'Start a fresh session (alias for /new)',
    executeOnEnter: true,
  },
  {
    name: '/model',
    argsHint: '[model] [effort]',
    description: 'Switch model or reasoning effort (/model effort <lvl>)',
    executeOnEnter: false,
  },
  {
    name: '/effort',
    argsHint: '<level>',
    description: 'Set reasoning effort / thought level',
    executeOnEnter: false,
  },
  {
    name: '/mode',
    argsHint: '<ask|auto|plan>',
    description: 'Set shell approval policy',
    executeOnEnter: false,
  },
  {
    name: '/compact',
    argsHint: '',
    description: 'Compact conversation context online',
    executeOnEnter: true,
    nativeOnly: true,
  },
  {
    name: '/acp',
    argsHint: ACP_PROFILE_ARGS_HINT,
    description: 'Start an ACP agent session or load an external session',
    executeOnEnter: false,
    acpRequired: true,
  },
  {
    name: '/tree',
    argsHint: '',
    description: 'Open WAL DAG Tree inspector',
    executeOnEnter: true,
    nativeOnly: true,
  },
  {
    name: '/diff',
    argsHint: '',
    description: 'Inspect uncommitted Git diff',
    executeOnEnter: true,
  },
  {
    name: '/context',
    argsHint: '',
    description: 'Inspect context window and usage telemetry',
    executeOnEnter: true,
  },
  {
    name: '/fork',
    argsHint: '[name]',
    description: 'Fork active WAL into a new branch',
    executeOnEnter: true,
    nativeOnly: true,
  },
  {
    name: '/rewind',
    argsHint: '[node_id]',
    description: 'Rewind conversation to an earlier WAL node',
    executeOnEnter: true,
    nativeOnly: true,
  },
  {
    name: '/undo',
    argsHint: '',
    description: 'Alias for /rewind',
    executeOnEnter: true,
    nativeOnly: true,
  },
  {
    name: '/spawn',
    argsHint: '[prompt]',
    description: 'Spawn a parallel worker with Git worktree isolation',
    executeOnEnter: false,
    nativeOnly: true,
  },
  {
    name: '/workers',
    argsHint: '',
    description: 'Inspect active workers and spawn panel',
    executeOnEnter: true,
  },
  {
    name: '/rename',
    argsHint: '<title>',
    description: 'Rename current session',
    executeOnEnter: false,
  },
  {
    name: '/import',
    argsHint: '',
    description: 'Load an external Antigravity / Claude / Codex session via ACP',
    executeOnEnter: true,
    acpRequired: true,
  },
  {
    name: '/copy',
    argsHint: '',
    description: 'Copy last assistant reply to clipboard',
    executeOnEnter: true,
  },
  {
    name: '/help',
    argsHint: '',
    description: 'Show available slash commands & shortcuts',
    executeOnEnter: true,
  },
];

export interface PaletteCandidate {
  id: string;
  label: string;
  argsHint?: string;
  description: string;
  badge?: string;
  /** Full text to replace the composer with (for slash) or token insert (for @file) */
  insertValue: string;
  executeOnEnter: boolean;
  kind: 'slash' | 'arg' | 'file' | 'mention';
  mentionKind?: 'bot' | 'plugin' | 'skill';
}

export interface MentionSpan {
  start: number;
  end: number;
  query: string;
}

/**
 * Detect an active `@partial` token ending at `cursor` (index 0, after whitespace, or after
 * punctuation / CJK text — rejecting ASCII email/handle chars like `foo@bar.com` to match
 * Rust `extract_at_mentions`).
 */
export function detectAtMention(text: string, cursor: number): MentionSpan | null {
  const before = text.slice(0, cursor);
  const atIdx = before.lastIndexOf('@');
  if (atIdx < 0) return null;
  if (atIdx > 0 && /[A-Za-z0-9_.+-]/.test(before[atIdx - 1])) return null;
  const query = before.slice(atIdx + 1);
  if (/\s/.test(query)) return null;
  return { start: atIdx, end: cursor, query };
}

export interface ClusterBotMentionInput {
  key: string;
  hostNodeId: string | null;
  id: string;
  name: string;
  description: string;
  tags?: string[];
  enabled?: boolean;
}

/**
 * Build human-first `@<id>` mention autocomplete items across all online cluster Bots.
 *
 * - When a Bot ID is unique across the cluster (99% of cases), inserts clean `@<id> ` (no robotic
 *   `bot:` or host prefix), while showing the host node as a subtle badge (`Bot · debian-dev`).
 * - Only when two different nodes share the exact same Bot ID does it auto-disambiguate with
 *   `@<hostNode>/<id> `.
 */
export function buildClusterBotMentionCandidates(
  bots: readonly ClusterBotMentionInput[],
  query: string,
  localNodeId?: string | null,
  currentBotKey?: string | null,
): PaletteCandidate[] {
  if (!bots.length) return [];
  const rawQ = query.trim().toLowerCase();
  const explicitBot = rawQ.startsWith('bot:');
  const subQ = explicitBot ? rawQ.slice(4).trim() : rawQ;

  const idCounts = new Map<string, number>();
  for (const b of bots) {
    const k = b.id.toLowerCase();
    idCounts.set(k, (idCounts.get(k) ?? 0) + 1);
  }

  const out: PaletteCandidate[] = [];
  for (const b of bots) {
    if (currentBotKey && b.key === currentBotKey) continue;
    const isDuplicate = (idCounts.get(b.id.toLowerCase()) ?? 0) > 1;
    const effectiveNode = b.hostNodeId ?? localNodeId ?? null;
    const token = isDuplicate && effectiveNode ? `${effectiveNode}/${b.id}` : b.id;
    const hay = [
      b.id,
      b.name,
      b.description,
      b.hostNodeId ?? localNodeId ?? 'local',
      `bot:${b.id}`,
      effectiveNode ? `${effectiveNode}/${b.id}` : '',
      ...(b.tags ?? []),
    ]
      .join(' ')
      .toLowerCase();
    if (subQ && !hay.includes(subQ)) continue;

    const desc = b.description.trim() ? `${b.name} · ${b.description.trim()}` : b.name;
    out.push({
      id: `mention:bot:${b.key}`,
      label: `@${token}`,
      description: desc,
      badge: b.hostNodeId ? `Bot · ${b.hostNodeId}` : 'Bot',
      insertValue: `@${token} `,
      executeOnEnter: false,
      kind: 'mention',
      mentionKind: 'bot',
    });
    if (out.length >= 12) break;
  }
  return out;
}

export interface PluginSlashCommandInput {
  command: string;
  description: string;
  pluginName: string;
  pluginId: string;
}

/** Compute live `/` slash command & sub-argument candidates matching `text` (when single-line starting with `/`). */
export function computeSlashCandidates(
  text: string,
  caps: BackendCapabilities | null,
  selectableModels: string[],
  acpAvailable: boolean,
  customCommands: CustomSlashCommandDto[],
  pluginSlashCommands: readonly PluginSlashCommandInput[] = [],
): PaletteCandidate[] | null {
  if (!text.startsWith('/') || text.includes('\n')) return null;

  const spaceIdx = text.indexOf(' ');
  const isNative = caps ? caps.kind.type === 'native_anix' : true;

  // Level 1: completing `/command` name
  if (spaceIdx < 0) {
    const q = text.toLowerCase();
    const out: PaletteCandidate[] = [];

    for (const cmd of BUILTIN_SLASH_COMMANDS) {
      if (cmd.name === '/compact') {
        if (caps && !caps.supports_compact) continue;
      } else if (cmd.nativeOnly && !isNative) {
        continue;
      }
      if (cmd.acpRequired && !acpAvailable) continue;
      if (
        q === '/' ||
        cmd.name.toLowerCase().includes(q) ||
        cmd.description.toLowerCase().includes(q.slice(1))
      ) {
        out.push({
          id: `cmd:${cmd.name}`,
          label: cmd.name,
          argsHint: cmd.argsHint,
          description: cmd.description,
          insertValue: cmd.executeOnEnter ? cmd.name : `${cmd.name} `,
          executeOnEnter: cmd.executeOnEnter,
          kind: 'slash',
        });
      }
    }

    for (const custom of customCommands) {
      if (
        q === '/' ||
        custom.name.toLowerCase().includes(q) ||
        custom.description.toLowerCase().includes(q.slice(1))
      ) {
        out.push({
          id: `custom:${custom.name}`,
          label: custom.name,
          description: custom.description || `Custom ${custom.source}`,
          badge: custom.source,
          insertValue: `${custom.name} `,
          executeOnEnter: false,
          kind: 'slash',
        });
      }
    }

    const seenNames = new Set(out.map((c) => c.label.toLowerCase()));
    for (const pCmd of pluginSlashCommands) {
      const normalized = pCmd.command.startsWith('/') ? pCmd.command : `/${pCmd.command}`;
      const lower = normalized.toLowerCase();
      if (seenNames.has(lower)) continue;
      if (
        q === '/' ||
        lower.includes(q) ||
        pCmd.description.toLowerCase().includes(q.slice(1)) ||
        pCmd.pluginName.toLowerCase().includes(q.slice(1))
      ) {
        seenNames.add(lower);
        out.push({
          id: `plugin_slash:${pCmd.pluginId}:${lower}`,
          label: normalized,
          description: pCmd.description || pCmd.pluginName,
          badge: pCmd.pluginName,
          insertValue: `${normalized} `,
          executeOnEnter: false,
          kind: 'slash',
        });
      }
    }

    for (const acpCmd of caps?.available_commands ?? []) {
      const normalized = acpCmd.startsWith('/') ? acpCmd : `/${acpCmd}`;
      const lower = normalized.toLowerCase();
      if (seenNames.has(lower)) continue;
      seenNames.add(lower);
      if (q === '/' || lower.includes(q)) {
        out.push({
          id: `acp:${lower}`,
          label: normalized,
          description: 'ACP backend slash command',
          badge: caps?.kind.type === 'acp' ? caps.kind.profile : 'acp',
          insertValue: `${normalized} `,
          executeOnEnter: false,
          kind: 'slash',
        });
      }
    }

    // Prioritize prefix matches over substring matches
    out.sort((a, b) => {
      const ap = a.label.toLowerCase().startsWith(q) ? 0 : 1;
      const bp = b.label.toLowerCase().startsWith(q) ? 0 : 1;
      if (ap !== bp) return ap - bp;
      return a.label.localeCompare(b.label);
    });

    return out.slice(0, 18);
  }

  // Level 2: sub-argument completion for `/model`, `/effort`, `/mode`, `/acp`
  const cmdName = text.slice(0, spaceIdx).toLowerCase();
  const argRaw = text.slice(spaceIdx + 1);
  const argLower = argRaw.trim().toLowerCase();

  if (cmdName === '/mode') {
    const backendModes = caps?.mode?.options ?? [];
    if (backendModes.length > 0) {
      return backendModes
        .filter(
          (m) =>
            !argLower ||
            m.id.toLowerCase().includes(argLower) ||
            m.label.toLowerCase().includes(argLower),
        )
        .map((m) => ({
          id: `mode:${m.id}`,
          label: m.label,
          badge: m.group || m.id,
          description: m.description || m.id,
          insertValue: `/mode ${m.id}`,
          executeOnEnter: true,
          kind: 'arg',
        }));
    }
    const modes: Array<[string, string]> = [
      ['ask', 'Prompt before running mutating shell commands'],
      ['auto', 'Auto-approve shell commands'],
      ['plan', 'Read-only planning mode (blocks mutations)'],
    ];
    return modes
      .filter(([m]) => !argLower || m.startsWith(argLower))
      .map(([m, desc]) => ({
        id: `mode:${m}`,
        label: m,
        description: desc,
        insertValue: `/mode ${m}`,
        executeOnEnter: true,
        kind: 'arg',
      }));
  }

  if (cmdName === '/acp' && acpAvailable) {
    const sub: Array<[string, string]> = [
      ...KNOWN_ACP_PROFILES.map((p): [string, string] => [p.id, p.description]),
      ['load', 'Browse & load an external session via ACP session/load or session/resume'],
    ];
    return sub
      .filter(([k]) => !argLower || k.startsWith(argLower))
      .map(([k, desc]) => ({
        id: `acp:${k}`,
        label: k,
        description: desc,
        insertValue: `/acp ${k}`,
        executeOnEnter: true,
        kind: 'arg',
      }));
  }

  if (cmdName === '/effort' || (cmdName === '/model' && argLower.startsWith('effort'))) {
    const levels = caps?.effort?.available ?? ['off', 'low', 'medium', 'high', 'xhigh'];
    const subQ = cmdName === '/effort' ? argLower : argRaw.replace(/^effort\s*/i, '').trim().toLowerCase();
    const prefix = cmdName === '/effort' ? '/effort' : '/model effort';
    return levels
      .filter((l) => !subQ || l.toLowerCase().includes(subQ))
      .map((l) => ({
        id: `effort:${l}`,
        label: l,
        description:
          caps?.effort?.current === l ? 'Current reasoning effort' : `Set reasoning effort to ${l}`,
        badge: caps?.effort?.current === l ? 'active' : undefined,
        insertValue: `${prefix} ${l}`,
        executeOnEnter: true,
        kind: 'arg',
      }));
  }

  if (cmdName === '/model') {
    const matches: PaletteCandidate[] = selectableModels
      .filter((m) => !argLower || m.toLowerCase().includes(argLower))
      .slice(0, 16)
      .map((m) => ({
        id: `model:${m}`,
        label: m,
        description: 'Switch active model',
        insertValue: `/model ${m}`,
        executeOnEnter: true,
        kind: 'arg',
      }));
    if (isNative && (!argLower || 'refresh'.startsWith(argLower))) {
      matches.unshift({
        id: 'model:refresh',
        label: 'refresh',
        description: 'Fetch live /models catalog from configured providers',
        insertValue: '/model refresh',
        executeOnEnter: true,
        kind: 'arg',
      });
    }
    if (!argLower || 'effort'.startsWith(argLower)) {
      matches.push({
        id: 'model:effort',
        label: 'effort',
        argsHint: '<level>',
        description: 'Change reasoning effort without changing model',
        insertValue: '/model effort ',
        executeOnEnter: false,
        kind: 'arg',
      });
    }
    return matches;
  }

  return null;
}
