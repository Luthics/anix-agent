import { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  ArrowRight,
  ArrowUpRight,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Cpu,
  Download,
  Folder,
  Laptop,
  Loader2,
  Search,
  Server,
  X,
  Zap,
} from 'lucide-react';
import { fetchExternalSessions, fetchHost, installAcpProfile } from '../api';
import type { ClusterSessionEntry } from '../hooks/useClusterSessions';
import {
  formatAcpSessionTitle,
  getAcpModelOptions,
  getAcpProfileShortLabel,
  hasAnyInstalledAcpProfile,
  isAcpProfileInstalled,
  pickDefaultEngineForHost,
  resolveHostAcpProfiles,
} from '../lib/acpProfiles';
import { fmtRelativeTime, folderBaseName, shortPath } from '../lib/format';
import { isOnlineWorkbenchGateway } from '../lib/lightNode';
import { useI18n } from '../lib/i18n';
import type {
  AcpProfileStatusDto,
  ApprovalPolicy,
  CreateSessionRequest,
  ExternalSessionDto,
  GlobalMeshNode,
  HostInfo,
} from '../types';

interface NewSessionModalProps {
  open: boolean;
  initialTab?: 'new' | 'external';
  initialCwd?: string | null;
  initialNodeId?: string | null;
  activeNodeId?: string | null;
  localGatewayId?: string | null;
  gateways?: GlobalMeshNode[];
  clusterSessions?: ClusterSessionEntry[];
  host: HostInfo | null;
  nodeLabel?: string | null;
  recentWorkspaces?: string[];
  onClose: () => void;
  onCreate: (req: CreateSessionRequest, targetNodeId: string | null) => Promise<unknown>;
  onHostUpdated?: (nodeId: string | null) => void;
  onToast?: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

type ModalTab = 'new' | 'external';
type EngineChoice = 'native' | string;
type PolicyChoice = 'default' | ApprovalPolicy | 'turbo';

const LAST_ENGINE_STORAGE_KEY = 'anix.newSession.lastEngine';

interface EngineBrand {
  monogram: string;
  accent: string;
  tint: string;
}

const KNOWN_ENGINE_BRAND: Record<string, EngineBrand> = {
  agy: { monogram: 'AG', accent: '#4f7df3', tint: 'rgba(79, 125, 243, 0.13)' },
  codex: { monogram: 'CX', accent: '#10b981', tint: 'rgba(16, 185, 129, 0.13)' },
  claude: { monogram: 'CL', accent: '#d97706', tint: 'rgba(217, 119, 6, 0.13)' },
  dsh: { monogram: 'DS', accent: '#0ea5e9', tint: 'rgba(14, 165, 233, 0.13)' },
  native: { monogram: 'NX', accent: '#8b5cf6', tint: 'rgba(139, 92, 246, 0.13)' },
};

function getEngineBrand(id: string): EngineBrand {
  const known = KNOWN_ENGINE_BRAND[id.toLowerCase()];
  if (known) return known;
  const parts = id
    .split(/[^a-zA-Z0-9]+/)
    .filter(Boolean);
  const monogram =
    parts.length >= 2
      ? `${parts[0][0]}${parts[1][0]}`.toUpperCase()
      : id.replace(/[^a-zA-Z0-9]/g, '').slice(0, 2).toUpperCase() || 'AC';
  return {
    monogram,
    accent: '#06b6d4',
    tint: 'rgba(6, 182, 212, 0.13)',
  };
}

function readLastEngine(): EngineChoice {
  try {
    const raw = window.localStorage.getItem(LAST_ENGINE_STORAGE_KEY)?.trim();
    if (raw) return raw;
  } catch {
    // ignore storage errors
  }
  return 'agy';
}

function saveLastEngine(engine: EngineChoice): void {
  try {
    window.localStorage.setItem(LAST_ENGINE_STORAGE_KEY, engine);
  } catch {
    // ignore storage errors
  }
}

export function NewSessionModal(props: NewSessionModalProps) {
  const hostCacheRef = useRef<Record<string, HostInfo>>({});
  if (!props.open) return null;
  return <NewSessionModalInner {...props} hostCacheRef={hostCacheRef} />;
}

function NewSessionModalInner({
  initialTab = 'new',
  initialCwd = null,
  initialNodeId,
  activeNodeId = null,
  localGatewayId = null,
  gateways = [],
  clusterSessions = [],
  host,
  nodeLabel = null,
  recentWorkspaces = [],
  onClose,
  onCreate,
  onHostUpdated,
  onToast,
  hostCacheRef,
}: NewSessionModalProps & { hostCacheRef: React.MutableRefObject<Record<string, HostInfo>> }) {
  const { t } = useI18n();
  const initNode = initialNodeId !== undefined ? initialNodeId : (activeNodeId ?? null);
  const [tab, setTab] = useState<ModalTab>(initialTab);
  const [targetNodeId, setTargetNodeId] = useState<string | null>(initNode);
  const [resolvedHost, setResolvedHost] = useState<HostInfo | null>(() => {
    if (initNode === activeNodeId && host) return host;
    return hostCacheRef.current[initNode ?? '__local__'] ?? null;
  });
  const [hostLoading, setHostLoading] = useState(false);
  const preferredEngineRef = useRef<EngineChoice>(readLastEngine());
  const [engine, setEngine] = useState<EngineChoice>(() =>
    pickDefaultEngineForHost(
      initNode === activeNodeId ? host : (hostCacheRef.current[initNode ?? '__local__'] ?? null),
      preferredEngineRef.current,
    ),
  );
  const [policy, setPolicy] = useState<PolicyChoice>('default');
  const [model, setModel] = useState('');
  const [customModelMode, setCustomModelMode] = useState(false);
  const [cwd, setCwd] = useState(() => initialCwd || (initNode === activeNodeId ? host?.cwd || '' : ''));
  const [showResumeId, setShowResumeId] = useState(false);
  const [resumeId, setResumeId] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [installingId, setInstallingId] = useState<string | null>(null);
  const [installError, setInstallError] = useState<{
    profile: string;
    title: string;
    message: string;
    command?: string | null;
    output?: string;
  } | null>(null);
  const [guideProfileId, setGuideProfileId] = useState<string | null>(null);
  const [copiedHint, setCopiedHint] = useState(false);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const isMountedRef = useRef(true);

  useEffect(() => {
    isMountedRef.current = true;
    return () => {
      isMountedRef.current = false;
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    };
  }, []);

  const [extSessions, setExtSessions] = useState<ExternalSessionDto[]>([]);
  const [extLoading, setExtLoading] = useState(false);
  const [extQuery, setExtQuery] = useState('');
  const [extSource, setExtSource] = useState<string>('all');

  const workbenchNodes = useMemo(
    () =>
      gateways
        .filter(isOnlineWorkbenchGateway)
        .sort((a, b) =>
          a.is_local !== b.is_local ? (a.is_local ? -1 : 1) : a.id.localeCompare(b.id),
        ),
    [gateways],
  );

  // Seed cache whenever the active workbench host updates
  useEffect(() => {
    if (!host) return;
    const key = activeNodeId ?? '__local__';
    hostCacheRef.current[key] = host;
    if (targetNodeId === activeNodeId) {
      setResolvedHost(host);
    }
  }, [host, activeNodeId, targetNodeId, hostCacheRef]);

  const targetRecentWorkspaces = useMemo(() => {
    if (targetNodeId === activeNodeId && recentWorkspaces.length > 0) {
      return recentWorkspaces;
    }
    const out: string[] = [];
    const seen = new Set<string>();
    const matchNode = (entry: ClusterSessionEntry) =>
      targetNodeId === null
        ? entry.isLocal || entry.hostNodeId === null
        : entry.hostNodeId === targetNodeId || entry.nodeId === targetNodeId;
    for (const entry of clusterSessions) {
      if (!matchNode(entry)) continue;
      const s = entry.session;
      const raw = (s.cwd || '').trim();
      if (!raw || s.parent_session_id || s.worktree_repo_root) continue;
      const norm = raw.replace(/[\\/]+$/, '').toLowerCase();
      if (seen.has(norm)) continue;
      seen.add(norm);
      out.push(raw);
      if (out.length >= 6) break;
    }
    return out;
  }, [targetNodeId, activeNodeId, recentWorkspaces, clusterSessions]);

  const recentWorkspacesRef = useRef<string[]>(targetRecentWorkspaces);
  recentWorkspacesRef.current = targetRecentWorkspaces;

  // Load real HostInfo for whichever machine is selected inside the modal
  useEffect(() => {
    const key = targetNodeId ?? '__local__';
    const applyHost = (h: HostInfo) => {
      setResolvedHost(h);
      setHostLoading(false);
      const nextEngine = pickDefaultEngineForHost(h, preferredEngineRef.current);
      setEngine(nextEngine);
      if (nextEngine !== 'agy') {
        setPolicy((prev) => (prev === 'turbo' ? 'auto' : prev));
      }
      if (!hasAnyInstalledAcpProfile(h)) {
        setTab((prev) => (prev === 'external' ? 'new' : prev));
      }
      setCwd((prev) => {
        if (prev.trim()) return prev;
        return recentWorkspacesRef.current[0] || h.cwd || '';
      });
    };

    if (targetNodeId === activeNodeId && host) {
      applyHost(host);
      return;
    }
    const cached = hostCacheRef.current[key];
    if (cached) {
      applyHost(cached);
      return;
    }

    let cancelled = false;
    setHostLoading(true);
    setResolvedHost(null);
    fetchHost(targetNodeId)
      .then((h) => {
        if (cancelled) return;
        hostCacheRef.current[key] = h;
        applyHost(h);
      })
      .catch((e: Error) => {
        if (cancelled) return;
        setHostLoading(false);
        setError(e.message);
      });
    return () => {
      cancelled = true;
    };
  }, [targetNodeId, activeNodeId, host, hostCacheRef]);

  useEffect(() => {
    if (tab !== 'external') return;
    let cancelled = false;
    setExtLoading(true);
    setExtSessions([]);
    fetchExternalSessions(targetNodeId)
      .then((list) => {
        if (!cancelled) setExtSessions(list);
      })
      .catch((e: Error) => {
        if (!cancelled) setError(e.message);
      })
      .finally(() => {
        if (!cancelled) setExtLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [tab, targetNodeId]);

  const effectiveHost = resolvedHost;
  const acpProfiles = useMemo(
    () => resolveHostAcpProfiles(effectiveHost),
    [effectiveHost],
  );
  const acpBridgeMissing = Boolean(effectiveHost && !effectiveHost.acp_available);
  const anyAcpInstalled = effectiveHost ? hasAnyInstalledAcpProfile(effectiveHost) : true;
  const externalTabDisabled = acpBridgeMissing || !anyAcpInstalled;
  const selectedEngineInstalled =
    engine === 'native' || (!acpBridgeMissing && isAcpProfileInstalled(effectiveHost, engine));

  const guideProfile = useMemo<AcpProfileStatusDto | null>(() => {
    if (!guideProfileId) return null;
    const found = acpProfiles.find((p) => p.id === guideProfileId);
    return found && !found.installed ? found : null;
  }, [acpProfiles, guideProfileId]);

  const extSourceOptions = useMemo(() => {
    const map = new Map<string, string>();
    for (const p of acpProfiles) {
      map.set(p.id, getAcpProfileShortLabel(p.id, p.title));
    }
    for (const ext of extSessions) {
      if (!map.has(ext.acp_profile)) {
        map.set(ext.acp_profile, getAcpProfileShortLabel(ext.acp_profile));
      }
    }
    return [
      ['all', t('common.all')] as const,
      ...Array.from(map.entries()).map(([id, label]) => [id, label] as const),
    ];
  }, [acpProfiles, extSessions, t]);

  const engineModelChoices = useMemo<Array<{ id: string; label: string }>>(() => {
    if (!effectiveHost) return [];
    if (engine === 'native') {
      return (effectiveHost.known_models ?? []).map((m) => ({ id: m, label: m }));
    }
    const opts = getAcpModelOptions(effectiveHost, engine);
    return opts.map((o) => ({
      id: o.id,
      label: o.group ? `${o.label} · ${o.group}` : o.label,
    }));
  }, [effectiveHost, engine]);

  const workspaceQuickPicks = useMemo(() => {
    const out: string[] = [];
    const seen = new Set<string>();
    const add = (p?: string | null) => {
      const clean = (p || '').trim();
      if (!clean) return;
      const norm = clean.replace(/[\\/]+$/, '').toLowerCase();
      if (seen.has(norm)) return;
      seen.add(norm);
      out.push(clean);
    };
    if (targetNodeId === initNode) add(initialCwd);
    add(effectiveHost?.cwd);
    for (const w of targetRecentWorkspaces) add(w);
    return out.slice(0, 4);
  }, [initialCwd, initNode, targetNodeId, effectiveHost?.cwd, targetRecentWorkspaces]);

  const filteredExternal = useMemo(() => {
    const q = extQuery.trim().toLowerCase();
    return extSessions.filter((s) => {
      if (extSource !== 'all' && s.acp_profile !== extSource) return false;
      if (!q) return true;
      return (
        s.title.toLowerCase().includes(q) ||
        s.id.toLowerCase().includes(q) ||
        (s.cwd && s.cwd.toLowerCase().includes(q))
      );
    });
  }, [extSessions, extQuery, extSource]);

  const selectedEngineTitle = useMemo(() => {
    if (engine === 'native') return 'Native Anix';
    return acpProfiles.find((p) => p.id === engine)?.title ?? engine;
  }, [engine, acpProfiles]);

  const handleSelectTargetNode = (nextNodeId: string | null) => {
    if (nextNodeId === targetNodeId || submitting || installingId) return;
    setTargetNodeId(nextNodeId);
    setError(null);
    setInstallError(null);
    setGuideProfileId(null);
    setModel('');
    setCustomModelMode(false);
    setResumeId('');
    setShowResumeId(false);
    setCwd('');
  };

  const selectEngine = (next: EngineChoice) => {
    preferredEngineRef.current = next;
    setEngine(next);
    saveLastEngine(next);
    setGuideProfileId(null);
    setInstallError(null);
    setModel('');
    setCustomModelMode(false);
    if (next === 'native') {
      setShowResumeId(false);
      setResumeId('');
    }
    if (next !== 'agy' && policy === 'turbo') {
      setPolicy('auto');
    }
  };

  const handleCopyHint = (text: string) => {
    const clean = text.trim();
    if (!clean) return;
    void navigator.clipboard?.writeText(clean).then(() => {
      if (!isMountedRef.current) return;
      setCopiedHint(true);
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => {
        if (isMountedRef.current) setCopiedHint(false);
      }, 1800);
    });
  };

  const handleInstallProfile = async (prof: AcpProfileStatusDto) => {
    if (installingId || submitting || hostLoading || acpBridgeMissing) return;
    const installNode = targetNodeId;
    const cacheKey = installNode ?? '__local__';
    setInstallingId(prof.id);
    setError(null);
    setInstallError(null);
    setGuideProfileId(null);
    try {
      const res = await installAcpProfile(prof.id, installNode);
      let freshHost: HostInfo | null = null;
      try {
        freshHost = await fetchHost(installNode);
        hostCacheRef.current[cacheKey] = freshHost;
        onHostUpdated?.(installNode);
      } catch {
        // best-effort host refresh
      }
      if (!isMountedRef.current) return;
      if (freshHost && targetNodeId === installNode) {
        setResolvedHost(freshHost);
      }
      if (res.ok && res.installed) {
        selectEngine(prof.id);
        onToast?.(t('new_session.install_ok', { engine: prof.title }), 'success');
      } else {
        setInstallError({
          profile: prof.id,
          title: prof.title,
          message: res.error || t('new_session.install_failed', { engine: prof.title }),
          command: res.command_ran || prof.install_command,
          output: res.output,
        });
      }
    } catch (e) {
      if (!isMountedRef.current) return;
      setInstallError({
        profile: prof.id,
        title: prof.title,
        message: e instanceof Error ? e.message : String(e),
        command: prof.install_command,
      });
    } finally {
      if (isMountedRef.current) {
        setInstallingId(null);
      }
    }
  };

  const handleSubmitNew = async () => {
    if (submitting || hostLoading || Boolean(installingId) || !selectedEngineInstalled) return;
    setSubmitting(true);
    setError(null);
    try {
      const isAgyTurbo = engine === 'agy' && policy === 'turbo';
      const effectivePolicy: ApprovalPolicy | undefined =
        policy === 'default' ? undefined : policy === 'turbo' ? 'auto' : policy;
      const req: CreateSessionRequest = {
        policy: effectivePolicy,
        cwd: cwd.trim() || undefined,
        model: model.trim() || undefined,
      };
      if (engine !== 'native') {
        req.acp_profile = engine;
        if (isAgyTurbo) {
          req.acp_mode = 'bypassPermissions';
        }
        if (resumeId.trim()) {
          req.acp_resume_session = resumeId.trim();
        }
      }
      await onCreate(req, targetNodeId);
      onClose();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSubmitting(false);
    }
  };

  const handleLoadExternal = async (ext: ExternalSessionDto) => {
    if (submitting) return;
    setSubmitting(true);
    setError(null);
    try {
      const isAgyTurbo = ext.acp_profile === 'agy' && policy === 'turbo';
      await onCreate(
        {
          acp_profile: ext.acp_profile,
          acp_resume_session: ext.id,
          acp_mode: isAgyTurbo ? 'bypassPermissions' : undefined,
          cwd: ext.cwd || undefined,
          title: formatAcpSessionTitle(ext.title, ext.acp_profile),
          policy: policy === 'default' ? undefined : policy === 'turbo' ? 'auto' : policy,
        },
        targetNodeId,
      );
      onClose();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setSubmitting(false);
    }
  };

  const policyChoices: readonly PolicyChoice[] =
    engine === 'agy'
      ? (['default', 'plan', 'ask', 'auto', 'turbo'] as const)
      : (['default', 'plan', 'ask', 'auto'] as const);

  const policyLabel = (p: PolicyChoice): string => {
    switch (p) {
      case 'default':
        return t('new_session.policy_default');
      case 'plan':
        return t('new_session.policy_plan');
      case 'ask':
        return t('new_session.policy_ask');
      case 'auto':
        return t('new_session.policy_auto');
      case 'turbo':
        return t('new_session.policy_turbo');
    }
  };

  const policyHint = (p: PolicyChoice): string => {
    switch (p) {
      case 'default':
        return t('new_session.policy_hint_default');
      case 'plan':
        return t('new_session.policy_hint_plan');
      case 'ask':
        return t('new_session.policy_hint_ask');
      case 'auto':
        return t('new_session.policy_hint_auto');
      case 'turbo':
        return t('new_session.policy_hint_turbo');
    }
  };

  const effectiveNode =
    targetNodeId || localGatewayId || effectiveHost?.hostname || nodeLabel || null;

  return (
    <div
      className="anix-modal-backdrop anix-ns-backdrop"
      onClick={(e) => {
        if (e.target === e.currentTarget && !submitting) onClose();
      }}
      onKeyDown={(e) => {
        if (tab === 'new' && (e.metaKey || e.ctrlKey) && e.key === 'Enter') {
          e.preventDefault();
          void handleSubmitNew();
        }
      }}
    >
      <div
        className="anix-modal anix-ns-modal"
        role="dialog"
        aria-modal="true"
        aria-label={t('new_session.title')}
      >
        <div className="anix-ns-header">
          <div className="anix-ns-title-group">
            <h2 className="anix-modal-title">{t('new_session.title')}</h2>
            {effectiveNode && (
              <span className="anix-ns-node-pill" title={effectiveNode}>
                <Server size={11} />
                <span>{effectiveNode}</span>
              </span>
            )}
          </div>

          <div className="anix-ns-header-right">
            <div className="anix-ns-mode-seg" role="tablist" aria-label={t('new_session.title')}>
              <button
                type="button"
                role="tab"
                aria-selected={tab === 'new'}
                className={`anix-ns-mode-btn${tab === 'new' ? ' active' : ''}`}
                onClick={() => setTab('new')}
              >
                {t('new_session.tab_create')}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={tab === 'external'}
                className={`anix-ns-mode-btn${tab === 'external' ? ' active' : ''}`}
                onClick={() => setTab('external')}
                disabled={externalTabDisabled}
                title={
                  acpBridgeMissing
                    ? t('new_session.acp_unavailable')
                    : !anyAcpInstalled
                      ? t('new_session.no_acp_installed')
                      : undefined
                }
              >
                {t('new_session.tab_external')}
              </button>
            </div>
            <button
              type="button"
              className="anix-icon-btn"
              onClick={onClose}
              disabled={submitting}
              aria-label={t('common.close')}
            >
              <X size={16} />
            </button>
          </div>
        </div>

        <div className="anix-ns-body">
          {error && <div className="anix-ns-error">{error}</div>}

          {/* 1-Click Target Machine Switcher (when multiple online Hive nodes exist) */}
          {workbenchNodes.length > 1 && (
            <div className="anix-ns-section">
              <div className="anix-ns-label-row">
                <label className="anix-ns-label">{t('new_session.target_node')}</label>
                {hostLoading && <Loader2 size={12} className="anix-spin" style={{ color: 'var(--anix-alias-label-tertiary)' }} />}
              </div>
              <div className="anix-ns-nodes" role="radiogroup" aria-label={t('new_session.target_node')}>
                {workbenchNodes.map((gw) => {
                  const gwNodeTarget = gw.is_local ? null : gw.id;
                  const active =
                    gw.is_local ? targetNodeId === null : targetNodeId === gw.id;
                  return (
                    <button
                      key={gw.id}
                      type="button"
                      role="radio"
                      aria-checked={active}
                      disabled={submitting || Boolean(installingId)}
                      className={`anix-ns-node-btn${active ? ' active' : ''}`}
                      onClick={() => handleSelectTargetNode(gwNodeTarget)}
                      title={`${gw.id}${gw.os ? ` · ${gw.os}` : ''}`}
                    >
                      {gw.is_local ? <Laptop size={13} /> : <Server size={13} />}
                      <span className="anix-ns-node-btn-name">{gw.id}</span>
                      {gw.is_local && (
                        <span className="anix-ns-node-btn-tag">
                          {t('new_session.local_tag')}
                        </span>
                      )}
                    </button>
                  );
                })}
              </div>
            </div>
          )}

          {tab === 'new' ? (
            <>
              {/* Engine Selection: Balanced 2x2 ACP grid + full-width Native kernel row */}
              <div className="anix-ns-section">
                <div className="anix-ns-label-row">
                  <label className="anix-ns-label">{t('new_session.engine')}</label>
                </div>

                <div className="anix-ns-acp-grid">
                  {acpProfiles.map((prof) => {
                    const isInstalled = !acpBridgeMissing && prof.installed;
                    const active = isInstalled && engine === prof.id;
                    const brand = getEngineBrand(prof.id);
                    const cachedCount = getAcpModelOptions(effectiveHost, prof.id).length;

                    if (isInstalled) {
                      return (
                        <button
                          key={prof.id}
                          type="button"
                          disabled={Boolean(installingId)}
                          className={`anix-ns-engine-card${active ? ' active' : ''}`}
                          onClick={() => selectEngine(prof.id)}
                          title={prof.resolved_path || prof.command}
                        >
                          <span
                            className="anix-ns-engine-badge"
                            style={{ color: brand.accent, background: brand.tint }}
                          >
                            {brand.monogram}
                          </span>
                          <span className="anix-ns-engine-copy">
                            <span className="anix-ns-engine-name">{prof.title}</span>
                            <span className="anix-ns-engine-sub">
                              ACP · {prof.id}
                              {cachedCount > 0 ? ` · ${cachedCount}` : ''}
                            </span>
                          </span>
                          <span className={`anix-ns-check${active ? ' is-on' : ''}`}>
                            {active && <Check size={11} strokeWidth={2.5} />}
                          </span>
                        </button>
                      );
                    }

                    if (prof.installable && !acpBridgeMissing) {
                      const isInstalling = installingId === prof.id;
                      return (
                        <div
                          key={prof.id}
                          className="anix-ns-engine-card is-uninstalled is-installable"
                          title={prof.install_command || prof.install_hint || undefined}
                        >
                          <span
                            className="anix-ns-engine-badge"
                            style={{ color: brand.accent, background: brand.tint }}
                          >
                            {brand.monogram}
                          </span>
                          <span className="anix-ns-engine-copy">
                            <span className="anix-ns-engine-name">{prof.title}</span>
                            <span className="anix-ns-engine-sub">
                              {t('new_session.not_installed')}
                            </span>
                          </span>
                          <button
                            type="button"
                            className="anix-ns-install-btn"
                            disabled={Boolean(installingId) || submitting || hostLoading}
                            onClick={() => void handleInstallProfile(prof)}
                            title={prof.install_command || prof.install_hint || undefined}
                          >
                            {isInstalling ? (
                              <>
                                <Loader2 size={12} className="anix-spin" />
                                <span>{t('new_session.installing_btn')}</span>
                              </>
                            ) : (
                              <>
                                <Download size={12} />
                                <span>{t('new_session.install_btn')}</span>
                              </>
                            )}
                          </button>
                        </div>
                      );
                    }

                    const isInspecting = guideProfileId === prof.id;
                    return (
                      <button
                        key={prof.id}
                        type="button"
                        disabled={acpBridgeMissing}
                        className={`anix-ns-engine-card is-uninstalled is-manual${isInspecting ? ' is-inspecting' : ''}`}
                        onClick={() => {
                          setInstallError(null);
                          setGuideProfileId((prev) => (prev === prof.id ? null : prof.id));
                        }}
                        title={prof.install_hint || prof.command}
                      >
                        <span
                          className="anix-ns-engine-badge"
                          style={{ color: brand.accent, background: brand.tint }}
                        >
                          {brand.monogram}
                        </span>
                        <span className="anix-ns-engine-copy">
                          <span className="anix-ns-engine-name">{prof.title}</span>
                          <span className="anix-ns-engine-sub">ACP · {prof.id}</span>
                        </span>
                        <span className="anix-ns-uninstalled-pill">
                          {t('new_session.not_installed')}
                        </span>
                      </button>
                    );
                  })}
                </div>

                {installError && (
                  <div className="anix-ns-install-guide is-error" role="alert">
                    <div className="anix-ns-install-guide-head">
                      <span className="anix-ns-install-guide-title">
                        <AlertCircle size={13} />
                        <span>{installError.message}</span>
                      </span>
                      <button
                        type="button"
                        className="anix-ns-input-clear"
                        onClick={() => setInstallError(null)}
                        aria-label={t('common.close')}
                      >
                        <X size={12} />
                      </button>
                    </div>
                    {installError.command && (
                      <p className="anix-ns-install-guide-hint">
                        {t('new_session.install_cmd_label')}: {installError.command}
                      </p>
                    )}
                    {installError.output && (
                      <pre className="anix-ns-install-log">{installError.output}</pre>
                    )}
                  </div>
                )}

                {!installError && guideProfile && (
                  <div className="anix-ns-install-guide">
                    <div className="anix-ns-install-guide-head">
                      <span className="anix-ns-install-guide-title">
                        <span>
                          {t('new_session.install_manual_title', {
                            engine: guideProfile.title,
                          })}
                        </span>
                      </span>
                      <span className="anix-ns-install-guide-actions">
                        {guideProfile.install_hint && (
                          <button
                            type="button"
                            className="anix-ns-link-btn"
                            onClick={() => handleCopyHint(guideProfile.install_hint || '')}
                          >
                            <Copy size={11} style={{ marginRight: 3, verticalAlign: '-1px' }} />
                            {copiedHint
                              ? t('new_session.copied_hint')
                              : t('new_session.copy_hint')}
                          </button>
                        )}
                        <button
                          type="button"
                          className="anix-ns-input-clear"
                          onClick={() => setGuideProfileId(null)}
                          aria-label={t('common.close')}
                        >
                          <X size={12} />
                        </button>
                      </span>
                    </div>
                    <p className="anix-ns-install-guide-hint">
                      {guideProfile.install_hint || guideProfile.command}
                    </p>
                  </div>
                )}

                <button
                  type="button"
                  className={`anix-ns-engine-card is-native-row${engine === 'native' ? ' active' : ''}`}
                  onClick={() => selectEngine('native')}
                >
                  <span
                    className="anix-ns-engine-badge"
                    style={{
                      color: KNOWN_ENGINE_BRAND.native.accent,
                      background: KNOWN_ENGINE_BRAND.native.tint,
                    }}
                  >
                    {KNOWN_ENGINE_BRAND.native.monogram}
                  </span>
                  <span className="anix-ns-engine-copy is-inline">
                    <span className="anix-ns-engine-name">Native Anix</span>
                    <span className="anix-ns-native-tag">{t('new_session.native_badge')}</span>
                    <span className="anix-ns-engine-sub">WAL · Fork · Worktrees</span>
                  </span>
                  <span className={`anix-ns-check${engine === 'native' ? ' is-on' : ''}`}>
                    {engine === 'native' && <Check size={11} strokeWidth={2.5} />}
                  </span>
                </button>
              </div>

              {/* Workspace Directory + 1-click Recent Workspace Chips */}
              <div className="anix-ns-section">
                <div className="anix-ns-label-row">
                  <label className="anix-ns-label" htmlFor="anix-ns-cwd">
                    {t('new_session.workspace_dir')}
                  </label>
                </div>
                <div className="anix-ns-input-wrap">
                  <Folder size={14} className="anix-ns-input-icon" />
                  <input
                    id="anix-ns-cwd"
                    type="text"
                    className="anix-ns-input"
                    value={cwd}
                    onChange={(e) => setCwd(e.target.value)}
                    placeholder={t('new_session.workspace_placeholder')}
                    spellCheck={false}
                  />
                  {cwd && (
                    <button
                      type="button"
                      className="anix-ns-input-clear"
                      onClick={() => setCwd('')}
                      aria-label={t('common.clear')}
                    >
                      <X size={12} />
                    </button>
                  )}
                </div>
                {workspaceQuickPicks.length > 1 && (
                  <div className="anix-ns-chips">
                    {workspaceQuickPicks.map((dir) => {
                      const isMatch =
                        cwd.trim().replace(/[\\/]+$/, '') ===
                        dir.trim().replace(/[\\/]+$/, '');
                      return (
                        <button
                          key={dir}
                          type="button"
                          className={`anix-ns-chip${isMatch ? ' active' : ''}`}
                          onClick={() => setCwd(dir)}
                          title={dir}
                        >
                          <Folder size={11} />
                          <span>{folderBaseName(dir, dir)}</span>
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>

              {/* Model Picker */}
              <div className="anix-ns-section">
                <div className="anix-ns-label-row">
                  <label className="anix-ns-label" htmlFor="anix-ns-model">
                    {t('new_session.model_optional')}
                  </label>
                  {engineModelChoices.length > 0 && (
                    <button
                      type="button"
                      className="anix-ns-link-btn"
                      onClick={() => {
                        setModel('');
                        setCustomModelMode((v) => !v);
                      }}
                    >
                      {customModelMode
                        ? t('new_session.model_list')
                        : t('new_session.model_custom')}
                    </button>
                  )}
                </div>

                {engineModelChoices.length > 0 && !customModelMode ? (
                  <div className="anix-ns-select-wrap">
                    <Cpu size={14} className="anix-ns-input-icon" />
                    <select
                      id="anix-ns-model"
                      className="anix-ns-select"
                      value={model}
                      onChange={(e) => setModel(e.target.value)}
                    >
                      <option value="">{t('new_session.model_auto')}</option>
                      {engineModelChoices.map((opt) => (
                        <option key={opt.id} value={opt.id}>
                          {opt.label}
                        </option>
                      ))}
                    </select>
                    <ChevronDown size={14} className="anix-ns-select-chevron" />
                  </div>
                ) : (
                  <div className="anix-ns-input-wrap">
                    <Cpu size={14} className="anix-ns-input-icon" />
                    <input
                      id="anix-ns-model"
                      type="text"
                      className="anix-ns-input"
                      value={model}
                      onChange={(e) => setModel(e.target.value)}
                      placeholder={
                        engine === 'native'
                          ? t('new_session.model_placeholder_native')
                          : t('new_session.model_placeholder_acp', { engine })
                      }
                      spellCheck={false}
                    />
                  </div>
                )}
              </div>

              {/* Approval Policy Segmented Control + Live Contextual Hint */}
              <div className="anix-ns-section">
                <div className="anix-ns-label-row">
                  <label className="anix-ns-label">{t('new_session.policy')}</label>
                </div>
                <div className="anix-ns-seg-track" role="radiogroup" aria-label={t('new_session.policy')}>
                  {policyChoices.map((p) => {
                    const active = policy === p;
                    const isTurbo = p === 'turbo';
                    return (
                      <button
                        key={p}
                        type="button"
                        role="radio"
                        aria-checked={active}
                        className={`anix-ns-seg-btn${active ? ' active' : ''}${isTurbo ? ' is-turbo' : ''}`}
                        onClick={() => setPolicy(p)}
                      >
                        {isTurbo && <Zap size={11} />}
                        <span>{policyLabel(p)}</span>
                      </button>
                    );
                  })}
                </div>
                <p className={`anix-ns-policy-hint${policy === 'turbo' ? ' is-warn' : ''}`}>
                  {policyHint(policy)}
                </p>
              </div>

              {/* Progressive Disclosure: Optional ACP Resume Session ID */}
              {engine !== 'native' && (
                <div className="anix-ns-disclosure">
                  <button
                    type="button"
                    className="anix-ns-disclosure-btn"
                    onClick={() => setShowResumeId((v) => !v)}
                    aria-expanded={showResumeId}
                  >
                    {showResumeId ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                    <span>{t('new_session.resume_toggle')}</span>
                  </button>
                  {showResumeId && (
                    <div className="anix-ns-input-wrap anix-ns-disclosure-body">
                      <input
                        type="text"
                        className="anix-ns-input"
                        value={resumeId}
                        onChange={(e) => setResumeId(e.target.value)}
                        placeholder={t('new_session.resume_placeholder')}
                        spellCheck={false}
                        autoFocus
                      />
                    </div>
                  )}
                </div>
              )}
            </>
          ) : (
            <div className="anix-ns-ext-wrap">
              <div className="anix-ns-ext-toolbar">
                <div className="anix-ns-input-wrap">
                  <Search size={14} className="anix-ns-input-icon" />
                  <input
                    type="text"
                    className="anix-ns-input is-sans"
                    placeholder={t('new_session.ext_search_placeholder')}
                    value={extQuery}
                    onChange={(e) => setExtQuery(e.target.value)}
                  />
                  {extQuery && (
                    <button
                      type="button"
                      className="anix-ns-input-clear"
                      onClick={() => setExtQuery('')}
                      aria-label={t('common.clear')}
                    >
                      <X size={12} />
                    </button>
                  )}
                  {!extLoading && (
                    <span className="anix-ns-count-badge">{filteredExternal.length}</span>
                  )}
                </div>

                <div className="anix-ns-ext-filters">
                  <div className="anix-ns-source-pills">
                    {extSourceOptions.map(([val, label]) => (
                      <button
                        key={val}
                        type="button"
                        className={`anix-ns-source-pill${extSource === val ? ' active' : ''}`}
                        onClick={() => setExtSource(val)}
                      >
                        {label}
                      </button>
                    ))}
                  </div>
                </div>
              </div>

              {extLoading ? (
                <div className="anix-ns-ext-state">
                  <Loader2 size={15} className="anix-spin" />
                  <span>{t('new_session.ext_loading')}</span>
                </div>
              ) : filteredExternal.length === 0 ? (
                <div className="anix-ns-ext-state">{t('new_session.ext_empty')}</div>
              ) : (
                <div className="anix-ns-ext-list">
                  {filteredExternal.map((ext) => {
                    const brand = getEngineBrand(ext.acp_profile);
                    return (
                      <button
                        key={`${ext.acp_profile}:${ext.id}`}
                        type="button"
                        className="anix-ns-ext-card"
                        disabled={submitting}
                        onClick={() => void handleLoadExternal(ext)}
                      >
                        <span
                          className="anix-ns-engine-badge is-sm"
                          style={{ color: brand.accent, background: brand.tint }}
                        >
                          {brand.monogram}
                        </span>
                        <span className="anix-ns-ext-main">
                          <span className="anix-ns-ext-row1">
                            <span className="anix-ns-ext-title">{ext.title || ext.id}</span>
                            <span className="anix-ns-ext-time">
                              {fmtRelativeTime(ext.updated_at)}
                            </span>
                          </span>
                          <span className="anix-ns-ext-row2">
                            {ext.cwd && (
                              <span className="anix-ns-ext-cwd" title={ext.cwd}>
                                <Folder size={11} />
                                <span>{shortPath(ext.cwd)}</span>
                              </span>
                            )}
                            {ext.model && (
                              <span className="anix-ns-ext-model">{ext.model}</span>
                            )}
                            {ext.message_count > 0 && (
                              <span className="anix-ns-ext-turns">
                                {t('new_session.ext_turns', { count: ext.message_count })}
                              </span>
                            )}
                          </span>
                        </span>
                        <ArrowUpRight size={14} className="anix-ns-ext-arrow" />
                      </button>
                    );
                  })}
                </div>
              )}
            </div>
          )}
        </div>

        {tab === 'new' && (
          <div className="anix-ns-footer">
            <span className="anix-ns-shortcut">{t('new_session.shortcut_hint')}</span>
            <div className="anix-ns-footer-actions">
              <button
                type="button"
                className="anix-btn-ghost"
                onClick={onClose}
                disabled={submitting}
              >
                {t('common.cancel')}
              </button>
              <button
                type="button"
                className="anix-btn-primary anix-ns-submit-btn"
                onClick={() => void handleSubmitNew()}
                disabled={submitting || hostLoading || Boolean(installingId) || !selectedEngineInstalled}
              >
                {submitting ? (
                  <>
                    <Loader2 size={14} className="anix-spin" />
                    <span>{t('new_session.creating')}</span>
                  </>
                ) : (
                  <>
                    <span>
                      {engine === 'native'
                        ? t('new_session.create_btn')
                        : t('new_session.start_engine_btn', { engine: selectedEngineTitle })}
                    </span>
                    <ArrowRight size={14} />
                  </>
                )}
              </button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
