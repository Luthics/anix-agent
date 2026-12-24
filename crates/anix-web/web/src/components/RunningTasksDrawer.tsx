import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Bot,
  ChevronDown,
  ChevronRight,
  Cpu,
  ExternalLink,
  Loader2,
  RefreshCw,
  Skull,
  Square,
  Terminal,
} from 'lucide-react';
import { cancelSessionTask, fetchSessionTasks } from '../api';
import { fmtBytes, fmtDuration } from '../lib/format';
import { useI18n } from '../lib/i18n';
import type {
  ActiveSubagentSnapshot,
  ActiveToolSnapshot,
  BackgroundTaskSnapshot,
  OsProcessTaskDto,
  SessionTasksResponseDto,
  WorkerSnapshot,
} from '../types';

const STALLED_MS = 300_000;

interface RunningTasksDrawerProps {
  sessionId: string;
  activeNodeId?: string | null;
  focusedWorker?: WorkerSnapshot | null;
  footerLabel: string;
  isBusy: boolean;
  onOpenTasksView?: () => void;
}

function fmtRssKb(kb: number): string {
  if (!kb || kb <= 0) return '0 B';
  return fmtBytes(kb * 1024);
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
  const [tickMs, setTickMs] = useState<number>(() => Date.now());
  const sampledAtClientRef = useRef<number>(Date.now());
  const workerSnapshotAtRef = useRef<number>(Date.now());

  const activeTools: ActiveToolSnapshot[] = focusedWorker?.active_tools ?? [];
  const bgTasks: BackgroundTaskSnapshot[] = focusedWorker?.background_tasks ?? [];
  const activeSubagents: ActiveSubagentSnapshot[] = focusedWorker?.active_subagents ?? [];

  // Track when worker snapshot updates so local elapsed tickers stay smooth without polling.
  useEffect(() => {
    workerSnapshotAtRef.current = Date.now();
  }, [focusedWorker]);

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
        sampledAtClientRef.current = Date.now();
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
  useEffect(() => {
    if (!hasAnyLiveItem && !expanded) return;
    const id = window.setInterval(() => setTickMs(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [hasAnyLiveItem, expanded]);

  const snapshotDriftMs = Math.max(0, tickMs - workerSnapshotAtRef.current);
  const apiDriftMs = Math.max(0, tickMs - sampledAtClientRef.current);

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
    const liveSecs = proc.elapsed_secs + Math.floor(apiDriftMs / 1000);
    const isStalled = proc.stalled || liveSecs >= 300;
    const termKey = `proc-term-${proc.pid}`;
    const killKey = `proc-kill-${proc.pid}`;
    return (
      <div
        key={`${shared ? 'shared' : 'proc'}-${proc.pid}`}
        className={`anix-rt-row${isStalled ? ' stalled' : ''}`}
      >
        <div className="anix-rt-row-main">
          <div className="anix-rt-row-head">
            <span className="anix-rt-badge pid">PID {proc.pid}</span>
            {shared && <span className="anix-rt-badge shared">{t('tasks.shared_pool')}</span>}
            {!shared && proc.attribution === 'cwd' && (
              <span className="anix-rt-badge muted">{t('tasks.cwd_match')}</span>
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
              disabled={busyAction !== null}
              onClick={() =>
                handleCancel(termKey, { kind: 'process', pid: proc.pid, force: false })
              }
              title={t('tasks.terminate_pid_tip', { pid: proc.pid })}
            >
              {busyAction === termKey ? (
                <Loader2 size={11} className="anix-spin" />
              ) : (
                <Square size={10.5} />
              )}
              <span>{t('tasks.stop_pid')}</span>
            </button>
            <button
              type="button"
              className="anix-rt-action-btn kill"
              disabled={busyAction !== null}
              onClick={() =>
                handleCancel(killKey, { kind: 'process', pid: proc.pid, force: true })
              }
              title={t('tasks.force_kill_tip', { pid: proc.pid })}
            >
              {busyAction === killKey ? (
                <Loader2 size={11} className="anix-spin" />
              ) : (
                <Skull size={11} />
              )}
              <span>{t('tasks.force_kill')}</span>
            </button>
          </div>
        )}
      </div>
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
                const liveMs = task.elapsed_ms + apiDriftMs;
                const isStalled = task.stalled || liveMs >= STALLED_MS;
                const proc = task.matched_process;
                const cancelKey = `task-${task.kind}-${task.id}`;
                const killKey = proc ? `task-kill-${proc.pid}` : '';
                const forceKey = proc ? `task-force-${proc.pid}` : '';
                return (
                  <div
                    key={`${task.worker_id}:${task.kind}:${task.id}`}
                    className={`anix-rt-row${isStalled ? ' stalled' : ''}`}
                  >
                    <div className="anix-rt-row-main">
                      <div className="anix-rt-row-head">
                        <Terminal size={12} className="anix-rt-icon" />
                        <span className="anix-rt-name">{task.name}</span>
                        {task.backgrounded && (
                          <span className="anix-rt-badge accent">{t('tasks.background')}</span>
                        )}
                        {task.kind === 'terminal' && (
                          <span className="anix-rt-badge muted">terminal</span>
                        )}
                        <span className="anix-rt-meta">{fmtDuration(liveMs)}</span>
                        {proc && (
                          <span className="anix-rt-meta">
                            · PID {proc.pid} · {fmtRssKb(proc.total_rss_kb)} ·{' '}
                            {proc.total_cpu_pct.toFixed(1)}%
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
                      {(task.cancellable || task.kind === 'terminal' || task.kind === 'tool_call') && (
                        <button
                          type="button"
                          className="anix-rt-action-btn"
                          disabled={busyAction !== null}
                          onClick={() =>
                            handleCancel(cancelKey, {
                              kind: task.kind === 'terminal' ? 'terminal' : 'tool_call',
                              worker_id: task.worker_id,
                              task_id: task.terminal_id || task.id,
                            })
                          }
                          title={t('tasks.cancel_acp_task_tip')}
                        >
                          {busyAction === cancelKey ? (
                            <Loader2 size={11} className="anix-spin" />
                          ) : (
                            <Square size={10.5} />
                          )}
                          <span>{t('tasks.cancel')}</span>
                        </button>
                      )}
                      {proc && proc.killable && (
                        <>
                          <button
                            type="button"
                            className="anix-rt-action-btn danger"
                            disabled={busyAction !== null}
                            onClick={() =>
                              handleCancel(killKey, {
                                kind: 'process',
                                pid: proc.pid,
                                force: false,
                              })
                            }
                            title={t('tasks.terminate_pid_tip', { pid: proc.pid })}
                          >
                            {busyAction === killKey ? (
                              <Loader2 size={11} className="anix-spin" />
                            ) : (
                              <Square size={10.5} />
                            )}
                            <span>{t('tasks.stop_pid')}</span>
                          </button>
                          {isStalled && (
                            <button
                              type="button"
                              className="anix-rt-action-btn kill"
                              disabled={busyAction !== null}
                              onClick={() =>
                                handleCancel(forceKey, {
                                  kind: 'process',
                                  pid: proc.pid,
                                  force: true,
                                })
                              }
                              title={t('tasks.force_kill_tip', { pid: proc.pid })}
                            >
                              {busyAction === forceKey ? (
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
              })}
            </div>
          )}

          {data && data.subagents.length > 0 && (
            <div className="anix-rt-section">
              <div className="anix-rt-section-label">{t('tasks.subagents_section')}</div>
              {data.subagents.map((sub) => {
                const liveMs = sub.elapsed_ms + apiDriftMs;
                const stopKey = `sub-${sub.id}`;
                return (
                  <div key={`${sub.worker_id}:${sub.id}`} className="anix-rt-row">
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
                        disabled={busyAction !== null}
                        onClick={() =>
                          handleCancel(stopKey, {
                            kind: 'subagent',
                            task_id: sub.id,
                            pid: sub.pid ?? undefined,
                          })
                        }
                      >
                        {busyAction === stopKey ? (
                          <Loader2 size={11} className="anix-spin" />
                        ) : (
                          <Square size={10.5} />
                        )}
                        <span>{t('tasks.stop')}</span>
                      </button>
                    </div>
                  </div>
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
