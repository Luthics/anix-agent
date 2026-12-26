import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  ArrowLeft,
  CheckCircle2,
  ChevronDown,
  Cpu,
  Download,
  FileCode2,
  History,
  KeyRound,
  Laptop,
  Loader2,
  Monitor,
  Moon,
  Network,
  Palette,
  Pencil,
  Pin,
  PinOff,
  Plus,
  RefreshCw,
  Rocket,
  RotateCcw,
  Search,
  Server,
  ShieldCheck,
  SlidersHorizontal,
  Sun,
  Trash2,
  Upload,
  X,
} from 'lucide-react';
import { fmtBytes, fmtDuration } from '../lib/format';
import { useI18n } from '../lib/i18n';
import { playNotificationChime } from '../lib/notifySound';
import { isOnlineWorkbenchGateway } from '../lib/lightNode';
import { LocaleSection } from './LocaleSection';
import {
  applyClusterBaselineToNode,
  deleteNodeAgentFile,
  fetchFleetLatest,
  fetchFleetMatrix,
  fetchNodeConfig,
  promoteClusterBaseline,
  pushFleetUpgrade,
  rollbackNodeConfig,
  saveNodeAgentFile,
  testNodeProviders,
  updateNodeAgentPrefs,
  updateNodeAnixConfig,
  updateNodeHiveConfig,
  updateNodeProviders,
  updateNodeSyncPolicy,
  type AgentFileViewDto,
  type FleetMatrixResponseDto,
  type FleetPushUpgradeResponseDto,
  type NodeConfigSnapshotDto,
  type NodeSyncPolicyDto,
  type ProviderConfigViewDto,
} from '../api';
import {
  COMPACT_MODE_PATCH,
  isCompactModeEnabled,
  STANDARD_MODE_PATCH,
  type ChatWidthPreset,
  type DisplayPrefs,
  type FoldedRepliesMode,
  type HiveActiveWindow,
  type SendKeyMode,
  type TranscriptMode,
} from '../hooks/useDisplayPrefs';
import type { ThemePref } from '../hooks/useTheme';
import type { GlobalMeshNode } from '../types';

export type SettingsTab = 'display' | 'providers' | 'anix' | 'agent' | 'cluster';

interface SettingsModalProps {
  open: boolean;
  suppressEscape?: boolean;
  initialNodeId: string | null;
  initialTab?: SettingsTab;
  localNodeId: string | null;
  gateways: GlobalMeshNode[];
  displayPrefs: DisplayPrefs;
  onUpdateDisplayPrefs: (patch: Partial<DisplayPrefs>) => void;
  onResetDisplayPrefs: () => void;
  themePref: ThemePref;
  onChangeTheme: (pref: ThemePref) => void;
  onClose: () => void;
  onOpenSecurity?: () => void;
  onConfigChanged?: (nodeId: string | null) => void;
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

const PROVIDER_BINS = [
  { label: 'OpenAI Responses (anix-provider-openai-responses)', value: 'anix-provider-openai-responses' },
  { label: 'OpenAI Compat (anix-provider-openai-compat)', value: 'anix-provider-openai-compat' },
  { label: 'Anthropic (anix-provider-anthropic)', value: 'anix-provider-anthropic' },
];

const INPUT_STYLE: React.CSSProperties = {
  width: '100%',
  padding: '7px 10px',
  borderRadius: 8,
  border: '0.5px solid var(--dsw-alias-border-l2)',
  background: 'var(--dsw-alias-bg-base)',
  color: 'var(--dsw-alias-label-primary)',
  fontSize: 12.5,
  fontFamily: 'inherit',
  boxSizing: 'border-box',
};

const CARD_STYLE: React.CSSProperties = {
  padding: '16px 18px',
  borderRadius: 12,
  border: '0.5px solid var(--dsw-alias-border-l1)',
  background: 'color-mix(in srgb, var(--dsw-alias-bg-layer-1) 55%, transparent)',
  display: 'flex',
  flexDirection: 'column',
  gap: 12,
};

const FLAT_SECTION_STYLE: React.CSSProperties = {
  padding: '0 0 8px',
  display: 'flex',
  flexDirection: 'column',
  gap: 0,
};

function formatLabelsToText(labels: Record<string, string>): string {
  return Object.entries(labels)
    .map(([k, v]) => `${k}=${v}`)
    .join('\n');
}

function parseLabelsText(raw: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of raw.split(/\r?\n|,/)) {
    const t = line.trim();
    if (!t) continue;
    const eq = t.indexOf('=');
    if (eq > 0) {
      const k = t.slice(0, eq).trim();
      const v = t.slice(eq + 1).trim();
      if (k && v) out[k] = v;
    }
  }
  return out;
}

const DEFAULT_SYNC_POLICY: NodeSyncPolicyDto = {
  auto_sync_anix: false,
  auto_sync_providers: false,
  auto_sync_agent: false,
  pin_local_shell: true,
  pinned_providers: [],
  pinned_agents: [],
};

