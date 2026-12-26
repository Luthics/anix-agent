import { useEffect, useState } from 'react';
import { AlertTriangle, Bot, Loader2, Skull, Square, Terminal } from 'lucide-react';
import { fmtDuration, fmtRssKb } from '../lib/format';
import { useI18n } from '../lib/i18n';
import type {
  OsProcessTaskDto,
  SessionSubagentTaskDto,
  SessionTaskItemDto,
} from '../types';

export const STALLED_MS = 300_000;

/**
 * Lightweight 1s local elapsed-time drift clock anchored to the last snapshot update.
 * Resets to 0 immediately whenever `resetKey` changes and only runs a timer while `active`.
 */
export function useLiveDriftMs(active: boolean, resetKey?: unknown): number {
  const [tick, setTick] = useState<{ anchorMs: number; nowMs: number }>(() => {
    const now = Date.now();
    return { anchorMs: now, nowMs: now };
  });

  useEffect(() => {
    const now = Date.now();
    setTick({ anchorMs: now, nowMs: now });
  }, [resetKey]);

  useEffect(() => {
    if (!active) return;
    const id = window.setInterval(() => {
      const now = Date.now();
      setTick((prev) => ({ anchorMs: prev.anchorMs, nowMs: now }));
    }, 1000);
    return () => window.clearInterval(id);
  }, [active]);

  return Math.max(0, tick.nowMs - tick.anchorMs);
}

export interface ProcessTaskRowProps {
  proc: OsProcessTaskDto;
  driftMs: number;
  shared?: boolean;
  showCwdBadge?: boolean;
  showPoolKey?: boolean;
  disabled: boolean;
  terminating: boolean;
  forceKilling: boolean;
  onTerminate: () => void;
  onForceKill: () => void;
}

export function ProcessTaskRow({
  proc,
  driftMs,
  shared = false,
  showCwdBadge = false,
  showPoolKey = false,
  disabled,
  terminating,
  forceKilling,
  onTerminate,
  onForceKill,
}: ProcessTaskRowProps) {
  const { t } = useI18n();
  const liveSecs = proc.elapsed_secs + Math.floor(driftMs / 1000);
  const isStalled = proc.stalled || liveSecs * 1000 >= STALLED_MS;

  return (
    <div className={`anix-rt-row${isStalled ? ' stalled' : ''}`}>
      <div className="anix-rt-row-main">
        <div className="anix-rt-row-head">
          <span className="anix-rt-badge pid">PID {proc.pid}</span>
          {shared && <span className="anix-rt-badge shared">{t('tasks.shared_pool')}</span>}
          {!shared && showCwdBadge && proc.attribution === 'cwd' && (
            <span className="anix-rt-badge muted">{t('tasks.cwd_match')}</span>
          )}
          {showPoolKey && proc.pool_key && (
            <span className="anix-rt-badge muted">{proc.pool_key}</span>
          )}
          <span className="anix-rt-name">{proc.name}</span>
          <span className="anix-rt-meta">
            {fmtDuration(liveSecs * 1000)} · {fmtRssKb(proc.total_rss_kb)} ·{' '}
            {proc.total_cpu_pct.toFixed(1)}%
            {proc.child_count > 0 ? ` · +${proc.child_count}` : ''}
          </span>
          {isStalled && (
            <span className="anix-rt-badge stalled">
              <AlertTriangle size={10.5} />
              <span>{t('tasks.stalled')}</span>
            </span>
          )}
        </div>
        <div className="anix-rt-cmd" title={proc.cmdline}>
          {proc.cmdline}
        </div>
        {proc.active_child_cmdline && proc.active_child_cmdline !== proc.cmdline && (
          <div className="anix-rt-subcmd" title={proc.active_child_cmdline}>
            ↳ {proc.active_child_cmdline}
          </div>
        )}
      </div>
      {proc.killable && (
        <div className="anix-rt-actions">
          <button
            type="button"
            className="anix-rt-action-btn danger"
            disabled={disabled}
            onClick={onTerminate}
            title={t('tasks.terminate_pid_tip', { pid: proc.pid })}
          >
            {terminating ? <Loader2 size={11} className="anix-spin" /> : <Square size={10.5} />}
            <span>{t('tasks.stop_pid')}</span>
          </button>
          <button
            type="button"
            className="anix-rt-action-btn kill"
            disabled={disabled}
            onClick={onForceKill}
            title={t('tasks.force_kill_tip', { pid: proc.pid })}
          >
            {forceKilling ? <Loader2 size={11} className="anix-spin" /> : <Skull size={11} />}
            <span>{t('tasks.force_kill')}</span>
          </button>
        </div>
      )}
    </div>
  );
}

export interface AgentTaskRowProps {
  task: SessionTaskItemDto;
  driftMs: number;
  showTerminalBadge?: boolean;
  disabled: boolean;
  cancelling: boolean;
  terminatingProc: boolean;
  forceKillingProc: boolean;
  onCancel?: () => void;
  onTerminateProc?: (pid: number) => void;
  onForceKillProc?: (pid: number) => void;
}

