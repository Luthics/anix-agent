import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  AlertTriangle,
  ChevronDown,
  ChevronRight,
  Cpu,
  ExternalLink,
  Loader2,
  RefreshCw,
} from 'lucide-react';
import { cancelSessionTask, fetchSessionTasks } from '../api';
import { fmtDuration } from '../lib/format';
import { useI18n } from '../lib/i18n';
import {
  AgentTaskRow,
  ProcessTaskRow,
  STALLED_MS,
  SubagentTaskRow,
  useLiveDriftMs,
} from './TaskRows';
import type {
  ActiveSubagentSnapshot,
  ActiveToolSnapshot,
  BackgroundTaskSnapshot,
  OsProcessTaskDto,
  SessionTasksResponseDto,
  WorkerSnapshot,
} from '../types';

interface RunningTasksDrawerProps {
  sessionId: string;
  activeNodeId?: string | null;
  focusedWorker?: WorkerSnapshot | null;
  footerLabel: string;
  isBusy: boolean;
  onOpenTasksView?: () => void;
}

export function RunningTasksDrawer({
  sessionId,
  activeNodeId,
  focusedWorker,
  footerLabel,
  isBusy,
  onOpenTasksView,
}: RunningTasksDrawerProps) {
  const { t } = useI18n();
  const [expanded, setExpanded] = useState(false);
  const [data, setData] = useState<SessionTasksResponseDto | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [busyAction, setBusyAction] = useState<string | null>(null);

  const activeTools: ActiveToolSnapshot[] = focusedWorker?.active_tools ?? [];
  const bgTasks: BackgroundTaskSnapshot[] = focusedWorker?.background_tasks ?? [];
  const activeSubagents: ActiveSubagentSnapshot[] = focusedWorker?.active_subagents ?? [];

  // Reset drawer state on session/node switch.
  useEffect(() => {
    setExpanded(false);
    setData(null);
    setError(null);
    setBusyAction(null);
  }, [sessionId, activeNodeId]);

  const loadTasks = useCallback(
    async (silent = false) => {
      if (!silent) setLoading(true);
      try {
        const res = await fetchSessionTasks(sessionId, activeNodeId ?? null);
        setData(res);
        setError(null);
      } catch (err) {
        setError(err instanceof Error ? err.message : String(err));
      } finally {
        if (!silent) setLoading(false);
      }
    },
    [sessionId, activeNodeId],
  );

  // On-demand OS process fetch ONLY while drawer is expanded (3s live refresh while open).
  useEffect(() => {
    if (!expanded) return;
    void loadTasks(false);
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') {
        void loadTasks(true);
      }
    }, 3000);
    return () => window.clearInterval(timer);
  }, [expanded, loadTasks]);

  // Lightweight 1s visual clock ONLY when something is running or drawer is expanded.
  const hasAnyLiveItem =
    isBusy || activeTools.length > 0 || bgTasks.length > 0 || activeSubagents.length > 0;
  const snapshotDriftMs = useLiveDriftMs(hasAnyLiveItem || expanded, focusedWorker);
  const apiDriftMs = useLiveDriftMs(expanded && data !== null, data);

  const summary = useMemo(() => {
    const toolCount = Math.max(activeTools.length, data?.tasks.length ?? 0);
    const bgCount = bgTasks.length;
    const subCount = Math.max(activeSubagents.length, data?.subagents.length ?? 0);
    const procCount = (data?.processes.length ?? 0) + (data?.shared_processes.length ?? 0);

    let maxElapsed = 0;
    for (const tool of activeTools) {
      maxElapsed = Math.max(maxElapsed, tool.elapsed_ms + snapshotDriftMs);
    }
    for (const bg of bgTasks) {
      maxElapsed = Math.max(maxElapsed, bg.elapsed_ms + snapshotDriftMs);
    }
    for (const sub of activeSubagents) {
      maxElapsed = Math.max(maxElapsed, sub.elapsed_ms + snapshotDriftMs);
    }
    if (data) {
      for (const task of data.tasks) {
        maxElapsed = Math.max(maxElapsed, task.elapsed_ms + apiDriftMs);
      }
      for (const p of data.processes) {
        maxElapsed = Math.max(maxElapsed, p.elapsed_secs * 1000 + apiDriftMs);
      }
    }

    const stalled =
      (data?.stalled_count ?? 0) > 0 ||
      maxElapsed >= STALLED_MS;
    return {
      totalTasks: Math.max(toolCount, bgCount) + subCount,
      bgCount,
      procCount,
      maxElapsed,
      stalled,
    };
  }, [activeTools, bgTasks, activeSubagents, data, snapshotDriftMs, apiDriftMs]);

  const handleCancel = useCallback(
    async (
      key: string,
      payload: Parameters<typeof cancelSessionTask>[1],
    ) => {
      setBusyAction(key);
      setError(null);
      try {
        await cancelSessionTask(sessionId, payload, activeNodeId ?? null);
        window.setTimeout(() => {
          void loadTasks(true);
        }, 350);
      } catch (err) {
        setError(err instanceof Error ? err.message : String(err));
      } finally {
        setBusyAction(null);
      }
    },
    [sessionId, activeNodeId, loadTasks],
  );

  // Build unmatched OS processes list (exclude PIDs already embedded inside a matched task card).
  const unmatchedProcs = useMemo<OsProcessTaskDto[]>(() => {
    if (!data) return [];
    const matchedPids = new Set<number>();
    for (const task of data.tasks) {
      if (task.matched_pid) matchedPids.add(task.matched_pid);
    }
    return data.processes.filter((p) => !matchedPids.has(p.pid));
  }, [data]);

  const sharedProcs = data?.shared_processes ?? [];

  const renderProcessRow = (proc: OsProcessTaskDto, shared = false) => {
    const termKey = `proc-term-${proc.pid}`;
    const killKey = `proc-kill-${proc.pid}`;
    return (
      <ProcessTaskRow
        key={`${shared ? 'shared' : 'proc'}-${proc.pid}`}
        proc={proc}
        driftMs={apiDriftMs}
        shared={shared}
        showCwdBadge
        disabled={busyAction !== null}
        terminating={busyAction === termKey}
        forceKilling={busyAction === killKey}
        onTerminate={() => handleCancel(termKey, { kind: 'process', pid: proc.pid, force: false })}
        onForceKill={() => handleCancel(killKey, { kind: 'process', pid: proc.pid, force: true })}
      />
    );
  };

  return (
    <div className={`anix-rt-wrap${expanded ? ' expanded' : ''}`}>
      <div
        role="button"
        tabIndex={0}
        className="anix-running-footer anix-rt-trigger"
        onClick={() => setExpanded((prev) => !prev)}
        onKeyDown={(e) => {
          if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            setExpanded((prev) => !prev);
          }
        }}
        title={t('tasks.toggle_drawer_tip')}
      >
        <Loader2 size={14} className="anix-spin" />
        <span className="anix-shimmer-text">{footerLabel}</span>
        {summary.maxElapsed >= 1000 && (
          <span className="anix-rt-pill elapsed">{fmtDuration(summary.maxElapsed)}</span>
        )}
        {summary.totalTasks > 1 && (
          <span className="anix-rt-pill">
            {t('tasks.count_pill', { count: summary.totalTasks })}
          </span>
        )}
        {summary.bgCount > 0 && (
          <span className="anix-rt-pill accent">
            {t('tasks.bg_pill', { count: summary.bgCount })}
          </span>
        )}
        {summary.stalled && (
          <span className="anix-rt-pill stalled">
            <AlertTriangle size={11} />
            <span>{t('tasks.stalled')}</span>
          </span>
        )}
        <span className="anix-rt-chevron">
          <span>{expanded ? t('tasks.hide_details') : t('tasks.inspect_tasks')}</span>
          {expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
        </span>
      </div>

      {expanded && (
        <div className="anix-rt-drawer">
          <div className="anix-rt-drawer-head">
            <div className="anix-rt-drawer-title">
              <Cpu size={13} />
              <span>{t('tasks.session_drawer_title')}</span>
              {summary.procCount > 0 && (
                <span className="anix-rt-badge muted">
                  {t('tasks.os_procs_badge', { count: summary.procCount })}
                </span>
              )}
            </div>
            <div className="anix-rt-drawer-controls">
              <button
                type="button"
                className="anix-rt-mini-btn"
                onClick={() => void loadTasks(false)}
                disabled={loading}
                title={t('tasks.refresh')}
              >
                <RefreshCw size={12} className={loading ? 'anix-spin' : undefined} />
                <span>{t('tasks.refresh')}</span>
              </button>
              {onOpenTasksView && (
                <button
                  type="button"
                  className="anix-rt-mini-btn"
                  onClick={onOpenTasksView}
                  title={t('tasks.open_global_view')}
                >
                  <ExternalLink size={12} />
                  <span>{t('tasks.open_global_view')}</span>
                </button>
              )}
            </div>
          </div>

          {error && <div className="anix-rt-error">{error}</div>}

          {!data && loading && (
            <div className="anix-rt-empty">
              <Loader2 size={13} className="anix-spin" />
              <span>{t('tasks.scanning_processes')}</span>
            </div>
          )}

          {data &&
            data.tasks.length === 0 &&
            data.subagents.length === 0 &&
            unmatchedProcs.length === 0 &&
            sharedProcs.length === 0 && (
              <div className="anix-rt-empty">
                <span>{t('tasks.no_os_tasks_for_session')}</span>
              </div>
            )}

          {data && data.tasks.length > 0 && (
            <div className="anix-rt-section">
              {data.tasks.map((task) => {
                const proc = task.matched_process;
                const cancelKey = `task-${task.kind}-${task.id}`;
                const killKey = proc ? `task-kill-${proc.pid}` : '';
                const forceKey = proc ? `task-force-${proc.pid}` : '';
                const canCancel =
                  task.cancellable || task.kind === 'terminal' || task.kind === 'tool_call';
                return (
                  <AgentTaskRow
                    key={`${task.worker_id}:${task.kind}:${task.id}`}
                    task={task}
                    driftMs={apiDriftMs}
                    showTerminalBadge
                    disabled={busyAction !== null}
                    cancelling={busyAction === cancelKey}
                    terminatingProc={Boolean(killKey && busyAction === killKey)}
                    forceKillingProc={Boolean(forceKey && busyAction === forceKey)}
                    onCancel={
                      canCancel
                        ? () =>
                            handleCancel(cancelKey, {
                              kind: task.kind === 'terminal' ? 'terminal' : 'tool_call',
                              worker_id: task.worker_id,
                              task_id: task.terminal_id || task.id,
                            })
                        : undefined
                    }
                    onTerminateProc={(pid) =>
                      handleCancel(killKey, { kind: 'process', pid, force: false })
                    }
                    onForceKillProc={(pid) =>
                      handleCancel(forceKey, { kind: 'process', pid, force: true })
                    }
                  />
                );
              })}
            </div>
          )}

          {data && data.subagents.length > 0 && (
            <div className="anix-rt-section">
              <div className="anix-rt-section-label">{t('tasks.subagents_section')}</div>
              {data.subagents.map((sub) => {
                const stopKey = `sub-${sub.id}`;
                return (
                  <SubagentTaskRow
                    key={`${sub.worker_id}:${sub.id}`}
                    sub={sub}
                    driftMs={apiDriftMs}
                    disabled={busyAction !== null}
                    stopping={busyAction === stopKey}
                    onStop={() =>
                      handleCancel(stopKey, {
                        kind: 'subagent',
                        task_id: sub.id,
                        pid: sub.pid ?? undefined,
                      })
                    }
                  />
                );
              })}
            </div>
          )}

          {unmatchedProcs.length > 0 && (
            <div className="anix-rt-section">
              <div className="anix-rt-section-label">{t('tasks.os_processes_section')}</div>
              {unmatchedProcs.map((p) => renderProcessRow(p, false))}
            </div>
          )}

          {sharedProcs.length > 0 && (
            <div className="anix-rt-section">
              <div className="anix-rt-section-label">{t('tasks.shared_pool_section')}</div>
              {sharedProcs.map((p) => renderProcessRow(p, true))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
