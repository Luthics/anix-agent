export type KnownAcpProfileId = 'agy' | 'claude' | 'codex' | 'gemini' | 'dsh';

export interface AcpProfileMeta {
  id: KnownAcpProfileId;
  title: string;
  shortLabel: string;
  description: string;
}

/**
 * Single source of truth for built-in ACP profiles in the WebUI.
 * Imported by NewSessionModal, slash autocomplete, and `/acp <profile>` dispatch
 * so new backends can never drift between UI pickers and command handlers.
 */
export const KNOWN_ACP_PROFILES: readonly AcpProfileMeta[] = [
  {
    id: 'agy',
    title: 'Antigravity',
    shortLabel: 'AGY',
    description: 'Start Antigravity ACP agent session',
  },
  {
    id: 'claude',
    title: 'Claude Code',
    shortLabel: 'Claude',
    description: 'Start Claude Code ACP agent session',
  },
  {
    id: 'codex',
    title: 'Codex CLI',
    shortLabel: 'Codex',
    description: 'Start Codex CLI ACP agent session',
  },
  {
    id: 'gemini',
    title: 'Gemini CLI',
    shortLabel: 'Gemini',
    description: 'Start Gemini CLI ACP agent session',
  },
  {
    id: 'dsh',
    title: 'DeepSeek Harness',
    shortLabel: 'DSH',
    description: 'Start DeepSeek Harness ACP agent session',
  },
] as const;

export const KNOWN_ACP_PROFILE_IDS: readonly KnownAcpProfileId[] = KNOWN_ACP_PROFILES.map(
  (p) => p.id,
);

const PROFILE_SET = new Set<string>(KNOWN_ACP_PROFILE_IDS);

export function isKnownAcpProfile(value: string): value is KnownAcpProfileId {
  return PROFILE_SET.has(value.trim().toLowerCase());
}

export const ACP_PROFILE_ARGS_HINT = `<${KNOWN_ACP_PROFILE_IDS.join('|')}|load>`;
