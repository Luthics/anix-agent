import { describe, expect, test } from 'bun:test';
import { computeSlashCandidates, detectAtMention } from '../src/lib/slash';
import type { BackendCapabilities, CustomSlashCommandDto } from '../src/types';

function makeCaps(overrides: Partial<BackendCapabilities> = {}): BackendCapabilities {
  return {
    kind: { type: 'native_anix' },
    supports_wal_tree: true,
    supports_fork: true,
    supports_rewind: true,
    supports_compact: true,
    supports_background_workers: true,
    supports_model_switch: true,
    available_models: [],
    model_options: [],
    effort: {
      supported: true,
      current: 'medium',
      available: ['low', 'medium', 'high'],
    },
    mode: {
      supported: true,
      active_id: 'ask',
      options: [],
    },
    available_commands: [],
    ...overrides,
  };
}

describe('detectAtMention', () => {
  test('matches @ at start of string or after whitespace, rejects emails and spaces', () => {
    expect(detectAtMention('@src/app', 8)).toEqual({ start: 0, end: 8, query: 'src/app' });
    expect(detectAtMention('read @Cargo.toml please', 16)).toEqual({
      start: 5,
      end: 16,
      query: 'Cargo.toml',
    });
    expect(detectAtMention('email foo@bar.com', 17)).toBeNull();
    expect(detectAtMention('@foo bar', 8)).toBeNull();
    expect(detectAtMention('plain text', 10)).toBeNull();
  });
});

describe('computeSlashCandidates', () => {
  test('returns null for non-slash or multiline text', () => {
    expect(computeSlashCandidates('hello', makeCaps(), [], true, [])).toBeNull();
    expect(computeSlashCandidates('/help\nmore', makeCaps(), [], true, [])).toBeNull();
  });

  test('gates nativeOnly, supports_compact, and acpRequired commands accurately', () => {
    const acpCaps = makeCaps({
      kind: { type: 'acp', profile: 'agy' },
      supports_wal_tree: false,
      supports_fork: false,
      supports_rewind: false,
      supports_compact: false,
      available_commands: ['review', '/help'], // `/help` duplicates builtin and must dedupe
    });
    const acpList = computeSlashCandidates('/', acpCaps, [], false, []) ?? [];
    const acpLabels = acpList.map((c) => c.label);
    expect(acpLabels).not.toContain('/compact');
    expect(acpLabels).not.toContain('/fork');
    expect(acpLabels).not.toContain('/acp');
    expect(acpLabels).toContain('/review');
    expect(acpLabels.filter((l) => l === '/help').length).toBe(1);

    const nativeWithCustom =
      computeSlashCandidates(
        '/comp',
        makeCaps({ supports_compact: true }),
        [],
        true,
        [
          {
            name: '/compile-check',
            description: 'Run check',
            source: 'workspace',
            kind: 'prompt',
            path: '.anix/commands/compile-check.md',
          } satisfies CustomSlashCommandDto,
        ],
      ) ?? [];
    expect(nativeWithCustom.map((c) => c.label)).toEqual(['/compact', '/compile-check']);
  });

  test('completes /mode, /effort, /model, and /acp arguments', () => {
    const caps = makeCaps({
      mode: {
        supported: true,
        active_id: 'turbo',
        options: [
          { id: 'ask', label: 'Ask', description: 'Prompt before running' },
          { id: 'turbo', label: 'Turbo', group: 'AGY', description: 'Auto-approve all' },
        ],
      },
    });
    const modeCands = computeSlashCandidates('/mode tur', caps, [], true, []) ?? [];
    expect(modeCands.map((c) => c.insertValue)).toEqual(['/mode turbo']);

    // Fallback default modes when backend advertises no explicit options.
    const defaultModes = computeSlashCandidates('/mode ', makeCaps(), [], true, []) ?? [];
    expect(defaultModes.map((c) => c.label)).toEqual(['ask', 'auto', 'plan']);

    // Effort completion marks active level.
    const efforts = computeSlashCandidates('/effort ', caps, [], true, []) ?? [];
    expect(efforts.find((e) => e.label === 'medium')?.badge).toBe('active');

    // Model completion exposes native refresh + effort subcommands and filters selectableModels.
    const models =
      computeSlashCandidates('/model gpt', makeCaps(), ['openai/gpt-5', 'anthropic/claude'], true, []) ??
      [];
    expect(models.map((m) => m.insertValue)).toEqual(['/model openai/gpt-5']);

    const acpProfiles = computeSlashCandidates('/acp ', makeCaps(), [], true, []) ?? [];
    expect(acpProfiles.map((p) => p.label)).not.toContain('gemini');
    expect(acpProfiles.map((p) => p.label)).toContain('agy');
    expect(acpProfiles.map((p) => p.label)).toContain('dsh');
    expect(acpProfiles.map((p) => p.label)).toContain('load');
  });
});
