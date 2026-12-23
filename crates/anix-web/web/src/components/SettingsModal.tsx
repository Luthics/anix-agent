import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  CheckCircle2,
  Cpu,
  Download,
  FileCode2,
  History,
  KeyRound,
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
  Settings,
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
  padding: '6px 9px',
  borderRadius: 7,
  border: '1px solid var(--dsw-alias-border-l3)',
  background: 'var(--dsw-alias-bg-layer-1)',
  color: 'var(--dsw-alias-label-primary)',
  fontSize: 12.5,
  fontFamily: 'inherit',
  boxSizing: 'border-box',
};

const CARD_STYLE: React.CSSProperties = {
  padding: 12,
  borderRadius: 10,
  border: '1px solid var(--dsw-alias-border-l3)',
  background: 'var(--dsw-alias-bg-layer-2)',
  display: 'flex',
  flexDirection: 'column',
  gap: 10,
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
  onConfigChanged,
  onToast,
}: SettingsModalProps) {
  const { t } = useI18n();
  const [targetNodeId, setTargetNodeId] = useState<string | null>(initialNodeId);
  const [tab, setTab] = useState<SettingsTab>(initialTab);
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
            onToast(`Latest release: ${res.latest_tag}`, 'success');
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
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onClose]);

  if (!open) return null;

  const targetLabel = targetNodeId ?? (localNodeId ? `${localNodeId} (This Computer)` : 'This Computer');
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
      wasPinned ? `Unpinned provider "${name}"` : `Pinned provider "${name}" (local override)`,
    );
  };

  const togglePinAgentFile = (name: string) => {
    const cur = new Set(syncPolicy.pinned_agents);
    const wasPinned = cur.has(name);
    if (wasPinned) cur.delete(name);
    else cur.add(name);
    void saveSyncPolicyPatch(
      { pinned_agents: Array.from(cur) },
      wasPinned ? `Unpinned ${name}` : `Pinned ${name} (local override)`,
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
      onToast('Provider name is required', 'error');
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
      onToast(`Saved provider "${trimmedName}" on ${targetLabel}`, 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingProvider(false);
    }
  };

  const handleDeleteProvider = async (name: string) => {
    if (!window.confirm(`Delete provider "${name}" on ${targetLabel}?`)) return;
    try {
      const res = await updateNodeProviders(targetNodeId, { delete: [name] });
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(`Deleted provider "${name}"`, 'success');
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
        `${targetLabel}: ${res.provider_count} provider(s), ${res.model_count} model(s) verified`,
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
      onToast(`Saved Anix kernel config on ${targetLabel}`, 'success');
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
      onToast(`Saved Agent config on ${targetLabel}`, 'success');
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
      onToast('Filename must end with .agent (e.g. reviewer.agent)', 'error');
      return;
    }
    setSavingAgentFile(true);
    try {
      const res = await saveNodeAgentFile(targetNodeId, name, afContent);
      hydrateFromSnapshot(res.config);
      setEditingAgentFile(null);
      setAddingAgentFile(false);
      onToast(`Saved ${name} on ${targetLabel}`, 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingAgentFile(false);
    }
  };

  const handleDeleteAgentFile = async (name: string) => {
    if (!window.confirm(`Delete agent file "${name}" on ${targetLabel}?`)) return;
    try {
      const res = await deleteNodeAgentFile(targetNodeId, name);
      hydrateFromSnapshot(res.config);
      onToast(`Deleted ${name}`, 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    }
  };

  const handlePromoteToCluster = async () => {
    if (!promoteAnix && !promoteProviders && !promoteAgent) {
      onToast('Select at least one section to promote', 'error');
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
        `Promoted ${res.source_node} → Cluster Baseline rev #${res.rev} (${okCount}/${res.results.length} peer(s) notified, ${appliedCount} auto-applied${failed.length ? `, ${failed.length} failed` : ''})`,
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
      onToast('Select at least one section to apply', 'error');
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
          ? `Applied Cluster Baseline to ${targetLabel}: ${res.summary}`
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
    if (!window.confirm(`Rollback ${targetLabel} config to "${reason}" (${snapshotId})?`)) return;
    setRollingBackId(snapshotId);
    try {
      const res = await rollbackNodeConfig(targetNodeId, snapshotId);
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(`Rolled back ${targetLabel}: ${res.summary}`, 'success');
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
      onToast(`Saved Hive network config on ${targetLabel}`, 'success');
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
      onToast('Select at least one node to upgrade', 'error');
      return;
    }
    const localId = fleetMatrix?.local_node_id ?? localNodeId;
    if (localId && nodeIds.includes(localId) && fleetRestartDaemon) {
      if (
        !window.confirm(
          `Upgrading "${localId}" with "Restart daemon" enabled will briefly restart this host daemon and interrupt active local sessions. Continue?`,
        )
      ) {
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
        onToast(`Pushed ${res.tag} to ${okCount}/${res.results.length} node(s)`, 'success');
      } else {
        onToast(
          `Push ${res.tag}: ${okCount}/${res.results.length} succeeded (check details below)`,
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

  return (
    <div
      className="anix-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Node & Cluster Settings"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        className="anix-modal"
        style={{
          width: 'min(860px, 94vw)',
          maxWidth: '94vw',
          maxHeight: '88vh',
          background: 'var(--dsw-alias-bg-layer-1)',
          border: '1px solid var(--dsw-alias-border-l2)',
          display: 'flex',
          flexDirection: 'column',
          overflow: 'hidden',
        }}
      >
        {/* Header */}
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'space-between',
            padding: '14px 18px',
            borderBottom: '1px solid var(--dsw-alias-border-l2)',
            gap: 12,
            flexWrap: 'wrap',
          }}
        >
          <div style={{ display: 'flex', alignItems: 'center', gap: 10, minWidth: 0 }}>
            <Settings size={17} style={{ color: 'var(--dsw-alias-label-secondary)', flexShrink: 0 }} />
            <div>
              <div style={{ fontSize: 15, fontWeight: 600 }}>Node & Cluster Config</div>
              <div style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                Per-node overrides + decentralized Cluster Baseline (write-only secrets, max 5 rollback snapshots)
              </div>
            </div>
          </div>

          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <select
              aria-label="Target node"
              value={targetNodeId ?? '__local__'}
              onChange={(e) => setTargetNodeId(e.target.value === '__local__' ? null : e.target.value)}
              style={{
                ...INPUT_STYLE,
                width: 'auto',
                minWidth: 185,
                fontWeight: 500,
              }}
            >
              <option value="__local__">
                {localNodeId ? `${localNodeId} (This Computer)` : 'This Computer'}
              </option>
              {remoteGateways.map((g) => (
                <option key={g.id} value={g.id}>
                  {g.id} ({g.os || 'remote'})
                </option>
              ))}
            </select>
            <button
              type="button"
              className="anix-icon-btn"
              title="Reload config"
              onClick={() => void loadConfig(targetNodeId)}
            >
              <RefreshCw size={15} className={loading ? 'anix-spin' : undefined} />
            </button>
            <button type="button" className="anix-icon-btn" title="Close" onClick={onClose}>
              <X size={16} />
            </button>
          </div>
        </div>

        {/* Tabs */}
        <div
          style={{
            display: 'flex',
            gap: 6,
            padding: '10px 18px 0',
            borderBottom: '1px solid var(--dsw-alias-border-l2)',
            overflowX: 'auto',
          }}
        >
          {(
            [
              ['display', t('settings.tab_display'), Palette],
              ['providers', t('settings.tab_providers'), KeyRound],
              ['anix', 'Anix Kernel', Cpu],
              ['agent', t('settings.tab_agent'), SlidersHorizontal],
              ['cluster', t('settings.tab_hive'), Network],
            ] as const
          ).map(([id, label, Icon]) => {
            const active = tab === id;
            const autoOn =
              (id === 'providers' && syncPolicy.auto_sync_providers) ||
              (id === 'anix' && syncPolicy.auto_sync_anix) ||
              (id === 'agent' && syncPolicy.auto_sync_agent);
            return (
              <button
                key={id}
                type="button"
                onClick={() => setTab(id)}
                style={{
                  display: 'inline-flex',
                  alignItems: 'center',
                  gap: 6,
                  padding: '8px 12px',
                  fontSize: 13,
                  fontWeight: active ? 600 : 500,
                  color: active ? 'var(--dsw-alias-label-primary)' : 'var(--dsw-alias-label-secondary)',
                  background: 'transparent',
                  border: 'none',
                  borderBottom: active ? '2px solid var(--dsw-alias-label-primary)' : '2px solid transparent',
                  cursor: 'pointer',
                  marginBottom: -1,
                  whiteSpace: 'nowrap',
                }}
              >
                <Icon size={14} />
                {label}
                {autoOn && (
                  <span
                    style={{
                      width: 6,
                      height: 6,
                      borderRadius: '50%',
                      background: 'var(--dsw-alias-state-success-primary)',
                    }}
                    title="Auto-sync enabled"
                  />
                )}
              </button>
            );
          })}
        </div>

        {/* Body */}
        <div style={{ flex: 1, overflowY: 'auto', padding: 18, display: 'flex', flexDirection: 'column', gap: 14 }}>
          {tab === 'display' ? (
            <div className="anix-display-settings">
              <LocaleSection cardStyle={CARD_STYLE} onToast={onToast} />
              {/* Appearance & Typography */}
              <div style={CARD_STYLE}>
                <div className="anix-disp-card-hdr">
                  <div>
                    <div className="anix-disp-card-title">Appearance & Typography</div>
                    <div className="anix-disp-card-sub">
                      Browser-local preferences — apply immediately without restarting any daemon.
                    </div>
                  </div>
                  <button
                    type="button"
                    className="anix-btn"
                    style={{ fontSize: 11.5, padding: '4px 9px', display: 'inline-flex', alignItems: 'center', gap: 5 }}
                    onClick={() => {
                      onResetDisplayPrefs();
                      onToast('Display settings reset to defaults', 'info');
                    }}
                  >
                    <RotateCcw size={12} />
                    Reset defaults
                  </button>
                </div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">Theme</span>
                    <span className="anix-disp-row-desc">Color scheme for this browser</span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['light', 'Light', Sun],
                        ['dark', 'Dark', Moon],
                        ['system', 'Auto', Monitor],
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
                    <span className="anix-disp-row-label">Message font size</span>
                    <span className="anix-disp-row-desc">Body text size in conversations</span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        [13, 'Compact'],
                        [14, 'Default'],
                        [15, 'Large'],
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
                    <span className="anix-disp-row-label">Code font size</span>
                    <span className="anix-disp-row-desc">Monospace text in code blocks & diffs</span>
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
                    <span className="anix-disp-row-label">Chat reading width</span>
                    <span className="anix-disp-row-desc">Wider columns help with diffs, tables & code</span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['default', 'Default'],
                        ['wide', 'Wide'],
                        ['full', 'Full'],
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
              <div style={CARD_STYLE}>
                <div className="anix-disp-card-title">Hive Topology Canvas</div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">Active agent time window</span>
                    <span className="anix-disp-row-desc">
                      Show agents active within this window (running, unread & pending approval are always shown)
                    </span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['live', 'Live'],
                        ['1h', '1h'],
                        ['6h', '6h'],
                        ['24h', '24h'],
                        ['7d', '7d'],
                        ['all', 'All'],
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
                    <span className="anix-disp-row-label">Show all orbiting agents (no +N collapse)</span>
                    <span className="anix-disp-row-desc">
                      Expand concentric rings around each node instead of truncating into a +N badge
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
                      <span className="anix-disp-row-label">Max orbiting agents per node</span>
                      <span className="anix-disp-row-desc">Excess agents fold into a +N badge</span>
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
              <div style={CARD_STYLE}>
                <div className="anix-disp-card-title">Sidebar</div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">Sessions shown per folder</span>
                    <span className="anix-disp-row-desc">Initial visible rows before “Show more”</span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        [3, '3'],
                        [5, '5'],
                        [10, '10'],
                        [0, 'All'],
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
                    <span className="anix-disp-row-label">Show node label on folders</span>
                    <span className="anix-disp-row-desc">Display muted host tag next to folder names in All-Nodes view</span>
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
                    <span className="anix-disp-row-label">Show runtime badge (agy / codex)</span>
                    <span className="anix-disp-row-desc">Show compact backend tag on session rows</span>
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
                    <span className="anix-disp-row-label">Show last-active timestamps</span>
                    <span className="anix-disp-row-desc">Display relative last-active time on session rows</span>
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
              <div style={CARD_STYLE}>
                <div className="anix-disp-card-title">Conversation</div>

                <div className="anix-disp-row">
                  <div className="anix-disp-row-info">
                    <span className="anix-disp-row-label">Compact mode</span>
                    <span className="anix-disp-row-desc">
                      Results-first interface: fold tool steps, condense telemetry, and hide developer panels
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
                    <span className="anix-disp-row-label">Work steps</span>
                    <span className="anix-disp-row-desc">
                      {displayPrefs.transcriptMode === 'compact'
                        ? 'Semantic live status only; completed turns fold automatically'
                        : displayPrefs.transcriptMode === 'standard'
                          ? 'Grouped steps with live command/thought preview; completed turns fold'
                          : 'Show every thinking block and tool call inline'}
                    </span>
                  </div>
                  <div className="anix-disp-seg">
                    {(
                      [
                        ['compact', 'Compact'],
                        ['standard', 'Standard'],
                        ['detailed', 'Detailed'],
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
                      <span className="anix-disp-row-label">Replies when folded</span>
                      <span className="anix-disp-row-desc">
                        Choose whether intermediate assistant updates stay visible outside collapsed work
                      </span>
                    </div>
                    <div className="anix-disp-seg">
                      {(
                        [
                          ['all', 'All replies'],
                          ['final', 'Final only'],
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
                            new Notification('Anix · Test Notification', {
                              body: 'Browser completion notifications are working across all Hive nodes.',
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
              Loading configuration from {targetLabel}...
            </div>
          ) : loadError ? (
            <div
              style={{
                ...CARD_STYLE,
                borderColor: 'var(--dsw-alias-state-error-primary)',
                color: 'var(--dsw-alias-state-error-primary)',
              }}
            >
              <div style={{ fontWeight: 600 }}>Failed to load node configuration</div>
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
                              ? `Enabled Providers auto-sync on ${targetLabel}`
                              : `Switched Providers to per-node only on ${targetLabel}`,
                          )
                        }
                      />
                      <span>
                        <b>Auto-sync Providers</b> from Cluster Baseline (skips pinned providers)
                      </span>
                    </label>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                      {snap.sync_state.applied_cluster_rev > 0 && (
                        <span style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                          Applied rev #{snap.sync_state.applied_cluster_rev}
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
                        Test Providers
                      </button>
                      <button
                        type="button"
                        className="anix-btn-primary"
                        style={{ padding: '4px 10px', fontSize: 12 }}
                        onClick={openAddProvider}
                      >
                        <Plus size={13} />
                        Add Provider
                      </button>
                    </div>
                  </div>

                  {/* Provider list */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                      <div style={{ fontSize: 13, fontWeight: 600 }}>
                        Providers ({snap.providers.length})
                      </div>
                      <span style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                        {snap.config_path}
                      </span>
                    </div>

                    {snap.providers.length === 0 && !addingProvider && (
                      <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-label-tertiary)', padding: '6px 0' }}>
                        No providers configured on this node. Add one or apply the Cluster Baseline.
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
                                  Local Pin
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
                                  no key
                                </span>
                              )}
                            </div>
                            <div style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)', marginTop: 2 }}>
                              {p.base_url || '(default endpoint)'}
                              {p.timeout_sec ? ` · timeout ${p.timeout_sec}s` : ''}
                            </div>
                          </div>

                          <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title={pinned ? 'Unpin (allow cluster sync)' : 'Pin local override (skip cluster sync)'}
                              disabled={savingPolicy}
                              onClick={() => togglePinProvider(p.name)}
                            >
                              {pinned ? <PinOff size={14} /> : <Pin size={14} />}
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title="Edit provider"
                              onClick={() => openEditProvider(p)}
                            >
                              <Pencil size={14} />
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title="Delete provider"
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
                          border: '1px solid var(--dsw-alias-border-l3)',
                          background: 'var(--dsw-alias-bg-layer-1)',
                          display: 'flex',
                          flexDirection: 'column',
                          gap: 9,
                        }}
                      >
                        <div style={{ fontSize: 12.5, fontWeight: 600 }}>
                          {addingProvider ? 'New Provider' : `Edit Provider: ${editingProvider}`}
                        </div>
                        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 9 }}>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>Name</span>
                            <input
                              style={INPUT_STYLE}
                              value={pName}
                              disabled={!addingProvider}
                              onChange={(e) => setPName(e.target.value)}
                              placeholder="openai-responses"
                            />
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>Provider Binary</span>
                            <select style={INPUT_STYLE} value={pBin} onChange={(e) => setPBin(e.target.value)}>
                              {PROVIDER_BINS.map((b) => (
                                <option key={b.value} value={b.value}>
                                  {b.label}
                                </option>
                              ))}
                              {!PROVIDER_BINS.some((b) => b.value === pBin) && pBin && (
                                <option value={pBin}>{pBin}</option>
                              )}
                            </select>
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                            <span>Base URL</span>
                            <input
                              style={INPUT_STYLE}
                              value={pBaseUrl}
                              onChange={(e) => setPBaseUrl(e.target.value)}
                              placeholder="https://api.openai.com/v1"
                            />
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>API Key (write-only; blank keeps existing)</span>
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
                            <span>API Key Env Var</span>
                            <input
                              style={INPUT_STYLE}
                              value={pApiKeyEnv}
                              onChange={(e) => setPApiKeyEnv(e.target.value)}
                              placeholder="OPENAI_API_KEY"
                            />
                          </label>
                          <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                            <span>Timeout (sec)</span>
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
                              Clear stored inline API key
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
                            Cancel
                          </button>
                          <button
                            type="button"
                            className="anix-btn-primary"
                            disabled={savingProvider}
                            onClick={() => void handleSaveProvider()}
                          >
                            {savingProvider ? <Loader2 size={13} className="anix-spin" /> : null}
                            Save Provider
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
                              ? `Enabled Anix kernel auto-sync on ${targetLabel}`
                              : `Switched Anix kernel to per-node only on ${targetLabel}`,
                          )
                        }
                      />
                      <span>
                        <b>Auto-sync Anix Kernel</b> (`[defaults]`, `[compact]`, `models.toml`)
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
                            e.target.checked ? 'Pinned local shell (recommended cross-OS)' : 'Unpinned local shell',
                          )
                        }
                      />
                      Pin local <code>shell</code>
                    </label>
                  </div>

                  {/* [defaults] */}
                  <div style={CARD_STYLE}>
                    <div style={{ fontSize: 13, fontWeight: 600 }}>Anix `[defaults]`</div>
                    <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr 1fr', gap: 10 }}>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: 'span 2' }}>
                        <span>Default Model (`provider/model`)</span>
                        <input
                          style={INPUT_STYLE}
                          value={defModel}
                          onChange={(e) => setDefModel(e.target.value)}
                          placeholder="openai-responses/deepseek-v4.1-flash"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>Shell {syncPolicy.pin_local_shell ? '(Pinned)' : ''}</span>
                        <input
                          style={INPUT_STYLE}
                          value={defShell}
                          onChange={(e) => setDefShell(e.target.value)}
                          placeholder="msh"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>Max Turns</span>
                        <input
                          style={INPUT_STYLE}
                          value={defMaxTurns}
                          onChange={(e) => setDefMaxTurns(e.target.value)}
                          placeholder="20"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>Max Tokens</span>
                        <input
                          style={INPUT_STYLE}
                          value={defMaxTokens}
                          onChange={(e) => setDefMaxTokens(e.target.value)}
                          placeholder="256000"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>Compact Threshold</span>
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
                    <div style={{ fontSize: 13, fontWeight: 600 }}>Anix `[compact]`</div>
                    <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>Compact Model (`provider/model`)</span>
                        <input
                          style={INPUT_STYLE}
                          value={compModel}
                          onChange={(e) => setCompModel(e.target.value)}
                          placeholder="(reuse session)"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>External Compact Bin</span>
                        <input
                          style={INPUT_STYLE}
                          value={compBin}
                          onChange={(e) => setCompBin(e.target.value)}
                          placeholder="(builtin)"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                        <span>Compact Prompt File</span>
                        <input
                          style={INPUT_STYLE}
                          value={compPromptFile}
                          onChange={(e) => setCompPromptFile(e.target.value)}
                          placeholder="~/.config/anix/compact.prompt.md"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                        <span>Inline Compact Prompt</span>
                        <textarea
                          style={{ ...INPUT_STYLE, minHeight: 54, resize: 'vertical' }}
                          value={compPrompt}
                          onChange={(e) => setCompPrompt(e.target.value)}
                          placeholder="Optional inline compaction prompt..."
                        />
                      </label>
                    </div>
                  </div>

                  {/* models.toml */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                      <div style={{ fontSize: 13, fontWeight: 600 }}>`models.toml` (Pricing & Effort Profiles)</div>
                      <span style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                        Strictly validated before save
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
                      placeholder="# Optional custom model context windows, pricing & effort profiles"
                    />
                    <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                      <button
                        type="button"
                        className="anix-btn-primary"
                        disabled={savingAnix}
                        onClick={() => void handleSaveAnix()}
                      >
                        {savingAnix ? <Loader2 size={13} className="anix-spin" /> : null}
                        Save Anix Config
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
                              ? `Enabled Agent auto-sync on ${targetLabel}`
                              : `Switched Agent config to per-node only on ${targetLabel}`,
                          )
                        }
                      />
                      <span>
                        <b>Auto-sync Agent</b> (`config.json` + unpinned `.agent` files)
                      </span>
                    </label>
                  </div>

                  {/* config.json prefs */}
                  <div style={CARD_STYLE}>
                    <div style={{ fontSize: 13, fontWeight: 600 }}>Agent Preferences (`config.json`)</div>
                    <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr 1fr', gap: 10 }}>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>Approval Mode</span>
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
                        <span>Bang (`!`) Mode</span>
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
                        <span>Currency</span>
                        <input
                          style={INPUT_STYLE}
                          value={agentCurrency}
                          onChange={(e) => setAgentCurrency(e.target.value)}
                          placeholder="native / CNY / USD"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>Max Turns Override</span>
                        <input
                          style={INPUT_STYLE}
                          value={agentMaxTurns}
                          onChange={(e) => setAgentMaxTurns(e.target.value)}
                          placeholder="(defer to anix)"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                        <span>Replay Turns</span>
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
                          Expand tool details
                        </label>
                        <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                          <input
                            type="checkbox"
                            checked={autoResume}
                            onChange={(e) => setAutoResume(e.target.checked)}
                          />
                          Auto-resume last
                        </label>
                      </div>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                        <span>Always Allowed Commands (comma-separated)</span>
                        <input
                          style={INPUT_STYLE}
                          value={alwaysAllowedText}
                          onChange={(e) => setAlwaysAllowedText(e.target.value)}
                          placeholder="cargo, git, rg, ls"
                        />
                      </label>
                      <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                        <span>Status Bar Template</span>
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
                        Save Agent Prefs
                      </button>
                    </div>
                  </div>

                  {/* Custom .agent files */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 13, fontWeight: 600 }}>
                        <FileCode2 size={14} />
                        Custom Agent Files ({snap.agents?.length ?? 0})
                      </div>
                      <button
                        type="button"
                        className="anix-btn-secondary"
                        style={{ padding: '4px 10px', fontSize: 12 }}
                        onClick={openAddAgentFile}
                      >
                        <Plus size={13} />
                        New `.agent`
                      </button>
                    </div>

                    {(snap.agents ?? []).length === 0 && !addingAgentFile && (
                      <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                        No custom `.agent` files in `~/.config/anix-agent/agents/`.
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
                                Local Pin
                              </span>
                            )}
                          </div>
                          <div style={{ display: 'flex', gap: 4 }}>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title={pinned ? 'Unpin' : 'Pin local override'}
                              onClick={() => togglePinAgentFile(f.name)}
                            >
                              {pinned ? <PinOff size={14} /> : <Pin size={14} />}
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title="Edit"
                              onClick={() => openEditAgentFile(f)}
                            >
                              <Pencil size={14} />
                            </button>
                            <button
                              type="button"
                              className="anix-icon-btn"
                              title="Delete"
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
                          border: '1px solid var(--dsw-alias-border-l3)',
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
                            Cancel
                          </button>
                          <button
                            type="button"
                            className="anix-btn-primary"
                            disabled={savingAgentFile}
                            onClick={() => void handleSaveAgentFile()}
                          >
                            {savingAgentFile ? <Loader2 size={13} className="anix-spin" /> : null}
                            Save File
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
                          Fleet Version &amp; Config Sync Matrix
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                          Admin node downloads &amp; SHA-256 verifies once, then pushes chunks over Hive (direct or Relay) — target nodes need zero GitHub access.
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
                            Latest {fleetLatestTag}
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
                          Check Latest
                        </button>
                        <button
                          type="button"
                          className="anix-btn-secondary"
                          style={{ padding: '4px 9px', fontSize: 11.5 }}
                          disabled={fleetLoading}
                          onClick={() => void loadFleetMatrix(false)}
                        >
                          <RefreshCw size={12} className={fleetLoading ? 'anix-spin' : undefined} />
                          Refresh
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
                        border: '1px solid var(--dsw-alias-border-l2)',
                      }}
                    >
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12 }}>
                        <span style={{ color: 'var(--dsw-alias-label-secondary)' }}>Release tag:</span>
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
                          <span style={{ color: 'var(--dsw-alias-label-tertiary)' }}>Cached:</span>
                          {(fleetMatrix?.cached_tags ?? []).map((ct) => (
                            <button
                              key={ct}
                              type="button"
                              onClick={() => setFleetTargetTag(ct)}
                              style={{
                                border: '1px solid var(--dsw-alias-border-l3)',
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
                          Restart daemon
                        </label>
                        <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                          <input
                            type="checkbox"
                            checked={fleetRestartWeb}
                            onChange={(e) => setFleetRestartWeb(e.target.checked)}
                          />
                          Restart web
                        </label>
                        <button
                          type="button"
                          className="anix-btn-primary"
                          style={{ padding: '5px 11px', fontSize: 12 }}
                          disabled={fleetPushing || fleetSelectedNodes.length === 0}
                          onClick={() => void handleFleetPush(fleetSelectedNodes)}
                        >
                          {fleetPushing ? <Loader2 size={13} className="anix-spin" /> : <Upload size={13} />}
                          Push Upgrade ({fleetSelectedNodes.length})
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
                                aria-label="Select all upgradable nodes"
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
                            <th style={{ padding: '6px 8px', fontWeight: 600 }}>Node</th>
                            <th style={{ padding: '6px 8px', fontWeight: 600 }}>Version</th>
                            <th style={{ padding: '6px 8px', fontWeight: 600 }}>Target</th>
                            <th style={{ padding: '6px 8px', fontWeight: 600 }}>Config Sync</th>
                            <th style={{ padding: '6px 8px', fontWeight: 600, textAlign: 'right' }}>Action</th>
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
                                Probing cluster nodes...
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
                                No workbench nodes discovered yet.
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
                                          LOCAL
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
                                        {node.online ? 'legacy' : 'offline'}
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
                                          {baselineRev > 0 ? `rev #${appliedRev}/#${baselineRev}` : 'no baseline'}
                                        </span>
                                        {autoFlags.length > 0 && (
                                          <span
                                            title="Auto-sync enabled: P=Providers, A=Anix, G=Agent"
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
                                              'Apply'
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
                                      Push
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
                            Push Result ({fleetPushResult.tag})
                          </span>
                          <button
                            type="button"
                            className="anix-icon-btn"
                            title="Dismiss result"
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
                          Cluster Config Baseline (Decentralized)
                        </div>
                        <div style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                          {snap.cluster_baseline
                            ? `rev #${snap.cluster_baseline.rev} · promoted from ${snap.cluster_baseline.source_node} · ${snap.cluster_baseline.updated_at}`
                            : 'No baseline published yet — validate any healthy node and promote it below.'}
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
                          Node at rev #{snap.sync_state.applied_cluster_rev}
                        </span>
                      )}
                    </div>

                    {snap.cluster_baseline && (
                      <div
                        style={{
                          padding: '8px 10px',
                          borderRadius: 8,
                          background: 'var(--dsw-alias-bg-layer-1)',
                          border: '1px solid var(--dsw-alias-border-l2)',
                          fontSize: 12,
                          display: 'flex',
                          flexWrap: 'wrap',
                          gap: 12,
                          color: 'var(--dsw-alias-label-secondary)',
                        }}
                      >
                        <span>
                          <b>Anix:</b> {snap.cluster_baseline.anix ? (snap.cluster_baseline.anix.defaults.model || '-') : 'not included'}
                        </span>
                        <span>
                          <b>Providers:</b>{' '}
                          {snap.cluster_baseline.providers
                            ? snap.cluster_baseline.providers.map((p) => p.name).join(', ') || '0'
                            : 'not included'}
                        </span>
                        <span>
                          <b>Agent:</b>{' '}
                          {snap.cluster_baseline.agent
                            ? `${snap.cluster_baseline.agent.prefs.default_mode} · ${Object.keys(snap.cluster_baseline.agent.agents ?? {}).length} file(s)`
                            : 'not included'}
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
                        Providers
                      </label>
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                        <input
                          type="checkbox"
                          checked={promoteAnix}
                          onChange={(e) => setPromoteAnix(e.target.checked)}
                        />
                        Anix Kernel
                      </label>
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                        <input
                          type="checkbox"
                          checked={promoteAgent}
                          onChange={(e) => setPromoteAgent(e.target.checked)}
                        />
                        Agent Config
                      </label>
                      <label style={{ display: 'flex', alignItems: 'center', gap: 6, color: 'var(--dsw-alias-label-secondary)' }}>
                        <input
                          type="checkbox"
                          checked={requireProviderTest}
                          onChange={(e) => setRequireProviderTest(e.target.checked)}
                        />
                        Pre-flight verify providers before promoting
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
                        Promote {effectiveSourceNodeId || 'This Node'} → Cluster Baseline
                      </button>
                      <button
                        type="button"
                        className="anix-btn-secondary"
                        disabled={applyingBaseline}
                        onClick={() => void handleApplyBaseline()}
                      >
                        {applyingBaseline ? <Loader2 size={13} className="anix-spin" /> : <Download size={13} />}
                        Apply Baseline → {targetLabel}
                      </button>
                    </div>
                  </div>

                  {/* Bounded Rollback Snapshots (max 5) */}
                  <div style={CARD_STYLE}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 13, fontWeight: 600 }}>
                      <History size={14} />
                      Rollback Snapshots on {targetLabel} ({snap.snapshots?.length ?? 0}/5)
                    </div>
                    {(snap.snapshots ?? []).length === 0 ? (
                      <div style={{ fontSize: 12, color: 'var(--dsw-alias-label-tertiary)' }}>
                        Snapshots are captured automatically before every edit or cluster sync.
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
                              border: '1px solid var(--dsw-alias-border-l2)',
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
                              Rollback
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
                        Hive Network (`hive.toml` · strictly per-node)
                      </div>
                      <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>Listen</span>
                          <input style={INPUT_STYLE} value={hiveListen} onChange={(e) => setHiveListen(e.target.value)} placeholder="0.0.0.0:19001" />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>Advertise</span>
                          <input style={INPUT_STYLE} value={hiveAdvertise} onChange={(e) => setHiveAdvertise(e.target.value)} placeholder="100.64.0.1:19001" />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12, gridColumn: '1 / -1' }}>
                          <span>Relay URL</span>
                          <input style={INPUT_STYLE} value={hiveRelay} onChange={(e) => setHiveRelay(e.target.value)} placeholder="http://49.234.221.216:39777" />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>Labels (`k=v` per line)</span>
                          <textarea
                            style={{ ...INPUT_STYLE, minHeight: 54, fontFamily: 'var(--ds-font-family-code)', fontSize: 11.5 }}
                            value={hiveLabelsText}
                            onChange={(e) => setHiveLabelsText(e.target.value)}
                          />
                        </label>
                        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
                          <span>Taints (comma-separated)</span>
                          <input style={INPUT_STYLE} value={hiveTaintsText} onChange={(e) => setHiveTaintsText(e.target.value)} />
                          <div style={{ display: 'flex', alignItems: 'center', gap: 10, marginTop: 4 }}>
                            <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                              <input
                                type="checkbox"
                                checked={hiveDirectReachable}
                                onChange={(e) => setHiveDirectReachable(e.target.checked)}
                              />
                              Direct reachable
                            </label>
                            <label style={{ display: 'flex', alignItems: 'center', gap: 5 }}>
                              <input
                                type="checkbox"
                                checked={hiveSpawnerEnabled}
                                onChange={(e) => setHiveSpawnerEnabled(e.target.checked)}
                              />
                              Spawner
                            </label>
                            <input
                              style={{ ...INPUT_STYLE, width: 54 }}
                              value={hiveSpawnerMax}
                              onChange={(e) => setHiveSpawnerMax(e.target.value)}
                              title="Max spawned agents"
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
                          Save Hive Config
                        </button>
                      </div>
                    </div>
                  )}

                  {/* Audit Trail */}
                  {snap.audit_recent.length > 0 && (
                    <div style={CARD_STYLE}>
                      <div style={{ fontSize: 12.5, fontWeight: 600 }}>Recent Config Audit</div>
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
    </div>
  );
}
