import { describe, expect, test } from 'bun:test';
import {
  getAcpProfileShortLabel,
  hasAnyInstalledAcpProfile,
  isAcpProfileInstalled,
  pickDefaultEngineForHost,
  resolveHostAcpProfiles,
} from '../src/lib/acpProfiles';
import type { AcpProfileStatusDto } from '../src/types';

const makeProfile = (
  id: string,
  installed: boolean,
  extra: Partial<AcpProfileStatusDto> = {},
): AcpProfileStatusDto => ({
  id,
  title: id.toUpperCase(),
  command: `${id}-acp`,
  installed,
  installable: !installed && (id === 'codex' || id === 'claude'),
  builtin: true,
  ...extra,
});

describe('acpProfiles host resolution', () => {
  test('uses host.acp_profiles when present, including custom profiles', () => {
    const profiles = resolveHostAcpProfiles({
      acp_available: true,
      acp_profiles: [
        makeProfile('agy', false),
        makeProfile('codex', true),
        makeProfile('my-agent', true, { title: 'My Agent', builtin: false }),
      ],
    });
    expect(profiles.map((p) => p.id)).toEqual(['agy', 'codex', 'my-agent']);
    expect(profiles[0].installed).toBe(false);
    expect(profiles[1].installed).toBe(true);
    expect(profiles[2].builtin).toBe(false);
  });

  test('falls back to built-ins for legacy hosts without acp_profiles', () => {
    const legacyAvailable = resolveHostAcpProfiles({ acp_available: true });
    expect(legacyAvailable.length).toBeGreaterThanOrEqual(4);
    expect(legacyAvailable.every((p) => p.installed && !p.installable)).toBe(true);

    const legacyUnavailable = resolveHostAcpProfiles({ acp_available: false });
    expect(legacyUnavailable.every((p) => !p.installed)).toBe(true);
  });

  test('pickDefaultEngineForHost keeps preferred when installed, else picks first installed, else native', () => {
    const hostWithCodexOnly = {
      acp_available: true,
      acp_profiles: [
        makeProfile('agy', false),
        makeProfile('claude', false),
        makeProfile('codex', true),
        makeProfile('dsh', false),
      ],
    };
    expect(pickDefaultEngineForHost(hostWithCodexOnly, 'agy')).toBe('codex');
    expect(pickDefaultEngineForHost(hostWithCodexOnly, 'codex')).toBe('codex');
    expect(pickDefaultEngineForHost(hostWithCodexOnly, 'native')).toBe('native');

    const hostWithNoneInstalled = {
      acp_available: true,
      acp_profiles: [
        makeProfile('agy', false),
        makeProfile('claude', false),
        makeProfile('codex', false),
        makeProfile('dsh', false),
      ],
    };
    expect(pickDefaultEngineForHost(hostWithNoneInstalled, 'agy')).toBe('native');
    expect(hasAnyInstalledAcpProfile(hostWithNoneInstalled)).toBe(false);

    const hostWithBridgeMissing = {
      acp_available: false,
      acp_profiles: [makeProfile('codex', true)],
    };
    expect(pickDefaultEngineForHost(hostWithBridgeMissing, 'codex')).toBe('native');
    expect(isAcpProfileInstalled(hostWithBridgeMissing, 'codex')).toBe(false);
    expect(hasAnyInstalledAcpProfile(hostWithBridgeMissing)).toBe(false);
  });

  test('getAcpProfileShortLabel uses shortLabel for built-ins and title/id for custom', () => {
    expect(getAcpProfileShortLabel('agy')).toBe('AGY');
    expect(getAcpProfileShortLabel('codex')).toBe('Codex');
    expect(getAcpProfileShortLabel('my-bot', 'My Bot')).toBe('My Bot');
    expect(getAcpProfileShortLabel('my-bot')).toBe('my-bot');
  });
});
