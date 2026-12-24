import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  AlertTriangle,
  Bot,
  Cpu,
  ExternalLink,
  Loader2,
  Menu,
  Pause,
  Play,
  Puzzle,
  RefreshCw,
  Search,
  Server,
  Skull,
  Square,
  Terminal,
  Workflow,
} from 'lucide-react';
import { fetchClusterTasks, killRuntimeTask } from '../api';
import { cleanSessionTitle, fmtBytes, fmtDuration } from '../lib/format';
import { useI18n } from '../lib/i18n';
import type {
  ClusterNodeTasksEntryDto,
  ClusterTasksResponseDto,
  OsProcessTaskDto,
} from '../types';

type TaskCategoryFilter = 'all' | 'agent' | 'subagents' | 'workflows' | 'plugins';

interface TasksViewProps {
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  selectedNodeId: string | null;
  onSelectNodeId: (nodeId: string | null) => void;
  onOpenSession: (hostNodeId: string | null, sessionId: string) => void;
  onOpenWorkflow?: (runId: string) => void;
  onToast?: (text: string, kind?: 'info' | 'error' | 'success') => void;
}

function fmtRssKb(kb: number): string {
  if (!kb || kb <= 0) return '0 B';
  return fmtBytes(kb * 1024);
}

export function TasksView({
  isMobile,
  onOpenMobileMenu,
  selectedNodeId,
  onSelectNodeId,
  onOpenSession,
  onOpenWorkflow,
  onToast,
}: TasksViewProps) {
  const { t } = useI18n();
  const [data, setData] = useState<ClusterTasksResponseDto | null>(null);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [autoRefresh, setAutoRefresh] = useState(true);
  const [category, setCategory] = useState<TaskCategoryFilter>('all');
  const [stalledOnly, setStalledOnly] = useState(false);
  const [query, setQuery] = useState('');
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [tickMs, setTickMs] = useState<number>(() => Date.now());
  const sampledClientAtRef = useRef<number>(Date.now());

  const loadClusterTasks = useCallback(async (silent = false) => {
    if (silent) {
      setRefreshing(true);
    } else {
      setLoading((prev) => prev || data === null);
      setRefreshing(true);
    }
    try {
      const res = await fetchClusterTasks();
      sampledClientAtRef.current = Date.now();
      setData(res);
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
      setRefreshing(false);
    }
  }, [data]);

  // Initial on-demand fetch + optional 5s live refresh strictly while mounted & visible.
  useEffect(() => {
    void loadClusterTasks(false);
  }, []);

  useEffect(() => {
    if (!autoRefresh) return;
    const timer = window.setInterval(() => {
      if (document.visibilityState === 'visible') {
        void loadClusterTasks(true);
      }
    }, 5000);
    return () => window.clearInterval(timer);
  }, [autoRefresh, loadClusterTasks]);

  useEffect(() => {
    const id = window.setInterval(() => setTickMs(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, []);

  const driftMs = Math.max(0, tickMs - sampledClientAtRef.current);

  const runKillAction = useCallback(
    async (
      key: string,
      node: ClusterNodeTasksEntryDto,
      req: Parameters<typeof killRuntimeTask>[0],
      successMsg: string,
    ) => {
      setBusyKey(key);
      try {
        await killRuntimeTask(req, node.is_local ? null : node.node_id);
        onToast?.(successMsg, 'success');
        window.setTimeout(() => {
          void loadClusterTasks(true);
        }, 350);
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        onToast?.(t('tasks.action_failed', { error: msg }), 'error');
      } finally {
        setBusyKey(null);
      }
    },
    [loadClusterTasks, onToast, t],
  );

  const normQuery = query.trim().toLowerCase();

  const matchesText = useCallback(
    (fields: Array<string | number | null | undefined>) => {
      if (!normQuery) return true;
      for (const f of fields) {
        if (f !== null && f !== undefined && String(f).toLowerCase().includes(normQuery)) {
          return true;
        }
      }
      return false;
    },
    [normQuery],
  );

  const visibleNodes = useMemo(() => {
    if (!data) return [];
    if (!selectedNodeId) return data.nodes;
    return data.nodes.filter((n) => n.node_id === selectedNodeId);
  }, [data, selectedNodeId]);

  const totals = data?.totals ?? {
    active_sessions: 0,
    agent_tasks: 0,
    processes: 0,
    subagents: 0,
    workflows: 0,
    plugin_services: 0,
    stalled: 0,
  };

  const renderProcessCard = (
    node: ClusterNodeTasksEntryDto,
    proc: OsProcessTaskDto,
    isShared: boolean,
  ) => {
    const liveSecs = proc.elapsed_secs + Math.floor(driftMs / 1000);
    const isStalled = proc.stalled || liveSecs >= 300;
    const stopKey = `${node.node_id}:proc:${proc.pid}:term`;
    const killKey = `${node.node_id}:proc:${proc.pid}:kill`;
    return (
      <div
        key={`${node.node_id}:${isShared ? 'shared' : 'proc'}:${proc.pid}`}
        className={`anix-rt-row${isStalled ? ' stalled' : ''}`}
      >
        <div className="anix-rt-row-main">
          <div className="anix-rt-row-head">
            <span className="anix-rt-badge pid">PID {proc.pid}</span>
            {isShared && <span className="anix-rt-badge shared">{t('tasks.shared_pool')}</span>}
            {proc.pool_key && <span className="anix-rt-badge muted">{proc.pool_key}</span>}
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
              disabled={busyKey !== null}
              onClick={() =>
                runKillAction(
                  stopKey,
                  node,
                  { target_type: 'process', pid: proc.pid, force: false },
                  t('tasks.killed_pid_toast', { pid: proc.pid }),
                )
              }
              title={t('tasks.terminate_pid_tip', { pid: proc.pid })}
            >
              {busyKey === stopKey ? (
                <Loader2 size={11} className="anix-spin" />
              ) : (
                <Square size={10.5} />
              )}
              <span>{t('tasks.stop_pid')}</span>
            </button>
            <button
              type="button"
              className="anix-rt-action-btn kill"
              disabled={busyKey !== null}
              onClick={() =>
                runKillAction(
                  killKey,
                  node,
                  { target_type: 'process', pid: proc.pid, force: true },
                  t('tasks.killed_pid_toast', { pid: proc.pid }),
                )
              }
              title={t('tasks.force_kill_tip', { pid: proc.pid })}
            >
              {busyKey === killKey ? (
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

  let renderedAnyItem = false;

  return (
    <div className="anix-tasks-root">
      <header className="anix-tasks-header">
        <div className="anix-tasks-title-wrap">
          {isMobile && (
            <button
              type="button"
              className="anix-icon-btn"
              onClick={onOpenMobileMenu}
              aria-label="Open menu"
            >
              <Menu size={18} />
            </button>
          )}
          <div className="anix-tasks-title-icon">
            <Activity size={17} />
          </div>
          <div>
            <h1 className="anix-tasks-title">{t('tasks.title')}</h1>
            <p className="anix-tasks-subtitle">{t('tasks.subtitle')}</p>
          </div>
        </div>
        <div className="anix-tasks-head-actions">
          <button
            type="button"
            className={`anix-tasks-btn${autoRefresh ? ' active' : ''}`}
            onClick={() => setAutoRefresh((v) => !v)}
            title={t('tasks.auto_refresh_tip')}
          >
            {autoRefresh ? <Pause size={13} /> : <Play size={13} />}
            <span>{autoRefresh ? t('tasks.live_on') : t('tasks.live_off')}</span>
          </button>
          <button
            type="button"
            className="anix-tasks-btn"
            onClick={() => void loadClusterTasks(false)}
            disabled={refreshing}
          >
            <RefreshCw size={13} className={refreshing ? 'anix-spin' : undefined} />
            <span>{t('tasks.refresh')}</span>
          </button>
        </div>
      </header>

      <div className="anix-tasks-kpis">
        <div className="anix-tasks-kpi">
          <span className="anix-tasks-kpi-label">{t('tasks.kpi_agent_tasks')}</span>
          <span className="anix-tasks-kpi-value">{totals.agent_tasks}</span>
          <span className="anix-tasks-kpi-sub">
            {t('tasks.kpi_sessions_sub', { count: totals.active_sessions })}
          </span>
        </div>
        <div className="anix-tasks-kpi">
          <span className="anix-tasks-kpi-label">{t('tasks.kpi_processes')}</span>
          <span className="anix-tasks-kpi-value">{totals.processes}</span>
          <span className="anix-tasks-kpi-sub">{t('tasks.kpi_processes_sub')}</span>
        </div>
        <div className="anix-tasks-kpi">
          <span className="anix-tasks-kpi-label">{t('tasks.kpi_subagents')}</span>
          <span className="anix-tasks-kpi-value">{totals.subagents}</span>
          <span className="anix-tasks-kpi-sub">{t('tasks.kpi_subagents_sub')}</span>
        </div>
        <div className="anix-tasks-kpi">
          <span className="anix-tasks-kpi-label">{t('tasks.kpi_workflows')}</span>
          <span className="anix-tasks-kpi-value">{totals.workflows}</span>
          <span className="anix-tasks-kpi-sub">{t('tasks.kpi_workflows_sub')}</span>
        </div>
        <div className="anix-tasks-kpi">
          <span className="anix-tasks-kpi-label">{t('tasks.kpi_plugins')}</span>
          <span className="anix-tasks-kpi-value">{totals.plugin_services}</span>
          <span className="anix-tasks-kpi-sub">{t('tasks.kpi_plugins_sub')}</span>
        </div>
        <div className={`anix-tasks-kpi${totals.stalled > 0 ? ' stalled' : ''}`}>
          <span className="anix-tasks-kpi-label">{t('tasks.kpi_stalled')}</span>
          <span className="anix-tasks-kpi-value">{totals.stalled}</span>
          <span className="anix-tasks-kpi-sub">{t('tasks.kpi_stalled_sub')}</span>
        </div>
      </div>

      <div className="anix-tasks-toolbar">
        <div className="anix-tasks-pills" role="group" aria-label="Node filter">
          <button
            type="button"
            className={`anix-tasks-pill${selectedNodeId === null ? ' active' : ''}`}
            onClick={() => onSelectNodeId(null)}
          >
            <Server size={12} />
            <span>{t('sidebar.all_nodes')}</span>
          </button>
          {(data?.nodes ?? []).map((n) => {
            const count = n.snapshot
              ? n.snapshot.totals.agent_tasks +
                n.snapshot.totals.processes +
                n.snapshot.totals.workflows +
                n.snapshot.totals.plugin_services
              : 0;
            const hasStalled = (n.snapshot?.totals.stalled ?? 0) > 0;
            return (
              <button
                key={n.node_id}
                type="button"
                className={`anix-tasks-pill${selectedNodeId === n.node_id ? ' active' : ''}${
                  !n.online ? ' offline' : ''
                }`}
                onClick={() => onSelectNodeId(n.node_id)}
                title={n.error || `${n.node_id} (${n.os}/${n.arch})`}
              >
                <span
                  className={`anix-tasks-dot${
                    !n.online ? ' off' : hasStalled ? ' warn' : ' on'
                  }`}
                />
                <span>{n.node_id}</span>
                {n.is_local && <span className="anix-tasks-pill-tag">{t('tasks.local_tag')}</span>}
                {count > 0 && <span className="anix-tasks-pill-count">{count}</span>}
              </button>
            );
          })}
        </div>

        <div className="anix-tasks-filters">
          <div className="anix-tasks-cat-tabs" role="tablist">
            {(
              [
                ['all', t('common.all')],
                ['agent', t('tasks.cat_agent')],
                ['subagents', t('tasks.cat_subagents')],
                ['workflows', t('tasks.cat_workflows')],
                ['plugins', t('tasks.cat_plugins')],
              ] as const
            ).map(([cat, label]) => (
              <button
                key={cat}
                type="button"
                role="tab"
                aria-selected={category === cat}
                className={`anix-tasks-cat-tab${category === cat ? ' active' : ''}`}
                onClick={() => setCategory(cat)}
              >
                {label}
              </button>
            ))}
          </div>

          <div className="anix-tasks-search-wrap">
            <Search size={13} className="anix-tasks-search-icon" />
            <input
              type="text"
              className="anix-tasks-search"
              placeholder={t('tasks.search_placeholder')}
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
          </div>

          {totals.stalled > 0 && (
            <button
              type="button"
              className={`anix-tasks-pill${stalledOnly ? ' active stalled' : ''}`}
              onClick={() => setStalledOnly((v) => !v)}
            >
              <AlertTriangle size={12} />
              <span>{t('tasks.stalled_only', { count: totals.stalled })}</span>
            </button>
          )}
        </div>
      </div>

      {error && <div className="anix-rt-error">{error}</div>}

      <div className="anix-tasks-body">
        {loading && !data ? (
          <div className="anix-tasks-empty">
            <Loader2 size={18} className="anix-spin" />
            <span>{t('tasks.loading_cluster')}</span>
          </div>
        ) : (
          <>
            {visibleNodes.map((node) => {
              const snap = node.snapshot;
              if (!snap) {
                return (
                  <section key={node.node_id} className="anix-tasks-node-card offline">
                    <div className="anix-tasks-node-head">
                      <div className="anix-tasks-node-meta">
                        <Server size={14} />
                        <strong>{node.node_id}</strong>
                        {node.os && (
                          <span className="anix-rt-badge muted">
                            {node.os}/{node.arch}
                          </span>
                        )}
                      </div>
                      <span className="anix-rt-badge stalled">
                        {!node.supported ? t('tasks.node_unsupported') : t('common.offline')}
                      </span>
                    </div>
                    {node.error && <div className="anix-tasks-node-err">{node.error}</div>}
                  </section>
                );
              }

              const showAgent = category === 'all' || category === 'agent';
              const showSubs = category === 'all' || category === 'subagents';
              const showWf = category === 'all' || category === 'workflows';
              const showPlugins = category === 'all' || category === 'plugins';

              const filteredSessions = snap.sessions
                .map((sess) => {
                  const matchedPids = new Set<number>();
                  for (const task of sess.tasks) {
                    if (task.matched_pid) matchedPids.add(task.matched_pid);
                  }
                  const tasks = showAgent
                    ? sess.tasks.filter(
                        (tk) =>
                          (!stalledOnly || tk.stalled) &&
                          matchesText([
                            node.node_id,
                            sess.session_id,
                            sess.title,
                            sess.backend,
                            tk.name,
                            tk.cmd,
                            tk.matched_pid,
                            tk.matched_process?.active_child_cmdline,
                          ]),
                      )
                    : [];
                  const subagents = showSubs
                    ? sess.subagents.filter(
                        (s) =>
                          (!stalledOnly || s.stalled) &&
                          matchesText([
                            node.node_id,
                            sess.session_id,
                            sess.title,
                            s.agent,
                            s.model,
                            s.task,
                            s.pid,
                          ]),
                      )
                    : [];
                  const unmatchedProcs = showAgent
                    ? sess.processes.filter(
                        (p) =>
                          !matchedPids.has(p.pid) &&
                          (!stalledOnly || p.stalled) &&
                          matchesText([
                            node.node_id,
                            sess.session_id,
                            sess.title,
                            p.pid,
                            p.name,
                            p.cmdline,
                            p.active_child_cmdline,
                          ]),
                      )
                    : [];
                  const sessionMatchesEmptyBusy =
                    showAgent &&
                    !stalledOnly &&
                    sess.busy &&
                    sess.tasks.length === 0 &&
                    sess.processes.length === 0 &&
                    matchesText([node.node_id, sess.session_id, sess.title, sess.backend, sess.cwd]);
                  return {
                    sess,
                    tasks,
                    subagents,
                    unmatchedProcs,
                    include:
                      tasks.length > 0 ||
                      subagents.length > 0 ||
                      unmatchedProcs.length > 0 ||
                      sessionMatchesEmptyBusy,
                  };
                })
                .filter((x) => x.include);

              const filteredShared = showAgent
                ? snap.shared_processes.filter(
                    (p) =>
                      (!stalledOnly || p.stalled) &&
                      matchesText([
                        node.node_id,
                        p.pid,
                        p.name,
                        p.cmdline,
                        p.active_child_cmdline,
                        p.pool_key,
                      ]),
                  )
                : [];

              const filteredWorkflows =
                showWf && !stalledOnly
                  ? snap.workflows.filter((wf) =>
                      matchesText([
                        node.node_id,
                        wf.run_id,
                        wf.workflow_name,
                        wf.status,
                        wf.waiting_prompt,
                        wf.runner_pid,
                      ]),
                    )
                  : [];

              const filteredPlugins =
                showPlugins && !stalledOnly
                  ? snap.plugin_services.filter((p) =>
                      matchesText([node.node_id, p.plugin_id, p.pid, p.port, p.manifest_version]),
                    )
                  : [];

              const nodeHasAnything =
                filteredSessions.length > 0 ||
                filteredShared.length > 0 ||
                filteredWorkflows.length > 0 ||
                filteredPlugins.length > 0;

              if (!nodeHasAnything) return null;
              renderedAnyItem = true;

              const targetNode = node.is_local ? null : node.node_id;

              return (
                <section key={node.node_id} className="anix-tasks-node-card">
                  <div className="anix-tasks-node-head">
                    <div className="anix-tasks-node-meta">
                      <Server size={14} />
                      <strong>{node.node_id}</strong>
                      {node.is_local && (
                        <span className="anix-rt-badge accent">{t('tasks.local_tag')}</span>
                      )}
                      <span className="anix-rt-badge muted">
                        {snap.os}/{snap.arch}
                      </span>
                      <span className="anix-rt-meta">daemon PID {snap.daemon_pid}</span>
                    </div>
                    <div className="anix-tasks-node-counts">
                      {snap.totals.stalled > 0 && (
                        <span className="anix-rt-badge stalled">
                          <AlertTriangle size={10.5} />
                          <span>
                            {t('tasks.stalled_count_badge', { count: snap.totals.stalled })}
                          </span>
                        </span>
                      )}
                    </div>
                  </div>

                  {filteredSessions.map(({ sess, tasks, subagents, unmatchedProcs }) => {
                    const stopSessKey = `${node.node_id}:sess:${sess.session_id}`;
                    return (
                      <div key={sess.session_id} className="anix-tasks-session-block">
                        <div className="anix-tasks-session-head">
                          <div className="anix-tasks-session-title">
                            <span
                              className={`anix-tasks-dot${
                                sess.stalled_count > 0 ? ' warn' : sess.busy ? ' on' : ' off'
                              }`}
                            />
                            <button
                              type="button"
                              className="anix-tasks-link-btn"
                              onClick={() => onOpenSession(targetNode, sess.session_id)}
                            >
                              <span>{cleanSessionTitle(sess.title, sess.session_id)}</span>
                              <ExternalLink size={11.5} />
                            </button>
                            <span className="anix-rt-badge muted">{sess.backend}</span>
                            {sess.parent_session_id && (
                              <span className="anix-rt-badge muted">{t('sidebar.sub_badge')}</span>
                            )}
                          </div>
                          <div className="anix-rt-actions">
                            {sess.busy && (
                              <button
                                type="button"
                                className="anix-rt-action-btn"
                                disabled={busyKey !== null}
                                onClick={() =>
                                  runKillAction(
                                    stopSessKey,
                                    node,
                                    { target_type: 'session', session_id: sess.session_id },
                                    t('tasks.cancelled_session_toast', { id: sess.session_id }),
                                  )
                                }
                              >
                                {busyKey === stopSessKey ? (
                                  <Loader2 size={11} className="anix-spin" />
                                ) : (
                                  <Square size={10.5} />
                                )}
                                <span>{t('tasks.stop_turn')}</span>
                              </button>
                            )}
                          </div>
                        </div>

                        {tasks.length === 0 &&
                          subagents.length === 0 &&
                          unmatchedProcs.length === 0 &&
                          sess.busy && (
                            <div className="anix-rt-row">
                              <div className="anix-rt-row-main">
                                <div className="anix-rt-row-head">
                                  <Loader2 size={12} className="anix-spin anix-rt-icon" />
                                  <span className="anix-rt-meta">
                                    {t('tasks.session_busy_thinking')}
                                  </span>
                                </div>
                              </div>
                            </div>
                          )}

                        {tasks.map((task) => {
                          const liveMs = task.elapsed_ms + driftMs;
                          const isStalled = task.stalled || liveMs >= 300_000;
                          const proc = task.matched_process;
                          const cKey = `${node.node_id}:tk:${sess.session_id}:${task.id}`;
                          const pTermKey = proc ? `${node.node_id}:tkpid:${proc.pid}:term` : '';
                          const pKillKey = proc ? `${node.node_id}:tkpid:${proc.pid}:kill` : '';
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
                                    <span className="anix-rt-badge accent">
                                      {t('tasks.background')}
                                    </span>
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
                                {proc?.active_child_cmdline &&
                                  proc.active_child_cmdline !== task.cmd && (
                                    <div
                                      className="anix-rt-subcmd"
                                      title={proc.active_child_cmdline}
                                    >
                                      ↳ {proc.active_child_cmdline}
                                    </div>
                                  )}
                              </div>
                              <div className="anix-rt-actions">
                                <button
                                  type="button"
                                  className="anix-rt-action-btn"
                                  disabled={busyKey !== null}
                                  onClick={() =>
                                    runKillAction(
                                      cKey,
                                      node,
                                      {
                                        target_type: 'session_task',
                                        session_id: sess.session_id,
                                        worker_id: task.worker_id,
                                        task_kind:
                                          task.kind === 'terminal' ? 'terminal' : 'tool_call',
                                        task_id: task.terminal_id || task.id,
                                      },
                                      t('tasks.cancelled_task_toast', { name: task.name }),
                                    )
                                  }
                                  title={t('tasks.cancel_acp_task_tip')}
                                >
                                  {busyKey === cKey ? (
                                    <Loader2 size={11} className="anix-spin" />
                                  ) : (
                                    <Square size={10.5} />
                                  )}
                                  <span>{t('tasks.cancel')}</span>
                                </button>
                                {proc && proc.killable && (
                                  <>
                                    <button
                                      type="button"
                                      className="anix-rt-action-btn danger"
                                      disabled={busyKey !== null}
                                      onClick={() =>
                                        runKillAction(
                                          pTermKey,
                                          node,
                                          { target_type: 'process', pid: proc.pid, force: false },
                                          t('tasks.killed_pid_toast', { pid: proc.pid }),
                                        )
                                      }
                                    >
                                      {busyKey === pTermKey ? (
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
                                        disabled={busyKey !== null}
                                        onClick={() =>
                                          runKillAction(
                                            pKillKey,
                                            node,
                                            { target_type: 'process', pid: proc.pid, force: true },
                                            t('tasks.killed_pid_toast', { pid: proc.pid }),
                                          )
                                        }
                                      >
                                        {busyKey === pKillKey ? (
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

                        {subagents.map((sub) => {
                          const liveMs = sub.elapsed_ms + driftMs;
                          const sKey = `${node.node_id}:sub:${sub.id}`;
                          return (
                            <div key={`${sub.worker_id}:${sub.id}`} className="anix-rt-row">
                              <div className="anix-rt-row-main">
                                <div className="anix-rt-row-head">
                                  <Bot size={12} className="anix-rt-icon" />
                                  <span className="anix-rt-name">{sub.agent}</span>
                                  {sub.model && (
                                    <span className="anix-rt-badge muted">{sub.model}</span>
                                  )}
                                  {sub.pid && (
                                    <span className="anix-rt-badge pid">PID {sub.pid}</span>
                                  )}
                                  <span className="anix-rt-meta">{fmtDuration(liveMs)}</span>
                                </div>
                                {sub.task && (
                                  <div className="anix-rt-cmd" title={sub.task}>
                                    {sub.task}
                                  </div>
                                )}
                              </div>
                              <div className="anix-rt-actions">
                                {sub.pid ? (
                                  <button
                                    type="button"
                                    className="anix-rt-action-btn danger"
                                    disabled={busyKey !== null}
                                    onClick={() =>
                                      runKillAction(
                                        sKey,
                                        node,
                                        { target_type: 'process', pid: sub.pid!, force: false },
                                        t('tasks.killed_pid_toast', { pid: sub.pid! }),
                                      )
                                    }
                                  >
                                    <Square size={10.5} />
                                    <span>{t('tasks.stop')}</span>
                                  </button>
                                ) : (
                                  <button
                                    type="button"
                                    className="anix-rt-action-btn danger"
                                    disabled={busyKey !== null}
                                    onClick={() =>
                                      runKillAction(
                                        sKey,
                                        node,
                                        { target_type: 'session', session_id: sub.id },
                                        t('tasks.cancelled_session_toast', { id: sub.id }),
                                      )
                                    }
                                  >
                                    <Square size={10.5} />
                                    <span>{t('tasks.stop')}</span>
                                  </button>
                                )}
                              </div>
                            </div>
                          );
                        })}

                        {unmatchedProcs.map((p) => renderProcessCard(node, p, false))}
                      </div>
                    );
                  })}

                  {filteredShared.length > 0 && (
                    <div className="anix-tasks-subblock">
                      <div className="anix-rt-section-label">
                        <Cpu size={12} />
                        <span>{t('tasks.shared_pool_section')}</span>
                      </div>
                      {filteredShared.map((p) => renderProcessCard(node, p, true))}
                    </div>
                  )}

                  {filteredWorkflows.length > 0 && (
                    <div className="anix-tasks-subblock">
                      <div className="anix-rt-section-label">
                        <Workflow size={12} />
                        <span>{t('tasks.cat_workflows')}</span>
                      </div>
                      {filteredWorkflows.map((wf) => {
                        const wfKey = `${node.node_id}:wf:${wf.run_id}`;
                        return (
                          <div key={wf.run_id} className="anix-rt-row">
                            <div className="anix-rt-row-main">
                              <div className="anix-rt-row-head">
                                <Workflow size={12} className="anix-rt-icon" />
                                <span className="anix-rt-name">{wf.workflow_name}</span>
                                <span className="anix-rt-badge accent">{wf.status}</span>
                                {wf.runner_pid && (
                                  <span className="anix-rt-badge pid">
                                    PID {wf.runner_pid}
                                    {wf.runner_alive ? '' : ' (idle)'}
                                  </span>
                                )}
                                <span className="anix-rt-meta">{wf.run_id}</span>
                              </div>
                              {wf.waiting_prompt && (
                                <div className="anix-rt-cmd">{wf.waiting_prompt}</div>
                              )}
                              {wf.waiting_session_id && (
                                <div className="anix-rt-subcmd">
                                  ↳ {t('tasks.wf_waiting_session', { id: wf.waiting_session_id })}
                                </div>
                              )}
                            </div>
                            <div className="anix-rt-actions">
                              {node.is_local && onOpenWorkflow && (
                                <button
                                  type="button"
                                  className="anix-rt-action-btn"
                                  onClick={() => onOpenWorkflow(wf.run_id)}
                                >
                                  <ExternalLink size={11} />
                                  <span>{t('common.open')}</span>
                                </button>
                              )}
                              <button
                                type="button"
                                className="anix-rt-action-btn danger"
                                disabled={busyKey !== null}
                                onClick={() =>
                                  runKillAction(
                                    wfKey,
                                    node,
                                    { target_type: 'workflow', run_id: wf.run_id },
                                    t('workflows.cancelled_toast', { runId: wf.run_id }),
                                  )
                                }
                              >
                                {busyKey === wfKey ? (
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

                  {filteredPlugins.length > 0 && (
                    <div className="anix-tasks-subblock">
                      <div className="anix-rt-section-label">
                        <Puzzle size={12} />
                        <span>{t('tasks.cat_plugins')}</span>
                      </div>
                      {filteredPlugins.map((pl) => {
                        const plKey = `${node.node_id}:plugin:${pl.plugin_id}`;
                        return (
                          <div key={pl.plugin_id} className="anix-rt-row">
                            <div className="anix-rt-row-main">
                              <div className="anix-rt-row-head">
                                <Puzzle size={12} className="anix-rt-icon" />
                                <span className="anix-rt-name">{pl.plugin_id}</span>
                                <span className="anix-rt-badge muted">v{pl.manifest_version}</span>
                                <span className="anix-rt-badge pid">PID {pl.pid}</span>
                                <span className="anix-rt-meta">
                                  :{pl.port} · WS {pl.active_ws} · up{' '}
                                  {fmtDuration(pl.uptime_secs * 1000)} · {fmtRssKb(pl.rss_kb)} ·{' '}
                                  {pl.cpu_pct.toFixed(1)}%
                                </span>
                              </div>
                            </div>
                            <div className="anix-rt-actions">
                              <button
                                type="button"
                                className="anix-rt-action-btn danger"
                                disabled={busyKey !== null}
                                onClick={() =>
                                  runKillAction(
                                    plKey,
                                    node,
                                    { target_type: 'plugin_service', plugin_id: pl.plugin_id },
                                    t('tasks.stopped_plugin_toast', { id: pl.plugin_id }),
                                  )
                                }
                              >
                                {busyKey === plKey ? (
                                  <Loader2 size={11} className="anix-spin" />
                                ) : (
                                  <Square size={10.5} />
                                )}
                                <span>{t('tasks.stop_service')}</span>
                              </button>
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  )}
                </section>
              );
            })}

            {!renderedAnyItem && (
              <div className="anix-tasks-empty">
                <Activity size={20} style={{ opacity: 0.45 }} />
                <span>{t('tasks.empty_all_quiet')}</span>
              </div>
            )}
          </>
        )}
      </div>
    </div>
  );
}
