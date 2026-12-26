import type { AcpProfileStatusDto, HostInfo, ModelOptionInfo } from '../types';

export type KnownAcpProfileId = 'agy' | 'claude' | 'codex' | 'dsh';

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
 * Resolve the list of ACP engine profiles for a target host.
 * Uses live `host.acp_profiles` when available (including custom user profiles),
 * falling back to built-in profiles only for un-upgraded legacy hosts.
 */
export function resolveHostAcpProfiles(
  host: Pick<HostInfo, 'acp_available' | 'acp_profiles'> | null | undefined,
): AcpProfileStatusDto[] {
  if (host?.acp_profiles && host.acp_profiles.length > 0) {
    return host.acp_profiles;
  }
  const fallbackInstalled = host ? Boolean(host.acp_available) : true;
  return KNOWN_ACP_PROFILES.map((p) => ({
    id: p.id,
    title: p.title,
    command: p.id,
    installed: fallbackInstalled,
    installable: false,
    builtin: true,
  }));
}

export function isAcpProfileInstalled(
  host: Pick<HostInfo, 'acp_available' | 'acp_profiles'> | null | undefined,
  profileId: string,
): boolean {
  if (!host || !host.acp_available) return false;
  return resolveHostAcpProfiles(host).some((p) => p.id === profileId && p.installed);
}

export function hasAnyInstalledAcpProfile(
  host: Pick<HostInfo, 'acp_available' | 'acp_profiles'> | null | undefined,
): boolean {
  if (!host || !host.acp_available) return false;
  return resolveHostAcpProfiles(host).some((p) => p.installed);
}

/**
 * Pick the best default engine for a host given a preferred engine ID.
 * Keeps `preferred` when it is `'native'` or installed on `host`, otherwise selects
 * the first installed ACP profile on `host`, falling back to `'native'`.
 */
export function pickDefaultEngineForHost(
  host: Pick<HostInfo, 'acp_available' | 'acp_profiles'> | null | undefined,
  preferred: string,
): string {
  if (preferred === 'native') return 'native';
  if (!host) return preferred;
  if (!host.acp_available) return 'native';
  const profiles = resolveHostAcpProfiles(host);
  if (profiles.some((p) => p.id === preferred && p.installed)) {
    return preferred;
  }
  const firstInstalled = profiles.find((p) => p.installed);
  return firstInstalled ? firstInstalled.id : 'native';
}

export function getAcpProfileShortLabel(profileId: string, title?: string): string {
  const known = KNOWN_ACP_PROFILES.find((p) => p.id === profileId);
  if (known) return known.shortLabel;
  return title?.trim() || profileId;
}

/**
 * Prefix a session title with `[acp:<profile>] ` when backed by an ACP profile.
 */
export function formatAcpSessionTitle(title: string, acpProfile?: string | null): string {
  const clean = title.trim();
  if (!acpProfile) return clean;
  return clean ? `[acp:${acpProfile}] ${clean}` : `[acp:${acpProfile}]`;
}
