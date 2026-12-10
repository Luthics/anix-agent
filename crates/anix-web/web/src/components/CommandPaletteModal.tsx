import { type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  Bell,
  Bot,
  Cpu,
  FileDiff,
  GitBranch,
  Laptop,
  Loader2,
  MessageSquare,
  Moon,
  Network,
  PanelLeft,
  Plus,
  RefreshCw,
  Rocket,
  Search,
  Server,
  Settings,
  ShieldCheck,
  Sparkles,
  Sun,
  X,
} from 'lucide-react';
import { fetchSessions } from '../api';
import type { ThemePref } from '../hooks/useTheme';
import { fmtRelativeTime } from '../lib/format';
import { isLightNode } from '../lib/lightNode';
import type { GlobalMeshNode, SessionListItem } from '../types';
import type { InspectorTab } from './Header';
import type { SettingsTab } from './SettingsModal';

export type PaletteScope = 'all' | 'attention' | 'sessions' | 'nodes' | 'actions';

interface CommandPaletteModalProps {
  open: boolean;
  onClose: () => void;
  activeView: 'chat' | 'hive';
  activeNodeId: string | null;
  activeSessionId: string | null;
  localNodeId: string | null;
  gateways: GlobalMeshNode[];
  currentSessions: SessionListItem[];
  unreadNotifications: number;
  themePref: ThemePref;
  supportsWalTree: boolean;
  onOpenSession: (hostNodeId: string | null, sessionId: string) => void;
  onSwitchNode: (nodeId: string | null) => void;
  onFocusNodeInHive: (nodeId: string) => void;
  onChangeView: (view: 'chat' | 'hive') => void;
  onOpenNewSession: () => void;
  onOpenExternalImport: () => void;
  onOpenSpawnModal: () => void;
  onOpenSettings: (nodeId: string | null, tab?: SettingsTab) => void;
  onOpenSecurity: () => void;
  onOpenNotifications: () => void;
  onToggleSidebar: () => void;
  onToggleInspector: (tab: InspectorTab) => void;
  onChangeTheme: (pref: ThemePref) => void;
}

interface IndexedSession {
  hostNodeId: string | null;
  nodeLabel: string;
  isLocal: boolean;
  session: SessionListItem;
}

interface PaletteItem {
  id: string;
  group: 'Attention' | 'Sessions' | 'Nodes' | 'Actions';
  title: string;
  subtitle: string;
  nodeTag?: string;
  badges?: Array<{ label: string; tone: 'error' | 'warn' | 'success' | 'neutral' | 'accent' }>;
  meta?: string;
  shortcut?: string;
  icon: ReactNode;
  scoreBoost: number;
  searchText: string;
  onSelect: () => void;
}

// Persisted in-memory cache across palette opens so reopening Cmd+K is instantaneous (0ms).
const remoteSessionCache: Record<string, SessionListItem[]> = {};

function cleanSessionTitle(raw: string): string {
  const stripped = raw.replace(/^\[acp:[^\]]+\]\s*/, '').trim();
  return stripped || 'New session';
}

function folderBaseName(path: string | undefined): string {
  if (!path) return '';
  const parts = path.replace(/[\\/]+$/, '').split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || path;
}

function isAttentionSession(s: SessionListItem): boolean {
  return Boolean(
    s.has_pending_approval || s.has_pending_elicitation || s.has_unread || s.is_busy,
  );
}

function attentionRank(s: SessionListItem): number {
  if (s.has_pending_approval) return 400;
  if (s.has_pending_elicitation) return 350;
  if (s.has_unread) return 250;
  if (s.is_busy) return 180;
  return 0;
}

/**
 * Multi-token match: every whitespace-separated token must match somewhere in `haystack`
 * (substring preferred, ordered character subsequence accepted as fallback).
 * Returns score >= 0 on match, or -1 if any token misses.
 */
