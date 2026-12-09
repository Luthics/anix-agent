import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  CheckCircle2,
  Cpu,
  KeyRound,
  Loader2,
  Network,
  Pencil,
  Plus,
  RefreshCw,
  Send,
  Settings,
  SlidersHorizontal,
  Trash2,
  X,
} from 'lucide-react';
import {
  fetchNodeConfig,
  syncProvidersToNodes,
  testNodeProviders,
  updateNodeAgentPrefs,
  updateNodeHiveConfig,
  updateNodeProviders,
  type NodeConfigSnapshotDto,
  type ProviderConfigViewDto,
} from '../api';
import type { GlobalMeshNode } from '../types';

export type SettingsTab = 'providers' | 'agent' | 'hive';

interface SettingsModalProps {
  open: boolean;
  initialNodeId: string | null;
  localNodeId: string | null;
  gateways: GlobalMeshNode[];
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

export function SettingsModal({
  open,
  initialNodeId,
  localNodeId,
  gateways,
  onClose,
  onConfigChanged,
  onToast,
}: SettingsModalProps) {
  const [targetNodeId, setTargetNodeId] = useState<string | null>(initialNodeId);
  const [tab, setTab] = useState<SettingsTab>('providers');
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [snap, setSnap] = useState<NodeConfigSnapshotDto | null>(null);

  // Defaults draft
  const [defProvider, setDefProvider] = useState('');
  const [defModel, setDefModel] = useState('');
  const [defMaxTurns, setDefMaxTurns] = useState('');
  const [defCompactThreshold, setDefCompactThreshold] = useState('');
  const [savingDefaults, setSavingDefaults] = useState(false);
  const [testingProviders, setTestingProviders] = useState(false);

  // Provider editor form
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

  // Daemon-to-daemon provider sync (local -> selected remote nodes)
  const [syncProviders, setSyncProviders] = useState<string[]>([]);
  const [syncNodes, setSyncNodes] = useState<string[]>([]);
  const [syncDefaultsFlag, setSyncDefaultsFlag] = useState(false);
  const [syncing, setSyncing] = useState(false);

  // Agent prefs draft
  const [agentMode, setAgentMode] = useState<'ask' | 'auto' | 'plan'>('ask');
  const [bangMode, setBangMode] = useState<'attach' | 'trigger' | 'silent'>('attach');
  const [agentMaxTurns, setAgentMaxTurns] = useState('');
  const [replayTurns, setReplayTurns] = useState('40');
  const [expandDetails, setExpandDetails] = useState(false);
  const [autoResume, setAutoResume] = useState(false);
  const [alwaysAllowedText, setAlwaysAllowedText] = useState('');
  const [savingAgent, setSavingAgent] = useState(false);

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
    () => gateways.filter((g) => !g.is_local && g.online),
    [gateways],
  );

  useEffect(() => {
    if (open) {
      setTargetNodeId(initialNodeId);
    }
  }, [open, initialNodeId]);

  const hydrateFromSnapshot = useCallback((data: NodeConfigSnapshotDto) => {
    setSnap(data);
    setDefProvider(data.defaults.provider ?? '');
    setDefModel(data.defaults.model ?? '');
    setDefMaxTurns(data.defaults.max_turns != null ? String(data.defaults.max_turns) : '');
    setDefCompactThreshold(
      data.defaults.compact_threshold != null ? String(data.defaults.compact_threshold) : '',
    );

    setAgentMode(data.agent.default_mode);
    setBangMode(data.agent.bang_mode);
    setAgentMaxTurns(data.agent.max_turns != null ? String(data.agent.max_turns) : '');
    setReplayTurns(String(data.agent.replay_turns));
    setExpandDetails(data.agent.expand_details);
    setAutoResume(data.agent.auto_resume_last);
    setAlwaysAllowedText((data.agent.always_allowed_commands ?? []).join(', '));

    if (data.hive) {
      setHiveListen(data.hive.listen ?? '');
      setHiveAdvertise(data.hive.advertise ?? '');
      setHiveRelay(data.hive.relay ?? '');
      setHiveDirectReachable(data.hive.direct_reachable);
      setHiveLabelsText(formatLabelsToText(data.hive.labels ?? {}));
      setHiveTaintsText((data.hive.taints ?? []).join(', '));
      setHiveSpawnerEnabled(data.hive.spawner_enabled);
      setHiveSpawnerMax(String(data.hive.spawner_max_agents ?? 8));
    }
  }, []);

