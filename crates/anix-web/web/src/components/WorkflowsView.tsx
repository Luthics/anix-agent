import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  AlertTriangle,
  Bot,
  Check,
  Clock,
  ExternalLink,
  Menu,
  Play,
  RefreshCw,
  RotateCcw,
  ShieldAlert,
  Square,
  Terminal,
  Webhook,
  Workflow,
  X,
} from 'lucide-react';
import {
  answerWorkflowRun,
  cancelWorkflowRun,
  fetchWorkflowRunDetail,
  fetchWorkflowRuns,
  fetchWorkflows,
  resumeWorkflowRun,
  runWorkflow,
  toggleWorkflowTrigger,
} from '../api';
import { useI18n } from '../lib/i18n';
import { fmtRelativeTime } from '../lib/format';
import type {
  DiscoveredWorkflowDto,
  WorkflowRunDetailDto,
  WorkflowRunStatus,
  WorkflowRunSummaryDto,
  WorkflowTriggerDto,
} from '../types';
import { PlanChecklist } from './PlanChecklist';

interface WorkflowsViewProps {
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  selectedRunId: string | null;
  onSelectRunId: (runId: string | null) => void;
  onOpenSession: (hostNodeId: string | null, sessionId: string) => void;
  onToast: (text: string, tone?: 'info' | 'error' | 'success') => void;
}

function statusTone(status: WorkflowRunStatus): string {
  switch (status) {
    case 'completed':
      return 'is-done';
    case 'running':
      return 'is-running';
    case 'waiting':
      return 'is-waiting';
    case 'drift_detected':
    case 'interrupted':
      return 'is-warn';
    case 'failed':
    case 'cancelled':
      return 'is-failed';
    default:
      return '';
  }
}

