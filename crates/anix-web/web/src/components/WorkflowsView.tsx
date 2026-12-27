import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  AlertTriangle,
  ArrowLeft,
  Bot,
  Check,
  ChevronDown,
  ChevronRight,
  Clock,
  Copy,
  ExternalLink,
  KeyRound,
  Pencil,
  Play,
  Plus,
  RefreshCw,
  RotateCcw,
  Server,
  ShieldAlert,
  Square,
  Terminal,
  Trash2,
  Webhook,
  Workflow,
  X,
} from 'lucide-react';
import {
  answerWorkflowRun,
  cancelWorkflowRun,
  deleteWorkflowTrigger,
  fetchWorkflowRunDetail,
  fetchWorkflowRuns,
  fetchWorkflowStepOutput,
  fetchWorkflows,
  gcWorkflowRuns,
  resumeWorkflowRun,
  runWorkflow,
  toggleWorkflowTrigger,
  upsertWorkflowTrigger,
} from '../api';
import { copyTextToClipboard } from '../lib/clipboard';
import { fmtRelativeTime } from '../lib/format';
import { useI18n } from '../lib/i18n';
import type {
  DiscoveredWorkflowDto,
  GlobalMeshNode,
  WorkflowRunDetailDto,
  WorkflowRunStatus,
  WorkflowRunSummaryDto,
  WorkflowStepOutputDto,
  WorkflowTriggerDto,
} from '../types';

interface WorkflowsViewProps {
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  gateways: GlobalMeshNode[];
  localGatewayId: string | null;
  selectedNodeId: string | null;
  onSelectNodeId: (nodeId: string | null) => void;
  selectedRunId: string | null;
  onSelectRunId: (runId: string | null) => void;
  onOpenSession: (hostNodeId: string | null, sessionId: string) => void;
  onToast: (text: string, tone?: 'info' | 'error' | 'success') => void;
}

interface TriggerFormState {
  isEdit: boolean;
  name: string;
  path: string;
  enabled: boolean;
  schedule: string;
  concurrency: 'skip' | 'queue' | 'replace';
  webhookSlug: string;
  hasExistingWebhook: boolean;
  rotateSecret: boolean;
  hiveAllow: string;
  storeNamespace: string;
  storeKeyPrefix: string;
  storeDebounceSecs: string;
  storeIncludeDeletes: boolean;
  storeAllowSelf: boolean;
  maxPolicy: '' | 'plan' | 'ask' | 'auto';
}