export function AgentTaskRow({
  task,
  driftMs,
  showTerminalBadge = false,
  disabled,
  cancelling,
  terminatingProc,
  forceKillingProc,
  onCancel,
  onTerminateProc,
  onForceKillProc,
}: AgentTaskRowProps) {
  const { t } = useI18n();
  const liveMs = task.elapsed_ms + driftMs;
  const isStalled = task.stalled || liveMs >= STALLED_MS;
  const proc = task.matched_process;

  return (
    <div className={`anix-rt-row${isStalled ? ' stalled' : ''}`}>
      <div className="anix-rt-row-main">
        <div className="anix-rt-row-head">
          <Terminal size={12} className="anix-rt-icon" />
          <span className="anix-rt-name">{task.name}</span>
          {task.backgrounded && (
            <span className="anix-rt-badge accent">{t('tasks.background')}</span>
          )}
          {showTerminalBadge && task.kind === 'terminal' && (
            <span className="anix-rt-badge muted">terminal</span>
          )}
          <span className="anix-rt-meta">{fmtDuration(liveMs)}</span>
          {proc && (
            <span className="anix-rt-meta">
              · PID {proc.pid} · {fmtRssKb(proc.total_rss_kb)} · {proc.total_cpu_pct.toFixed(1)}%
            </span>
          )}
          {isStalled && (
            <span className="anix-rt-badge stalled">
              <AlertTriangle size={10.5} />
              <span>{t('tasks.stalled')}</span>
            </span>
          )}
        </div>
        {task.cmd && (
          <div className="anix-rt-cmd" title={task.cmd}>
            {task.cmd}
          </div>
        )}
        {proc?.active_child_cmdline && proc.active_child_cmdline !== task.cmd && (
          <div className="anix-rt-subcmd" title={proc.active_child_cmdline}>
            ↳ {proc.active_child_cmdline}
          </div>
        )}
      </div>
      <div className="anix-rt-actions">
        {onCancel && (
          <button
            type="button"
            className="anix-rt-action-btn"
            disabled={disabled}
            onClick={onCancel}
            title={t('tasks.cancel_acp_task_tip')}
          >
            {cancelling ? <Loader2 size={11} className="anix-spin" /> : <Square size={10.5} />}
            <span>{t('tasks.cancel')}</span>
          </button>
        )}
        {proc && proc.killable && onTerminateProc && (
          <>
            <button
              type="button"
              className="anix-rt-action-btn danger"
              disabled={disabled}
              onClick={() => onTerminateProc(proc.pid)}
              title={t('tasks.terminate_pid_tip', { pid: proc.pid })}
            >
              {terminatingProc ? (
                <Loader2 size={11} className="anix-spin" />
              ) : (
                <Square size={10.5} />
              )}
              <span>{t('tasks.stop_pid')}</span>
            </button>
            {isStalled && onForceKillProc && (
              <button
                type="button"
                className="anix-rt-action-btn kill"
                disabled={disabled}
                onClick={() => onForceKillProc(proc.pid)}
                title={t('tasks.force_kill_tip', { pid: proc.pid })}
              >
                {forceKillingProc ? (
                  <Loader2 size={11} className="anix-spin" />
                ) : (
                  <Skull size={11} />
                )}
                <span>{t('tasks.force_kill')}</span>
              </button>
            )}
          </>
        )}
      </div>
    </div>
  );
}

export interface SubagentTaskRowProps {
  sub: SessionSubagentTaskDto;
  driftMs: number;
  disabled: boolean;
  stopping: boolean;
  onStop: () => void;
}

export function SubagentTaskRow({
  sub,
  driftMs,
  disabled,
  stopping,
  onStop,
}: SubagentTaskRowProps) {
  const { t } = useI18n();
  const liveMs = sub.elapsed_ms + driftMs;

  return (
    <div className="anix-rt-row">
      <div className="anix-rt-row-main">
        <div className="anix-rt-row-head">
          <Bot size={12} className="anix-rt-icon" />
          <span className="anix-rt-name">{sub.agent}</span>
          {sub.model && <span className="anix-rt-badge muted">{sub.model}</span>}
          {sub.pid && <span className="anix-rt-badge pid">PID {sub.pid}</span>}
          <span className="anix-rt-meta">{fmtDuration(liveMs)}</span>
        </div>
        {sub.task && (
          <div className="anix-rt-cmd" title={sub.task}>
            {sub.task}
          </div>
        )}
      </div>
      <div className="anix-rt-actions">
        <button
          type="button"
          className="anix-rt-action-btn danger"
          disabled={disabled}
          onClick={onStop}
        >
          {stopping ? <Loader2 size={11} className="anix-spin" /> : <Square size={10.5} />}
          <span>{t('tasks.stop')}</span>
        </button>
      </div>
    </div>
  );
}
