import { describe, expect, it } from 'bun:test';
import { parsePlanToolCall } from '../src/lib/planTool';

describe('parsePlanToolCall', () => {
  it('parses agy update_steps JSON into structured steps and active summary', () => {
    const input = JSON.stringify({
      steps: [
        { title: 'Inspect codebase', status: 'done' },
        { title: 'Implement feature', status: 'in_progress' },
        { title: 'Run tests', status: 'pending' },
      ],
    });
    const parsed = parsePlanToolCall('update_steps', input);
    expect(parsed).not.toBeNull();
    expect(parsed?.steps.length).toBe(3);
    expect(parsed?.doneCount).toBe(1);
    expect(parsed?.activeStep?.title).toBe('Implement feature');
    expect(parsed?.summary).toBe('Implement feature (1/3)');
  });

  it('parses claude TodoWrite with completed/cancelled/failed statuses', () => {
    const input = JSON.stringify({
      todos: [
        { content: 'Read files', status: 'completed' },
        { content: 'Old approach', status: 'cancelled' },
        { content: 'Broken check', status: 'failed' },
      ],
    });
    const parsed = parsePlanToolCall('TodoWrite', input);
    expect(parsed).not.toBeNull();
    expect(parsed?.steps.map((s) => s.status)).toEqual(['done', 'skipped', 'failed']);
    expect(parsed?.failedCount).toBe(1);
  });

  it('summarizes completed checklists cleanly and ignores non-plan tools', () => {
    const input = JSON.stringify({
      plan: [
        { step: 'Step A', status: 'completed' },
        { step: 'Step B', status: 'done' },
      ],
    });
    const parsed = parsePlanToolCall('update_plan', input);
    expect(parsed?.summary).toBe('All 2 steps completed');
    expect(parsed?.allDone).toBe(true);
    expect(parsePlanToolCall('run_command', input)).toBeNull();
  });

  it('recognizes ACP generic other tool kind carrying update_steps checklist', () => {
    const input = JSON.stringify({
      steps: [
        { title: 'Audit ACP bridge', status: 'done' },
        { title: 'Wire UI drawer', status: 'in_progress' },
      ],
    });
    const parsed = parsePlanToolCall('other', input, 'update_steps');
    expect(parsed?.steps.length).toBe(2);
    expect(parsed?.headline).toBe('Wire UI drawer');
    // Unrelated generic tool without status field must NOT be mistaken for a plan
    const unrelated = JSON.stringify({ steps: [{ title: 'not a plan' }] });
    expect(parsePlanToolCall('other', unrelated, 'some_other_tool')).toBeNull();
  });
});