const CRON_PRESETS = ['*/15 * * * *', '0 9 * * 1-5', '0 2 * * *'];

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
  gateways,
  localGatewayId,
  selectedNodeId,
  onSelectNodeId,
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

  // Trigger editor modal/drawer state + one-time generated webhook secret banner.
  const [triggerForm, setTriggerForm] = useState<TriggerFormState | null>(null);
  const [issuedSecretBanner, setIssuedSecretBanner] = useState<{
    name: string;
    path: string;
    secret: string;
  } | null>(null);

  // Lazy per-step cached stdout state (`wf logs --step <step_id>`).
  const [expandedSteps, setExpandedSteps] = useState<Record<string, boolean>>({});
  const [stepOutputs, setStepOutputs] = useState<Record<string, WorkflowStepOutputDto>>({});
  const [loadingStep, setLoadingStep] = useState<string | null>(null);

  // Effective remote node ID (`null` means local host).
  const apiNodeId =
    selectedNodeId && selectedNodeId !== localGatewayId ? selectedNodeId : null;
  const isRemoteNode = apiNodeId !== null;

  const selectableGateways = useMemo(
    () => gateways.filter((g) => g.online && !g.is_local),
    [gateways],
  );

  const refreshList = useCallback(
    async (silent = false) => {
      if (!silent) setLoading(true);
      try {
        const [wfRes, runRes] = await Promise.all([
          fetchWorkflows(apiNodeId),
          fetchWorkflowRuns(apiNodeId),
        ]);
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
            t('workflows.action_failed_toast', {
              error: err instanceof Error ? err.message : String(err),
            }),
            'error',
          );
        }
      } finally {
        if (!silent) setLoading(false);
      }
    },
    [apiNodeId, onSelectRunId, onToast, selectedRunId, t],
  );

  const refreshDetail = useCallback(
    async (runId: string) => {
      try {
        const d = await fetchWorkflowRunDetail(runId, apiNodeId);
        setDetail(d);
      } catch {
        setDetail(null);
      }
    },
    [apiNodeId],
  );

  useEffect(() => {
    setExpandedSteps({});
    setStepOutputs({});
    setTriggerForm(null);
    void refreshList(false);
  }, [refreshList]);

  useEffect(() => {
    setExpandedSteps({});
    setStepOutputs({});
    if (selectedRunId) {
      void refreshDetail(selectedRunId);
    } else {
      setDetail(null);
    }
  }, [selectedRunId, refreshDetail]);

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
      const res = await runWorkflow(wf.path, defaults, undefined, apiNodeId);
      onToast(t('workflows.started_toast', { name: res.name, runId: res.run_id }), 'success');
      onSelectRunId(res.run_id);
      setExpandedWorkflow(null);
      await refreshList(true);
      await refreshDetail(res.run_id);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', {
          error: err instanceof Error ? err.message : String(err),
        }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleAnswer = async (runId: string, value: string) => {
    setBusyAction(`answer:${runId}`);
    try {
      await answerWorkflowRun(runId, value, true, apiNodeId);
      setSchemaAnswer('');
      onToast(t('workflows.answered_toast', { runId }), 'success');
      await refreshList(true);
      await refreshDetail(runId);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', {
          error: err instanceof Error ? err.message : String(err),
        }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleResume = async (runId: string, opts: { from_drift?: boolean; reload?: boolean }) => {
    setBusyAction(`resume:${runId}`);
    try {
      await resumeWorkflowRun(runId, opts, apiNodeId);
      onToast(t('workflows.resumed_toast', { runId }), 'success');
      await refreshList(true);
      await refreshDetail(runId);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', {
          error: err instanceof Error ? err.message : String(err),
        }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleCancel = async (runId: string) => {
    setBusyAction(`cancel:${runId}`);
    try {
      await cancelWorkflowRun(runId, apiNodeId);
      onToast(t('workflows.cancelled_toast', { runId }), 'info');
      await refreshList(true);
      await refreshDetail(runId);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', {
          error: err instanceof Error ? err.message : String(err),
        }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleGcRuns = async () => {
    setBusyAction('gc');
    try {
      const res = await gcWorkflowRuns({ keep_days: 30, keep_max: 200, dry_run: false }, apiNodeId);
      if (res.count > 0) {
        onToast(t('workflows.gc_done_toast', { count: res.count }), 'success');
        await refreshList(true);
      } else {
        onToast(t('workflows.gc_none_toast'), 'info');
      }
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', {
          error: err instanceof Error ? err.message : String(err),
        }),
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
        t('workflows.action_failed_toast', {
          error: err instanceof Error ? err.message : String(err),
        }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const openNewTriggerForm = (prefillWf?: DiscoveredWorkflowDto) => {
    const first = prefillWf ?? workflows[0];
    setTriggerForm({
      isEdit: false,
      name: first?.name ?? '',
      path: first?.path ?? '',
      enabled: true,
      schedule: '',
      concurrency: 'skip',
      webhookSlug: '',
      hasExistingWebhook: false,
      rotateSecret: false,
      hiveAllow: '',
      storeNamespace: '',
      storeKeyPrefix: '',
      storeDebounceSecs: '',
      storeIncludeDeletes: false,
      storeAllowSelf: false,
      maxPolicy: 'ask',
    });
  };

  const openEditTriggerForm = (tr: WorkflowTriggerDto) => {
    setTriggerForm({
      isEdit: true,
      name: tr.name,
      path: tr.path,
      enabled: tr.enabled,
      schedule: tr.schedule ?? '',
      concurrency: tr.concurrency ?? 'skip',
      webhookSlug: tr.webhook?.slug ?? '',
      hasExistingWebhook: Boolean(tr.webhook),
      rotateSecret: false,
      hiveAllow: tr.hive?.allow?.join(', ') ?? '',
      storeNamespace: tr.store?.namespace ?? '',
      storeKeyPrefix: tr.store?.key_prefix ?? '',
      storeDebounceSecs:
        tr.store?.debounce_secs && tr.store.debounce_secs > 0 ? String(tr.store.debounce_secs) : '',
      storeIncludeDeletes: Boolean(tr.store?.include_deletes),
      storeAllowSelf: Boolean(tr.store?.allow_self_trigger),
      maxPolicy: (tr.max_policy as TriggerFormState['maxPolicy']) ?? '',
    });
  };

  const handleSaveTrigger = async () => {
    if (!triggerForm) return;
    const cleanName = triggerForm.name.trim();
    const cleanPath = triggerForm.path.trim();
    if (!cleanName || !cleanPath) return;

    setBusyAction('save-trigger');
    try {
      const slug = triggerForm.webhookSlug.trim();
      const hiveAllow = triggerForm.hiveAllow
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean);
      const res = await upsertWorkflowTrigger(cleanName, {
        path: cleanPath,
        enabled: triggerForm.enabled,
        schedule: triggerForm.schedule.trim() || null,
        concurrency: triggerForm.concurrency,
        webhook_slug: slug || null,
        clear_webhook: !slug,
        rotate_webhook_secret: Boolean(slug && triggerForm.rotateSecret),
        hive_allow: hiveAllow,
        store_namespace: triggerForm.storeNamespace.trim() || null,
        store_key_prefix: triggerForm.storeKeyPrefix.trim() || null,
        store_debounce_secs:
          Number.isFinite(Number.parseInt(triggerForm.storeDebounceSecs, 10)) &&
          Number.parseInt(triggerForm.storeDebounceSecs, 10) > 0
            ? Number.parseInt(triggerForm.storeDebounceSecs, 10)
            : 0,
        store_include_deletes: triggerForm.storeIncludeDeletes,
        store_allow_self: triggerForm.storeAllowSelf,
        max_policy: triggerForm.maxPolicy || null,
      });
      onToast(t('workflows.trigger_updated_toast', { name: res.name }), 'success');
      if (res.webhook_secret && res.trigger.webhook) {
        setIssuedSecretBanner({
          name: res.name,
          path: res.trigger.webhook.path,
          secret: res.webhook_secret,
        });
      }
      setTriggerForm(null);
      await refreshList(true);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', {
          error: err instanceof Error ? err.message : String(err),
        }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleDeleteTrigger = async (name: string) => {
    setBusyAction(`delete-trigger:${name}`);
    try {
      await deleteWorkflowTrigger(name);
      onToast(t('workflows.trigger_deleted_toast', { name }), 'info');
      await refreshList(true);
    } catch (err) {
      onToast(
        t('workflows.action_failed_toast', {
          error: err instanceof Error ? err.message : String(err),
        }),
        'error',
      );
    } finally {
      setBusyAction(null);
    }
  };

  const handleToggleStepStdout = async (runId: string, stepId: string) => {
    const nextOpen = !expandedSteps[stepId];
    setExpandedSteps((prev) => ({ ...prev, [stepId]: nextOpen }));
    if (nextOpen && !stepOutputs[stepId]) {
      setLoadingStep(stepId);
      try {
        const res = await fetchWorkflowStepOutput(runId, stepId, apiNodeId);
        setStepOutputs((prev) => ({ ...prev, [stepId]: res }));
      } catch (err) {
        onToast(
          t('workflows.action_failed_toast', {
            error: err instanceof Error ? err.message : String(err),
          }),
          'error',
        );
      } finally {
        setLoadingStep(null);
      }
    }
  };

  const activeMeta = detail?.meta ?? null;
  const waitingAsk = activeMeta?.waiting_ask ?? null;
  const driftAffected = detail?.drift_preview?.affected_steps ?? [];
  const hasRiskyDrift = driftAffected.some((s) => Boolean(s.risk));

  return (
    <div className="anix-wf-page">
      <header className="anix-wf-header">
        <div className="anix-wf-header-left">
          {isMobile && (
            <button
              type="button"
              className="anix-icon-btn anix-mobile-back-icon"
              onClick={onOpenMobileMenu}
              aria-label={t('mobile.back')}
            >
              <ArrowLeft size={18} />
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
        <div className="anix-wf-header-right">
          {selectableGateways.length > 0 && (
            <label className="anix-wf-node-select-wrap">
              <Server size={13} />
              <select
                className="anix-wf-node-select"
                value={apiNodeId ?? ''}
                onChange={(e) => onSelectNodeId(e.target.value || null)}
              >
                <option value="">{t('common.this_computer')}</option>
                {selectableGateways.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.id}
                  </option>
                ))}
              </select>
            </label>
          )}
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
        </div>
      </header>

      {/* One-time copyable Webhook Secret banner (only shown right after creation/rotation) */}
      {issuedSecretBanner && (
        <div className="anix-wf-secret-banner">
          <div className="anix-wf-secret-head">
            <KeyRound size={15} />
            <strong>{t('workflows.trigger_secret_title')}</strong>
            <code>{issuedSecretBanner.name}</code>
            <button
              type="button"
              className="anix-icon-btn"
              onClick={() => setIssuedSecretBanner(null)}
              aria-label={t('common.close')}
            >
              <X size={14} />
            </button>
          </div>
          <div className="anix-wf-secret-row">
            <code className="anix-wf-secret-val">{issuedSecretBanner.secret}</code>
            <button
              type="button"
              className="anix-btn-secondary"
              onClick={async () => {
                await copyTextToClipboard(issuedSecretBanner.secret);
                onToast(t('workflows.trigger_secret_copied'), 'success');
              }}
            >
              <Copy size={12} />
              <span>{t('common.copy')}</span>
            </button>
          </div>
          <pre className="anix-wf-secret-curl">
            {`curl -X POST ${window.location.origin}${issuedSecretBanner.path} \\\n  -H "X-Anix-Webhook-Secret: ${issuedSecretBanner.secret}" \\\n  -H "Content-Type: application/json" -d '{"event":"manual"}'`}
          </pre>
        </div>
      )}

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
              <div className="anix-wf-head-inline">
                <h2>{t('workflows.triggers_title')}</h2>
                <span className="anix-wf-count">{triggers.length}</span>
              </div>
              {!isRemoteNode && (
                <button
                  type="button"
                  className="anix-btn-secondary anix-wf-mini-btn"
                  onClick={() => openNewTriggerForm()}
                >
                  <Plus size={12} />
                  <span>{t('workflows.trigger_add_btn')}</span>
                </button>
              )}
            </div>
            {isRemoteNode && (
              <div className="anix-wf-desc" style={{ marginBottom: 8 }}>
                {t('workflows.trigger_remote_readonly')}
              </div>
            )}

            {/* Inline Create / Edit Trigger Form */}
            {triggerForm && !isRemoteNode && (
              <div className="anix-wf-trigger-editor">
                <div className="anix-wf-editor-head">
                  <strong>
                    {triggerForm.isEdit
                      ? t('workflows.trigger_edit_title')
                      : t('workflows.trigger_new_title')}
                  </strong>
                  <button
                    type="button"
                    className="anix-icon-btn"
                    onClick={() => setTriggerForm(null)}
                    aria-label={t('common.close')}
                  >
                    <X size={14} />
                  </button>
                </div>

                <label className="anix-wf-input-field">
                  <span>{t('workflows.trigger_name_label')}</span>
                  <input
                    type="text"
                    disabled={triggerForm.isEdit}
                    value={triggerForm.name}
                    placeholder="nightly-ci"
                    onChange={(e) =>
                      setTriggerForm((f) => (f ? { ...f, name: e.target.value } : f))
                    }
                  />
                </label>

                <label className="anix-wf-input-field">
                  <span>{t('workflows.trigger_script_label')}</span>
                  <input
                    type="text"
                    list="anix-wf-script-options"
                    value={triggerForm.path}
                    placeholder="./.anix/workflows/ci.sh"
                    onChange={(e) =>
                      setTriggerForm((f) => (f ? { ...f, path: e.target.value } : f))
                    }
                  />
                  <datalist id="anix-wf-script-options">
                    {workflows.map((w) => (
                      <option key={w.path} value={w.path}>
                        {w.name}
                      </option>
                    ))}
                  </datalist>
                </label>

                <label className="anix-wf-input-field">
                  <span>{t('workflows.trigger_cron_label')}</span>
                  <input
                    type="text"
                    value={triggerForm.schedule}
                    placeholder="0 9 * * 1-5"
                    onChange={(e) =>
                      setTriggerForm((f) => (f ? { ...f, schedule: e.target.value } : f))
                    }
                  />
                  <div className="anix-wf-preset-row">
                    {CRON_PRESETS.map((p) => (
                      <button
                        key={p}
                        type="button"
                        className="anix-wf-preset-btn"
                        onClick={() =>
                          setTriggerForm((f) => (f ? { ...f, schedule: p } : f))
                        }
                      >
                        {p}
                      </button>
                    ))}
                  </div>
                </label>

                <div className="anix-wf-editor-grid2">
                  <label className="anix-wf-input-field">
                    <span>{t('workflows.trigger_concurrency_label')}</span>
                    <select
                      value={triggerForm.concurrency}
                      onChange={(e) =>
                        setTriggerForm((f) =>
                          f
                            ? {
                                ...f,
                                concurrency: e.target.value as TriggerFormState['concurrency'],
                              }
                            : f,
                        )
                      }
                    >
                      <option value="skip">skip</option>
                      <option value="queue">queue</option>
                      <option value="replace">replace</option>
                    </select>
                  </label>
                  <label className="anix-wf-input-field">
                    <span>{t('workflows.trigger_max_policy_label')}</span>
                    <select
                      value={triggerForm.maxPolicy}
                      onChange={(e) =>
                        setTriggerForm((f) =>
                          f
                            ? {
                                ...f,
                                maxPolicy: e.target.value as TriggerFormState['maxPolicy'],
                              }
                            : f,
                        )
                      }
                    >
                      <option value="">{t('common.default')}</option>
                      <option value="plan">plan</option>
                      <option value="ask">ask</option>
                      <option value="auto">auto</option>
                    </select>
                  </label>
                </div>

                <label className="anix-wf-input-field">
                  <span>{t('workflows.trigger_webhook_label')}</span>
                  <input
                    type="text"
                    value={triggerForm.webhookSlug}
                    placeholder="gh-pr"
                    onChange={(e) =>
                      setTriggerForm((f) => (f ? { ...f, webhookSlug: e.target.value } : f))
                    }
                  />
                </label>

                {triggerForm.hasExistingWebhook && triggerForm.webhookSlug.trim() && (
                  <label className="anix-wf-checkbox-row">
                    <input
                      type="checkbox"
                      checked={triggerForm.rotateSecret}
                      onChange={(e) =>
                        setTriggerForm((f) => (f ? { ...f, rotateSecret: e.target.checked } : f))
                      }
                    />
                    <span>{t('workflows.trigger_rotate_secret')}</span>
                  </label>
                )}

                <label className="anix-wf-input-field">
                  <span>{t('workflows.trigger_hive_allow_label')}</span>
                  <input
                    type="text"
                    value={triggerForm.hiveAllow}
                    placeholder="node:esp32-s3, tag:sensor"
                    onChange={(e) =>
                      setTriggerForm((f) => (f ? { ...f, hiveAllow: e.target.value } : f))
                    }
                  />
                </label>

                <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
                  <label className="anix-wf-input-field">
                    <span>{t('workflows.trigger_store_ns_label')}</span>
                    <input
                      type="text"
                      value={triggerForm.storeNamespace}
                      placeholder="board"
                      onChange={(e) =>
                        setTriggerForm((f) => (f ? { ...f, storeNamespace: e.target.value } : f))
                      }
                    />
                  </label>
                  <label className="anix-wf-input-field">
                    <span>{t('workflows.trigger_store_prefix_label')}</span>
                    <input
                      type="text"
                      value={triggerForm.storeKeyPrefix}
                      placeholder="msg/tasks/"
                      onChange={(e) =>
                        setTriggerForm((f) => (f ? { ...f, storeKeyPrefix: e.target.value } : f))
                      }
                    />
                  </label>
                  <label className="anix-wf-input-field">
                    <span>{t('bots.trig_store_debounce')}</span>
                    <input
                      type="number"
                      min={0}
                      max={3600}
                      value={triggerForm.storeDebounceSecs}
                      placeholder="0"
                      onChange={(e) =>
                        setTriggerForm((f) =>
                          f ? { ...f, storeDebounceSecs: e.target.value } : f,
                        )
                      }
                    />
                  </label>
                </div>

                <div className="anix-wf-editor-actions">
                  <button
                    type="button"
                    className="anix-btn-secondary"
                    onClick={() => setTriggerForm(null)}
                  >
                    {t('common.cancel')}
                  </button>
                  <button
                    type="button"
                    className="anix-btn-primary"
                    disabled={
                      busyAction === 'save-trigger' ||
                      !triggerForm.name.trim() ||
                      !triggerForm.path.trim()
                    }
                    onClick={() => void handleSaveTrigger()}
                  >
                    {t('common.save')}
                  </button>
                </div>
              </div>
            )}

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
                        {tr.store && (
                          <span className="anix-wf-chip">
                            store:{tr.store.namespace}
                            {tr.store.key_prefix ? `:${tr.store.key_prefix}*` : ''}
                          </span>
                        )}
                      </div>
                    </div>
                    <div className="anix-wf-trigger-controls">
                      {!isRemoteNode && (
                        <>
                          <button
                            type="button"
                            className="anix-icon-btn"
                            title={t('common.edit')}
                            onClick={() => openEditTriggerForm(tr)}
                          >
                            <Pencil size={12} />
                          </button>
                          <button
                            type="button"
                            className="anix-icon-btn"
                            title={t('common.delete')}
                            disabled={busyAction === `delete-trigger:${tr.name}`}
                            onClick={() => void handleDeleteTrigger(tr.name)}
                          >
                            <Trash2 size={12} />
                          </button>
                        </>
                      )}
                      <button
                        type="button"
                        className={`anix-wf-toggle${tr.enabled ? ' is-on' : ''}`}
                        disabled={isRemoteNode || busyAction === `trigger:${tr.name}`}
                        onClick={() => void handleToggleTrigger(tr)}
                      >
                        {tr.enabled ? t('common.on') : t('common.off')}
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            )}
          </section>

          {/* Recent Runs */}
          <section className="anix-wf-card">
            <div className="anix-wf-card-head">
              <div className="anix-wf-head-inline">
                <h2>{t('workflows.runs_title')}</h2>
                <span className="anix-wf-count">{runs.length}</span>
              </div>
              <button
                type="button"
                className="anix-btn-secondary anix-wf-mini-btn"
                disabled={busyAction === 'gc'}
                onClick={() => void handleGcRuns()}
              >
                <Trash2 size={11} />
                <span>{t('workflows.gc_btn')}</span>
              </button>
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
                      className={hasRiskyDrift ? 'anix-btn-danger' : 'anix-btn-primary'}
                      disabled={busyAction !== null}
                      onClick={() =>
                        void handleResume(activeMeta.run_id, { from_drift: true, reload: true })
                      }
                    >
                      <RotateCcw size={12} />
                      <span>
                        {hasRiskyDrift
                          ? t('workflows.drift_risk_confirm')
                          : t('workflows.from_drift_btn')}
                      </span>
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

              {/* Drift Diagnostics + Affected/Risky Steps Dry-Run Preview */}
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
                  {driftAffected.length > 0 && (
                    <div className="anix-wf-drift-preview">
                      <div className="anix-wf-inputs-label">
                        {t('workflows.drift_risk_heading', { count: driftAffected.length })}
                      </div>
                      <ul className="anix-wf-drift-list">
                        {driftAffected.map((st) => (
                          <li key={st.step_id} className={st.risk ? 'is-risky' : ''}>
                            <code>{st.step_id}</code>
                            {st.risk && <span className="anix-wf-risk-tag">RISKY: {st.risk}</span>}
                            <span className="anix-wf-step-argv">{st.argv.join(' ')}</span>
                          </li>
                        ))}
                      </ul>
                    </div>
                  )}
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
                          onClick={() => onOpenSession(apiNodeId, sid)}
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

              {/* Interactive Execution Steps (click any step to inspect cached stdout) */}
              <div className="anix-wf-card">
                <div className="anix-wf-card-head">
                  <h2>{t('workflows.steps_title')}</h2>
                  <span className="anix-wf-count">{detail?.steps.length ?? 0}</span>
                </div>
                {detail && (detail.steps.length > 0 || Object.keys(detail.incomplete_steps).length > 0) ? (
                  <div className="anix-wf-steps-list">
                    {detail.steps.map((st) => {
                      const isStep = st.kind === 'step';
                      const open = Boolean(expandedSteps[st.step_id]);
                      const cached = stepOutputs[st.step_id];
                      const failed = isStep && st.exit_code !== 0 && !st.keep_exit;
                      return (
                        <div key={st.step_id} className="anix-wf-step-row">
                          <button
                            type="button"
                            className="anix-wf-step-btn"
                            disabled={!isStep}
                            onClick={() => {
                              if (isStep) void handleToggleStepStdout(activeMeta.run_id, st.step_id);
                            }}
                          >
                            <span className={`anix-wf-step-ico${failed ? ' is-failed' : ' is-done'}`}>
                              {isStep ? (
                                open ? (
                                  <ChevronDown size={13} />
                                ) : (
                                  <ChevronRight size={13} />
                                )
                              ) : (
                                <Check size={12} />
                              )}
                            </span>
                            <code className="anix-wf-step-id">{st.step_id}</code>
                            {isStep ? (
                              <>
                                <span className="anix-wf-pill">
                                  exit {st.exit_code ?? 0} · {st.duration_ms ?? 0}ms
                                </span>
                                {st.output_omitted && (
                                  <span className="anix-wf-pill">no-cache</span>
                                )}
                                {st.argv && (
                                  <span className="anix-wf-step-argv">{st.argv.join(' ')}</span>
                                )}
                              </>
                            ) : st.kind === 'ask' ? (
                              <span className="anix-wf-pill">answer: {st.answer}</span>
                            ) : (
                              <span className="anix-wf-pill">timer elapsed</span>
                            )}
                          </button>
                          {isStep && open && (
                            <div className="anix-wf-step-stdout">
                              {loadingStep === st.step_id ? (
                                <div className="anix-wf-desc">{t('common.loading')}</div>
                              ) : cached?.output_omitted ? (
                                <div className="anix-wf-desc">
                                  {t('workflows.step_stdout_omitted')}
                                </div>
                              ) : (
                                <>
                                  {cached?.truncated && (
                                    <div className="anix-wf-desc">
                                      {t('workflows.step_stdout_truncated', {
                                        bytes: cached.total_bytes,
                                      })}
                                    </div>
                                  )}
                                  <pre className="anix-wf-log-pre">
                                    {cached?.stdout ? cached.stdout : t('workflows.step_stdout_empty')}
                                  </pre>
                                </>
                              )}
                            </div>
                          )}
                        </div>
                      );
                    })}
                    {Object.entries(detail.incomplete_steps).map(([sid, argv]) => (
                      <div key={sid} className="anix-wf-step-row">
                        <div className="anix-wf-step-btn">
                          <span className="anix-plan-active-dot" aria-hidden="true" />
                          <code className="anix-wf-step-id">{sid}</code>
                          <span className="anix-wf-step-argv">{argv.join(' ')}</span>
                        </div>
                      </div>
                    ))}
                  </div>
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