  const loadConfig = useCallback(async () => {
    setLoading(true);
    setLoadError(null);
    setEditingProvider(null);
    setAddingProvider(false);
    try {
      const data = await fetchNodeConfig(targetNodeId);
      hydrateFromSnapshot(data);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setLoadError(msg);
      setSnap(null);
    } finally {
      setLoading(false);
    }
  }, [targetNodeId, hydrateFromSnapshot]);

  useEffect(() => {
    if (open) {
      void loadConfig();
    }
  }, [open, loadConfig]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onClose]);

  if (!open) return null;

  const targetLabel = targetNodeId ?? `This host (${localNodeId || 'local'})`;

  const startEditProvider = (p: ProviderConfigViewDto) => {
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

  const startAddProvider = () => {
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

  const handleSaveDefaults = async () => {
    setSavingDefaults(true);
    try {
      const res = await updateNodeProviders(targetNodeId, {
        defaults: {
          provider: defProvider.trim(),
          model: defModel.trim(),
          max_turns: defMaxTurns.trim() ? Number(defMaxTurns) : undefined,
          compact_threshold: defCompactThreshold.trim() ? Number(defCompactThreshold) : undefined,
        },
      });
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(`Saved defaults on ${targetLabel}`, 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingDefaults(false);
    }
  };

  const handleSaveProvider = async () => {
    if (!pName.trim()) {
      onToast('Provider name is required', 'error');
      return;
    }
    setSavingProvider(true);
    try {
      const res = await updateNodeProviders(targetNodeId, {
        upsert: [
          {
            name: pName.trim(),
            bin: pBin.trim(),
            base_url: pBaseUrl.trim() || null,
            api_key_env: pApiKeyEnv.trim() || null,
            api_key: pApiKey.trim() || null,
            clear_api_key: pClearKey,
            timeout_sec: pTimeout.trim() ? Number(pTimeout) : null,
          },
        ],
      });
      hydrateFromSnapshot(res.config);
      setEditingProvider(null);
      setAddingProvider(false);
      setPApiKey('');
      onConfigChanged?.(targetNodeId);
      onToast(`Saved provider "${pName.trim()}" on ${targetLabel}`, 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingProvider(false);
    }
  };

  const handleDeleteProvider = async (name: string) => {
    if (!window.confirm(`Delete provider "${name}" from ${targetLabel}?`)) return;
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
        `${targetLabel}: ${res.provider_count} provider(s), ${res.model_count} model(s) loaded`,
        'success',
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setTestingProviders(false);
    }
  };

  const handleSyncProviders = async () => {
    if (syncProviders.length === 0 || syncNodes.length === 0) {
      onToast('Select at least one provider and one target node', 'error');
      return;
    }
    if (
      !window.confirm(
        `Sync [${syncProviders.join(', ')}] (including stored API keys daemon-to-daemon) to [${syncNodes.join(', ')}]?`,
      )
    ) {
      return;
    }
    setSyncing(true);
    try {
      const res = await syncProvidersToNodes({
        provider_names: syncProviders,
        target_nodes: syncNodes,
        sync_defaults: syncDefaultsFlag,
      });
      const okNodes = res.results.filter((r) => r.ok).map((r) => r.node_id);
      const failNodes = res.results.filter((r) => !r.ok);
      if (failNodes.length === 0) {
        onToast(`Synced to ${okNodes.join(', ')}`, 'success');
      } else {
        onToast(
          `Synced: ${okNodes.join(', ') || 'none'}; failed: ${failNodes.map((f) => `${f.node_id} (${f.error})`).join('; ')}`,
          'error',
        );
      }
      void loadConfig();
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSyncing(false);
    }
  };

  const handleSaveAgent = async () => {
    if (
      agentMode === 'auto' &&
      snap?.agent.default_mode !== 'auto' &&
      !window.confirm(
        `Switch default approval mode on ${targetLabel} to AUTO? New sessions will run shell commands without prompting.`,
      )
    ) {
      return;
    }
    setSavingAgent(true);
    try {
      const cmds = alwaysAllowedText
        .split(/[\n,]/)
        .map((s) => s.trim())
        .filter(Boolean);
      const res = await updateNodeAgentPrefs(targetNodeId, {
        default_mode: agentMode,
        bang_mode: bangMode,
        expand_details: expandDetails,
        auto_resume_last: autoResume,
        replay_turns: Number(replayTurns) || 40,
        max_turns: agentMaxTurns.trim() ? Number(agentMaxTurns) : null,
        always_allowed_commands: cmds,
      });
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(`Saved agent preferences on ${targetLabel}`, 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingAgent(false);
    }
  };

  const handleSaveHive = async () => {
    if (
      targetNodeId &&
      !window.confirm(
        `Apply Hive network changes and hot-reload remote node "${targetNodeId}"?`,
      )
    ) {
      return;
    }
    setSavingHive(true);
    try {
      const taints = hiveTaintsText
        .split(/[\n,]/)
        .map((s) => s.trim())
        .filter(Boolean);
      const res = await updateNodeHiveConfig(targetNodeId, {
        listen: hiveListen.trim() || null,
        advertise: hiveAdvertise.trim() || null,
        relay: hiveRelay.trim() || null,
        direct_reachable: hiveDirectReachable,
        labels: parseLabelsText(hiveLabelsText),
        taints,
        spawner_enabled: hiveSpawnerEnabled,
        spawner_max_agents: Number(hiveSpawnerMax) || 8,
      });
      hydrateFromSnapshot(res.config);
      onConfigChanged?.(targetNodeId);
      onToast(`Saved & hot-reloaded Hive config on ${targetLabel}`, 'success');
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSavingHive(false);
    }
  };

  return (
    <div
      className="dsh-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Node Settings"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="dsh-modal" style={{ maxWidth: 780, width: '94vw' }}>
        <div className="dsh-modal-header" style={{ justifyContent: 'space-between', gap: 10 }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
            <Settings size={16} />
            <span style={{ fontWeight: 600, fontSize: 14.5 }}>Node Settings</span>
            <select
              aria-label="Target Hive Node"
              value={targetNodeId ?? ''}
              onChange={(e) => setTargetNodeId(e.target.value || null)}
              style={{
                ...INPUT_STYLE,
                width: 'auto',
                minWidth: 185,
                padding: '4px 8px',
                fontSize: 12,
              }}
            >
              <option value="">This host ({localNodeId || 'local'})</option>
              {remoteGateways.map((g) => (
                <option key={g.id} value={g.id}>
                  {g.id} {g.relay_connected && !g.advertise ? '(relay)' : g.os ? `(${g.os})` : ''}
                </option>
              ))}
            </select>
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
            <button
              type="button"
              className="dsh-icon-btn"
              onClick={() => void loadConfig()}
              title="Refresh"
              aria-label="Refresh"
            >
              <RefreshCw size={14} className={loading ? 'spin' : undefined} />
            </button>
            <button type="button" className="dsh-icon-btn" onClick={onClose} aria-label="Close">
              <X size={15} />
            </button>
          </div>
        </div>

        {/* 3-tab bar */}
        <div
          style={{
            display: 'flex',
            gap: 6,
            padding: '8px 16px',
            borderBottom: '1px solid var(--dsw-alias-border-l3)',
          }}
        >
          <button
            type="button"
            className={`dsh-btn${tab === 'providers' ? ' primary' : ''}`}
            onClick={() => setTab('providers')}
            style={{ fontSize: 12.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}
          >
            <KeyRound size={13} />
            Providers ({snap?.providers.length ?? 0})
          </button>
          <button
            type="button"
            className={`dsh-btn${tab === 'agent' ? ' primary' : ''}`}
            onClick={() => setTab('agent')}
            style={{ fontSize: 12.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}
          >
            <SlidersHorizontal size={13} />
            Agent Prefs
          </button>
          <button
            type="button"
            className={`dsh-btn${tab === 'hive' ? ' primary' : ''}`}
            onClick={() => setTab('hive')}
            style={{ fontSize: 12.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}
          >
            <Network size={13} />
            Hive Node
          </button>
        </div>

        <div
          className="dsh-modal-body"
          style={{
            display: 'flex',
            flexDirection: 'column',
            gap: 14,
            maxHeight: '70vh',
            overflowY: 'auto',
          }}
        >
          {loading && !snap && (
            <div style={{ display: 'flex', alignItems: 'center', gap: 8, padding: 16, fontSize: 13 }}>
              <Loader2 size={15} className="spin" />
              Loading configuration from {targetLabel}…
            </div>
          )}

          {loadError && (
            <div
              style={{
                padding: 12,
                borderRadius: 10,
                border: '1px solid var(--dsw-alias-state-error-primary)',
                background: 'var(--dsw-alias-bg-layer-2)',
                color: 'var(--dsw-alias-state-error-primary)',
                fontSize: 12.5,
              }}
            >
              Failed loading config from <strong>{targetLabel}</strong>: {loadError}
            </div>
          )}

          {/* TAB 1: PROVIDERS */}
          {snap && tab === 'providers' && (
            <>
              <div style={CARD_STYLE}>
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'center',
                    gap: 8,
                    flexWrap: 'wrap',
                  }}
                >
                  <div>
                    <div style={{ fontWeight: 600, fontSize: 13 }}>Layer 1 Defaults</div>
                    <div
                      style={{
                        fontSize: 11,
                        fontFamily: 'var(--ds-font-family-code)',
                        color: 'var(--dsw-alias-label-tertiary)',
                      }}
                    >
                      {snap.config_path}
                    </div>
                  </div>
                  <div style={{ display: 'flex', gap: 6 }}>
                    <button
                      type="button"
                      className="dsh-btn"
                      disabled={testingProviders}
                      onClick={() => void handleTestProviders()}
                      style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 5 }}
                    >
                      {testingProviders ? (
                        <Loader2 size={12} className="spin" />
                      ) : (
                        <CheckCircle2 size={12} />
                      )}
                      Test &amp; Refresh Models
                    </button>
                    <button
                      type="button"
                      className="dsh-btn primary"
                      disabled={savingDefaults}
                      onClick={() => void handleSaveDefaults()}
                      style={{ fontSize: 12 }}
                    >
                      {savingDefaults ? 'Saving…' : 'Save Defaults'}
                    </button>
                  </div>
                </div>
                <div
                  style={{
                    display: 'grid',
                    gridTemplateColumns: 'repeat(auto-fit, minmax(150px, 1fr))',
                    gap: 8,
                  }}
                >
                  <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                    Default Provider
                    <select
                      value={defProvider}
                      onChange={(e) => setDefProvider(e.target.value)}
                      style={{ ...INPUT_STYLE, marginTop: 4 }}
                    >
                      <option value="">(auto)</option>
                      {snap.providers.map((p) => (
                        <option key={p.name} value={p.name}>
                          {p.name}
                        </option>
                      ))}
                    </select>
                  </label>
                  <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                    Default Model
                    <input
                      value={defModel}
                      onChange={(e) => setDefModel(e.target.value)}
                      placeholder="e.g. deepseek-v4.1-flash"
                      style={{ ...INPUT_STYLE, marginTop: 4 }}
                    />
                  </label>
                  <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                    Max Turns
                    <input
                      type="number"
                      min={1}
                      max={500}
                      value={defMaxTurns}
                      onChange={(e) => setDefMaxTurns(e.target.value)}
                      placeholder="20"
                      style={{ ...INPUT_STYLE, marginTop: 4 }}
                    />
                  </label>
                  <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                    Compact Threshold
                    <input
                      type="number"
                      step="0.05"
                      min={0.1}
                      max={0.99}
                      value={defCompactThreshold}
                      onChange={(e) => setDefCompactThreshold(e.target.value)}
                      placeholder="0.8"
                      style={{ ...INPUT_STYLE, marginTop: 4 }}
                    />
                  </label>
                </div>
              </div>

              {/* Providers list + editor */}
              <div style={CARD_STYLE}>
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'center',
                  }}
                >
                  <div>
                    <div style={{ fontWeight: 600, fontSize: 13 }}>Configured Providers</div>
                    <div style={{ fontSize: 11, color: 'var(--dsw-alias-label-tertiary)' }}>
                      API keys are write-only and never returned to the browser.
                    </div>
                  </div>
                  <button
                    type="button"
                    className="dsh-btn"
                    onClick={startAddProvider}
                    style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 5 }}
                  >
                    <Plus size={13} />
                    Add Provider
                  </button>
                </div>

                {snap.providers.length === 0 && !addingProvider && (
                  <div style={{ fontSize: 12, color: 'var(--dsw-alias-label-tertiary)' }}>
                    No providers configured on this node yet.
                  </div>
                )}

                {snap.providers.map((p) => (
                  <div
                    key={p.name}
                    style={{
                      padding: '8px 10px',
                      borderRadius: 8,
                      border: '1px solid var(--dsw-alias-border-l3)',
                      background: 'var(--dsw-alias-bg-layer-1)',
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      gap: 10,
                    }}
                  >
                    <div style={{ minWidth: 0, flex: 1 }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                        <strong style={{ fontSize: 13 }}>{p.name}</strong>
                        <span
                          style={{
                            fontSize: 11,
                            fontFamily: 'var(--ds-font-family-code)',
                            color: 'var(--dsw-alias-label-tertiary)',
                          }}
                        >
                          {p.bin}
                        </span>
                        {p.has_api_key && (
                          <span
                            style={{
                              fontSize: 10.5,
                              padding: '1px 6px',
                              borderRadius: 5,
                              background: 'var(--dsw-alias-bg-layer-2)',
                              fontFamily: 'var(--ds-font-family-code)',
                            }}
                          >
                            key {p.api_key_hint || 'set'}
                          </span>
                        )}
                        {p.api_key_env && (
                          <span
                            style={{
                              fontSize: 10.5,
                              padding: '1px 6px',
                              borderRadius: 5,
                              background: 'var(--dsw-alias-bg-layer-2)',
                              fontFamily: 'var(--ds-font-family-code)',
                            }}
                          >
                            env:{p.api_key_env}
                          </span>
                        )}
                      </div>
                      {p.base_url && (
                        <div
                          style={{
                            fontSize: 11.5,
                            color: 'var(--dsw-alias-label-secondary)',
                            fontFamily: 'var(--ds-font-family-code)',
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {p.base_url}
                        </div>
                      )}
                    </div>
                    <div style={{ display: 'flex', gap: 4 }}>
                      <button
                        type="button"
                        className="dsh-icon-btn"
                        title="Edit provider"
                        onClick={() => startEditProvider(p)}
                      >
                        <Pencil size={13} />
                      </button>
                      <button
                        type="button"
                        className="dsh-icon-btn"
                        title="Delete provider"
                        onClick={() => void handleDeleteProvider(p.name)}
                      >
                        <Trash2 size={13} />
                      </button>
                    </div>
                  </div>
                ))}

                {(addingProvider || editingProvider) && (
                  <div
                    style={{
                      padding: 12,
                      borderRadius: 8,
                      border: '1px solid var(--dsw-alias-border-l3)',
                      background: 'var(--dsw-alias-bg-layer-2)',
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 9,
                    }}
                  >
                    <div style={{ fontWeight: 600, fontSize: 12.5 }}>
                      {addingProvider ? 'New Provider' : `Edit Provider: ${editingProvider}`}
                    </div>
                    <div
                      style={{
                        display: 'grid',
                        gridTemplateColumns: 'repeat(auto-fit, minmax(200px, 1fr))',
                        gap: 8,
                      }}
                    >
                      <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                        Name
                        <input
                          value={pName}
                          disabled={!addingProvider}
                          onChange={(e) => setPName(e.target.value)}
                          placeholder="e.g. openai-responses"
                          style={{ ...INPUT_STYLE, marginTop: 4 }}
                        />
                      </label>
                      <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                        Provider Binary / Dialect
                        <select
                          value={
                            PROVIDER_BINS.some((b) => b.value === pBin) ? pBin : '__custom__'
                          }
                          onChange={(e) => {
                            if (e.target.value !== '__custom__') setPBin(e.target.value);
                          }}
                          style={{ ...INPUT_STYLE, marginTop: 4 }}
                        >
                          {PROVIDER_BINS.map((b) => (
                            <option key={b.value} value={b.value}>
                              {b.label}
                            </option>
                          ))}
                          <option value="__custom__">Custom binary…</option>
                        </select>
                      </label>
                    </div>
                    {!PROVIDER_BINS.some((b) => b.value === pBin) && (
                      <input
                        value={pBin}
                        onChange={(e) => setPBin(e.target.value)}
                        placeholder="anix-provider-..."
                        style={INPUT_STYLE}
                      />
                    )}
                    <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                      Base URL
                      <input
                        value={pBaseUrl}
                        onChange={(e) => setPBaseUrl(e.target.value)}
                        placeholder="https://api.openai.com/v1"
                        style={{ ...INPUT_STYLE, marginTop: 4 }}
                      />
                    </label>
                    <div
                      style={{
                        display: 'grid',
                        gridTemplateColumns: 'repeat(auto-fit, minmax(180px, 1fr))',
                        gap: 8,
                      }}
                    >
                      <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                        API Key (write-only)
                        <input
                          type="password"
                          autoComplete="new-password"
                          value={pApiKey}
                          onChange={(e) => {
                            setPApiKey(e.target.value);
                            if (e.target.value) setPClearKey(false);
                          }}
                          placeholder={
                            editingProvider
                              ? 'Leave blank to keep existing key'
                              : 'sk-… (or leave blank & use env var)'
                          }
                          style={{ ...INPUT_STYLE, marginTop: 4 }}
                        />
                      </label>
                      <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                        API Key Env Var (recommended)
                        <input
                          value={pApiKeyEnv}
                          onChange={(e) => setPApiKeyEnv(e.target.value)}
                          placeholder="OPENAI_API_KEY"
                          style={{ ...INPUT_STYLE, marginTop: 4 }}
                        />
                      </label>
                      <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                        Timeout (sec)
                        <input
                          type="number"
                          min={5}
                          max={3600}
                          value={pTimeout}
                          onChange={(e) => setPTimeout(e.target.value)}
                          style={{ ...INPUT_STYLE, marginTop: 4 }}
                        />
                      </label>
                    </div>
                    {editingProvider && (
                      <label
                        style={{
                          display: 'inline-flex',
                          alignItems: 'center',
                          gap: 6,
                          fontSize: 12,
                          color: 'var(--dsw-alias-label-secondary)',
                        }}
                      >
                        <input
                          type="checkbox"
                          checked={pClearKey}
                          onChange={(e) => {
                            setPClearKey(e.target.checked);
                            if (e.target.checked) setPApiKey('');
                          }}
                        />
                        Clear stored API key on disk
                      </label>
                    )}
                    <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 6 }}>
                      <button
                        type="button"
                        className="dsh-btn"
                        onClick={() => {
                          setAddingProvider(false);
                          setEditingProvider(null);
                        }}
                      >
                        Cancel
                      </button>
                      <button
                        type="button"
                        className="dsh-btn primary"
                        disabled={savingProvider}
                        onClick={() => void handleSaveProvider()}
                      >
                        {savingProvider ? 'Saving…' : 'Save Provider'}
                      </button>
                    </div>
                  </div>
                )}
              </div>

              {/* Daemon-to-daemon provider sync */}
              {targetNodeId === null && snap.providers.length > 0 && remoteGateways.length > 0 && (
                <div style={CARD_STYLE}>
                  <div>
                    <div style={{ fontWeight: 600, fontSize: 13 }}>
                      Sync Providers to Hive Nodes
                    </div>
                    <div style={{ fontSize: 11, color: 'var(--dsw-alias-label-tertiary)' }}>
                      Transfers providers (including stored API keys) directly daemon-to-daemon over
                      APQT/1 or Blind-E2E Relay — secrets never pass through the browser.
                    </div>
                  </div>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 12 }}>
                    <div style={{ flex: 1, minWidth: 180 }}>
                      <div style={{ fontSize: 11.5, marginBottom: 4, fontWeight: 500 }}>
                        Providers
                      </div>
                      {snap.providers.map((p) => (
                        <label
                          key={p.name}
                          style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12 }}
                        >
                          <input
                            type="checkbox"
                            checked={syncProviders.includes(p.name)}
                            onChange={(e) =>
                              setSyncProviders((prev) =>
                                e.target.checked
                                  ? [...prev, p.name]
                                  : prev.filter((x) => x !== p.name),
                              )
                            }
                          />
                          {p.name}
                        </label>
                      ))}
                    </div>
                    <div style={{ flex: 1, minWidth: 180 }}>
                      <div style={{ fontSize: 11.5, marginBottom: 4, fontWeight: 500 }}>
                        Target Nodes
                      </div>
                      {remoteGateways.map((g) => (
                        <label
                          key={g.id}
                          style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12 }}
                        >
                          <input
                            type="checkbox"
                            checked={syncNodes.includes(g.id)}
                            onChange={(e) =>
                              setSyncNodes((prev) =>
                                e.target.checked
                                  ? [...prev, g.id]
                                  : prev.filter((x) => x !== g.id),
                              )
                            }
                          />
                          {g.id}
                        </label>
                      ))}
                    </div>
                  </div>
                  <div
                    style={{
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      flexWrap: 'wrap',
                      gap: 8,
                    }}
                  >
                    <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12 }}>
                      <input
                        type="checkbox"
                        checked={syncDefaultsFlag}
                        onChange={(e) => setSyncDefaultsFlag(e.target.checked)}
                      />
                      Also sync default provider &amp; model
                    </label>
                    <button
                      type="button"
                      className="dsh-btn primary"
                      disabled={syncing || syncProviders.length === 0 || syncNodes.length === 0}
                      onClick={() => void handleSyncProviders()}
                      style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 5 }}
                    >
                      {syncing ? <Loader2 size={12} className="spin" /> : <Send size={12} />}
                      Sync Now
                    </button>
                  </div>
                </div>
              )}
            </>
          )}

          {/* TAB 2: AGENT PREFS */}
          {snap && tab === 'agent' && (
            <div style={CARD_STYLE}>
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                <div style={{ fontWeight: 600, fontSize: 13 }}>Agent Preferences &amp; Approvals</div>
                <button
                  type="button"
                  className="dsh-btn primary"
                  disabled={savingAgent}
                  onClick={() => void handleSaveAgent()}
                  style={{ fontSize: 12 }}
                >
                  {savingAgent ? 'Saving…' : 'Save Agent Prefs'}
                </button>
              </div>
              <div
                style={{
                  display: 'grid',
                  gridTemplateColumns: 'repeat(auto-fit, minmax(160px, 1fr))',
                  gap: 8,
                }}
              >
                <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                  Default Approval Mode
                  <select
                    value={agentMode}
                    onChange={(e) => setAgentMode(e.target.value as 'ask' | 'auto' | 'plan')}
                    style={{ ...INPUT_STYLE, marginTop: 4 }}
                  >
                    <option value="ask">ask (prompt mutating commands)</option>
                    <option value="auto">auto (approve all commands)</option>
                    <option value="plan">plan (read-only)</option>
                  </select>
                </label>
                <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                  Inline `!` Shell Mode
                  <select
                    value={bangMode}
                    onChange={(e) => setBangMode(e.target.value as 'attach' | 'trigger' | 'silent')}
                    style={{ ...INPUT_STYLE, marginTop: 4 }}
                  >
                    <option value="attach">attach</option>
                    <option value="trigger">trigger</option>
                    <option value="silent">silent</option>
                  </select>
                </label>
                <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                  Max Turns Override
                  <input
                    type="number"
                    min={1}
                    max={500}
                    value={agentMaxTurns}
                    onChange={(e) => setAgentMaxTurns(e.target.value)}
                    placeholder="(inherit config.toml)"
                    style={{ ...INPUT_STYLE, marginTop: 4 }}
                  />
                </label>
                <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                  Replay Turns
                  <input
                    type="number"
                    min={1}
                    max={500}
                    value={replayTurns}
                    onChange={(e) => setReplayTurns(e.target.value)}
                    style={{ ...INPUT_STYLE, marginTop: 4 }}
                  />
                </label>
              </div>
              <div style={{ display: 'flex', gap: 16, flexWrap: 'wrap' }}>
                <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12 }}>
                  <input
                    type="checkbox"
                    checked={expandDetails}
                    onChange={(e) => setExpandDetails(e.target.checked)}
                  />
                  Expand thinking &amp; tool details by default
                </label>
                <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12 }}>
                  <input
                    type="checkbox"
                    checked={autoResume}
                    onChange={(e) => setAutoResume(e.target.checked)}
                  />
                  Auto-resume latest session in cwd
                </label>
              </div>
              <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                Always-Allowed Command Basenames (comma or newline separated)
                <textarea
                  rows={3}
                  value={alwaysAllowedText}
                  onChange={(e) => setAlwaysAllowedText(e.target.value)}
                  placeholder="git, cargo, bun, rg"
                  style={{
                    ...INPUT_STYLE,
                    marginTop: 4,
                    fontFamily: 'var(--ds-font-family-code)',
                    resize: 'vertical',
                  }}
                />
              </label>
            </div>
          )}

          {/* TAB 3: HIVE NODE */}
          {snap && tab === 'hive' && (
            <div style={CARD_STYLE}>
              {!snap.hive?.exists ? (
                <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-label-tertiary)' }}>
                  No <code>hive.toml</code> found on {targetLabel}.
                </div>
              ) : (
                <>
                  <div
                    style={{
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      gap: 8,
                    }}
                  >
                    <div>
                      <div style={{ fontWeight: 600, fontSize: 13 }}>
                        Hive Mesh Node ({snap.hive.node_id})
                      </div>
                      <div
                        style={{
                          fontSize: 11,
                          fontFamily: 'var(--ds-font-family-code)',
                          color: 'var(--dsw-alias-label-tertiary)',
                        }}
                      >
                        {snap.hive.config_path} · hot-reloads immediately without restarting daemon
                      </div>
                    </div>
                    <button
                      type="button"
                      className="dsh-btn primary"
                      disabled={savingHive}
                      onClick={() => void handleSaveHive()}
                      style={{ fontSize: 12 }}
                    >
                      {savingHive ? 'Applying…' : 'Save & Hot-Reload'}
                    </button>
                  </div>
                  <div
                    style={{
                      display: 'grid',
                      gridTemplateColumns: 'repeat(auto-fit, minmax(200px, 1fr))',
                      gap: 8,
                    }}
                  >
                    <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                      Relay Hub URL
                      <input
                        value={hiveRelay}
                        onChange={(e) => setHiveRelay(e.target.value)}
                        placeholder="http://vps:39777"
                        style={{ ...INPUT_STYLE, marginTop: 4 }}
                      />
                    </label>
                    <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                      Listen Address (host:port)
                      <input
                        value={hiveListen}
                        onChange={(e) => setHiveListen(e.target.value)}
                        placeholder="0.0.0.0:19001"
                        style={{ ...INPUT_STYLE, marginTop: 4 }}
                      />
                    </label>
                    <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                      Advertise Address (host:port)
                      <input
                        value={hiveAdvertise}
                        onChange={(e) => setHiveAdvertise(e.target.value)}
                        placeholder="100.64.0.1:19001"
                        style={{ ...INPUT_STYLE, marginTop: 4 }}
                      />
                    </label>
                    <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                      Spawner Max Agents
                      <input
                        type="number"
                        min={1}
                        max={64}
                        value={hiveSpawnerMax}
                        onChange={(e) => setHiveSpawnerMax(e.target.value)}
                        style={{ ...INPUT_STYLE, marginTop: 4 }}
                      />
                    </label>
                  </div>
                  <div style={{ display: 'flex', gap: 16, flexWrap: 'wrap' }}>
                    <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12 }}>
                      <input
                        type="checkbox"
                        checked={hiveDirectReachable}
                        onChange={(e) => setHiveDirectReachable(e.target.checked)}
                      />
                      Direct reachable from Relay peers (enable only on public/routable IPs)
                    </label>
                    <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, fontSize: 12 }}>
                      <input
                        type="checkbox"
                        checked={hiveSpawnerEnabled}
                        onChange={(e) => setHiveSpawnerEnabled(e.target.checked)}
                      />
                      Enable Agent Spawner
                    </label>
                  </div>
                  <div
                    style={{
                      display: 'grid',
                      gridTemplateColumns: 'repeat(auto-fit, minmax(220px, 1fr))',
                      gap: 8,
                    }}
                  >
                    <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                      Labels (one <code>key=value</code> per line)
                      <textarea
                        rows={3}
                        value={hiveLabelsText}
                        onChange={(e) => setHiveLabelsText(e.target.value)}
                        placeholder="gpu=rtx5080"
                        style={{
                          ...INPUT_STYLE,
                          marginTop: 4,
                          fontFamily: 'var(--ds-font-family-code)',
                        }}
                      />
                    </label>
                    <label style={{ fontSize: 11.5, color: 'var(--dsw-alias-label-secondary)' }}>
                      Taints (comma separated)
                      <textarea
                        rows={3}
                        value={hiveTaintsText}
                        onChange={(e) => setHiveTaintsText(e.target.value)}
                        placeholder="prod:NoSchedule"
                        style={{
                          ...INPUT_STYLE,
                          marginTop: 4,
                          fontFamily: 'var(--ds-font-family-code)',
                        }}
                      />
                    </label>
                  </div>
                </>
              )}
            </div>
          )}

          {/* Audit Trail Footer */}
          {snap && snap.audit_recent.length > 0 && (
            <div style={{ ...CARD_STYLE, padding: 10 }}>
              <div
                style={{
                  fontSize: 11.5,
                  fontWeight: 600,
                  color: 'var(--dsw-alias-label-secondary)',
                  display: 'flex',
                  alignItems: 'center',
                  gap: 5,
                }}
              >
                <Cpu size={12} />
                Recent Config Audit ({targetLabel})
              </div>
              <div style={{ display: 'flex', flexDirection: 'column', gap: 3 }}>
                {snap.audit_recent.slice(0, 5).map((a, i) => (
                  <div
                    key={`${a.ts}-${i}`}
                    style={{
                      fontSize: 11,
                      fontFamily: 'var(--ds-font-family-code)',
                      color: 'var(--dsw-alias-label-tertiary)',
                    }}
                  >
                    [{a.ts.slice(0, 19).replace('T', ' ')}] {a.caller} · {a.section}: {a.summary}
                  </div>
                ))}
              </div>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