function scoreMatch(queryTokens: string[], titleLower: string, searchLower: string): number {
  if (queryTokens.length === 0) return 100;
  let score = 0;
  for (const tok of queryTokens) {
    if (titleLower === tok) {
      score += 120;
    } else if (titleLower.startsWith(tok)) {
      score += 85;
    } else if (titleLower.includes(tok)) {
      score += 60;
    } else if (searchLower.includes(tok)) {
      score += 38;
    } else {
      // Ordered subsequence fallback (e.g. "flup" -> "fleet push upgrade")
      let qi = 0;
      let consecutive = 0;
      let maxConsecutive = 0;
      for (let i = 0; i < searchLower.length && qi < tok.length; i++) {
        if (searchLower[i] === tok[qi]) {
          qi++;
          consecutive++;
          if (consecutive > maxConsecutive) maxConsecutive = consecutive;
        } else {
          consecutive = 0;
        }
      }
      if (qi < tok.length) return -1;
      score += 12 + maxConsecutive * 4;
    }
  }
  return score;
}

const SCOPES: Array<{ id: PaletteScope; label: string; prefix?: string }> = [
  { id: 'all', label: 'All' },
  { id: 'attention', label: 'Attention', prefix: '!' },
  { id: 'sessions', label: 'Sessions' },
  { id: 'nodes', label: 'Nodes', prefix: '@' },
  { id: 'actions', label: 'Actions', prefix: '>' },
];