export function WorkflowsView({
  isMobile,
  onOpenMobileMenu,
  selectedRunId,
  onSelectRunId,
  onOpenSession,
  onToast,
}: WorkflowsViewProps) {
  const { t } = useI18n();
  const [workflows, setWorkflows] = useState<DiscoveredWorkflowDto[]>([]);
  const [triggers, setTriggers] = useState<WorkflowTriggerDto[]>([]);
  const [runs, setRuns] = useState<WorkflowRunSummaryDto[]>([]);
  const [detail, setDetail] = useState<WorkflowRunDetailDto | null>(null);
  const [loading, setLoading] = useState(true);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [expandedWorkflow, setExpandedWorkflow] = useState<string | null>(null);
  const [inputDrafts, setInputDrafts] = useState<Record<string, Record<string, string>>>({});
  const [schemaAnswer, setSchemaAnswer] = useState('');

  const refreshList = useCallback(async (silent = false) => {
    if (!silent) setLoading(true);
    try {
      const [wfRes, runRes] = await Promise.all([fetchWorkflows(), fetchWorkflowRuns()]);
      setWorkflows(wfRes.workflows ?? []);
      setTriggers(wfRes.triggers ?? []);
      const list = runRes.runs ?? [];
      setRuns(list);
      if (!selectedRunId && list.length > 0) {
        onSelectRunId(list[0].meta.run_id);
      }
    } catch (err) {
      if (!silent) {
        onToast(
          t('workflows.action_failed_toast', { error: err instanceof Error ? err.message : String(err) }),
          'error',
        );
      }
    } finally {
      if (!silent) setLoading(false);
    }
  }, [onSelectRunId, onToast, selectedRunId, t]);

  const refreshDetail = useCallback(async (runId: string) => {
    try {
      const d = await fetchWorkflowRunDetail(runId);
      setDetail(d);
    } catch {
      setDetail(null);
    }
  }, []);

  useEffect(() => {
    void refreshList(false);
  }, [refreshList]);

  useEffect(() => {
    if (selectedRunId) {
      void refreshDetail(selectedRunId);
    } else {
      setDetail(null);
    }
  }, [selectedRunId, refreshDetail]);

  // Poll live updates every 2.5s while any run is active or waiting.
  const hasActiveRun = useMemo(
    () =>
      runs.some((r) => r.meta.status === 'running' || r.meta.status === 'waiting') ||
      detail?.meta.status === 'running' ||
      detail?.meta.status === 'waiting',
    [runs, detail?.meta.status],
  );

  useEffect(() => {
    const intervalMs = hasActiveRun ? 2500 : 8000;
    const timer = window.setInterval(() => {
      void refreshList(true);
      if (selectedRunId) {
        void refreshDetail(selectedRunId);
      }
    }, intervalMs);
    return () => window.clearInterval(timer);
  }, [hasActiveRun, refreshList, refreshDetail, selectedRunId]);

  const handleRunWorkflow = async (wf: DiscoveredWorkflowDto) => {
    setBusyAction(`run:${wf.name}`);
    try {
      const defaults: Record<string, string> = {};
      for (const spec of wf.metadata.inputs ?? []) {
        const draftVal = inputDrafts[wf.name]?.[spec.name];
        if (draftVal !== undefined && draftVal !== '') {
          defaults[spec.name] = draftVal;
        } else if (spec.default) {
          defaults[spec.name] = spec.default;
        }
      }
      const res = await runWorkflow(wf.path, defaults);
      onToast(t('workflows.started_toast', { name: res.name, runId: res.run_id }), 'success');
      onSelectRunId(res.run_id);
      setExpandedWorkflow(null);
      await refreshList(true);
      await refreshDetail(res.run_id);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', { error: err instanceof Error ? err.message : String(err) }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleAnswer = async (runId: string, value: string) => {
    setBusyAction(`answer:${runId}`);
    try {
      await answerWorkflowRun(runId, value, true);
      setSchemaAnswer('');
      onToast(t('workflows.answered_toast', { runId }), 'success');
      await refreshList(true);
      await refreshDetail(runId);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', { error: err instanceof Error ? err.message : String(err) }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleResume = async (runId: string, opts: { from_drift?: boolean; reload?: boolean }) => {
    setBusyAction(`resume:${runId}`);
    try {
      await resumeWorkflowRun(runId, opts);
      onToast(t('workflows.resumed_toast', { runId }), 'success');
      await refreshList(true);
      await refreshDetail(runId);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', { error: err instanceof Error ? err.message : String(err) }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleCancel = async (runId: string) => {
    setBusyAction(`cancel:${runId}`);
    try {
      await cancelWorkflowRun(runId);
      onToast(t('workflows.cancelled_toast', { runId }), 'info');
      await refreshList(true);
      await refreshDetail(runId);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', { error: err instanceof Error ? err.message : String(err) }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleToggleTrigger = async (tr: WorkflowTriggerDto) => {
    setBusyAction(`trigger:${tr.name}`);
    try {
      await toggleWorkflowTrigger(tr.name, !tr.enabled);
      onToast(t('workflows.trigger_updated_toast', { name: tr.name }), 'success');
      await refreshList(true);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', { error: err instanceof Error ? err.message : String(err) }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const activeMeta = detail?.meta ?? null;
  const waitingAsk = activeMeta?.waiting_ask ?? null;

  return (
    <div className="anix-wf-page">
      <header className="anix-wf-header">
        <div className="anix-wf-header-left">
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
          <div className="anix-wf-title-group">
            <h1 className="anix-wf-title">
              <Workflow size={18} />
              <span>{t('workflows.title')}</span>
            </h1>
            <p className="anix-wf-subtitle">{t('workflows.subtitle')}</p>
          </div>
        </div>
        <button
          type="button"
          className="anix-btn-secondary"
          onClick={() => {
            void refreshList(false);
            if (selectedRunId) void refreshDetail(selectedRunId);
          }}
          disabled={loading}
        >
          <RefreshCw size={13} className={loading ? 'anix-spin' : ''} />
          <span>{t('common.refresh')}</span>
        </button>
      </header>

      <div className="anix-wf-layout">
        <aside className="anix-wf-left">
          {/* Workflow scripts library */}
          <section className="anix-wf-card">
            <div className="anix-wf-card-head">
              <h2>{t('workflows.library_title')}</h2>
              <span className="anix-wf-count">{workflows.length}</span>
            </div>
            {workflows.length === 0 ? (
              <div className="anix-wf-empty">{t('workflows.library_empty')}</div>
            ) : (
              <div className="anix-wf-list">
                {workflows.map((wf) => {
                  const hasInputs = (wf.metadata.inputs?.length ?? 0) > 0;
                  const isOpen = expandedWorkflow === wf.name;
                  return (
                    <div key={wf.path} className="anix-wf-script-row">
                      <div className="anix-wf-script-main">
                        <div className="anix-wf-script-title">
                          <span className="anix-wf-name">{wf.name}</span>
                          <span className="anix-wf-pill">{wf.scope}</span>
                        </div>
                        {wf.metadata.description && (
                          <div className="anix-wf-desc">{wf.metadata.description}</div>
                        )}
                      </div>
                      <button
                        type="button"
                        className="anix-btn-primary anix-wf-run-btn"
                        disabled={busyAction === `run:${wf.name}`}
                        onClick={() => {
                          if (hasInputs && !isOpen) {
                            setExpandedWorkflow(wf.name);
                          } else {
                            void handleRunWorkflow(wf);
                          }
                        }}
                      >
                        <Play size={12} />
                        <span>
                          {busyAction === `run:${wf.name}`
                            ? t('workflows.running_btn')
                            : t('workflows.run_btn')}
                        </span>
                      </button>
                      {hasInputs && isOpen && (
                        <div className="anix-wf-inputs-form">
                          <div className="anix-wf-inputs-label">{t('workflows.inputs_label')}</div>
                          {wf.metadata.inputs.map((inp) => (
                            <label key={inp.name} className="anix-wf-input-field">
                              <span>
                                {inp.name}
                                {inp.required ? ' *' : ''}
                              </span>
                              <input
                                type="text"
                                value={inputDrafts[wf.name]?.[inp.name] ?? inp.default ?? ''}
                                placeholder={inp.description ?? inp.default ?? ''}
                                onChange={(e) =>
                                  setInputDrafts((prev) => ({
                                    ...prev,
                                    [wf.name]: {
                                      ...(prev[wf.name] ?? {}),
                                      [inp.name]: e.target.value,
                                    },
                                  }))
                                }
                              />
                            </label>
                          ))}
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </section>

          {/* Centralized Triggers */}
          <section className="anix-wf-card">
            <div className="anix-wf-card-head">
              <h2>{t('workflows.triggers_title')}</h2>
              <span className="anix-wf-count">{triggers.length}</span>
            </div>
            {triggers.length === 0 ? (
              <div className="anix-wf-empty">{t('workflows.triggers_empty')}</div>
            ) : (
              <div className="anix-wf-list">
                {triggers.map((tr) => (
                  <div key={tr.name} className="anix-wf-trigger-row">
                    <div className="anix-wf-script-main">
                      <div className="anix-wf-script-title">
                        <span className="anix-wf-name">{tr.name}</span>
                        {tr.max_policy && (
                          <span className="anix-wf-pill">max:{tr.max_policy}</span>
                        )}
                      </div>
                      <div className="anix-wf-trigger-meta">
                        {tr.schedule && (
                          <span className="anix-wf-chip">
                            <Clock size={11} />
                            {tr.schedule}
                          </span>
                        )}
                        {tr.webhook && (
                          <span className="anix-wf-chip">
                            <Webhook size={11} />
                            {tr.webhook.path}
                          </span>
                        )}
                        {tr.hive && (
                          <span className="anix-wf-chip">
                            hive:{tr.hive.allow.join(',') || 'deny'}
                          </span>
                        )}
                      </div>
                    </div>
                    <button
                      type="button"
                      className={`anix-wf-toggle${tr.enabled ? ' is-on' : ''}`}
                      disabled={busyAction === `trigger:${tr.name}`}
                      onClick={() => void handleToggleTrigger(tr)}
                    >
                      {tr.enabled ? t('common.on') : t('common.off')}
                    </button>
                  </div>
                ))}
              </div>
            )}
          </section>

          {/* Recent Runs */}
          <section className="anix-wf-card">
            <div className="anix-wf-card-head">
              <h2>{t('workflows.runs_title')}</h2>
              <span className="anix-wf-count">{runs.length}</span>
            </div>
            {runs.length === 0 ? (
              <div className="anix-wf-empty">{t('workflows.runs_empty')}</div>
            ) : (
              <div className="anix-wf-list">
                {runs.map((item) => {
                  const m = item.meta;
                  const active = m.run_id === selectedRunId;
                  const hasLinkedApproval = item.linked_session_approvals.length > 0;
                  return (
                    <button
                      key={m.run_id}
                      type="button"
                      className={`anix-wf-run-item${active ? ' active' : ''}`}
                      onClick={() => onSelectRunId(m.run_id)}
                    >
                      <div className="anix-wf-run-item-top">
                        <span className="anix-wf-name">{m.name}</span>
                        <span className={`anix-wf-status ${statusTone(m.status)}`}>
                          {m.queued ? t('workflows.queued_badge') : m.status}
                        </span>
                      </div>
                      <div className="anix-wf-run-item-sub">
                        <code>{m.run_id}</code>
                        <span>· {m.trigger_kind}</span>
                        <span>· {item.step_count} steps</span>
                        <span>· {fmtRelativeTime(m.updated_at)}</span>
                      </div>
                      {(m.waiting_ask || hasLinkedApproval) && (
                        <div className="anix-wf-run-alert">
                          <ShieldAlert size={12} />
                          <span>
                            {m.waiting_ask
                              ? `${m.waiting_ask.step_id}: ${m.waiting_ask.prompt}`
                              : t('workflows.linked_approval_badge')}
                          </span>
                        </div>
                      )}
                    </button>
                  );
                })}
              </div>
            )}
          </section>
        </aside>

        <section className="anix-wf-detail">
          {!activeMeta ? (
            <div className="anix-wf-empty-detail">
              <Workflow size={28} />
              <p>{t('workflows.select_run_hint')}</p>
            </div>
          ) : (
            <>
              <div className="anix-wf-detail-head">
                <div>
                  <div className="anix-wf-detail-title-row">
                    <h2>{activeMeta.name}</h2>
                    <span className={`anix-wf-status ${statusTone(activeMeta.status)}`}>
                      {activeMeta.queued ? t('workflows.queued_badge') : activeMeta.status}
                    </span>
                    {activeMeta.max_policy && (
                      <span className="anix-wf-pill">max_policy:{activeMeta.max_policy}</span>
                    )}
                    {activeMeta.caller_node && (
                      <span className="anix-wf-pill">caller:{activeMeta.caller_node}</span>
                    )}
                  </div>
                  <div className="anix-wf-detail-meta">
                    <code>{activeMeta.run_id}</code>
                    <span>· {activeMeta.script_path}</span>
                    <span>· attempts={activeMeta.attempt_seq}</span>
                    {activeMeta.waiting_until_unix && (
                      <span>
                        ·{' '}
                        {t('workflows.waiting_timer', {
                          time: new Date(activeMeta.waiting_until_unix * 1000).toLocaleTimeString(),
                        })}
                      </span>
                    )}
                  </div>
                </div>
                <div className="anix-wf-detail-actions">
                  {(activeMeta.status === 'interrupted' ||
                    activeMeta.status === 'failed' ||
                    activeMeta.status === 'cancelled') && (
                    <>
                      <button
                        type="button"
                        className="anix-btn-secondary"
                        disabled={busyAction !== null}
                        onClick={() => void handleResume(activeMeta.run_id, {})}
                      >
                        <Play size={12} />
                        <span>{t('workflows.resume_btn')}</span>
                      </button>
                      <button
                        type="button"
                        className="anix-btn-secondary"
                        disabled={busyAction !== null}
                        onClick={() => void handleResume(activeMeta.run_id, { reload: true })}
                      >
                        <RotateCcw size={12} />
                        <span>{t('workflows.reload_resume_btn')}</span>
                      </button>
                    </>
                  )}
                  {activeMeta.status === 'drift_detected' && (
                    <button
                      type="button"
                      className="anix-btn-primary"
                      disabled={busyAction !== null}
                      onClick={() =>
                        void handleResume(activeMeta.run_id, { from_drift: true, reload: true })
                      }
                    >
                      <RotateCcw size={12} />
                      <span>{t('workflows.from_drift_btn')}</span>
                    </button>
                  )}
                  {(activeMeta.status === 'running' || activeMeta.status === 'waiting') && (
                    <button
                      type="button"
                      className="anix-btn-danger"
                      disabled={busyAction !== null}
                      onClick={() => void handleCancel(activeMeta.run_id)}
                    >
                      <Square size={12} />
                      <span>{t('workflows.cancel_btn')}</span>
                    </button>
                  )}
                </div>
              </div>

              {/* Human Approval / Choice / Schema Gate */}
              {waitingAsk && (
                <div className="anix-wf-gate-card">
                  <div className="anix-wf-gate-head">
                    <ShieldAlert size={16} />
                    <strong>{t('workflows.waiting_gate_title')}</strong>
                    <code>{waitingAsk.step_id}</code>
                    <span className="anix-wf-pill">assurance:{waitingAsk.assurance}</span>
                  </div>
                  <p className="anix-wf-gate-prompt">{waitingAsk.prompt}</p>
                  {waitingAsk.assurance === 'signed' ? (
                    <div className="anix-wf-signed-note">
                      {t('workflows.signed_hitl_required')}
                    </div>
                  ) : waitingAsk.ask.kind === 'approve' ? (
                    <div className="anix-wf-gate-btns">
                      <button
                        type="button"
                        className="anix-btn-primary"
                        disabled={busyAction !== null}
                        onClick={() => void handleAnswer(activeMeta.run_id, 'allow')}
                      >
                        <Check size={13} />
                        <span>{t('workflows.approve_btn')}</span>
                      </button>
                      <button
                        type="button"
                        className="anix-btn-danger"
                        disabled={busyAction !== null}
                        onClick={() => void handleAnswer(activeMeta.run_id, 'deny')}
                      >
                        <X size={13} />
                        <span>{t('workflows.deny_btn')}</span>
                      </button>
                    </div>
                  ) : waitingAsk.ask.kind === 'choices' ? (
                    <div className="anix-wf-gate-btns">
                      {waitingAsk.ask.choices.map((choice) => (
                        <button
                          key={choice}
                          type="button"
                          className="anix-btn-secondary"
                          disabled={busyAction !== null}
                          onClick={() => void handleAnswer(activeMeta.run_id, choice)}
                        >
                          {choice}
                        </button>
                      ))}
                    </div>
                  ) : (
                    <div className="anix-wf-schema-form">
                      <textarea
                        rows={4}
                        value={schemaAnswer}
                        placeholder='{"key": "value"}'
                        onChange={(e) => setSchemaAnswer(e.target.value)}
                      />
                      <button
                        type="button"
                        className="anix-btn-primary"
                        disabled={busyAction !== null || !schemaAnswer.trim()}
                        onClick={() => void handleAnswer(activeMeta.run_id, schemaAnswer)}
                      >
                        {t('workflows.submit_answer_btn')}
                      </button>
                    </div>
                  )}
                </div>
              )}

              {/* Drift Diagnostics */}
              {activeMeta.drift && (
                <div className="anix-wf-drift-card">
                  <div className="anix-wf-gate-head">
                    <AlertTriangle size={15} />
                    <strong>{t('workflows.drift_title')}</strong>
                    <code>{activeMeta.drift.step_id}</code>
                  </div>
                  <div className="anix-wf-drift-diff">
                    <div>- cached: {JSON.stringify(activeMeta.drift.old_argv)}</div>
                    <div>+ current: {JSON.stringify(activeMeta.drift.new_argv)}</div>
                  </div>
                  {activeMeta.drift.hint && <p className="anix-wf-desc">{activeMeta.drift.hint}</p>}
                </div>
              )}

              {/* Linked Agent Sessions + Approval Bubble-up */}
              {((activeMeta.linked_sessions?.length ?? 0) > 0 ||
                (detail?.linked_session_approvals.length ?? 0) > 0) && (
                <div className="anix-wf-card">
                  <div className="anix-wf-card-head">
                    <h2>{t('workflows.linked_sessions_title')}</h2>
                  </div>
                  <div className="anix-wf-linked-list">
                    {(activeMeta.linked_sessions ?? []).map((sid) => {
                      const approval = detail?.linked_session_approvals.find(
                        (a) => a.session_id === sid,
                      );
                      return (
                        <button
                          key={sid}
                          type="button"
                          className={`anix-wf-linked-pill${approval ? ' has-alert' : ''}`}
                          onClick={() => onOpenSession(null, sid)}
                        >
                          <Bot size={13} />
                          <code>{sid}</code>
                          {approval && (
                            <span className="anix-wf-linked-badge">
                              <ShieldAlert size={11} />
                              {t('workflows.linked_approval_badge')}
                            </span>
                          )}
                          <ExternalLink size={11} />
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}

              {/* Steps Checklist (reusing PlanChecklist) */}
              <div className="anix-wf-card">
                <div className="anix-wf-card-head">
                  <h2>{t('workflows.steps_title')}</h2>
                  <span className="anix-wf-count">{detail?.plan_steps.length ?? 0}</span>
                </div>
                {detail && detail.plan_steps.length > 0 ? (
                  <PlanChecklist steps={detail.plan_steps} />
                ) : (
                  <div className="anix-wf-empty">{t('common.loading')}</div>
                )}
              </div>

              {/* Stderr Log Tail */}
              <div className="anix-wf-card">
                <div className="anix-wf-card-head">
                  <h2>
                    <Terminal size={13} />
                    <span>{t('workflows.logs_title')}</span>
                  </h2>
                </div>
                <pre className="anix-wf-log-pre">
                  {detail?.stderr_tail?.trim() ? detail.stderr_tail : t('workflows.logs_empty')}
                </pre>
              </div>
            </>
          )}
        </section>
      </div>
    </div>
  );
}
