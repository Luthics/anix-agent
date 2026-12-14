import type { HostInfo, ModelOptionInfo } from '../types';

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

export const BACKEND_DISPLAY_LABELS: Record<string, string> = {
  anix: 'Native Anix',
  ...Object.fromEntries(KNOWN_ACP_PROFILES.map((p) => [p.id, p.title])),
};

/**
 * Case-insensitive lookup of cached per-profile ACP model options advertised by a host.
 */
export function getAcpModelOptions(
  host: Pick<HostInfo, 'acp_models'> | null | undefined,
  profile: string | null | undefined,
): ModelOptionInfo[] {
  if (!profile || !host?.acp_models) return [];
  const exact = host.acp_models[profile];
  if (exact && exact.length > 0) return exact;
  const lower = profile.toLowerCase();
  for (const [k, v] of Object.entries(host.acp_models)) {
    if (k.toLowerCase() === lower && v.length > 0) return v;
  }
  return [];
}

/**
 * Prefix a session title with `[acp:<profile>] ` when backed by an ACP profile.
 */
export function formatAcpSessionTitle(title: string, acpProfile?: string | null): string {
  const clean = title.trim();
  if (!acpProfile) return clean;
  return clean ? `[acp:${acpProfile}] ${clean}` : `[acp:${acpProfile}]`;
}