export function CommandPaletteModal({
  open,
  onClose,
  activeView,
  activeNodeId,
  activeSessionId,
  localNodeId,
  gateways,
  currentSessions,
  unreadNotifications,
  themePref,
  supportsWalTree,
  onOpenSession,
  onSwitchNode,
  onFocusNodeInHive,
  onChangeView,
  onOpenNewSession,
  onOpenExternalImport,
  onOpenSpawnModal,
  onOpenSettings,
  onOpenSecurity,
  onOpenNotifications,
  onToggleSidebar,
  onToggleInspector,
  onChangeTheme,
}: CommandPaletteModalProps) {
  const [rawQuery, setRawQuery] = useState('');
  const [manualScope, setManualScope] = useState<PaletteScope>('all');
  const [selectedIndex, setSelectedIndex] = useState(0);
  const [remoteByNode, setRemoteByNode] = useState<Record<string, SessionListItem[]>>(() => ({
    ...remoteSessionCache,
  }));
  const [syncProgress, setSyncProgress] = useState<{ done: number; total: number } | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);
  const fetchSeqRef = useRef(0);

  const localGatewayId = useMemo(
    () => gateways.find((g) => g.is_local)?.id ?? localNodeId ?? 'local',
    [gateways, localNodeId],
  );

  // Sync cross-node sessions across online workbench-capable gateways with bounded concurrency.
  const refreshRemoteSessions = useCallback(async () => {
    const seq = ++fetchSeqRef.current;
    const targets = gateways
      .filter((g) => g.online && g.workbench_available !== false && !isLightNode(g))
      .filter((g) => !((g.is_local && activeNodeId === null) || (!g.is_local && activeNodeId === g.id)))
      .slice(0, 24);

    if (targets.length === 0) {
      setSyncProgress(null);
      return;
    }

    setSyncProgress({ done: 0, total: targets.length });
    let completed = 0;
    let cursor = 0;
    const CONCURRENCY = 4;

    const worker = async () => {
      while (cursor < targets.length) {
        if (fetchSeqRef.current !== seq) return;
        const gw = targets[cursor++];
        try {
          const list = await fetchSessions(gw.is_local ? null : gw.id);
          if (fetchSeqRef.current !== seq) return;
          remoteSessionCache[gw.id] = list;
          setRemoteByNode((prev) => ({ ...prev, [gw.id]: list }));
        } catch {
          // Keep cached sessions on transient peer errors.
        } finally {
          completed++;
          if (fetchSeqRef.current === seq) {
            setSyncProgress({ done: completed, total: targets.length });
          }
        }
      }
    };

    await Promise.all(
      Array.from({ length: Math.min(CONCURRENCY, targets.length) }, () => worker()),
    );
    if (fetchSeqRef.current === seq) {
      setSyncProgress(null);
    }
  }, [gateways, activeNodeId]);

  useEffect(() => {
    if (!open) return;
    setRawQuery('');
    setManualScope('all');
    setSelectedIndex(0);
    setRemoteByNode({ ...remoteSessionCache });
    void refreshRemoteSessions();
    const raf = window.requestAnimationFrame(() => {
      inputRef.current?.focus();
    });
    return () => {
      window.cancelAnimationFrame(raf);
      fetchSeqRef.current++;
    };
  }, [open, refreshRemoteSessions]);

  // Parse optional keyboard scope prefix (`>`, `@`, `!`) cleanly.
  const { effectiveScope, queryText } = useMemo(() => {
    const trimmed = rawQuery.trimStart();
    if (trimmed.startsWith('>')) {
      return { effectiveScope: 'actions' as PaletteScope, queryText: trimmed.slice(1).trim() };
    }
    if (trimmed.startsWith('@')) {
      return { effectiveScope: 'nodes' as PaletteScope, queryText: trimmed.slice(1).trim() };
    }
    if (trimmed.startsWith('!')) {
      return { effectiveScope: 'attention' as PaletteScope, queryText: trimmed.slice(1).trim() };
    }
    return { effectiveScope: manualScope, queryText: trimmed.trim() };
  }, [rawQuery, manualScope]);

  const queryTokens = useMemo(
    () =>
      queryText
        .toLowerCase()
        .split(/\s+/)
        .filter(Boolean),
    [queryText],
  );

  // Merge live sessions from the attached node + cached/fresh sessions from all online Hive peers.
  const allIndexedSessions = useMemo<IndexedSession[]>(() => {
    const out: IndexedSession[] = [];
    const seenNodeIds = new Set<string>();
    const liveHostKey = activeNodeId ?? localGatewayId;
    const liveIsLocal = activeNodeId === null;

    // 1. Live currently-attached node sessions (freshest via WS)
    seenNodeIds.add(liveHostKey);
    for (const session of currentSessions) {
      out.push({
        hostNodeId: activeNodeId,
        nodeLabel: liveIsLocal ? `${localGatewayId}` : liveHostKey,
        isLocal: liveIsLocal,
        session,
      });
    }

    // 2. Other online workbench gateways
    for (const gw of gateways) {
      if (!gw.online || isLightNode(gw) || gw.workbench_available === false) continue;
      if (seenNodeIds.has(gw.id)) continue;
      seenNodeIds.add(gw.id);
      const list = remoteByNode[gw.id] ?? [];
      for (const session of list) {
        out.push({
          hostNodeId: gw.is_local ? null : gw.id,
          nodeLabel: gw.id,
          isLocal: Boolean(gw.is_local),
          session,
        });
      }
    }

    out.sort((a, b) => {
      const ar = attentionRank(a.session);
      const br = attentionRank(b.session);
      if (ar !== br) return br - ar;
      return b.session.updated_at.localeCompare(a.session.updated_at);
    });
    return out;
  }, [activeNodeId, localGatewayId, currentSessions, gateways, remoteByNode]);

  const attentionCount = useMemo(
    () => allIndexedSessions.filter((x) => isAttentionSession(x.session)).length,
    [allIndexedSessions],
  );

  const sessionCountByNode = useMemo(() => {
    const counts: Record<string, { total: number; active: number }> = {};
    for (const item of allIndexedSessions) {
      const key = item.nodeLabel;
      if (!counts[key]) counts[key] = { total: 0, active: 0 };
      counts[key].total++;
      if (isAttentionSession(item.session)) counts[key].active++;
    }
    return counts;
  }, [allIndexedSessions]);

  const runAndClose = useCallback(
    (fn: () => void) => {
      onClose();
      fn();
    },
    [onClose],
  );

  const items = useMemo<PaletteItem[]>(() => {
    const result: PaletteItem[] = [];
    const hasQuery = queryTokens.length > 0;

    // 1. Attention & Sessions
    const wantAttention = effectiveScope === 'all' || effectiveScope === 'attention';
    const wantSessions = effectiveScope === 'all' || effectiveScope === 'sessions';

    if (wantAttention || wantSessions) {
      const attentionList: PaletteItem[] = [];
      const regularList: PaletteItem[] = [];

      for (const idx of allIndexedSessions) {
        const s = idx.session;
        const title = cleanSessionTitle(s.title);
        const dir = folderBaseName(s.cwd);
        const isCurrent =
          idx.hostNodeId === activeNodeId && activeSessionId !== null && s.id === activeSessionId;
        const attn = isAttentionSession(s);

        const badges: PaletteItem['badges'] = [];
        if (s.has_pending_approval) {
          badges.push({ label: 'APPROVAL', tone: 'error' });
        }
        if (s.has_pending_elicitation) {
          badges.push({ label: 'INPUT', tone: 'warn' });
        }
        if (s.has_unread) {
          badges.push({ label: 'NEW', tone: 'accent' });
        }
        if (s.is_busy) {
          badges.push({ label: 'BUSY', tone: 'success' });
        }
        if (s.acp_profile) {
          badges.push({ label: `acp:${s.acp_profile}`, tone: 'neutral' });
        }
        if (s.parent_session_id) {
          badges.push({ label: s.worktree_branch ? `wt:${s.worktree_branch}` : 'sub', tone: 'neutral' });
        }
        if (isCurrent) {
          badges.push({ label: 'OPEN', tone: 'neutral' });
        }

        const searchParts = [
          title,
          idx.nodeLabel,
          idx.isLocal ? 'local this computer' : 'remote',
          s.id,
          s.cwd,
          dir,
          s.acp_profile ?? '',
          s.model ?? '',
          s.worktree_branch ?? '',
          s.delegated_by ?? '',
          s.has_pending_approval ? 'approval pending' : '',
          s.has_pending_elicitation ? 'question input pending' : '',
          s.has_unread ? 'unread new' : '',
          s.is_busy ? 'busy running active' : '',
        ];
        const searchLower = searchParts.join(' ').toLowerCase();
        const titleLower = title.toLowerCase();
        const matchScore = scoreMatch(queryTokens, titleLower, searchLower);
        if (matchScore < 0) continue;

        const subtitlePieces = [dir || s.cwd];
        if (s.model) subtitlePieces.push(s.model);
        if (s.delegated_by) subtitlePieces.push(`by ${s.delegated_by}`);

        const paletteItem: PaletteItem = {
          id: `sess:${idx.nodeLabel}:${s.id}`,
          group: attn && wantAttention ? 'Attention' : 'Sessions',
          title,
          subtitle: subtitlePieces.filter(Boolean).join(' · '),
          nodeTag: idx.isLocal ? `${idx.nodeLabel} (local)` : idx.nodeLabel,
          badges,
          meta: fmtRelativeTime(s.updated_at),
          icon: s.has_pending_approval ? (
            <AlertCircle size={15} className="dsh-cmdk-ico-error" />
          ) : s.parent_session_id ? (
            <GitBranch size={15} />
          ) : s.acp_profile ? (
            <Bot size={15} />
          ) : (
            <MessageSquare size={15} />
          ),
          scoreBoost: matchScore + (attn ? attentionRank(s) * 0.2 : 0) + (idx.isLocal ? 4 : 0),
          searchText: searchLower,
          onSelect: () => runAndClose(() => onOpenSession(idx.hostNodeId, s.id)),
        };

        if (attn && wantAttention) {
          attentionList.push(paletteItem);
        } else if (wantSessions) {
          regularList.push(paletteItem);
        }
      }

      if (hasQuery) {
        attentionList.sort((a, b) => b.scoreBoost - a.scoreBoost);
        regularList.sort((a, b) => b.scoreBoost - a.scoreBoost);
      }

      const attnLimit = effectiveScope === 'attention' ? 40 : hasQuery ? 12 : 6;
      const sessLimit = effectiveScope === 'sessions' ? 50 : hasQuery ? 16 : 8;
      result.push(...attentionList.slice(0, attnLimit));
      if (wantSessions) {
        result.push(...regularList.slice(0, sessLimit));
      }
    }

    // 2. Hive Nodes (Workbenches + Light/IoT nodes)
    if (effectiveScope === 'all' || effectiveScope === 'nodes') {
      const nodeItems: PaletteItem[] = [];
      const sortedGws = [...gateways].sort((a, b) => {
        if (a.is_local !== b.is_local) return a.is_local ? -1 : 1;
        if (a.online !== b.online) return a.online ? -1 : 1;
        return a.id.localeCompare(b.id);
      });

      for (const gw of sortedGws) {
        const light = isLightNode(gw);
        const counts = sessionCountByNode[gw.id];
        const userCaps = (gw.capabilities ?? []).filter(
          (c) =>
            !c.startsWith('ping.') &&
            !c.startsWith('describe.') &&
            !c.startsWith('tool.') &&
            !c.startsWith('spawn.') &&
            !c.startsWith('exec.') &&
            !c.startsWith('notify.'),
        );
        const searchLower = [
          gw.id,
          gw.is_local ? 'local this computer' : 'remote',
          gw.os ?? '',
          gw.arch ?? '',
          gw.endpoint ?? '',
          light ? 'iot light hardware esp32 sensor' : 'workbench host node',
          userCaps.join(' '),
          Object.entries(gw.labels ?? {})
            .map(([k, v]) => `${k}=${v}`)
            .join(' '),
        ]
          .join(' ')
          .toLowerCase();

        const matchScore = scoreMatch(queryTokens, gw.id.toLowerCase(), searchLower);
        if (matchScore < 0) continue;

        const badges: PaletteItem['badges'] = [];
        if (gw.is_local) badges.push({ label: 'LOCAL', tone: 'neutral' });
        if (light) badges.push({ label: 'IoT', tone: 'accent' });
        if (!gw.online) {
          badges.push({ label: 'OFFLINE', tone: 'error' });
        } else if (counts && counts.active > 0) {
          badges.push({ label: `${counts.active} active`, tone: 'success' });
        }

        const subParts: string[] = [];
        if (gw.os || gw.arch) subParts.push(`${gw.os || '?'}/${gw.arch || '?'}`);
        if (counts && counts.total > 0) subParts.push(`${counts.total} sessions`);
        if (userCaps.length > 0) subParts.push(userCaps.slice(0, 4).join(', '));
        else if (gw.endpoint) subParts.push(gw.endpoint);

        nodeItems.push({
          id: `node:${gw.id}`,
          group: 'Nodes',
          title: gw.id,
          subtitle: subParts.join(' · ') || 'Hive node',
          badges,
          meta: light ? 'IoT console' : 'Open node',
          icon: light ? (
            <Cpu size={15} className="dsh-cmdk-ico-accent" />
          ) : gw.is_local ? (
            <Laptop size={15} />
          ) : (
            <Server size={15} />
          ),
          scoreBoost: matchScore + (gw.online ? 18 : -10),
          searchText: searchLower,
          onSelect: () =>
            runAndClose(() => {
              if (gw.online || light || gw.is_local) {
                onSwitchNode(gw.is_local ? null : gw.id);
              } else {
                onFocusNodeInHive(gw.id);
              }
            }),
        });
      }

      if (hasQuery) {
        nodeItems.sort((a, b) => b.scoreBoost - a.scoreBoost);
      }
      result.push(...nodeItems.slice(0, effectiveScope === 'nodes' ? 40 : hasQuery ? 10 : 8));
    }

    // 3. Quick Actions
    if (effectiveScope === 'all' || effectiveScope === 'actions') {
      const nextTheme: ThemePref = themePref === 'dark' ? 'light' : 'dark';
      const rawActions: Array<Omit<PaletteItem, 'scoreBoost' | 'group'>> = [
        {
          id: 'act:new-session',
          title: 'New Agent Session',
          subtitle: 'Create a native Anix or ACP session on the active node',
          icon: <Plus size={15} />,
          searchText: 'new session create chat agent acp claude codex agy',
          onSelect: () => runAndClose(onOpenNewSession),
        },
        {
          id: 'act:import-external',
          title: 'Import External Session (Antigravity / Claude / Codex)',
          subtitle: 'Browse and import external IDE or CLI sessions',
          icon: <Sparkles size={15} />,
          searchText: 'import external session antigravity desktop claude codex resume',
          onSelect: () => runAndClose(onOpenExternalImport),
        },
        {
          id: 'act:fleet-upgrade',
          title: 'Fleet Push Upgrade & Version Matrix',
          subtitle: 'Inspect all node versions, config sync rev, and push release archives',
          icon: <Rocket size={15} />,
          searchText: 'fleet upgrade push release version matrix cluster config sync update',
          onSelect: () => runAndClose(() => onOpenSettings(activeNodeId, 'cluster')),
        },
        {
          id: 'act:toggle-view',
          title: activeView === 'hive' ? 'Switch to Chat Workbench' : 'Switch to Hive Topology Canvas',
          subtitle: activeView === 'hive' ? 'Return to active agent conversation' : 'View all Hive nodes, routes, and orbiting agents',
          shortcut: activeView === 'hive' ? '⌘1' : '⌘2',
          icon: activeView === 'hive' ? <MessageSquare size={15} /> : <Network size={15} />,
          searchText: 'hive topology canvas mesh map chat view switch',
          onSelect: () => runAndClose(() => onChangeView(activeView === 'hive' ? 'chat' : 'hive')),
        },
        {
          id: 'act:spawn-agent',
          title: 'Spawn Hive Agent',
          subtitle: 'Launch a new agent process on a spawner-enabled Hive host',
          icon: <Bot size={15} />,
          searchText: 'spawn remote hive agent deploy launch',
          onSelect: () => runAndClose(onOpenSpawnModal),
        },
        {
          id: 'act:settings',
          title: 'Node & Cluster Settings',
          subtitle: 'Configure providers, Anix kernel, agent preferences, and Hive network',
          icon: <Settings size={15} />,
          searchText: 'settings config providers models anix agent hive toml',
          onSelect: () => runAndClose(() => onOpenSettings(activeNodeId, 'providers')),
        },
        {
          id: 'act:security',
          title: 'Cluster Security, Certs & Pairing',
          subtitle: 'Manage invites, node certificates, ACL policy, and browser sessions',
          icon: <ShieldCheck size={15} />,
          searchText: 'security certs invite acl revoke pairing token browser sessions',
          onSelect: () => runAndClose(onOpenSecurity),
        },
        {
          id: 'act:notifications',
          title: 'Hive Reports & Notifications',
          subtitle:
            unreadNotifications > 0
              ? `${unreadNotifications} unread report(s) waiting`
              : 'Review cross-node reports and notifications',
          badges:
            unreadNotifications > 0
              ? [{ label: `${unreadNotifications} unread`, tone: 'error' }]
              : undefined,
          icon: <Bell size={15} />,
          searchText: 'notifications inbox reports alerts bell unread',
          onSelect: () => runAndClose(onOpenNotifications),
        },
        {
          id: 'act:inspector-diff',
          title: 'Toggle Git Diff Inspector',
          subtitle: 'Inspect uncommitted working tree changes for the active session',
          shortcut: '⌘J',
          icon: <FileDiff size={15} />,
          searchText: 'git diff inspector changes panel',
          onSelect: () =>
            runAndClose(() => {
              onChangeView('chat');
              onToggleInspector('diff');
            }),
        },
        ...(supportsWalTree
          ? [
              {
                id: 'act:inspector-tree',
                title: 'Toggle WAL DAG Tree',
                subtitle: 'Inspect conversation branches, fork, or rewind',
                icon: <GitBranch size={15} />,
                searchText: 'wal dag tree branch fork rewind history',
                onSelect: () =>
                  runAndClose(() => {
                    onChangeView('chat');
                    onToggleInspector('tree');
                  }),
              },
            ]
          : []),
        {
          id: 'act:sidebar',
          title: 'Toggle Sidebar',
          subtitle: 'Collapse or expand the left navigation sidebar',
          shortcut: '⌘B',
          icon: <PanelLeft size={15} />,
          searchText: 'sidebar toggle collapse expand layout',
          onSelect: () => runAndClose(onToggleSidebar),
        },
        {
          id: 'act:theme',
          title: `Switch Theme to ${nextTheme === 'dark' ? 'Dark' : 'Light'} Mode`,
          subtitle: `Current preference: ${themePref}`,
          icon: nextTheme === 'dark' ? <Moon size={15} /> : <Sun size={15} />,
          searchText: 'theme dark light appearance mode color',
          onSelect: () => runAndClose(() => onChangeTheme(nextTheme)),
        },
      ];

      const actionItems: PaletteItem[] = [];
      for (const act of rawActions) {
        const matchScore = scoreMatch(queryTokens, act.title.toLowerCase(), act.searchText);
        if (matchScore < 0) continue;
        actionItems.push({
          ...act,
          group: 'Actions',
          scoreBoost: matchScore,
        });
      }
      if (hasQuery) {
        actionItems.sort((a, b) => b.scoreBoost - a.scoreBoost);
      }
      result.push(...actionItems.slice(0, effectiveScope === 'actions' ? 20 : hasQuery ? 8 : 6));
    }

    return result;
  }, [
    queryTokens,
    effectiveScope,
    allIndexedSessions,
    activeNodeId,
    activeSessionId,
    gateways,
    sessionCountByNode,
    themePref,
    activeView,
    unreadNotifications,
    supportsWalTree,
    runAndClose,
    onOpenSession,
    onSwitchNode,
    onFocusNodeInHive,
    onOpenNewSession,
    onOpenExternalImport,
    onOpenSettings,
    onChangeView,
    onOpenSpawnModal,
    onOpenSecurity,
    onOpenNotifications,
    onToggleInspector,
    onToggleSidebar,
    onChangeTheme,
  ]);

  // Keep selected index clamped whenever filtered results change.
  useEffect(() => {
    setSelectedIndex((prev) => {
      if (items.length === 0) return 0;
      return Math.min(prev, items.length - 1);
    });
  }, [items.length]);

  useEffect(() => {
    setSelectedIndex(0);
  }, [rawQuery, manualScope]);

  // Smoothly scroll highlighted item into view when navigating with keyboard.
  useEffect(() => {
    if (!open || !listRef.current) return;
    const activeEl = listRef.current.querySelector<HTMLElement>(
      `[data-cmdk-idx="${selectedIndex}"]`,
    );
    activeEl?.scrollIntoView({ block: 'nearest' });
  }, [open, selectedIndex]);

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === 'Escape') {
      e.preventDefault();
      onClose();
      return;
    }
    if (e.key === 'ArrowDown' || (e.ctrlKey && e.key.toLowerCase() === 'n')) {
      e.preventDefault();
      if (items.length > 0) setSelectedIndex((i) => (i + 1) % items.length);
      return;
    }
    if (e.key === 'ArrowUp' || (e.ctrlKey && e.key.toLowerCase() === 'p')) {
      e.preventDefault();
      if (items.length > 0) setSelectedIndex((i) => (i - 1 + items.length) % items.length);
      return;
    }
    if (e.key === 'Tab') {
      e.preventDefault();
      const idx = SCOPES.findIndex((s) => s.id === effectiveScope);
      const nextIdx = (idx + (e.shiftKey ? -1 : 1) + SCOPES.length) % SCOPES.length;
      setManualScope(SCOPES[nextIdx].id);
      // Clear leading prefix char if user manually tabbed to another scope.
      if (/^[>@!]/.test(rawQuery.trimStart())) {
        setRawQuery(rawQuery.trimStart().slice(1).trimStart());
      }
      return;
    }
    if (e.key === 'Enter' && items[selectedIndex]) {
      e.preventDefault();
      items[selectedIndex].onSelect();
    }
  };

  if (!open) return null;

  // Group flat list sequentially for section headers while preserving flat keyboard index.
  const renderedRows: Array<
    | { kind: 'header'; label: string }
    | { kind: 'item'; item: PaletteItem; flatIndex: number }
  > = [];
  let lastGroup: string | null = null;
  items.forEach((item, flatIndex) => {
    if (item.group !== lastGroup) {
      renderedRows.push({ kind: 'header', label: item.group });
      lastGroup = item.group;
    }
    renderedRows.push({ kind: 'item', item, flatIndex });
  });

  const onlineNodeCount = gateways.filter((g) => g.online).length;

  return (
    <div
      className="dsh-modal-backdrop dsh-cmdk-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Global Command Palette"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
      onKeyDown={handleKeyDown}
    >
      <div className="dsh-cmdk-card">
        {/* Search Bar */}
        <div className="dsh-cmdk-input-row">
          <Search size={16} className="dsh-cmdk-search-ico" />
          <input
            ref={inputRef}
            className="dsh-cmdk-input"
            type="text"
            value={rawQuery}
            onChange={(e) => setRawQuery(e.target.value)}
            placeholder="Jump to any session, node, capability, or action… (! attention, @ nodes, > actions)"
            autoComplete="off"
            spellCheck={false}
          />
          {syncProgress ? (
            <span className="dsh-cmdk-sync-pill" title="Syncing remote Hive node sessions">
              <Loader2 size={12} className="dsh-spin" />
              {syncProgress.done}/{syncProgress.total}
            </span>
          ) : (
            <button
              type="button"
              className="dsh-icon-btn"
              title="Refresh sessions across all online Hive nodes"
              onClick={() => void refreshRemoteSessions()}
            >
              <RefreshCw size={13} />
            </button>
          )}
          <button type="button" className="dsh-icon-btn" title="Close (Esc)" onClick={onClose}>
            <X size={15} />
          </button>
        </div>

        {/* Scope Filter Pills */}
        <div className="dsh-cmdk-scopes">
          {SCOPES.map((sc) => {
            const active = effectiveScope === sc.id;
            return (
              <button
                key={sc.id}
                type="button"
                className={`dsh-cmdk-scope-pill${active ? ' active' : ''}`}
                onClick={() => {
                  setManualScope(sc.id);
                  if (/^[>@!]/.test(rawQuery.trimStart())) {
                    setRawQuery(rawQuery.trimStart().slice(1).trimStart());
                  }
                  inputRef.current?.focus();
                }}
              >
                <span>{sc.label}</span>
                {sc.id === 'attention' && attentionCount > 0 && (
                  <span className="dsh-cmdk-scope-count">{attentionCount}</span>
                )}
                {sc.prefix && <kbd className="dsh-cmdk-prefix-kbd">{sc.prefix}</kbd>}
              </button>
            );
          })}
          <span className="dsh-cmdk-stats">
            {onlineNodeCount} online · {allIndexedSessions.length} sessions
          </span>
        </div>

        {/* Results List */}
        <div className="dsh-cmdk-list" ref={listRef} role="listbox">
          {renderedRows.length === 0 ? (
            <div className="dsh-cmdk-empty">
              {effectiveScope === 'attention' && !queryText
                ? 'All clear — no agents awaiting approval, unread, or busy across online nodes.'
                : `No matches for "${queryText || rawQuery}".`}
            </div>
          ) : (
            renderedRows.map((row) => {
              if (row.kind === 'header') {
                return (
                  <div key={`hdr:${row.label}`} className="dsh-cmdk-group-hdr">
                    {row.label}
                  </div>
                );
              }
              const { item, flatIndex } = row;
              const isSelected = flatIndex === selectedIndex;
              return (
                <button
                  key={item.id}
                  type="button"
                  role="option"
                  aria-selected={isSelected}
                  data-cmdk-idx={flatIndex}
                  className={`dsh-cmdk-item${isSelected ? ' selected' : ''}`}
                  onMouseEnter={() => setSelectedIndex(flatIndex)}
                  onClick={item.onSelect}
                >
                  <span className="dsh-cmdk-item-ico">{item.icon}</span>
                  <div className="dsh-cmdk-item-main">
                    <div className="dsh-cmdk-item-top">
                      <span className="dsh-cmdk-item-title">{item.title}</span>
                      {item.nodeTag && <span className="dsh-cmdk-node-tag">{item.nodeTag}</span>}
                      {item.badges?.map((b, bi) => (
                        <span key={`${b.label}-${bi}`} className={`dsh-cmdk-badge ${b.tone}`}>
                          {b.label}
                        </span>
                      ))}
                    </div>
                    {item.subtitle && <div className="dsh-cmdk-item-sub">{item.subtitle}</div>}
                  </div>
                  <div className="dsh-cmdk-item-right">
                    {item.meta && <span className="dsh-cmdk-item-meta">{item.meta}</span>}
                    {item.shortcut && <kbd className="dsh-cmdk-kbd">{item.shortcut}</kbd>}
                  </div>
                </button>
              );
            })
          )}
        </div>

        {/* Footer Hints */}
        <div className="dsh-cmdk-footer">
          <span>
            <kbd className="dsh-cmdk-kbd">↑↓</kbd> Navigate
          </span>
          <span>
            <kbd className="dsh-cmdk-kbd">↵</kbd> Open
          </span>
          <span>
            <kbd className="dsh-cmdk-kbd">Tab</kbd> Scope
          </span>
          <span>
            <kbd className="dsh-cmdk-kbd">Esc</kbd> Close
          </span>
        </div>
      </div>
    </div>
  );
}