export function SettingsModal({
  open,
  suppressEscape = false,
  initialNodeId,
  initialTab = 'providers',
  localNodeId,
  gateways,
  displayPrefs,
  onUpdateDisplayPrefs,
  onResetDisplayPrefs,
  themePref,
  onChangeTheme,
  onClose,
  onOpenSecurity,
  onConfigChanged,
  onToast,
}: SettingsModalProps) {
  const { t } = useI18n();
  const [targetNodeId, setTargetNodeId] = useState<string | null>(initialNodeId);
  const [tab, setTab] = useState<SettingsTab>(initialTab);
  const [navQuery, setNavQuery] = useState('');
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [snap, setSnap] = useState<NodeConfigSnapshotDto | null>(null);

  // Anix kernel draft (defaults + compact + models.toml)
  const [defModel, setDefModel] = useState('');
  const [defShell, setDefShell] = useState('');
  const [defMaxTurns, setDefMaxTurns] = useState('');
  const [defMaxTokens, setDefMaxTokens] = useState('');
  const [defCompactThreshold, setDefCompactThreshold] = useState('');
  const [compModel, setCompModel] = useState('');
  const [compPrompt, setCompPrompt] = useState('');
  const [compPromptFile, setCompPromptFile] = useState('');
  const [compBin, setCompBin] = useState('');
  const [modelsToml, setModelsToml] = useState('');
  const [savingAnix, setSavingAnix] = useState(false);

  // Providers editor
  const [testingProviders, setTestingProviders] = useState(false);
  const [editingProvider, setEditingProvider] = useState<string | null>(null);
  const [addingProvider, setAddingProvider] = useState(false);
  const [pName, setPName] = useState('');
  const [pBin, setPBin] = useState('anix-provider-openai-responses');
  const [pBaseUrl, setPBaseUrl] = useState('');
  const [pApiKeyEnv, setPApiKeyEnv] = useState('');
  const [pApiKey, setPApiKey] = useState('');
  const [pClearKey, setPClearKey] = useState(false);
  const [pTimeout, setPTimeout] = useState('120');
  const [savingProvider, setSavingProvider] = useState(false);

  // Agent prefs + custom .agent files
  const [agentMode, setAgentMode] = useState<'ask' | 'auto' | 'plan'>('ask');
  const [bangMode, setBangMode] = useState<'attach' | 'trigger' | 'silent'>('attach');
  const [agentMaxTurns, setAgentMaxTurns] = useState('');
  const [replayTurns, setReplayTurns] = useState('8');
  const [agentCurrency, setAgentCurrency] = useState('native');
  const [agentStatusBar, setAgentStatusBar] = useState('');
  const [expandDetails, setExpandDetails] = useState(false);
  const [autoResume, setAutoResume] = useState(false);
  const [alwaysAllowedText, setAlwaysAllowedText] = useState('');
  const [savingAgent, setSavingAgent] = useState(false);
  const [editingAgentFile, setEditingAgentFile] = useState<string | null>(null);
  const [addingAgentFile, setAddingAgentFile] = useState(false);
  const [afName, setAfName] = useState('');
  const [afContent, setAfContent] = useState('');
  const [savingAgentFile, setSavingAgentFile] = useState(false);

  // Cluster baseline promote / apply & sync policy
  const [savingPolicy, setSavingPolicy] = useState(false);
  const [promoteAnix, setPromoteAnix] = useState(true);
  const [promoteProviders, setPromoteProviders] = useState(true);
  const [promoteAgent, setPromoteAgent] = useState(true);
  const [requireProviderTest, setRequireProviderTest] = useState(true);
  const [promoting, setPromoting] = useState(false);
  const [applyingBaseline, setApplyingBaseline] = useState(false);
  const [rollingBackId, setRollingBackId] = useState<string | null>(null);

  // Fleet Version & Config Sync Matrix + Push Upgrade
  const [fleetMatrix, setFleetMatrix] = useState<FleetMatrixResponseDto | null>(null);
  const [fleetLoading, setFleetLoading] = useState(false);
  const [fleetError, setFleetError] = useState<string | null>(null);
  const [fleetLatestTag, setFleetLatestTag] = useState<string | null>(null);
  const [fleetCheckingLatest, setFleetCheckingLatest] = useState(false);
  const [fleetTargetTag, setFleetTargetTag] = useState('');
  const [fleetSelectedNodes, setFleetSelectedNodes] = useState<string[]>([]);
  const [fleetRestartDaemon, setFleetRestartDaemon] = useState(true);
  const [fleetRestartWeb, setFleetRestartWeb] = useState(false);
  const [fleetPushing, setFleetPushing] = useState(false);
  const [fleetPushResult, setFleetPushResult] = useState<FleetPushUpgradeResponseDto | null>(null);
  const [fleetApplyingNodeId, setFleetApplyingNodeId] = useState<string | null>(null);

  // Hive node draft
  const [hiveListen, setHiveListen] = useState('');
  const [hiveAdvertise, setHiveAdvertise] = useState('');
  const [hiveRelay, setHiveRelay] = useState('');
  const [hiveDirectReachable, setHiveDirectReachable] = useState(false);
  const [hiveLabelsText, setHiveLabelsText] = useState('');
  const [hiveTaintsText, setHiveTaintsText] = useState('');
  const [hiveSpawnerEnabled, setHiveSpawnerEnabled] = useState(true);
  const [hiveSpawnerMax, setHiveSpawnerMax] = useState('8');
  const [savingHive, setSavingHive] = useState(false);

  const remoteGateways = useMemo(
    () => gateways.filter((g) => !g.is_local && isOnlineWorkbenchGateway(g)),
    [gateways],
  );

  const syncPolicy = snap?.sync_state?.policy ?? DEFAULT_SYNC_POLICY;

  useEffect(() => {
    if (open) {
      setTargetNodeId(initialNodeId);
      setTab(initialTab);
      setNavQuery('');
    }
  }, [open, initialNodeId, initialTab]);

  const hydrateFromSnapshot = useCallback((s: NodeConfigSnapshotDto) => {
    setSnap(s);
    setDefModel(s.defaults.model ?? '');
    setDefShell(s.defaults.shell ?? '');
    setDefMaxTurns(s.defaults.max_turns != null ? String(s.defaults.max_turns) : '');
    setDefMaxTokens(s.defaults.max_tokens != null ? String(s.defaults.max_tokens) : '');
    setDefCompactThreshold(
      s.defaults.compact_threshold != null ? String(s.defaults.compact_threshold) : '',
    );
    setCompModel(s.compact?.model ?? '');
    setCompPrompt(s.compact?.prompt ?? '');
    setCompPromptFile(s.compact?.prompt_file ?? '');
    setCompBin(s.compact?.bin ?? '');
    setModelsToml(s.models_toml ?? '');

    setAgentMode(s.agent.default_mode);
    setBangMode(s.agent.bang_mode);
    setAgentMaxTurns(s.agent.max_turns != null ? String(s.agent.max_turns) : '');
    setReplayTurns(String(s.agent.replay_turns));
    setAgentCurrency(s.agent.currency ?? 'native');
    setAgentStatusBar(s.agent.status_bar ?? '');
    setExpandDetails(s.agent.expand_details);
    setAutoResume(s.agent.auto_resume_last);
    setAlwaysAllowedText((s.agent.always_allowed_commands ?? []).join(', '));

    if (s.hive) {
      setHiveListen(s.hive.listen ?? '');
      setHiveAdvertise(s.hive.advertise ?? '');
      setHiveRelay(s.hive.relay ?? '');
      setHiveDirectReachable(s.hive.direct_reachable);
      setHiveLabelsText(formatLabelsToText(s.hive.labels ?? {}));
      setHiveTaintsText((s.hive.taints ?? []).join(', '));
      setHiveSpawnerEnabled(s.hive.spawner_enabled);
      setHiveSpawnerMax(String(s.hive.spawner_max_agents ?? 8));
    }
  }, []);

  const loadConfig = useCallback(
    async (nodeId: string | null) => {
      setLoading(true);
      setLoadError(null);
      setEditingProvider(null);
      setAddingProvider(false);
      setEditingAgentFile(null);
      setAddingAgentFile(false);
      try {
        const res = await fetchNodeConfig(nodeId);
        hydrateFromSnapshot(res);
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        setLoadError(msg);
        setSnap(null);
      } finally {
        setLoading(false);
      }
    },
    [hydrateFromSnapshot],
  );

  const loadFleetMatrix = useCallback(async (refreshLatest = false) => {
    setFleetLoading(true);
    setFleetError(null);
    try {
      const res = await fetchFleetMatrix(refreshLatest);
      setFleetMatrix(res);
      if (res.latest_tag) {
        setFleetLatestTag(res.latest_tag);
        setFleetTargetTag((prev) => (prev.trim() ? prev : res.latest_tag ?? ''));
      }
    } catch (err) {
      setFleetError(err instanceof Error ? err.message : String(err));
    } finally {
      setFleetLoading(false);
    }
  }, []);

  const checkFleetLatest = useCallback(
    async (forceRefresh: boolean) => {
      setFleetCheckingLatest(true);
      try {
        const res = await fetchFleetLatest(forceRefresh);
        if (res.latest_tag) {
          setFleetLatestTag(res.latest_tag);
          setFleetTargetTag((prev) => (forceRefresh || !prev.trim() ? res.latest_tag ?? '' : prev));
          if (forceRefresh) {
            onToast(t('settings.toast_latest_release', { tag: res.latest_tag }), 'success');
          }
        } else if (forceRefresh && res.error) {
          onToast(res.error, 'error');
        }
        if (res.cached_tags.length > 0) {
          setFleetMatrix((prev) => (prev ? { ...prev, cached_tags: res.cached_tags } : prev));
        }
      } catch (err) {
        if (forceRefresh) {
          onToast(err instanceof Error ? err.message : String(err), 'error');
        }
      } finally {
        setFleetCheckingLatest(false);
      }
    },
    [onToast],
  );

  useEffect(() => {
    if (!open) return;
    void loadConfig(targetNodeId);
  }, [open, targetNodeId, loadConfig]);

  useEffect(() => {
    if (!open || tab !== 'cluster') return;
    void loadFleetMatrix(false);
    void checkFleetLatest(false);
  }, [open, tab, loadFleetMatrix, checkFleetLatest]);

  useEffect(() => {
    if (!open || suppressEscape) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, suppressEscape, onClose]);

  if (!open) return null;

  const targetLabel =
    targetNodeId ??
    (localNodeId ? `${localNodeId} (${t('common.this_computer')})` : t('common.this_computer'));
  const effectiveSourceNodeId = targetNodeId ?? localNodeId;

  const saveSyncPolicyPatch = async (patch: Partial<NodeSyncPolicyDto>, toastLabel: string) => {
    setSavingPolicy(true);
    try {
      const next: NodeSyncPolicyDto = { ...syncPolicy, ...patch };
      const res = await updateNodeSyncPolicy(targetNodeId, next);
      hydrateFromSnapshot(res.config);
      onToast(toastLabel, 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingPolicy(false);
    }
  };

  const togglePinProvider = (name: string) => {
    const cur = new Set(syncPolicy.pinned_providers);
    const wasPinned = cur.has(name);
    if (wasPinned) cur.delete(name);
    else cur.add(name);
    void saveSyncPolicyPatch(
      { pinned_providers: Array.from(cur) },
      wasPinned
        ? t('settings.toast_provider_unpinned', { name })
        : t('settings.toast_provider_pinned', { name }),
    );
  };

  const togglePinAgentFile = (name: string) => {
    const cur = new Set(syncPolicy.pinned_agents);
    const wasPinned = cur.has(name);
    if (wasPinned) cur.delete(name);
    else cur.add(name);
    void saveSyncPolicyPatch(
      { pinned_agents: Array.from(cur) },
      wasPinned
        ? t('settings.toast_agent_unpinned', { name })
        : t('settings.toast_agent_pinned', { name }),
    );
  };

  const openEditProvider = (p: ProviderConfigViewDto) => {
    setAddingProvider(false);
    setEditingProvider(p.name);
    setPName(p.name);
    setPBin(p.bin || 'anix-provider-openai-responses');
    setPBaseUrl(p.base_url ?? '');
    setPApiKeyEnv(p.api_key_env ?? '');
    setPApiKey('');
    setPClearKey(false);
    setPTimeout(p.timeout_sec != null ? String(p.timeout_sec) : '120');
  };

  const openAddProvider = () => {
    setEditingProvider(null);
    setAddingProvider(true);
    setPName('');
    setPBin('anix-provider-openai-responses');
    setPBaseUrl('');
    setPApiKeyEnv('');
    setPApiKey('');
    setPClearKey(false);
    setPTimeout('120');
  };

  const handleSaveProvider = async () => {
    const trimmedName = pName.trim();
    if (!trimmedName) {
      onToast(t('settings.toast_provider_name_required'), 'error');
      return;
    }
    setSavingProvider(true);
    try {
      const timeoutVal = pTimeout.trim() ? Number.parseInt(pTimeout.trim(), 10) : null;
      const res = await updateNodeProviders(targetNodeId, {
        upsert: [
          {
            name: trimmedName,
            bin: pBin.trim(),
            base_url: pBaseUrl.trim() || null,
            api_key_env: pApiKeyEnv.trim() || null,
            api_key: pApiKey.trim() || undefined,
            clear_api_key: pClearKey,
            timeout_sec: timeoutVal && !Number.isNaN(timeoutVal) ? timeoutVal : null,
          },
        ],
      });
      hydrateFromSnapshot(res.config);
      setEditingProvider(null);
      setAddingProvider(false);
      setPApiKey('');
      onConfigChanged?.(targetNodeId);
      onToast(t('settings.toast_provider_saved', { name: trimmedName, node: targetLabel }), 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingProvider(false);
    }
  };

  const handleDeleteProvider = async (name: string) => {
    if (!window.confirm(t('settings.confirm_delete_provider', { name, node: targetLabel }))) return;
    try {
      const res = await updateNodeProviders(targetNodeId, { delete: [name] });
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(t('settings.toast_provider_deleted', { name }), 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handleTestProviders = async () => {
    setTestingProviders(true);
    try {
      const res = await testNodeProviders(targetNodeId);
      onConfigChanged?.(targetNodeId);
      onToast(
        t('settings.toast_providers_tested', {
          node: targetLabel,
          providers: res.provider_count,
          models: res.model_count,
        }),
        'success',
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setTestingProviders(false);
    }
  };

  const handleSaveAnix = async () => {
    setSavingAnix(true);
    try {
      const mt = defMaxTurns.trim() ? Number.parseInt(defMaxTurns.trim(), 10) : null;
      const mtok = defMaxTokens.trim() ? Number.parseInt(defMaxTokens.trim(), 10) : null;
      const ct = defCompactThreshold.trim() ? Number.parseFloat(defCompactThreshold.trim()) : null;
      const res = await updateNodeAnixConfig(targetNodeId, {
        defaults: {
          model: defModel.trim(),
          shell: defShell.trim() || null,
          max_turns: mt && !Number.isNaN(mt) ? mt : null,
          max_tokens: mtok && !Number.isNaN(mtok) ? mtok : null,
          compact_threshold: ct && !Number.isNaN(ct) ? ct : null,
        },
        compact: {
          model: compModel.trim() || null,
          prompt: compPrompt.trim() || null,
          prompt_file: compPromptFile.trim() || null,
          bin: compBin.trim() || null,
        },
        models_toml: modelsToml,
      });
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(t('settings.toast_anix_saved', { node: targetLabel }), 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingAnix(false);
    }
  };

  const handleSaveAgent = async () => {
    setSavingAgent(true);
    try {
      const mt = agentMaxTurns.trim() ? Number.parseInt(agentMaxTurns.trim(), 10) : null;
      const rt = replayTurns.trim() ? Number.parseInt(replayTurns.trim(), 10) : 8;
      const cmds = alwaysAllowedText
        .split(/[\n,]/)
        .map((s) => s.trim())
        .filter(Boolean);
      const res = await updateNodeAgentPrefs(targetNodeId, {
        default_mode: agentMode,
        bang_mode: bangMode,
        expand_details: expandDetails,
        auto_resume_last: autoResume,
        replay_turns: Number.isNaN(rt) ? 8 : rt,
        max_turns: mt && !Number.isNaN(mt) ? mt : null,
        always_allowed_commands: cmds,
        currency: agentCurrency.trim() || 'native',
        status_bar: agentStatusBar.trim() || undefined,
      });
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(t('settings.toast_agent_saved', { node: targetLabel }), 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingAgent(false);
    }
  };

  const openEditAgentFile = (f: AgentFileViewDto) => {
    setAddingAgentFile(false);
    setEditingAgentFile(f.name);
    setAfName(f.name);
    setAfContent(f.content);
  };

  const openAddAgentFile = () => {
    setEditingAgentFile(null);
    setAddingAgentFile(true);
    setAfName('');
    setAfContent('# Custom agent instructions\n');
  };

  const handleSaveAgentFile = async () => {
    const name = afName.trim();
    if (!name.endsWith('.agent')) {
      onToast(t('settings.toast_agent_file_ext'), 'error');
      return;
    }
    setSavingAgentFile(true);
    try {
      const res = await saveNodeAgentFile(targetNodeId, name, afContent);
      hydrateFromSnapshot(res.config);
      setEditingAgentFile(null);
      setAddingAgentFile(false);
      onToast(t('settings.toast_agent_file_saved', { name, node: targetLabel }), 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingAgentFile(false);
    }
  };

  const handleDeleteAgentFile = async (name: string) => {
    if (!window.confirm(t('settings.confirm_delete_agent_file', { name, node: targetLabel }))) return;
    try {
      const res = await deleteNodeAgentFile(targetNodeId, name);
      hydrateFromSnapshot(res.config);
      onToast(t('settings.toast_agent_file_deleted', { name }), 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handlePromoteToCluster = async () => {
    if (!promoteAnix && !promoteProviders && !promoteAgent) {
      onToast(t('settings.toast_select_promote'), 'error');
      return;
    }
    setPromoting(true);
    try {
      const res = await promoteClusterBaseline({
        source_node_id: effectiveSourceNodeId,
        sections: {
          anix: promoteAnix,
          providers: promoteProviders,
          agent: promoteAgent,
        },
        require_provider_test: requireProviderTest,
      });
      const okCount = res.results.filter((r) => r.ok).length;
      const appliedCount = res.results.filter((r) => r.applied).length;
      const failed = res.results.filter((r) => !r.ok);
      onToast(
        failed.length
          ? t('settings.toast_promoted_failed', {
              node: res.source_node,
              rev: res.rev,
              ok: okCount,
              total: res.results.length,
              applied: appliedCount,
              failed: failed.length,
            })
          : t('settings.toast_promoted', {
              node: res.source_node,
              rev: res.rev,
              ok: okCount,
              total: res.results.length,
              applied: appliedCount,
            }),
        failed.length ? 'info' : 'success',
      );
      await loadConfig(targetNodeId);
      void loadFleetMatrix(false);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setPromoting(false);
    }
  };

  const handleApplyBaseline = async () => {
    if (!promoteAnix && !promoteProviders && !promoteAgent) {
      onToast(t('settings.toast_select_apply'), 'error');
      return;
    }
    setApplyingBaseline(true);
    try {
      const res = await applyClusterBaselineToNode(targetNodeId, {
        anix: promoteAnix,
        providers: promoteProviders,
        agent: promoteAgent,
      });
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(
        res.applied
          ? t('settings.toast_baseline_applied', { node: targetLabel, summary: res.summary })
          : res.summary,
        'success',
      );
      void loadFleetMatrix(false);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setApplyingBaseline(false);
    }
  };

  const handleRollback = async (snapshotId: string, reason: string) => {
    if (!window.confirm(t('settings.confirm_rollback', { node: targetLabel, reason, id: snapshotId }))) return;
    setRollingBackId(snapshotId);
    try {
      const res = await rollbackNodeConfig(targetNodeId, snapshotId);
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(t('settings.toast_rolled_back', { node: targetLabel, summary: res.summary }), 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setRollingBackId(null);
    }
  };

  const handleSaveHive = async () => {
    setSavingHive(true);
    try {
      const labels = parseLabelsText(hiveLabelsText);
      const taints = hiveTaintsText
        .split(/[\n,]/)
        .map((s) => s.trim())
        .filter(Boolean);
      const maxAgents = hiveSpawnerMax.trim() ? Number.parseInt(hiveSpawnerMax.trim(), 10) : 8;
      const res = await updateNodeHiveConfig(targetNodeId, {
        listen: hiveListen.trim() || null,
        advertise: hiveAdvertise.trim() || null,
        relay: hiveRelay.trim() || null,
        direct_reachable: hiveDirectReachable,
        labels,
        taints,
        spawner_enabled: hiveSpawnerEnabled,
        spawner_max_agents: Number.isNaN(maxAgents) ? 8 : maxAgents,
      });
      hydrateFromSnapshot(res.config);
      onToast(t('settings.toast_hive_saved', { node: targetLabel }), 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingHive(false);
    }
  };

  const isProviderPinned = (name: string) => syncPolicy.pinned_providers.includes(name);
  const isAgentPinned = (name: string) => syncPolicy.pinned_agents.includes(name);

  const normalizeVer = (v?: string | null) => (v ?? '').trim().replace(/^v/i, '');

  const toggleFleetNodeSelection = (nodeId: string) => {
    setFleetSelectedNodes((prev) =>
      prev.includes(nodeId) ? prev.filter((id) => id !== nodeId) : [...prev, nodeId],
    );
  };

  const handleFleetPush = async (nodeIds: string[]) => {
    if (nodeIds.length === 0) {
      onToast(t('settings.toast_select_upgrade_node'), 'error');
      return;
    }
    const localId = fleetMatrix?.local_node_id ?? localNodeId;
    if (localId && nodeIds.includes(localId) && fleetRestartDaemon) {
      if (!window.confirm(t('settings.confirm_upgrade_local_restart', { node: localId }))) {
        return;
      }
    }
    setFleetPushing(true);
    setFleetPushResult(null);
    try {
      const res = await pushFleetUpgrade({
        tag: fleetTargetTag.trim() || null,
        nodes: nodeIds,
        restart_daemon: fleetRestartDaemon,
        restart_web: fleetRestartWeb,
      });
      setFleetPushResult(res);
      const okCount = res.results.filter((r) => r.ok).length;
      if (res.ok) {
        onToast(
          t('settings.toast_fleet_push_ok', { tag: res.tag, ok: okCount, total: res.results.length }),
          'success',
        );
      } else {
        onToast(
          t('settings.toast_fleet_push_partial', {
            tag: res.tag,
            ok: okCount,
            total: res.results.length,
          }),
          'error',
        );
      }
      window.setTimeout(() => void loadFleetMatrix(false), 2200);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setFleetPushing(false);
    }
  };

  const handleFleetQuickApplyBaseline = async (nodeId: string, isLocal: boolean) => {
    setFleetApplyingNodeId(nodeId);
    try {
      const res = await applyClusterBaselineToNode(isLocal ? null : nodeId, {
        anix: true,
        providers: true,
        agent: true,
      });
      onToast(`${nodeId}: ${res.summary}`, 'success');
      await loadFleetMatrix(false);
      if ((isLocal && !targetNodeId) || targetNodeId === nodeId) {
        await loadConfig(targetNodeId);
      }
      onConfigChanged?.(isLocal ? null : nodeId);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setFleetApplyingNodeId(null);
    }
  };

  const tabMeta: Record<
    SettingsTab,
    { label: string; sub: string; nodeScoped: boolean; keywords: string }
  > = {
    display: {
      label: t('settings.tab_display'),
      sub: t('settings.sub_display'),
      nodeScoped: false,
      keywords: t('settings.kw_display').toLowerCase(),
    },
    providers: {
      label: t('settings.tab_providers'),
      sub: t('settings.sub_providers'),
      nodeScoped: true,
      keywords: t('settings.kw_providers').toLowerCase(),
    },
    anix: {
      label: t('settings.tab_anix'),
      sub: t('settings.sub_anix'),
      nodeScoped: true,
      keywords: t('settings.kw_anix').toLowerCase(),
    },
    agent: {
      label: t('settings.tab_agent'),
      sub: t('settings.sub_agent'),
      nodeScoped: true,
      keywords: t('settings.kw_agent').toLowerCase(),
    },
    cluster: {
      label: t('settings.tab_hive'),
      sub: t('settings.sub_cluster'),
      nodeScoped: false,
      keywords: t('settings.kw_cluster').toLowerCase(),
    },
  };
  const currentTabMeta = tabMeta[tab];
  const activeNodeDisplay = targetNodeId ?? localNodeId ?? t('common.this_computer');
  const normNavQ = navQuery.trim().toLowerCase();
  const matchesNav = (id: SettingsTab, label: string) =>
    !normNavQ ||
    label.toLowerCase().includes(normNavQ) ||
    tabMeta[id].sub.toLowerCase().includes(normNavQ) ||
    tabMeta[id].keywords.includes(normNavQ);

  const handleNavSearchChange = (nextVal: string) => {
    setNavQuery(nextVal);
    const q = nextVal.trim().toLowerCase();
    if (!q) return;
    const order: SettingsTab[] = ['display', 'providers', 'anix', 'agent', 'cluster'];
    const hits = order.filter((id) => {
      const m = tabMeta[id];
      return (
        m.label.toLowerCase().includes(q) ||
        m.sub.toLowerCase().includes(q) ||
        m.keywords.includes(q)
      );
    });
    if (hits.length > 0 && !hits.includes(tab)) {
      setTab(hits[0]);
    }
  };

  const renderNavBtn = (
    id: SettingsTab,
    label: string,
    Icon: typeof Palette,
    autoOn = false,
  ) => {
    if (!matchesNav(id, label)) return null;
    return (
      <button
        key={id}
        type="button"
        className={`anix-settings-nav-btn${tab === id ? ' active' : ''}`}
        onClick={() => setTab(id)}
      >
        <Icon size={15} strokeWidth={1.75} className="anix-settings-nav-ico" />
        <span className="anix-settings-nav-label">{label}</span>
        {autoOn && (
          <span className="anix-settings-sync-dot" title={t('settings.auto_sync_enabled_tip')} />
        )}
      </button>
    );
  };

  const showGeneralGroup = matchesNav('display', t('settings.tab_display'));
  const showNodeGroup =
    matchesNav('providers', t('settings.tab_providers')) ||
    matchesNav('anix', t('settings.tab_anix')) ||
    matchesNav('agent', t('settings.tab_agent'));
  const showSecurityItem =
    Boolean(onOpenSecurity) &&
    (!normNavQ ||
      t('sidebar.security_label').toLowerCase().includes(normNavQ) ||
      'security acl cert auth token'.includes(normNavQ));
  const showClusterGroup =
    matchesNav('cluster', t('settings.tab_hive')) || showSecurityItem;

  return (
    <div
      className="anix-settings-page"
      role="dialog"
      aria-modal="true"
      aria-label={t('settings.title')}
    >
      {/* Left Navigation Column — Full-Screen ChatGPT Desktop Settings */}
      <aside className="anix-settings-nav">
        <button
          type="button"
          className="anix-settings-back-btn"
          onClick={onClose}
        >
          <ArrowLeft size={15} strokeWidth={1.8} />
          <span>{t('settings.back_to_app')}</span>
        </button>

        <div className="anix-settings-search-box">
          <Search size={13.5} className="anix-settings-search-ico" />
          <input
            type="text"
            className="anix-settings-search-input"
            placeholder={t('settings.search_placeholder')}
            value={navQuery}
            onChange={(e) => handleNavSearchChange(e.target.value)}
          />
          {navQuery && (
            <button
              type="button"
              className="anix-settings-search-clear"
              aria-label={t('settings.clear_search')}
              onClick={() => setNavQuery('')}
            >
              <X size={12} />
            </button>
          )}
        </div>

        <div className="anix-settings-nav-scroll">
          {showGeneralGroup && (
            <div className="anix-settings-nav-group">
              <div className="anix-settings-group-label">{t('settings.group_general')}</div>
              {renderNavBtn('display', t('settings.tab_display'), Palette)}
            </div>
          )}

          {showNodeGroup && (
            <div className="anix-settings-nav-group">
              <div className="anix-settings-group-label">{t('settings.group_node')}</div>
              <div className="anix-settings-node-box">
                <span className="anix-settings-node-ico">
                  {targetNodeId ? <Server size={13} /> : <Laptop size={13} />}
                </span>
                <select
                  aria-label={t('settings.target_node')}
                  className="anix-settings-node-select"
                  value={targetNodeId ?? '__local__'}
                  onChange={(e) =>
                    setTargetNodeId(e.target.value === '__local__' ? null : e.target.value)
                  }
                >
                  <option value="__local__">
                    {localNodeId
                      ? `${localNodeId} (${t('common.this_computer')})`
                      : t('common.this_computer')}
                  </option>
                  {remoteGateways.map((g) => (
                    <option key={g.id} value={g.id}>
                      {g.id} ({g.os || 'remote'})
                    </option>
                  ))}
                </select>
                <ChevronDown size={12} className="anix-settings-node-caret" aria-hidden="true" />
              </div>
              {renderNavBtn(
                'providers',
                t('settings.tab_providers'),
                KeyRound,
                syncPolicy.auto_sync_providers,
              )}
              {renderNavBtn('anix', t('settings.tab_anix'), Cpu, syncPolicy.auto_sync_anix)}
              {renderNavBtn(
                'agent',
                t('settings.tab_agent'),
                SlidersHorizontal,
                syncPolicy.auto_sync_agent,
              )}
            </div>
          )}

          {showClusterGroup && (
            <div className="anix-settings-nav-group">
              <div className="anix-settings-group-label">{t('settings.group_cluster')}</div>
              {renderNavBtn('cluster', t('settings.tab_hive'), Network)}
              {showSecurityItem && onOpenSecurity && (
                <button
                  type="button"
                  className="anix-settings-nav-btn"
                  onClick={() => {
                    onClose();
                    onOpenSecurity();
                  }}
                >
                  <ShieldCheck size={15} strokeWidth={1.75} className="anix-settings-nav-ico" />
                  <span className="anix-settings-nav-label">{t('sidebar.security_label')}</span>
                </button>
              )}
            </div>
          )}
        </div>
      </aside>

      {/* Right Full-Bleed Canvas — Zero top header divider, flat ChatGPT Desktop rhythm */}
      <section className="anix-settings-main">
        <div className="anix-settings-body">
          <div className="anix-settings-inner">
            <div className="anix-settings-page-hdr">
              <div className="anix-settings-page-hdr-copy">
                <div className="anix-settings-page-title-row">
                  <h1 className="anix-settings-heading">{currentTabMeta.label}</h1>
                  {currentTabMeta.nodeScoped && (
                    <span className="anix-settings-node-tag">{activeNodeDisplay}</span>
                  )}
                </div>
                <p className="anix-settings-page-sub">{currentTabMeta.sub}</p>
              </div>
              {tab !== 'display' && (
                <button
                  type="button"
                  className="anix-icon-btn quiet"
                  title={t('settings.reload_tip')}
                  onClick={() => void loadConfig(targetNodeId)}
                >
                  <RefreshCw size={15} className={loading ? 'anix-spin' : undefined} />
                </button>
              )}
            </div>
          {tab === 'display' ? (
            <div className="anix-display-settings">
              <LocaleSection cardStyle={FLAT_SECTION_STYLE} onToast={onToast} />
              {/* Appearance & Typography */}
              <div style={FLAT_SECTION_STYLE}>
                <div className="anix-disp-card-hdr">
                  <div>
                    <div className="anix-disp-card-title">{t('settings.disp_appearance')}</div>
                    <div className="anix-disp-card-sub">
                      {t('settings.disp_appearance_sub')}
                    </div>
                  </div>
                  <button
                    type="button"
                    className="anix-btn"
                    style={{ fontSize: 11.5, padding: '4px 9px', display: 'inline-flex', alignItems: 'center', gap: 5 }}
                    onClick={() => {
                      onResetDisplayPrefs();
                      onToast(t('settings.disp_reset_toast'), 'info');
                    }}
                  >
                    <RotateCcw size={12} />
                    {t('settings.disp_reset')}
                  </button>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_theme')}</span>
                    <span className="anix-disp-row-desc">{t('settings.disp_theme_desc')}</span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['light', t('sidebar.theme_light'), Sun],
                        ['dark', t('sidebar.theme_dark'), Moon],
                        ['system', t('sidebar.theme_auto'), Monitor],
                      ] as const
                    ).map(([val, label, Icon]) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-disp-seg-btn${themePref === val ? ' active' : ''}`}
                        onClick={() => onChangeTheme(val)}
                      >
                        <Icon size={12} />
                        <span>{label}</span>
                      </button>
                    ))}
                  </div>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_font_size')}</span>
                    <span className="anix-disp-row-desc">{t('settings.disp_font_size_desc')}</span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        [13, t('settings.disp_font_compact')],
                        [14, t('settings.disp_font_default')],
                        [15, t('settings.disp_font_large')],
                      ] as const
                    ).map(([val, label]) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-disp-seg-btn${displayPrefs.contentFontSize === val ? ' active' : ''}`}
                        onClick={() => onUpdateDisplayPrefs({ contentFontSize: val })}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_code_size')}</span>
                    <span className="anix-disp-row-desc">{t('settings.disp_code_size_desc')}</span>
                  </div>
                  <div className="anix-disp-seg">
                    {([11, 12, 13] as const).map((val) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-disp-seg-btn${displayPrefs.codeFontSize === val ? ' active' : ''}`}
                        onClick={() => onUpdateDisplayPrefs({ codeFontSize: val })}
                      >
                        {val}px
                      </button>
                    ))}
                  </div>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_chat_width')}</span>
                    <span className="anix-disp-row-desc">{t('settings.disp_chat_width_desc')}</span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['default', t('settings.disp_width_default')],
                        ['wide', t('settings.disp_width_wide')],
                        ['full', t('settings.disp_width_full')],
                      ] as const satisfies ReadonlyArray<readonly [ChatWidthPreset, string]>
                    ).map(([val, label]) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-disp-seg-btn${displayPrefs.chatWidth === val ? ' active' : ''}`}
                        onClick={() => onUpdateDisplayPrefs({ chatWidth: val })}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>
              </div>

              {/* Hive Honeycomb Canvas */}
              <div style={FLAT_SECTION_STYLE}>
                <div className="anix-disp-card-title">{t('settings.disp_hive_title')}</div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_hive_window')}</span>
                    <span className="anix-disp-row-desc">
                      {t('settings.disp_hive_window_desc')}
                    </span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['live', t('settings.disp_hive_live')],
                        ['1h', '1h'],
                        ['6h', '6h'],
                        ['24h', '24h'],
                        ['7d', '7d'],
                        ['all', t('settings.disp_hive_all')],
                      ] as const satisfies ReadonlyArray<readonly [HiveActiveWindow, string]>
                    ).map(([val, label]) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-disp-seg-btn${displayPrefs.hiveActiveWindow === val ? ' active' : ''}`}
                        onClick={() => onUpdateDisplayPrefs({ hiveActiveWindow: val })}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_hive_show_all')}</span>
                    <span className="anix-disp-row-desc">
                      {t('settings.disp_hive_show_all_desc')}
                    </span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.hiveShowAllAgents}
                      onChange={(e) => onUpdateDisplayPrefs({ hiveShowAllAgents: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                {!displayPrefs.hiveShowAllAgents && (
                  <div className="anix-disp-row">
                    <div className="anix-disp-row-info">
                      <span className="anix-disp-row-label">{t('settings.disp_hive_max_agents')}</span>
                      <span className="anix-disp-row-desc">{t('settings.disp_hive_max_agents_desc')}</span>
                    </div>
                    <div className="anix-disp-seg">
                      {([6, 12, 18, 24] as const).map((val) => (
                        <button
                          key={val}
                          type="button"
                          className={`anix-disp-seg-btn${displayPrefs.hiveMaxAgentsPerNode === val ? ' active' : ''}`}
                          onClick={() => onUpdateDisplayPrefs({ hiveMaxAgentsPerNode: val })}
                        >
                          {val}
                        </button>
                      ))}
                    </div>
                  </div>
                )}
              </div>

              {/* Sidebar */}
              <div style={FLAT_SECTION_STYLE}>
                <div className="anix-disp-card-title">{t('settings.disp_sidebar_title')}</div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_sidebar_per_folder')}</span>
                    <span className="anix-disp-row-desc">{t('settings.disp_sidebar_per_folder_desc')}</span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        [3, '3'],
                        [5, '5'],
                        [10, '10'],
                        [0, t('settings.disp_hive_all')],
                      ] as const
                    ).map(([val, label]) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-disp-seg-btn${displayPrefs.sidebarSessionsPerFolder === val ? ' active' : ''}`}
                        onClick={() => onUpdateDisplayPrefs({ sidebarSessionsPerFolder: val })}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_sidebar_node_tag')}</span>
                    <span className="anix-disp-row-desc">{t('settings.disp_sidebar_node_tag_desc')}</span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.sidebarShowNodeTag}
                      onChange={(e) => onUpdateDisplayPrefs({ sidebarShowNodeTag: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_sidebar_acp_chip')}</span>
                    <span className="anix-disp-row-desc">{t('settings.disp_sidebar_acp_chip_desc')}</span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.sidebarShowAcpChip}
                      onChange={(e) => onUpdateDisplayPrefs({ sidebarShowAcpChip: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_sidebar_timestamps')}</span>
                    <span className="anix-disp-row-desc">{t('settings.disp_sidebar_timestamps_desc')}</span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.sidebarShowTimestamps}
                      onChange={(e) => onUpdateDisplayPrefs({ sidebarShowTimestamps: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>
              </div>

              {/* Conversation Behavior */}
              <div style={FLAT_SECTION_STYLE}>
                <div className="anix-disp-card-title">{t('settings.disp_conv_title')}</div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_compact_mode')}</span>
                    <span className="anix-disp-row-desc">
                      {t('settings.disp_compact_mode_desc')}
                    </span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={isCompactModeEnabled(displayPrefs)}
                      onChange={(e) =>
                        onUpdateDisplayPrefs(
                          e.target.checked ? COMPACT_MODE_PATCH : STANDARD_MODE_PATCH,
                        )
                      }
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.disp_work_steps')}</span>
                    <span className="anix-disp-row-desc">
                      {displayPrefs.transcriptMode === 'compact'
                        ? t('settings.disp_steps_compact_desc')
                        : displayPrefs.transcriptMode === 'standard'
                          ? t('settings.disp_steps_standard_desc')
                          : t('settings.disp_steps_detailed_desc')}
                    </span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['compact', t('settings.disp_steps_compact')],
                        ['standard', t('settings.disp_steps_standard')],
                        ['detailed', t('settings.disp_steps_detailed')],
                      ] as const satisfies ReadonlyArray<readonly [TranscriptMode, string]>
                    ).map(([val, label]) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-disp-seg-btn${displayPrefs.transcriptMode === val ? ' active' : ''}`}
                        onClick={() => onUpdateDisplayPrefs({ transcriptMode: val })}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>

                {displayPrefs.transcriptMode !== 'detailed' && (
                  <div className="anix-disp-row">
                    <div className="anix-disp-row-info">
                      <span className="anix-disp-row-label">{t('settings.disp_folded_replies')}</span>
                      <span className="anix-disp-row-desc">
                        {t('settings.disp_folded_replies_desc')}
                      </span>
                    </div>
                    <div className="anix-disp-seg">
                      {(
                        [
                          ['all', t('settings.disp_folded_all')],
                          ['final', t('settings.disp_folded_final')],
                        ] as const satisfies ReadonlyArray<readonly [FoldedRepliesMode, string]>
                      ).map(([val, label]) => (
                        <button
                          key={val}
                          type="button"
                          className={`anix-disp-seg-btn${displayPrefs.foldedReplies === val ? ' active' : ''}`}
                          onClick={() => onUpdateDisplayPrefs({ foldedReplies: val })}
                        >
                          {label}
                        </button>
                      ))}
                    </div>
                  </div>
                )}

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.display_visual_ui')}</span>
                    <span className="anix-disp-row-desc">
                      {t('settings.display_visual_ui_desc')}
                    </span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.visualUi}
                      onChange={(e) => onUpdateDisplayPrefs({ visualUi: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.display_compact_metrics')}</span>
                    <span className="anix-disp-row-desc">
                      {t('settings.display_compact_metrics_desc')}
                    </span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.compactMetrics}
                      onChange={(e) => onUpdateDisplayPrefs({ compactMetrics: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.display_dev_views')}</span>
                    <span className="anix-disp-row-desc">
                      {t('settings.display_dev_views_desc')}
                    </span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.showDevControls}
                      onChange={(e) => onUpdateDisplayPrefs({ showDevControls: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.display_track_attention')}</span>
                    <span className="anix-disp-row-desc">
                      {t('settings.display_track_attention_desc')}
                    </span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.trackAttention}
                      onChange={(e) => onUpdateDisplayPrefs({ trackAttention: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.display_expand_thinking')}</span>
                    <span className="anix-disp-row-desc">
                      {t('settings.display_expand_thinking_desc')}
                    </span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.expandThinkingByDefault}
                      onChange={(e) => onUpdateDisplayPrefs({ expandThinkingByDefault: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.display_send_key')}</span>
                    <span className="anix-disp-row-desc">
                      {displayPrefs.sendKeyMode === 'enter'
                        ? t('settings.display_send_key_enter_desc')
                        : t('settings.display_send_key_mod_desc')}
                    </span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['mod_enter', '⌘ / Ctrl + ↵'],
                        ['enter', 'Enter'],
                      ] as const satisfies ReadonlyArray<readonly [SendKeyMode, string]>
                    ).map(([val, label]) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-disp-seg-btn${displayPrefs.sendKeyMode === val ? ' active' : ''}`}
                        onClick={() => onUpdateDisplayPrefs({ sendKeyMode: val })}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">
                      {t('settings.display_desktop_notify')}
                    </span>
                    <span className="anix-disp-row-desc">
                      {t('settings.display_desktop_notify_desc')}
                    </span>
                  </div>
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 10 }}>
                    <button
                      type="button"
                      className="anix-btn anix-btn-ghost"
                      style={{ height: 26, padding: '0 10px', fontSize: 12 }}
                      onClick={() => {
                        if (typeof Notification === 'undefined') {
                          onToast(t('settings.display_desktop_notify_unsupported'), 'error');
                          return;
                        }
                        const fireTest = () => {
                          try {
                            new Notification(t('settings.notify_test_title'), {
                              body: t('settings.notify_test_body'),
                              tag: 'anix-notify-test',
                            });
                            if (displayPrefs.desktopNotifySound) {
                              playNotificationChime('reply');
                            }
                            onToast(t('settings.display_desktop_notify_test_sent'), 'success');
                          } catch {
                            onToast(t('settings.display_desktop_notify_unsupported'), 'error');
                          }
                        };
                        if (Notification.permission === 'granted') {
                          fireTest();
                        } else if (Notification.permission === 'denied') {
                          onToast(t('settings.display_desktop_notify_blocked'), 'error');
                        } else {
                          void Notification.requestPermission().then((perm) => {
                            if (perm === 'granted') {
                              onUpdateDisplayPrefs({ desktopNotifications: true });
                              fireTest();
                            } else {
                              onToast(t('settings.display_desktop_notify_blocked'), 'error');
                            }
                          });
                        }
                      }}
                    >
                      {t('settings.display_desktop_notify_test')}
                    </button>
                    <label className="anix-toggle">
                      <input
                        type="checkbox"
                        checked={displayPrefs.desktopNotifications}
                        onChange={(e) => {
                          const want = e.target.checked;
                          if (!want) {
                            onUpdateDisplayPrefs({ desktopNotifications: false });
                            return;
                          }
                          if (typeof Notification === 'undefined') {
                            onToast(t('settings.display_desktop_notify_unsupported'), 'error');
                            return;
                          }
                          if (Notification.permission === 'granted') {
                            onUpdateDisplayPrefs({ desktopNotifications: true });
                            return;
                          }
                          if (Notification.permission === 'denied') {
                            onToast(t('settings.display_desktop_notify_blocked'), 'error');
                            return;
                          }
                          void Notification.requestPermission().then((perm) => {
                            if (perm === 'granted') {
                              onUpdateDisplayPrefs({ desktopNotifications: true });
                            } else {
                              onToast(t('settings.display_desktop_notify_blocked'), 'error');
                            }
                          });
                        }}
                      />
                      <span className="anix-toggle-track" />
                    </label>
                  </div>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">
                      {t('settings.display_desktop_notify_sound')}
                    </span>
                    <span className="anix-disp-row-desc">
                      {t('settings.display_desktop_notify_sound_desc')}
                    </span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.desktopNotifySound}
                      onChange={(e) => {
                        const enabled = e.target.checked;
                        onUpdateDisplayPrefs({ desktopNotifySound: enabled });
                        if (enabled) playNotificationChime('reply');
                      }}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">{t('settings.display_expand_tools')}</span>
                    <span className="anix-disp-row-desc">{t('settings.display_expand_tools_desc')}</span>
                  </div>
                  <label className="anix-toggle">
                    <input
                      type="checkbox"
                      checked={displayPrefs.expandToolsByDefault}
                      onChange={(e) => onUpdateDisplayPrefs({ expandToolsByDefault: e.target.checked })}
                    />
                    <span className="anix-toggle-track" />
                  </label>
                </div>
              </div>
            </div>
          ) : loading && !snap ? (
            <div style={{ display: 'flex', alignItems: 'center', gap: 8, padding: 24, color: 'var(--dsw-alias-label-secondary)' }}>
              <Loader2 size={16} className="anix-spin" />
              {t('settings.loading_config', { node: targetLabel })}
            </div>
          ) : loadError ? (
            <div
              style={{
                ...CARD_STYLE,
                borderColor: 'var(--dsw-alias-state-error-primary)',
                color: 'var(--dsw-alias-state-error-primary)',
              }}
            >
              <div style={{ fontWeight: 600 }}>{t('settings.load_failed')}</div>
              <div style={{ fontSize: 12.5 }}>{loadError}</div>
            </div>
          ) : snap ? (
            <>
              {/* ──────────────────── TAB 1: PROVIDERS ──────────────────── */}
              {tab === 'providers' && (
                <>
                  {/* Per-node auto-sync bar */}
                  <div
                    style={{
                      ...CARD_STYLE,
                      flexDirection: 'row',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      flexWrap: 'wrap',
                      padding: '10px 12px',
                    }}
                  >
                    <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 12.5, cursor: 'pointer' }}>
                      <input
                        type="checkbox"
                        checked={syncPolicy.auto_sync_providers}
                        disabled={savingPolicy}
                        onChange={(e) =>
                          void saveSyncPolicyPatch(
                            { auto_sync_providers: e.target.checked },
                            e.target.checked
                              ? t('settings.toast_autosync_on', {
                                  section: t('settings.tab_providers'),
                                  node: targetLabel,
                                })
                              : t('settings.toast_autosync_off', {
                                  section: t('settings.tab_providers'),
                                  node: targetLabel,
                                }),
                          )
                        }
                      />
                      <span>
                        <b>{t('settings.prov_auto_sync')}</b> {t('settings.prov_auto_sync_desc')}
                      </span>
                    </label>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                      {snap.sync_state.applied_cluster_rev > 0 && (
                        <span style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                          {t('settings.prov_applied_rev', { rev: snap.sync_state.applied_cluster_rev })}
                        </span>
                      )}
                      <button
                        type="button"
                        className="anix-btn-secondary"
                        style={{ padding: '4px 10px', fontSize: 12 }}
                        disabled={testingProviders}
                        onClick={() => void handleTestProviders()}
                      >
                        {testingProviders ? <Loader2 size={12} className="anix-spin" /> : <CheckCircle2 size={12} />}
                        {t('settings.prov_test')}
                      </button>
                      <button
                        type="button"
                        className="anix-btn-primary"
                        style={{ padding: '4px 10px', fontSize: 12 }}
                        onClick={openAddProvider}
                      >
                        <Plus size={13} />
                        {t('settings.prov_add')}
                      </button>
                    </div>
                  </div>

                  {/* Provider list */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                      <div style={{ fontSize: 13, fontWeight: 600 }}>
                        {t('settings.prov_list_title', { count: snap.providers.length })}
                      </div>
                      <span style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                        {snap.config_path}
                      </span>
                    </div>

                    {snap.providers.length === 0 && !addingProvider && (
                      <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-label-tertiary)', padding: '6px 0' }}>
                        {t('settings.prov_empty')}
                      </div>
                    )}

                    {snap.providers.map((p) => {
                      const pinned = isProviderPinned(p.name);
                      return (
                        <div
                          key={p.name}
                          style={{
                            padding: '10px 12px',
                            borderRadius: 8,
                            border: '1px solid var(--dsw-alias-border-l2)',
                            background: 'var(--dsw-alias-bg-layer-1)',
                            display: 'flex',
                            alignItems: 'center',
                            justifyContent: 'space-between',
                            gap: 10,
                            flexWrap: 'wrap',
                          }}
                        >
                          <div style={{ minWidth: 0, flex: 1 }}>
                            <div style={{ display: 'flex', alignItems: 'center', gap: 7, flexWrap: 'wrap' }}>
                              <span style={{ fontWeight: 600, fontSize: 13 }}>{p.name}</span>
                              <span style={{ fontSize: 11, color: 'var(--dsw-alias-label-tertiary)', fontFamily: 'var(--ds-font-family-code)' }}>
                                {p.bin}
                              </span>
                              {pinned && (
                                <span
                                  style={{
                                    fontSize: 10.5,
                                    padding: '1px 6px',
                                    borderRadius: 99,
                                    background: 'var(--dsw-alias-state-warn-tertiary)',
                                    color: 'var(--dsw-alias-state-warn-primary)',
                                    fontWeight: 600,
                                  }}
                                >
                                  {t('settings.prov_local_pin')}
                                </span>
                              )}
                              {p.has_api_key ? (
                                <span
                                  style={{
                                    fontSize: 10.5,
                                    padding: '1px 6px',
                                    borderRadius: 99,
                                    background: 'var(--dsw-alias-state-success-tertiary)',
                                    color: 'var(--dsw-alias-state-success-primary)',
                                    fontFamily: 'var(--ds-font-family-code)',
                                  }}
                                >
                                  key {p.api_key_hint || 'set'}
                                </span>
                              ) : p.api_key_env ? (
                                <span
                                  style={{
                                    fontSize: 10.5,
                                    padding: '1px 6px',
                                    borderRadius: 99,
                                    background: 'var(--dsw-alias-bg-layer-2)',
                                    color: 'var(--dsw-alias-label-secondary)',
                                    fontFamily: 'var(--ds-font-family-code)',
                                  }}
                                >
                                  env:${p.api_key_env}
                                </span>
                              ) : (
                                <span
                                  style={{
                                    fontSize: 10.5,
                                    padding: '1px 6px',
                                    borderRadius: 99,
                                    background: 'var(--dsw-alias-state-warn-tertiary)',
                                    color: 'var(--dsw-alias-state-warn-primary)',
                                  }}
                                >
                                  {t('settings.prov_no_key')}
                                </span>
                              )}
                            </div>
                            <div style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)', marginTop: 2 }}>
                              {p.base_url || t('settings.prov_default_endpoint')}
                              {p.timeout_sec ? ` · ${p.timeout_sec}s` : ''}
                            </div>
                          </div>

                          <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title={pinned ? t('settings.prov_unpin_tip') : t('settings.prov_pin_tip')}
                              disabled={savingPolicy}
                              onClick={() => togglePinProvider(p.name)}
                            >
                              {pinned ? <PinOff size={14} /> : <Pin size={14} />}
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title={t('settings.prov_edit_tip')}
                              onClick={() => openEditProvider(p)}
                            >
                              <Pencil size={14} />
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title={t('settings.prov_delete_tip')}
                              onClick={() => void handleDeleteProvider(p.name)}
                            >
                              <Trash2 size={14} />
                            </button>
                          </div>
                        </div>
                      );
                    })}

                    {(addingProvider || editingProvider) && (
                      <div
                        style={{
                          padding: 12,
                          borderRadius: 8,
                          border: '0.5px solid var(--dsw-alias-border-l2)',
                          background: 'var(--dsw-alias-bg-layer-1)',
                          display: 'flex',
                          flexDirection: 'column',
                          gap: 9,
                        }}
                      >
                        <div style={{ fontSize: 12.5, fontWeight: 600 }}>
                          {addingProvider
                            ? t('settings.prov_new_title')
                            : t('settings.prov_edit_title', { name: editingProvider || '' })}
                        </div>
                        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 9 }}>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>{t('settings.prov_name')}</span>
                            <input
                              style={INPUT_STYLE}
                              value={pName}
                              disabled={!addingProvider}
                              onChange={(e) => setPName(e.target.value)}
                              placeholder="openai-responses"
                            />
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>{t('settings.prov_bin')}</span>
                            <input
                              style={INPUT_STYLE}
                              list="anix-provider-bins"
                              value={pBin}
                              onChange={(e) => setPBin(e.target.value)}
                              placeholder="anix-provider-openai-responses"
                            />
                            <datalist id="anix-provider-bins">
                              {PROVIDER_BINS.map((b) => (
                                <option key={b.value} value={b.value} label={b.label} />
                              ))}
                            </datalist>
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                            <span>{t('settings.prov_base_url')}</span>
                            <input
                              style={INPUT_STYLE}
                              value={pBaseUrl}
                              onChange={(e) => setPBaseUrl(e.target.value)}
                              placeholder="https://api.openai.com/v1"
                            />
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>{t('settings.prov_api_key')}</span>
                            <input
                              style={INPUT_STYLE}
                              type="password"
                              autoComplete="new-password"
                              value={pApiKey}
                              onChange={(e) => setPApiKey(e.target.value)}
                              placeholder="sk-..."
                            />
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>{t('settings.prov_api_key_env')}</span>
                            <input
                              style={INPUT_STYLE}
                              value={pApiKeyEnv}
                              onChange={(e) => setPApiKeyEnv(e.target.value)}
                              placeholder="OPENAI_API_KEY"
                            />
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>{t('settings.prov_timeout')}</span>
                            <input
                              style={INPUT_STYLE}
                              value={pTimeout}
                              onChange={(e) => setPTimeout(e.target.value)}
                              placeholder="120"
                            />
                          </label>
                          {!addingProvider && (
                            <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12, alignSelf: 'end', paddingBottom: 6 }}>
                              <input
                                type="checkbox"
                                checked={pClearKey}
                                onChange={(e) => setPClearKey(e.target.checked)}
                              />
                              {t('settings.prov_clear_key')}
                            </label>
                          )}
                        </div>
                        <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                          <button
                            type="button"
                            className="anix-btn-secondary"
                            onClick={() => {
                              setAddingProvider(false);
                              setEditingProvider(null);
                            }}
                          >
                            {t('common.cancel')}
                          </button>
                          <button
                            type="button"
                            className="anix-btn-primary"
                            disabled={savingProvider}
                            onClick={() => void handleSaveProvider()}
                          >
                            {savingProvider ? <Loader2 size={13} className="anix-spin" /> : null}
                            {t('settings.prov_save')}
                          </button>
                        </div>
                      </div>
                    )}
                  </div>
                </>
              )}

              {/* ──────────────────── TAB 2: ANIX KERNEL ──────────────────── */}
              {tab === 'anix' && (
                <>
                  <div
                    style={{
                      ...CARD_STYLE,
                      flexDirection: 'row',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      flexWrap: 'wrap',
                      padding: '10px 12px',
                    }}
                  >
                    <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 12.5, cursor: 'pointer' }}>
                      <input
                        type="checkbox"
                        checked={syncPolicy.auto_sync_anix}
                        disabled={savingPolicy}
                        onChange={(e) =>
                          void saveSyncPolicyPatch(
                            { auto_sync_anix: e.target.checked },
                            e.target.checked
                              ? t('settings.toast_autosync_on', {
                                  section: t('settings.tab_anix'),
                                  node: targetLabel,
                                })
                              : t('settings.toast_autosync_off', {
                                  section: t('settings.tab_anix'),
                                  node: targetLabel,
                                }),
                          )
                        }
                      />
                      <span>
                        <b>{t('settings.anix_auto_sync')}</b> (`[defaults]`, `[compact]`, `models.toml`)
                      </span>
                    </label>
                    <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12, cursor: 'pointer' }}>
                      <input
                        type="checkbox"
                        checked={syncPolicy.pin_local_shell}
                        disabled={savingPolicy}
                        onChange={(e) =>
                          void saveSyncPolicyPatch(
                            { pin_local_shell: e.target.checked },
                            e.target.checked
                              ? t('settings.toast_shell_pinned')
                              : t('settings.toast_shell_unpinned'),
                          )
                        }
                      />
                      {t('settings.anix_pin_shell')}
                    </label>
                  </div>

                  {/* [defaults] */}
                  <div style={CARD_STYLE}>
                    <div style={{ fontSize: 13, fontWeight: 600 }}>{t('settings.anix_defaults_title')}</div>
                    <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr 1fr', gap: 10 }}>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: 'span 2' }}>
                        <span>{t('settings.anix_default_model')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={defModel}
                          onChange={(e) => setDefModel(e.target.value)}
                          placeholder="openai-responses/deepseek-v4.1-flash"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.anix_shell')}{syncPolicy.pin_local_shell ? ` (${t('settings.anix_pinned')})` : ''}</span>
                        <input
                          style={INPUT_STYLE}
                          value={defShell}
                          onChange={(e) => setDefShell(e.target.value)}
                          placeholder="msh"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.anix_max_turns')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={defMaxTurns}
                          onChange={(e) => setDefMaxTurns(e.target.value)}
                          placeholder="20"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.anix_max_tokens')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={defMaxTokens}
                          onChange={(e) => setDefMaxTokens(e.target.value)}
                          placeholder="256000"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.anix_compact_threshold')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={defCompactThreshold}
                          onChange={(e) => setDefCompactThreshold(e.target.value)}
                          placeholder="0.8"
                        />
                      </label>
                    </div>
                  </div>

                  {/* [compact] */}
                  <div style={CARD_STYLE}>
                    <div style={{ fontSize: 13, fontWeight: 600 }}>{t('settings.anix_compact_title')}</div>
                    <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.anix_compact_model')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={compModel}
                          onChange={(e) => setCompModel(e.target.value)}
                          placeholder={t('settings.anix_compact_model_ph')}
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.anix_compact_bin')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={compBin}
                          onChange={(e) => setCompBin(e.target.value)}
                          placeholder={t('settings.anix_compact_bin_ph')}
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                        <span>{t('settings.anix_compact_prompt_file')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={compPromptFile}
                          onChange={(e) => setCompPromptFile(e.target.value)}
                          placeholder="~/.config/anix/compact.prompt.md"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                        <span>{t('settings.anix_compact_prompt_inline')}</span>
                        <textarea
                          style={{ ...INPUT_STYLE, minHeight: 54, resize: 'vertical' }}
                          value={compPrompt}
                          onChange={(e) => setCompPrompt(e.target.value)}
                          placeholder={t('settings.anix_compact_prompt_ph')}
                        />
                      </label>
                    </div>
                  </div>

                  {/* models.toml */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                      <div style={{ fontSize: 13, fontWeight: 600 }}>{t('settings.anix_models_toml_title')}</div>
                      <span style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                        {t('settings.anix_models_validated')}
                      </span>
                    </div>
                    <textarea
                      style={{
                        ...INPUT_STYLE,
                        minHeight: 120,
                        fontFamily: 'var(--ds-font-family-code)',
                        fontSize: 12,
                        resize: 'vertical',
                      }}
                      value={modelsToml}
                      onChange={(e) => setModelsToml(e.target.value)}
                      placeholder={t('settings.anix_models_ph')}
                    />
                    <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                      <button
                        type="button"
                        className="anix-btn-primary"
                        disabled={savingAnix}
                        onClick={() => void handleSaveAnix()}
                      >
                        {savingAnix ? <Loader2 size={13} className="anix-spin" /> : null}
                        {t('settings.anix_save')}
                      </button>
                    </div>
                  </div>
                </>
              )}

              {/* ──────────────────── TAB 3: AGENT ──────────────────── */}
              {tab === 'agent' && (
                <>
                  <div
                    style={{
                      ...CARD_STYLE,
                      flexDirection: 'row',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      padding: '10px 12px',
                    }}
                  >
                    <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 12.5, cursor: 'pointer' }}>
                      <input
                        type="checkbox"
                        checked={syncPolicy.auto_sync_agent}
                        disabled={savingPolicy}
                        onChange={(e) =>
                          void saveSyncPolicyPatch(
                            { auto_sync_agent: e.target.checked },
                            e.target.checked
                              ? t('settings.toast_autosync_on', {
                                  section: t('settings.tab_agent'),
                                  node: targetLabel,
                                })
                              : t('settings.toast_autosync_off', {
                                  section: t('settings.tab_agent'),
                                  node: targetLabel,
                                }),
                          )
                        }
                      />
                      <span>
                        <b>{t('settings.agent_auto_sync')}</b> {t('settings.agent_auto_sync_desc')}
                      </span>
                    </label>
                  </div>

                  {/* config.json prefs */}
                  <div style={CARD_STYLE}>
                    <div style={{ fontSize: 13, fontWeight: 600 }}>{t('settings.agent_prefs_title')}</div>
                    <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr 1fr', gap: 10 }}>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.agent_approval_mode')}</span>
                        <select
                          style={INPUT_STYLE}
                          value={agentMode}
                          onChange={(e) => setAgentMode(e.target.value as 'ask' | 'auto' | 'plan')}
                        >
                          <option value="ask">ask</option>
                          <option value="auto">auto</option>
                          <option value="plan">plan</option>
                        </select>
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.agent_bang_mode')}</span>
                        <select
                          style={INPUT_STYLE}
                          value={bangMode}
                          onChange={(e) => setBangMode(e.target.value as 'attach' | 'trigger' | 'silent')}
                        >
                          <option value="attach">attach</option>
                          <option value="trigger">trigger</option>
                          <option value="silent">silent</option>
                        </select>
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.agent_currency')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={agentCurrency}
                          onChange={(e) => setAgentCurrency(e.target.value)}
                          placeholder="native / CNY / USD"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.agent_max_turns')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={agentMaxTurns}
                          onChange={(e) => setAgentMaxTurns(e.target.value)}
                          placeholder={t('settings.agent_max_turns_ph')}
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>{t('settings.agent_replay_turns')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={replayTurns}
                          onChange={(e) => setReplayTurns(e.target.value)}
                          placeholder="8"
                        />
                      </label>
                      <div style={{ display: 'flex', flexDirection: 'column', justifyContent: 'center', gap: 6, fontSize: 12 }}>
                        <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                          <input
                            type="checkbox"
                            checked={expandDetails}
                            onChange={(e) => setExpandDetails(e.target.checked)}
                          />
                          {t('settings.agent_expand_details')}
                        </label>
                        <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                          <input
                            type="checkbox"
                            checked={autoResume}
                            onChange={(e) => setAutoResume(e.target.checked)}
                          />
                          {t('settings.agent_auto_resume')}
                        </label>
                      </div>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                        <span>{t('settings.agent_always_allowed')}</span>
                        <input
                          style={INPUT_STYLE}
                          value={alwaysAllowedText}
                          onChange={(e) => setAlwaysAllowedText(e.target.value)}
                          placeholder="cargo, git, rg, ls"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                        <span>{t('settings.agent_status_bar')}</span>
                        <input
                          style={{ ...INPUT_STYLE, fontFamily: 'var(--ds-font-family-code)', fontSize: 11.5 }}
                          value={agentStatusBar}
                          onChange={(e) => setAgentStatusBar(e.target.value)}
                        />
                      </label>
                    </div>
                    <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                      <button
                        type="button"
                        className="anix-btn-primary"
                        disabled={savingAgent}
                        onClick={() => void handleSaveAgent()}
                      >
                        {savingAgent ? <Loader2 size={13} className="anix-spin" /> : null}
                        {t('settings.agent_save')}
                      </button>
                    </div>
                  </div>

                  {/* Custom .agent files */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 13, fontWeight: 600 }}>
                        <FileCode2 size={14} />
                        {t('settings.agent_files_title', { count: snap.agents?.length ?? 0 })}
                      </div>
                      <button
                        type="button"
                        className="anix-btn-secondary"
                        style={{ padding: '4px 10px', fontSize: 12 }}
                        onClick={openAddAgentFile}
                      >
                        <Plus size={13} />
                        {t('settings.agent_new_file')}
                      </button>
                    </div>

                    {(snap.agents ?? []).length === 0 && !addingAgentFile && (
                      <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                        {t('settings.agent_files_empty')}
                      </div>
                    )}

                    {(snap.agents ?? []).map((f) => {
                      const pinned = isAgentPinned(f.name);
                      return (
                        <div
                          key={f.name}
                          style={{
                            padding: '8px 10px',
                            borderRadius: 8,
                            border: '1px solid var(--dsw-alias-border-l2)',
                            background: 'var(--dsw-alias-bg-layer-1)',
                            display: 'flex',
                            alignItems: 'center',
                            justifyContent: 'space-between',
                            gap: 8,
                          }}
                        >
                          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                            <span style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12.5, fontWeight: 600 }}>
                              {f.name}
                            </span>
                            <span style={{ fontSize: 11, color: 'var(--dsw-alias-label-tertiary)' }}>
                              {f.bytes} B
                            </span>
                            {pinned && (
                              <span
                                style={{
                                  fontSize: 10.5,
                                  padding: '1px 6px',
                                  borderRadius: 99,
                                  background: 'var(--dsw-alias-state-warn-tertiary)',
                                  color: 'var(--dsw-alias-state-warn-primary)',
                                  fontWeight: 600,
                                }}
                              >
                                {t('settings.prov_local_pin')}
                              </span>
                            )}
                          </div>
                          <div style={{ display: 'flex', gap: 4 }}>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title={pinned ? t('settings.prov_unpin_tip') : t('settings.prov_pin_tip')}
                              onClick={() => togglePinAgentFile(f.name)}
                            >
                              {pinned ? <PinOff size={14} /> : <Pin size={14} />}
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title={t('common.edit')}
                              onClick={() => openEditAgentFile(f)}
                            >
                              <Pencil size={14} />
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title={t('common.delete')}
                              onClick={() => void handleDeleteAgentFile(f.name)}
                            >
                              <Trash2 size={14} />
                            </button>
                          </div>
                        </div>
                      );
                    })}

                    {(addingAgentFile || editingAgentFile) && (
                      <div
                        style={{
                          padding: 10,
                          borderRadius: 8,
                          border: '0.5px solid var(--dsw-alias-border-l2)',
                          background: 'var(--dsw-alias-bg-layer-1)',
                          display: 'flex',
                          flexDirection: 'column',
                          gap: 8,
                        }}
                      >
                        <input
                          style={{ ...INPUT_STYLE, fontFamily: 'var(--ds-font-family-code)' }}
                          value={afName}
                          disabled={!addingAgentFile}
                          onChange={(e) => setAfName(e.target.value)}
                          placeholder="reviewer.agent"
                        />
                        <textarea
                          style={{
                            ...INPUT_STYLE,
                            minHeight: 140,
                            fontFamily: 'var(--ds-font-family-code)',
                            fontSize: 12,
                            resize: 'vertical',
                          }}
                          value={afContent}
                          onChange={(e) => setAfContent(e.target.value)}
                        />
                        <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                          <button
                            type="button"
                            className="anix-btn-secondary"
                            onClick={() => {
                              setAddingAgentFile(false);
                              setEditingAgentFile(null);
                            }}
                          >
                            {t('common.cancel')}
                          </button>
                          <button
                            type="button"
                            className="anix-btn-primary"
                            disabled={savingAgentFile}
                            onClick={() => void handleSaveAgentFile()}
                          >
                            {savingAgentFile ? <Loader2 size={13} className="anix-spin" /> : null}
                            {t('settings.agent_save_file')}
                          </button>
                        </div>
                      </div>
                    )}
                  </div>
                </>
              )}

              {/* ──────────────────── TAB 4: CLUSTER & HIVE ──────────────────── */}
              {tab === 'cluster' && (
                <>
                  {/* Fleet Version & Config Sync Matrix + Push Upgrade */}
                  <div style={CARD_STYLE}>
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        flexWrap: 'wrap',
                        gap: 8,
                      }}
                    >
                      <div>
                        <div style={{ fontSize: 13.5, fontWeight: 600, display: 'flex', alignItems: 'center', gap: 6 }}>
                          <Rocket size={14} />
                          {t('settings.fleet_title')}
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                          {t('settings.fleet_desc')}
                        </div>
                      </div>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                        {fleetLatestTag && (
                          <span
                            style={{
                              fontSize: 11,
                              padding: '2px 8px',
                              borderRadius: 99,
                              background: 'var(--dsw-alias-state-success-tertiary)',
                              color: 'var(--dsw-alias-state-success-primary)',
                              fontWeight: 600,
                              fontFamily: 'var(--ds-font-family-code)',
                            }}
                          >
                            {t('settings.fleet_latest', { tag: fleetLatestTag })}
                          </span>
                        )}
                        <button
                          type="button"
                          className="anix-btn-secondary"
                          style={{ padding: '4px 9px', fontSize: 11.5 }}
                          disabled={fleetCheckingLatest}
                          onClick={() => void checkFleetLatest(true)}
                        >
                          {fleetCheckingLatest ? <Loader2 size={12} className="anix-spin" /> : <Download size={12} />}
                          {t('settings.fleet_check_latest')}
                        </button>
                        <button
                          type="button"
                          className="anix-btn-secondary"
                          style={{ padding: '4px 9px', fontSize: 11.5 }}
                          disabled={fleetLoading}
                          onClick={() => void loadFleetMatrix(false)}
                        >
                          <RefreshCw size={12} className={fleetLoading ? 'anix-spin' : undefined} />
                          {t('common.refresh')}
                        </button>
                      </div>
                    </div>

                    {/* Target release + push controls */}
                    <div
                      style={{
                        display: 'flex',
                        flexWrap: 'wrap',
                        alignItems: 'center',
                        gap: 10,
                        padding: '8px 10px',
                        borderRadius: 8,
                        background: 'var(--dsw-alias-bg-layer-1)',
                        border: '0.5px solid var(--dsw-alias-border-l2)',
                      }}
                    >
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12 }}>
                        <span style={{ color: 'var(--dsw-alias-label-secondary)' }}>{t('settings.fleet_release_tag')}</span>
                        <input
                          style={{
                            ...INPUT_STYLE,
                            width: 118,
                            padding: '4px 8px',
                            fontFamily: 'var(--ds-font-family-code)',
                            fontSize: 12,
                          }}
                          value={fleetTargetTag}
                          onChange={(e) => setFleetTargetTag(e.target.value)}
                          placeholder={fleetLatestTag || 'v0.0.15'}
                        />
                      </label>

                      {(fleetMatrix?.cached_tags ?? []).length > 0 && (
                        <div style={{ display: 'flex', alignItems: 'center', gap: 4, flexWrap: 'wrap', fontSize: 11 }}>
                          <span style={{ color: 'var(--dsw-alias-label-tertiary)' }}>{t('settings.fleet_cached')}</span>
                          {(fleetMatrix?.cached_tags ?? []).map((ct) => (
                            <button
                              key={ct}
                              type="button"
                              onClick={() => setFleetTargetTag(ct)}
                              style={{
                                border: '0.5px solid var(--dsw-alias-border-l2)',
                                borderRadius: 6,
                                padding: '2px 6px',
                                background:
                                  fleetTargetTag.trim() === ct
                                    ? 'var(--dsw-alias-bg-layer-3)'
                                    : 'transparent',
                                color: 'var(--dsw-alias-label-secondary)',
                                fontFamily: 'var(--ds-font-family-code)',
                                fontSize: 11,
                                cursor: 'pointer',
                              }}
                            >
                              {ct}
                            </button>
                          ))}
                        </div>
                      )}

                      <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginLeft: 'auto', flexWrap: 'wrap', fontSize: 12 }}>
                        <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                          <input
                            type="checkbox"
                            checked={fleetRestartDaemon}
                            onChange={(e) => setFleetRestartDaemon(e.target.checked)}
                          />
                          {t('settings.fleet_restart_daemon')}
                        </label>
                        <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                          <input
                            type="checkbox"
                            checked={fleetRestartWeb}
                            onChange={(e) => setFleetRestartWeb(e.target.checked)}
                          />
                          {t('settings.fleet_restart_web')}
                        </label>
                        <button
                          type="button"
                          className="anix-btn-primary"
                          style={{ padding: '5px 11px', fontSize: 12 }}
                          disabled={fleetPushing || fleetSelectedNodes.length === 0}
                          onClick={() => void handleFleetPush(fleetSelectedNodes)}
                        >
                          {fleetPushing ? <Loader2 size={13} className="anix-spin" /> : <Upload size={13} />}
                          {t('settings.fleet_push_btn', { count: fleetSelectedNodes.length })}
                        </button>
                      </div>
                    </div>

                    {fleetError && (
                      <div
                        style={{
                          padding: '7px 10px',
                          borderRadius: 7,
                          fontSize: 12,
                          color: 'var(--dsw-alias-state-error-primary)',
                          background: 'color-mix(in srgb, var(--dsw-alias-state-error-primary) 12%, transparent)',
                        }}
                      >
                        {fleetError}
                      </div>
                    )}

                    {/* Fleet Matrix Table */}
                    <div style={{ overflowX: 'auto', WebkitOverflowScrolling: 'touch' }}>
                      <table
                        style={{
                          width: '100%',
                          borderCollapse: 'collapse',
                          fontSize: 12,
                          minWidth: 620,
                        }}
                      >
                        <thead>
                          <tr
                            style={{
                              textAlign: 'left',
                              color: 'var(--dsw-alias-label-tertiary)',
                              borderBottom: '1px solid var(--dsw-alias-border-l2)',
                            }}
                          >
                            <th style={{ padding: '6px 6px', width: 26 }}>
                              <input
                                type="checkbox"
                                aria-label={t('settings.fleet_select_all')}
                                checked={
                                  (fleetMatrix?.nodes ?? []).filter((n) => n.fleet_supported).length > 0 &&
                                  (fleetMatrix?.nodes ?? [])
                                    .filter((n) => n.fleet_supported)
                                    .every((n) => fleetSelectedNodes.includes(n.node_id))
                                }
                                onChange={(e) => {
                                  const supported = (fleetMatrix?.nodes ?? [])
                                    .filter((n) => n.fleet_supported)
                                    .map((n) => n.node_id);
                                  setFleetSelectedNodes(e.target.checked ? supported : []);
                                }}
                              />
                            </th>
                            <th style={{ padding: '6px 8px', fontWeight: 600 }}>{t('settings.fleet_col_node')}</th>
                            <th style={{ padding: '6px 8px', fontWeight: 600 }}>{t('settings.fleet_col_version')}</th>
                            <th style={{ padding: '6px 8px', fontWeight: 600 }}>{t('settings.fleet_col_target')}</th>
                            <th style={{ padding: '6px 8px', fontWeight: 600 }}>{t('settings.fleet_col_sync')}</th>
                            <th style={{ padding: '6px 8px', fontWeight: 600, textAlign: 'right' }}>{t('settings.fleet_col_action')}</th>
                          </tr>
                        </thead>
                        <tbody>
                          {fleetLoading && !fleetMatrix ? (
                            <tr>
                              <td
                                colSpan={6}
                                style={{
                                  padding: '14px 8px',
                                  textAlign: 'center',
                                  color: 'var(--dsw-alias-label-tertiary)',
                                }}
                              >
                                <Loader2 size={14} className="anix-spin" style={{ verticalAlign: 'middle', marginRight: 6 }} />
                                {t('settings.fleet_probing')}
                              </td>
                            </tr>
                          ) : (fleetMatrix?.nodes ?? []).length === 0 ? (
                            <tr>
                              <td
                                colSpan={6}
                                style={{
                                  padding: '12px 8px',
                                  color: 'var(--dsw-alias-label-tertiary)',
                                }}
                              >
                                {t('settings.fleet_empty')}
                              </td>
                            </tr>
                          ) : (
                            (fleetMatrix?.nodes ?? []).map((node) => {
                              const desiredVer = normalizeVer(fleetTargetTag || fleetLatestTag);
                              const nodeVer = normalizeVer(node.version);
                              const verMatches = Boolean(desiredVer && nodeVer && desiredVer === nodeVer);
                              const verOutdated = Boolean(desiredVer && nodeVer && desiredVer !== nodeVer);
                              const baselineRev = fleetMatrix?.cluster_baseline_rev ?? 0;
                              const appliedRev = node.config_applied_rev ?? 0;
                              const cfgBehind = node.fleet_supported && baselineRev > 0 && appliedRev < baselineRev;
                              const autoFlags = [
                                node.auto_sync_providers ? 'P' : null,
                                node.auto_sync_anix ? 'A' : null,
                                node.auto_sync_agent ? 'G' : null,
                              ].filter(Boolean);

                              return (
                                <tr
                                  key={node.node_id}
                                  style={{
                                    borderBottom: '1px solid var(--dsw-alias-border-l1)',
                                  }}
                                >
                                  <td style={{ padding: '7px 6px' }}>
                                    <input
                                      type="checkbox"
                                      disabled={!node.fleet_supported || fleetPushing}
                                      checked={fleetSelectedNodes.includes(node.node_id)}
                                      onChange={() => toggleFleetNodeSelection(node.node_id)}
                                    />
                                  </td>
                                  <td style={{ padding: '7px 8px' }}>
                                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                                      <span style={{ fontWeight: 600 }}>{node.node_id}</span>
                                      {node.is_local && (
                                        <span
                                          style={{
                                            fontSize: 10,
                                            padding: '1px 5px',
                                            borderRadius: 4,
                                            background: 'var(--dsw-alias-bg-layer-3)',
                                            color: 'var(--dsw-alias-label-secondary)',
                                            fontWeight: 600,
                                          }}
                                        >
                                          {t('settings.fleet_local_tag')}
                                        </span>
                                      )}
                                      <span
                                        style={{
                                          fontSize: 10.5,
                                          color: 'var(--dsw-alias-label-tertiary)',
                                          fontFamily: 'var(--ds-font-family-code)',
                                        }}
                                      >
                                        {node.scheme}
                                      </span>
                                    </div>
                                    {node.error && (
                                      <div
                                        style={{
                                          fontSize: 10.5,
                                          color: 'var(--dsw-alias-state-warn-label)',
                                          marginTop: 2,
                                        }}
                                      >
                                        {node.error}
                                      </div>
                                    )}
                                  </td>
                                  <td style={{ padding: '7px 8px', fontFamily: 'var(--ds-font-family-code)' }}>
                                    {node.version ? (
                                      <span
                                        style={{
                                          fontSize: 11.5,
                                          padding: '2px 7px',
                                          borderRadius: 99,
                                          fontWeight: 600,
                                          background: verMatches
                                            ? 'var(--dsw-alias-state-success-tertiary)'
                                            : verOutdated
                                              ? 'color-mix(in srgb, var(--dsw-alias-state-warn-label) 15%, transparent)'
                                              : 'var(--dsw-alias-bg-layer-1)',
                                          color: verMatches
                                            ? 'var(--dsw-alias-state-success-primary)'
                                            : verOutdated
                                              ? 'var(--dsw-alias-state-warn-label)'
                                              : 'var(--dsw-alias-label-primary)',
                                        }}
                                      >
                                        v{nodeVer}
                                      </span>
                                    ) : (
                                      <span style={{ color: 'var(--dsw-alias-label-tertiary)' }}>
                                        {node.online ? t('settings.fleet_legacy') : t('settings.fleet_offline')}
                                      </span>
                                    )}
                                  </td>
                                  <td
                                    style={{
                                      padding: '7px 8px',
                                      fontFamily: 'var(--ds-font-family-code)',
                                      fontSize: 11,
                                      color: 'var(--dsw-alias-label-secondary)',
                                    }}
                                  >
                                    {node.target || `${node.os || '?'}/${node.arch || '?'}`}
                                  </td>
                                  <td style={{ padding: '7px 8px' }}>
                                    {node.fleet_supported ? (
                                      <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                                        <span
                                          style={{
                                            fontSize: 11,
                                            fontFamily: 'var(--ds-font-family-code)',
                                            color: cfgBehind
                                              ? 'var(--dsw-alias-state-warn-label)'
                                              : 'var(--dsw-alias-label-secondary)',
                                            fontWeight: cfgBehind ? 600 : 400,
                                          }}
                                        >
                                          {baselineRev > 0 ? `rev #${appliedRev}/#${baselineRev}` : t('settings.fleet_no_baseline')}
                                        </span>
                                        {autoFlags.length > 0 && (
                                          <span
                                            title={t('settings.fleet_autosync_tip')}
                                            style={{
                                              fontSize: 10,
                                              padding: '1px 5px',
                                              borderRadius: 4,
                                              background: 'var(--dsw-alias-state-success-tertiary)',
                                              color: 'var(--dsw-alias-state-success-primary)',
                                              fontWeight: 600,
                                            }}
                                          >
                                            Auto:{autoFlags.join('')}
                                          </span>
                                        )}
                                        {node.pinned_count > 0 && (
                                          <span
                                            style={{
                                              fontSize: 10,
                                              color: 'var(--dsw-alias-label-tertiary)',
                                            }}
                                          >
                                            {node.pinned_count} pin
                                          </span>
                                        )}
                                        {cfgBehind && (
                                          <button
                                            type="button"
                                            className="anix-btn-secondary"
                                            style={{ padding: '2px 7px', fontSize: 10.5 }}
                                            disabled={fleetApplyingNodeId === node.node_id}
                                            onClick={() =>
                                              void handleFleetQuickApplyBaseline(node.node_id, node.is_local)
                                            }
                                          >
                                            {fleetApplyingNodeId === node.node_id ? (
                                              <Loader2 size={10} className="anix-spin" />
                                            ) : (
                                              t('settings.fleet_apply')
                                            )}
                                          </button>
                                        )}
                                      </div>
                                    ) : (
                                      <span style={{ color: 'var(--dsw-alias-label-tertiary)', fontSize: 11 }}>—</span>
                                    )}
                                  </td>
                                  <td style={{ padding: '7px 8px', textAlign: 'right' }}>
                                    <button
                                      type="button"
                                      className="anix-btn-secondary"
                                      style={{ padding: '3px 8px', fontSize: 11 }}
                                      disabled={!node.fleet_supported || fleetPushing}
                                      onClick={() => void handleFleetPush([node.node_id])}
                                    >
                                      {t('settings.fleet_push_one')}
                                    </button>
                                  </td>
                                </tr>
                              );
                            })
                          )}
                        </tbody>
                      </table>
                    </div>

                    {/* Push Upgrade Results */}
                    {fleetPushResult && (
                      <div
                        style={{
                          padding: '8px 10px',
                          borderRadius: 8,
                          background: 'var(--dsw-alias-bg-layer-1)',
                          border: '1px solid var(--dsw-alias-border-l2)',
                          display: 'flex',
                          flexDirection: 'column',
                          gap: 5,
                          fontSize: 11.5,
                        }}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                          <span style={{ fontWeight: 600 }}>
                            {t('settings.fleet_result_title', { tag: fleetPushResult.tag })}
                          </span>
                          <button
                            type="button"
                            className="anix-icon-btn"
                            title={t('common.close')}
                            onClick={() => setFleetPushResult(null)}
                          >
                            <X size={13} />
                          </button>
                        </div>
                        {fleetPushResult.results.map((r) => (
                          <div
                            key={r.node_id}
                            style={{
                              display: 'flex',
                              alignItems: 'center',
                              justifyContent: 'space-between',
                              gap: 8,
                              flexWrap: 'wrap',
                              fontFamily: 'var(--ds-font-family-code)',
                              color: r.ok
                                ? 'var(--dsw-alias-state-success-primary)'
                                : 'var(--dsw-alias-state-error-primary)',
                            }}
                          >
                            <span>
                              {r.ok ? '✓' : '✗'} {r.node_id}
                              {r.prev_version ? ` (v${normalizeVer(r.prev_version)} → ${fleetPushResult.tag})` : ''}
                            </span>
                            <span style={{ color: 'var(--dsw-alias-label-secondary)' }}>
                              {r.ok
                                ? `${fmtBytes(r.bytes_pushed)} · ${fmtDuration(r.duration_ms)}${r.restart_scheduled ? ' · restarting' : ''}`
                                : r.error || 'failed'}
                            </span>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>

                  {/* Leaderless Cluster Baseline */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', flexWrap: 'wrap', gap: 8 }}>
                      <div>
                        <div style={{ fontSize: 13.5, fontWeight: 600 }}>
                          {t('settings.baseline_title')}
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                          {snap.cluster_baseline
                            ? t('settings.baseline_rev_info', {
                                rev: snap.cluster_baseline.rev,
                                node: snap.cluster_baseline.source_node,
                                time: snap.cluster_baseline.updated_at,
                              })
                            : t('settings.baseline_empty')}
                        </div>
                      </div>
                      {snap.sync_state.applied_cluster_rev > 0 && (
                        <span
                          style={{
                            fontSize: 11,
                            padding: '2px 8px',
                            borderRadius: 99,
                            background: 'var(--dsw-alias-state-success-tertiary)',
                            color: 'var(--dsw-alias-state-success-primary)',
                            fontWeight: 600,
                          }}
                        >
                          {t('settings.baseline_node_rev', { rev: snap.sync_state.applied_cluster_rev })}
                        </span>
                      )}
                    </div>

                    {snap.cluster_baseline && (
                      <div
                        style={{
                          padding: '8px 10px',
                          borderRadius: 8,
                          background: 'var(--dsw-alias-bg-layer-1)',
                          border: '0.5px solid var(--dsw-alias-border-l2)',
                          fontSize: 12,
                          display: 'flex',
                          flexWrap: 'wrap',
                          gap: 12,
                          color: 'var(--dsw-alias-label-secondary)',
                        }}
                      >
                        <span>
                          <b>{t('settings.tab_anix')}:</b>{' '}
                          {snap.cluster_baseline.anix
                            ? snap.cluster_baseline.anix.defaults.model || '-'
                            : t('settings.baseline_not_included')}
                        </span>
                        <span>
                          <b>{t('settings.tab_providers')}:</b>{' '}
                          {snap.cluster_baseline.providers
                            ? snap.cluster_baseline.providers.map((p) => p.name).join(', ') || '0'
                            : t('settings.baseline_not_included')}
                        </span>
                        <span>
                          <b>{t('settings.tab_agent')}:</b>{' '}
                          {snap.cluster_baseline.agent
                            ? `${snap.cluster_baseline.agent.prefs.default_mode} · ${Object.keys(snap.cluster_baseline.agent.agents ?? {}).length}`
                            : t('settings.baseline_not_included')}
                        </span>
                      </div>
                    )}

                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 14, fontSize: 12.5 }}>
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                        <input
                          type="checkbox"
                          checked={promoteProviders}
                          onChange={(e) => setPromoteProviders(e.target.checked)}
                        />
                        {t('settings.tab_providers')}
                      </label>
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                        <input
                          type="checkbox"
                          checked={promoteAnix}
                          onChange={(e) => setPromoteAnix(e.target.checked)}
                        />
                        {t('settings.tab_anix')}
                      </label>
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                        <input
                          type="checkbox"
                          checked={promoteAgent}
                          onChange={(e) => setPromoteAgent(e.target.checked)}
                        />
                        {t('settings.tab_agent')}
                      </label>
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6, color: 'var(--dsw-alias-label-secondary)' }}>
                        <input
                          type="checkbox"
                          checked={requireProviderTest}
                          onChange={(e) => setRequireProviderTest(e.target.checked)}
                        />
                        {t('settings.baseline_verify')}
                      </label>
                    </div>

                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
                      <button
                        type="button"
                        className="anix-btn-primary"
                        disabled={promoting}
                        onClick={() => void handlePromoteToCluster()}
                      >
                        {promoting ? <Loader2 size={13} className="anix-spin" /> : <Upload size={13} />}
                        {t('settings.baseline_promote', {
                          node: effectiveSourceNodeId || t('common.this_computer'),
                        })}
                      </button>
                      <button
                        type="button"
                        className="anix-btn-secondary"
                        disabled={applyingBaseline}
                        onClick={() => void handleApplyBaseline()}
                      >
                        {applyingBaseline ? <Loader2 size={13} className="anix-spin" /> : <Download size={13} />}
                        {t('settings.baseline_apply', { node: targetLabel })}
                      </button>
                    </div>
                  </div>

                  {/* Bounded Rollback Snapshots (max 5) */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 13, fontWeight: 600 }}>
                      <History size={14} />
                      {t('settings.rollback_title', {
                        node: targetLabel,
                        count: snap.snapshots?.length ?? 0,
                      })}
                    </div>
                    {(snap.snapshots ?? []).length === 0 ? (
                      <div style={{ fontSize: 12, color: 'var(--dsw-alias-label-tertiary)' }}>
                        {t('settings.rollback_empty')}
                      </div>
                    ) : (
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                        {(snap.snapshots ?? []).map((s) => (
                          <div
                            key={s.id}
                            style={{
                              padding: '7px 10px',
                              borderRadius: 7,
                              background: 'var(--dsw-alias-bg-layer-1)',
                              border: '0.5px solid var(--dsw-alias-border-l2)',
                              display: 'flex',
                              alignItems: 'center',
                              justifyContent: 'space-between',
                              gap: 10,
                              fontSize: 12,
                            }}
                          >
                            <div style={{ minWidth: 0 }}>
                              <span style={{ fontWeight: 600 }}>{s.reason}</span>
                              <span style={{ color: 'var(--dsw-alias-label-tertiary)', marginLeft: 8 }}>
                                {s.ts}
                              </span>
                            </div>
                            <button
                              type="button"
                              className="anix-btn-secondary"
                              style={{ padding: '3px 9px', fontSize: 11.5 }}
                              disabled={rollingBackId === s.id}
                              onClick={() => void handleRollback(s.id, s.reason)}
                            >
                              {rollingBackId === s.id ? (
                                <Loader2 size={12} className="anix-spin" />
                              ) : (
                                <RotateCcw size={12} />
                              )}
                              {t('settings.rollback_btn')}
                            </button>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>

                  {/* Per-node Hive Network (never synced) */}
                  {snap.hive && (
                    <div style={CARD_STYLE}>
                      <div style={{ fontSize: 13, fontWeight: 600 }}>
                        {t('settings.hive_net_title')}
                      </div>
                      <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>{t('settings.hive_listen')}</span>
                          <input style={INPUT_STYLE} value={hiveListen} onChange={(e) => setHiveListen(e.target.value)} placeholder="0.0.0.0:19001" />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>{t('settings.hive_advertise')}</span>
                          <input style={INPUT_STYLE} value={hiveAdvertise} onChange={(e) => setHiveAdvertise(e.target.value)} placeholder="100.64.0.10:19001" />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                          <span>{t('settings.hive_relay')}</span>
                          <input style={INPUT_STYLE} value={hiveRelay} onChange={(e) => setHiveRelay(e.target.value)} placeholder="https://relay.example.com" />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>{t('settings.hive_labels')}</span>
                          <textarea
                            style={{ ...INPUT_STYLE, minHeight: 54, fontFamily: 'var(--ds-font-family-code)', fontSize: 11.5 }}
                            value={hiveLabelsText}
                            onChange={(e) => setHiveLabelsText(e.target.value)}
                          />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>{t('settings.hive_taints')}</span>
                          <input style={INPUT_STYLE} value={hiveTaintsText} onChange={(e) => setHiveTaintsText(e.target.value)} />
                          <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginTop: 4 }}>
                            <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                              <input
                                type="checkbox"
                                checked={hiveDirectReachable}
                                onChange={(e) => setHiveDirectReachable(e.target.checked)}
                              />
                              {t('settings.hive_direct')}
                            </label>
                            <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                              <input
                                type="checkbox"
                                checked={hiveSpawnerEnabled}
                                onChange={(e) => setHiveSpawnerEnabled(e.target.checked)}
                              />
                              {t('settings.hive_spawner')}
                            </label>
                            <input
                              style={{ ...INPUT_STYLE, width: 54 }}
                              value={hiveSpawnerMax}
                              onChange={(e) => setHiveSpawnerMax(e.target.value)}
                              title={t('settings.hive_spawner_max_tip')}
                            />
                          </div>
                        </label>
                      </div>
                      <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                        <button
                          type="button"
                          className="anix-btn-primary"
                          disabled={savingHive}
                          onClick={() => void handleSaveHive()}
                        >
                          {savingHive ? <Loader2 size={13} className="anix-spin" /> : null}
                          {t('settings.hive_save')}
                        </button>
                      </div>
                    </div>
                  )}

                  {/* Audit Trail */}
                  {snap.audit_recent.length > 0 && (
                    <div style={CARD_STYLE}>
                      <div style={{ fontSize: 12.5, fontWeight: 600 }}>{t('settings.audit_title')}</div>
                      <div style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 11.5, fontFamily: 'var(--ds-font-family-code)' }}>
                        {snap.audit_recent.slice(0, 8).map((a, idx) => (
                          <div key={`${a.ts}-${idx}`} style={{ color: 'var(--dsw-alias-label-secondary)' }}>
                            <span style={{ color: 'var(--dsw-alias-label-tertiary)' }}>{a.ts.slice(11, 19)}</span>{' '}
                            <b>[{a.section}]</b> {a.summary} <span style={{ color: 'var(--dsw-alias-label-tertiary)' }}>({a.caller})</span>
                          </div>
                        ))}
                      </div>
                    </div>
                  )}
                </>
              )}
            </>
          ) : null}
          </div>
        </div>
      </section>
    </div>
  );
}
