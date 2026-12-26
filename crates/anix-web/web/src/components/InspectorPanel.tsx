import { useCallback, useEffect, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import {
  Activity,
  ChevronDown,
  ChevronRight,
  FileDiff,
  GitBranch,
  GitFork,
  Loader2,
  Network,
  Plus,
  RefreshCw,
  RotateCcw,
  Send,
  Wrench,
  X,
} from 'lucide-react';
import { fetchContext, fetchDiff, fetchHiveStatus, fetchWalTree, sendHiveMessage } from '../api';
import { fmtTokens } from '../lib/format';
import type {
  ContextBreakdownDto,
  DiffResponse,
  GlobalMeshNode,
  HiveStatusResponse,
  SessionListItem,
  SessionSnapshot,
  WalTreeNodeDto,
  WalTreeResponse,
} from '../types';
import { useNodeDescribe } from '../hooks/useNodeDescribe';
import { DeviceToolCards } from './DeviceToolCards';
import type { InspectorTab } from './Header';

interface InspectorPanelProps {
  toolsNode?: GlobalMeshNode;
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
  tab: InspectorTab | null;
  width: number;
  isMobile: boolean;
  onResize: (nextWidth: number) => void;
  onChangeTab: (tab: InspectorTab) => void;
  onClose: () => void;
  snapshot: SessionSnapshot | null;
  sessions?: SessionListItem[];
  onSelectSession?: (id: string) => void;
  onRewindLeaf: (leafId: number) => void;
  onForkLeaf: (leafId?: number) => void;
  onSpawnWorker: (prompt: string, worktree: boolean, fork: boolean) => void;
  onOpenFullHive?: () => void;
}

const LANE_COLORS = [
  'var(--anix-static-accent-500)',
  'var(--anix-static-violet-400)',
  'var(--anix-static-green-400)',
  'var(--anix-static-amber-400)',
  'var(--anix-static-red-400)',
  'var(--anix-static-blue-450)',
];

function DeviceTools({ node, onToast }: {
  node: GlobalMeshNode;
  onToast: InspectorPanelProps['onToast'];
}) {
  const { response, error, loading } = useNodeDescribe(node.id, node.online, true);
  const actions = response?.schema.actions ?? [];
  return (
    <div className="anix-light-insp-body">
      <div className="anix-light-insp-meta">
        {[node.id, response?.schema.os || node.os, response?.schema.runtime].filter(Boolean).join(' · ')}
      </div>
      {!node.online ? (
        <div className="anix-hive-muted">Device offline</div>
      ) : loading ? (
        <Loader2 size={16} className="anix-spin" />
      ) : actions.length ? (
        <DeviceToolCards nodeId={node.id} actions={actions} device online onToast={onToast} />
      ) : (
        <div className="anix-hive-muted">
          {error || response?.describe_error || 'No tools advertised. Refresh to retry.'}
        </div>
      )}
    </div>
  );
}

export function InspectorPanel({
  toolsNode,
  onToast,
  tab,
  width,
  isMobile,
  onResize,
  onChangeTab,
  onClose,
  snapshot,
  sessions = [],
  onSelectSession,
  onRewindLeaf,
  onForkLeaf,
  onSpawnWorker,
  onOpenFullHive,
}: InspectorPanelProps) {
  const [toolsRevision, setToolsRevision] = useState(0);
  const [dragging, setDragging] = useState(false);

  const [tree, setTree] = useState<WalTreeResponse | null>(null);
  const [treeLoading, setTreeLoading] = useState(false);
  const [selectedNode, setSelectedNode] = useState<WalTreeNodeDto | null>(null);
  const treeScrollRef = useRef<HTMLDivElement | null>(null);

  const [diff, setDiff] = useState<DiffResponse | null>(null);
  const [diffLoading, setDiffLoading] = useState(false);
  const [openDiffFiles, setOpenDiffFiles] = useState<Record<string, boolean>>({});

  const [ctxInfo, setCtxInfo] = useState<ContextBreakdownDto | null>(null);
  const [ctxLoading, setCtxLoading] = useState(false);
  const [spawnPrompt, setSpawnPrompt] = useState('');
  const [spawnWorktree, setSpawnWorktree] = useState(true);
  const [spawnFork, setSpawnFork] = useState(false);

  const [hiveStatus, setHiveStatus] = useState<HiveStatusResponse | null>(null);
  const [hiveLoading, setHiveLoading] = useState(false);
  const [hiveTarget, setHiveTarget] = useState('');
  const [hiveMessage, setHiveMessage] = useState('');
  const [hiveSending, setHiveSending] = useState(false);
  const [hiveResult, setHiveResult] = useState<string | null>(null);

  const sessionId = snapshot?.session_id ?? null;
  const focusedWorker = snapshot?.focused_worker ?? null;

  const loadTree = useCallback(() => {
    if (!sessionId) return;
    setTreeLoading(true);
    setTree(null);
    setSelectedNode(null);
    fetchWalTree(sessionId, 250)
      .then((res) => {
        setTree(res);
        setSelectedNode(null);
      })
      .catch(() => {})
      .finally(() => setTreeLoading(false));
  }, [sessionId, focusedWorker]);

  const loadDiff = useCallback(() => {
    if (!sessionId) return;
    setDiffLoading(true);
    fetchDiff(sessionId)
      .then((res) => {
        setDiff(res);
        const initOpen: Record<string, boolean> = {};
        res.files.slice(0, 6).forEach((f) => {
          initOpen[f.path] = true;
        });
        setOpenDiffFiles(initOpen);
      })
      .catch(() => {})
      .finally(() => setDiffLoading(false));
  }, [sessionId]);

  const loadContext = useCallback(() => {
    if (!sessionId) return;
    setCtxLoading(true);
    fetchContext(sessionId)
      .then((res) => setCtxInfo(res))
      .catch(() => {})
      .finally(() => setCtxLoading(false));
  }, [sessionId]);

  const loadHive = useCallback(() => {
    setHiveLoading(true);
    fetchHiveStatus()
      .then((res) => setHiveStatus(res))
      .catch(() => {})
      .finally(() => setHiveLoading(false));
  }, []);

  useEffect(() => {
    if (!tab) return;
    if (tab === 'hive') {
      loadHive();
      return;
    }
    if (!sessionId) return;
    if (tab === 'tree') loadTree();
    else if (tab === 'diff') loadDiff();
    else if (tab === 'info') loadContext();
  }, [tab, sessionId, focusedWorker, loadTree, loadDiff, loadContext, loadHive]);

  const nodes = tree?.nodes ?? [];
  const treeVirtualizer = useVirtualizer({
    count: nodes.length,
    getScrollElement: () => treeScrollRef.current,
    estimateSize: () => 30,
    overscan: 12,
    getItemKey: (i) => nodes[i]?.id ?? i,
  });

  useEffect(() => {
    if (!dragging) return;
    const onMove = (e: MouseEvent) => {
      const next = Math.min(720, Math.max(300, window.innerWidth - e.clientX));
      onResize(next);
    };
    const onUp = () => setDragging(false);
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
    return () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
    };
  }, [dragging, onResize]);

  if (!tab) return null;

  const refreshCurrent = () => {
    if (tab === 'tree') loadTree();
    else if (tab === 'diff') loadDiff();
    else if (tab === 'hive') loadHive();
    else if (tab === 'device') setToolsRevision(n => n + 1);
    else loadContext();
  };

  return (
    <>
      {isMobile ? (
        <div className="anix-mobile-backdrop" onClick={onClose} aria-hidden="true" />
      ) : (
        <div
          className={`anix-right-sash${dragging ? ' dragging' : ''}`}
          onMouseDown={() => setDragging(true)}
        />
      )}
      <aside
        className={`anix-right-panel${isMobile ? ' mobile-sheet' : ''}`}
        style={isMobile ? undefined : { width }}
      >
        {isMobile && (
          <div className="anix-sheet-handle-row" onClick={onClose}>
            <span className="anix-sheet-handle" />
          </div>
        )}
        <div className={`anix-dock-strip${toolsNode ? ' with-tools' : ''}`}>
          <div className="anix-dock-tabs">
            {toolsNode && (
              <button
                type="button"
                className={`anix-dock-tab${tab === 'device' ? ' active' : ''}`}
                onClick={() => onChangeTab('device')}
              >
                <Wrench size={13} />
                <span>Device Tools</span>
              </button>
            )}
            {snapshot?.capabilities.supports_wal_tree && (
              <button
                type="button"
                className={`anix-dock-tab${tab === 'tree' ? ' active' : ''}`}
                onClick={() => onChangeTab('tree')}
              >
                <GitBranch size={13} />
                <span>Tree</span>
              </button>
            )}
            <button
              type="button"
              className={`anix-dock-tab${tab === 'diff' ? ' active' : ''}`}
              onClick={() => onChangeTab('diff')}
            >
              <FileDiff size={13} />
              <span>Diff</span>
            </button>
            <button
              type="button"
              className={`anix-dock-tab${tab === 'info' ? ' active' : ''}`}
              onClick={() => onChangeTab('info')}
            >
              <Activity size={13} />
              <span>Info</span>
            </button>
            <button
              type="button"
              className={`anix-dock-tab${tab === 'hive' ? ' active' : ''}`}
              onClick={() => onChangeTab('hive')}
            >
              <Network size={13} />
              <span>Hive</span>
            </button>
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 2 }}>
            <button type="button" className="anix-icon-btn" title="Refresh" onClick={refreshCurrent}>
              <RefreshCw size={14} />
            </button>
            <button type="button" className="anix-icon-btn" title="Close panel" onClick={onClose}>
              <X size={15} />
            </button>
          </div>
        </div>

        <div style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
          {tab === 'device' && toolsNode && (
            <DeviceTools key={`${toolsNode.id}:${toolsRevision}`} node={toolsNode} onToast={onToast} />
          )}
          {tab === 'tree' && (
            <>
              {treeLoading ? (
                <div style={{ padding: 28, textAlign: 'center', color: 'var(--anix-alias-label-tertiary)' }}>
                  <Loader2 size={16} className="anix-spin" />
                </div>
              ) : !tree || !tree.supported ? (
                <div style={{ padding: 20, fontSize: 13, color: 'var(--anix-alias-label-tertiary)' }}>
                  WAL DAG tree is available on native Anix sessions.
                </div>
              ) : nodes.length === 0 ? (
                <div style={{ padding: 20, fontSize: 13, color: 'var(--anix-alias-label-tertiary)' }}>
                  No WAL nodes recorded yet.
                </div>
              ) : (
                <>
                  <div
                    style={{
                      padding: '8px 14px',
                      fontSize: 12,
                      color: 'var(--anix-alias-label-tertiary)',
                      borderBottom: '0.5px solid var(--anix-alias-border-l2)',
                      display: 'flex',
                      justifyContent: 'space-between',
                    }}
                  >
                    <span>
                      {nodes.length} / {tree.total_nodes} nodes · {tree.branch_count} branch
                      {tree.branch_count === 1 ? '' : 'es'}
                    </span>
                    {tree.active_leaf != null && (
                      <span style={{ fontFamily: 'var(--anix-font-family-code)' }}>
                        HEAD #{tree.active_leaf}
                      </span>
                    )}
                  </div>

                  <div ref={treeScrollRef} style={{ flex: 1, overflowY: 'auto', padding: '6px 8px' }}>
                    <div
                      style={{
                        height: treeVirtualizer.getTotalSize(),
                        width: '100%',
                        position: 'relative',
                      }}
                    >
                      {treeVirtualizer.getVirtualItems().map((vRow) => {
                        const n = nodes[vRow.index];
                        const color = LANE_COLORS[n.lane % LANE_COLORS.length];
                        const laneX = 8 + Math.min(n.lane, 5) * 12;
                        const isSel = selectedNode?.id === n.id;
                        return (
                          <div
                            key={vRow.key}
                            onClick={() => setSelectedNode(n)}
                            style={{
                              position: 'absolute',
                              top: 0,
                              left: 0,
                              width: '100%',
                              height: 30,
                              transform: `translateY(${vRow.start}px)`,
                              display: 'flex',
                              alignItems: 'center',
                              gap: 8,
                              padding: '0 8px',
                              borderRadius: 'var(--anix-radius-sm)',
                              cursor: 'pointer',
                              fontSize: 12.5,
                              background: isSel
                                ? 'var(--anix-alias-interactive-bg-active)'
                                : 'transparent',
                              color: isSel
                                ? 'var(--anix-alias-label-primary)'
                                : 'var(--anix-alias-label-secondary)',
                              opacity: n.on_active_lineage ? 1 : 0.6,
                            }}
                          >
                            <svg
                              width={Math.min(n.lane, 5) * 12 + 18}
                              height={30}
                              style={{ flexShrink: 0 }}
                            >
                              <line
                                x1={laneX}
                                y1={0}
                                x2={laneX}
                                y2={30}
                                stroke={color}
                                strokeWidth={n.on_active_lineage ? 2 : 1.2}
                                strokeOpacity={n.on_active_lineage ? 0.85 : 0.4}
                              />
                              <circle
                                cx={laneX}
                                cy={15}
                                r={n.is_head ? 4.5 : n.is_branch_point ? 3.8 : 2.8}
                                fill={n.is_head ? color : 'var(--anix-alias-bg-base)'}
                                stroke={color}
                                strokeWidth={1.8}
                              />
                            </svg>
                            <span
                              style={{
                                fontFamily: 'var(--anix-font-family-code)',
                                fontSize: 11,
                                color: 'var(--anix-alias-label-tertiary)',
                                flexShrink: 0,
                              }}
                            >
                              #{n.id}
                            </span>
                            <span
                              style={{
                                overflow: 'hidden',
                                textOverflow: 'ellipsis',
                                whiteSpace: 'nowrap',
                                flex: 1,
                              }}
                            >
                              {n.preview || n.kind}
                            </span>
                          </div>
                        );
                      })}
                    </div>
                  </div>

                  {selectedNode && (
                    <div
                      style={{
                        borderTop: '0.5px solid var(--anix-alias-border-l3)',
                        padding: '12px 14px',
                        background: 'var(--anix-alias-markdown-code-block)',
                        maxHeight: 220,
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 8,
                      }}
                    >
                      <div
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: 8,
                        }}
                      >
                        <span
                          style={{
                            fontFamily: 'var(--anix-font-family-code)',
                            fontSize: 12,
                            fontWeight: 500,
                          }}
                        >
                          Node #{selectedNode.id} · {selectedNode.kind}
                        </span>
                        <div style={{ display: 'flex', gap: 6 }}>
                          {snapshot?.capabilities.supports_rewind && (
                            <button
                              type="button"
                              className="anix-btn-ghost"
                              style={{ height: 26, fontSize: 12, padding: '0 8px' }}
                              onClick={() => onRewindLeaf(selectedNode.id)}
                            >
                              <RotateCcw size={12} />
                              <span>Rewind</span>
                            </button>
                          )}
                          {snapshot?.capabilities.supports_fork && (
                            <button
                              type="button"
                              className="anix-btn-ghost"
                              style={{ height: 26, fontSize: 12, padding: '0 8px' }}
                              onClick={() => onForkLeaf(selectedNode.id)}
                            >
                              <GitFork size={12} />
                              <span>Fork</span>
                            </button>
                          )}
                        </div>
                      </div>
                      <pre
                        style={{
                          margin: 0,
                          flex: 1,
                          overflowY: 'auto',
                          fontFamily: 'var(--anix-font-family-code)',
                          fontSize: 11.5,
                          lineHeight: '18px',
                          whiteSpace: 'pre-wrap',
                          wordBreak: 'break-word',
                          color: 'var(--anix-alias-label-secondary)',
                        }}
                      >
                        {selectedNode.full_text || selectedNode.preview}
                      </pre>
                    </div>
                  )}
                </>
              )}
            </>
          )}

          {tab === 'diff' && (
            <div style={{ flex: 1, overflowY: 'auto', padding: 12 }}>
              {diffLoading ? (
                <div style={{ padding: 28, textAlign: 'center', color: 'var(--anix-alias-label-tertiary)' }}>
                  <Loader2 size={16} className="anix-spin" />
                </div>
              ) : !diff || !diff.is_git_repo ? (
                <div style={{ fontSize: 13, color: 'var(--anix-alias-label-tertiary)' }}>
                  Not a Git repository.
                </div>
              ) : diff.files.length === 0 ? (
                <div style={{ fontSize: 13, color: 'var(--anix-alias-label-tertiary)' }}>
                  Working tree is clean ({diff.branch}).
                </div>
              ) : (
                diff.files.map((f) => {
                  const isOpen = Boolean(openDiffFiles[f.path]);
                  return (
                    <div key={f.path} className="anix-diff-card">
                      <button
                        type="button"
                        className="anix-diff-head"
                        onClick={() =>
                          setOpenDiffFiles((prev) => ({ ...prev, [f.path]: !prev[f.path] }))
                        }
                      >
                        <span
                          style={{
                            display: 'inline-flex',
                            alignItems: 'center',
                            gap: 5,
                            minWidth: 0,
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                          }}
                        >
                          {isOpen ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>
                            {f.path}
                          </span>
                        </span>
                        <span style={{ flexShrink: 0, display: 'inline-flex', gap: 6 }}>
                          <span style={{ color: 'var(--anix-alias-state-success-primary)' }}>
                            +{f.additions}
                          </span>
                          <span style={{ color: 'var(--anix-alias-state-error-primary)' }}>
                            -{f.deletions}
                          </span>
                        </span>
                      </button>
                      {isOpen && f.diff && (
                        <div className="anix-diff-lines">
                          {f.diff.split('\n').map((line, i) => {
                            const cls =
                              line.startsWith('+') && !line.startsWith('+++')
                                ? ' add'
                                : line.startsWith('-') && !line.startsWith('---')
                                  ? ' del'
                                  : line.startsWith('@@')
                                    ? ' hunk'
                                    : '';
                            return (
                              <div key={i} className={`anix-diff-line${cls}`}>
                                {line || ' '}
                              </div>
                            );
                          })}
                        </div>
                      )}
                    </div>
                  );
                })
              )}
            </div>
          )}

          {tab === 'info' && (
            <div style={{ flex: 1, overflowY: 'auto', padding: 14, display: 'flex', flexDirection: 'column', gap: 12 }}>
              {ctxLoading ? (
                <div style={{ padding: 28, textAlign: 'center', color: 'var(--anix-alias-label-tertiary)' }}>
                  <Loader2 size={16} className="anix-spin" />
                </div>
              ) : (
                <>
                  {ctxInfo && (
                    <div
                      style={{
                        padding: 14,
                        borderRadius: 'var(--anix-radius-lg)',
                        border: '0.5px solid var(--anix-alias-border-l2)',
                        background: 'var(--anix-alias-markdown-code-block)',
                      }}
                    >
                      <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 13, fontWeight: 500 }}>
                        <span>
                          Context & Usage{ctxInfo.is_estimated ? ' (est.)' : ''}
                        </span>
                        <span style={{ fontFamily: 'var(--anix-font-family-code)', fontSize: 12 }}>
                          {ctxInfo.context_known !== false && ctxInfo.max_tokens > 0
                            ? `${fmtTokens(ctxInfo.active_tokens)} / ${fmtTokens(ctxInfo.max_tokens)}`
                            : '—'}
                        </span>
                      </div>

                      {ctxInfo.context_known !== false && ctxInfo.max_tokens > 0 && (
                        ctxInfo.supported ? (
                          <div className="anix-ctx-bar">
                            {[
                              ['var(--anix-alias-chart-system)', ctxInfo.system_tokens],
                              [
                                'var(--anix-alias-chart-messages)',
                                ctxInfo.user_tokens + ctxInfo.assistant_tokens,
                              ],
                              [
                                'var(--anix-alias-chart-tools)',
                                ctxInfo.tool_call_tokens + ctxInfo.tool_output_tokens,
                              ],
                            ].map(([bg, val], i) => {
                              const denom = Math.max(ctxInfo.max_tokens, ctxInfo.active_tokens, 1);
                              const pct = Math.min(100, ((val as number) / denom) * 100);
                              if (pct <= 0) return null;
                              return <div key={i} style={{ width: `${pct}%`, background: bg as string }} />;
                            })}
                          </div>
                        ) : (
                          <div className="anix-ctx-bar">
                            <div
                              style={{
                                width: `${Math.min(100, (ctxInfo.active_tokens / ctxInfo.max_tokens) * 100)}%`,
                                background: 'var(--anix-alias-chart-messages)',
                                minWidth: ctxInfo.active_tokens > 0 ? 3 : 0,
                              }}
                            />
                          </div>
                        )
                      )}

                      <div
                        style={{
                          display: 'grid',
                          gridTemplateColumns: '1fr 1fr',
                          gap: 10,
                          marginTop: 10,
                          fontSize: 12,
                        }}
                      >
                        <div>
                          <div style={{ color: 'var(--anix-alias-label-tertiary)' }}>Input / Output</div>
                          <div style={{ fontFamily: 'var(--anix-font-family-code)', fontWeight: 500 }}>
                            {fmtTokens(ctxInfo.input_tokens)} / {fmtTokens(ctxInfo.output_tokens)}
                          </div>
                        </div>
                        <div>
                          <div style={{ color: 'var(--anix-alias-label-tertiary)' }}>Cached</div>
                          <div style={{ fontFamily: 'var(--anix-font-family-code)', fontWeight: 500 }}>
                            {fmtTokens(ctxInfo.cache_read_tokens)}
                          </div>
                        </div>
                        <div>
                          <div style={{ color: 'var(--anix-alias-label-tertiary)' }}>Turns</div>
                          <div style={{ fontFamily: 'var(--anix-font-family-code)', fontWeight: 500 }}>
                            {ctxInfo.turns}
                          </div>
                        </div>
                        <div>
                          <div style={{ color: 'var(--anix-alias-label-tertiary)' }}>Cost</div>
                          <div style={{ fontFamily: 'var(--anix-font-family-code)', fontWeight: 500 }}>
                            {ctxInfo.cost_display || '—'}
                          </div>
                        </div>
                      </div>
                    </div>
                  )}

                  {snapshot && (
                    <div
                      style={{
                        padding: 14,
                        borderRadius: 'var(--anix-radius-lg)',
                        border: '0.5px solid var(--anix-alias-border-l2)',
                        background: 'var(--anix-alias-markdown-code-block)',
                      }}
                    >
                      <div style={{ fontSize: 13, fontWeight: 500, marginBottom: 8 }}>
                        Workers ({snapshot.workers.length})
                      </div>
                      {snapshot.workers.length === 0 ? (
                        <div style={{ fontSize: 12.5, color: 'var(--anix-alias-label-tertiary)' }}>
                          Worker starts automatically on first prompt.
                        </div>
                      ) : (
                        snapshot.workers.map((w) => (
                          <div
                            key={w.worker_id}
                            style={{
                              display: 'flex',
                              alignItems: 'center',
                              justifyContent: 'space-between',
                              padding: '6px 0',
                              borderTop: '0.5px solid var(--anix-alias-border-l1)',
                              fontSize: 12.5,
                            }}
                          >
                            <span style={{ fontFamily: 'var(--anix-font-family-code)' }}>
                              {w.worker_id} · {w.model || w.provider || 'booting'}
                            </span>
                            <span
                              style={{
                                fontSize: 11,
                                fontWeight: 500,
                                color: w.busy
                                  ? 'var(--anix-alias-state-business-primary)'
                                  : w.alive
                                    ? 'var(--anix-alias-state-success-primary)'
                                    : 'var(--anix-alias-state-error-primary)',
                              }}
                            >
                              {w.busy ? 'busy' : w.alive ? 'idle' : 'exited'}
                            </span>
                          </div>
                        ))
                      )}
                    </div>
                  )}

                  {snapshot && (() => {
                    const childSessions = sessions.filter(
                      (s) => s.parent_session_id === snapshot.session_id,
                    );
                    const liveSubs = snapshot.workers.flatMap((w) => w.active_subagents ?? []);
                    const parentId = snapshot.parent_session_id;
                    if (!parentId && childSessions.length === 0 && liveSubs.length === 0) {
                      return null;
                    }
                    return (
                      <div
                        style={{
                          padding: 14,
                          borderRadius: 'var(--anix-radius-lg)',
                          border: '0.5px solid var(--anix-alias-border-l2)',
                          background: 'var(--anix-alias-markdown-code-block)',
                          display: 'flex',
                          flexDirection: 'column',
                          gap: 8,
                        }}
                      >
                        <div style={{ fontSize: 13, fontWeight: 500 }}>
                          Subagents &amp; Lineage ({childSessions.length + liveSubs.length})
                        </div>
                        {parentId && (
                          <button
                            type="button"
                            className="anix-starter-pill"
                            style={{ alignSelf: 'flex-start', fontSize: 12 }}
                            onClick={() => onSelectSession?.(parentId)}
                          >
                            ← Parent: {parentId}
                          </button>
                        )}
                        {snapshot.worktree_branch && (
                          <div
                            style={{
                              fontSize: 11.5,
                              fontFamily: 'var(--anix-font-family-code)',
                              color: 'var(--anix-alias-label-secondary)',
                            }}
                          >
                            worktree: {snapshot.worktree_branch}
                          </div>
                        )}
                        {childSessions.map((c) => (
                          <button
                            key={c.id}
                            type="button"
                            onClick={() => onSelectSession?.(c.id)}
                            style={{
                              display: 'flex',
                              alignItems: 'center',
                              justifyContent: 'space-between',
                              gap: 8,
                              padding: '6px 8px',
                              borderRadius: 'var(--anix-radius-sm)',
                              border: '0.5px solid var(--anix-alias-border-l2)',
                              background: 'var(--anix-alias-bg-base)',
                              color: 'var(--anix-alias-label-primary)',
                              textAlign: 'left',
                              cursor: 'pointer',
                              fontSize: 12,
                            }}
                          >
                            <span
                              style={{
                                overflow: 'hidden',
                                textOverflow: 'ellipsis',
                                whiteSpace: 'nowrap',
                              }}
                            >
                              {c.title}
                            </span>
                            <span
                              style={{
                                fontSize: 11,
                                fontFamily: 'var(--anix-font-family-code)',
                                color: c.is_busy
                                  ? 'var(--anix-alias-state-business-primary)'
                                  : 'var(--anix-alias-label-tertiary)',
                                flexShrink: 0,
                              }}
                            >
                              {c.is_busy ? 'running' : c.acp_profile || 'anix'}
                            </span>
                          </button>
                        ))}
                        {liveSubs.map((sub) => (
                          <div
                            key={sub.id}
                            style={{
                              display: 'flex',
                              flexDirection: 'column',
                              gap: 2,
                              padding: '6px 8px',
                              borderRadius: 'var(--anix-radius-sm)',
                              border: '0.5px solid var(--anix-alias-border-l2)',
                              background: 'var(--anix-alias-bg-base)',
                              fontSize: 12,
                            }}
                          >
                            <div
                              style={{
                                display: 'flex',
                                justifyContent: 'space-between',
                                fontFamily: 'var(--anix-font-family-code)',
                                fontSize: 11.5,
                              }}
                            >
                              <span>
                                {sub.id} · {sub.agent}
                              </span>
                              <span style={{ color: 'var(--anix-alias-state-business-primary)' }}>
                                {Math.round(sub.elapsed_ms / 1000)}s
                              </span>
                            </div>
                            <div
                              style={{
                                fontSize: 11.5,
                                color: 'var(--anix-alias-label-secondary)',
                                overflow: 'hidden',
                                textOverflow: 'ellipsis',
                                whiteSpace: 'nowrap',
                              }}
                            >
                              {sub.task}
                            </div>
                          </div>
                        ))}
                      </div>
                    );
                  })()}

                  {snapshot?.capabilities.supports_worktree_isolation && (
                    <div
                      style={{
                        padding: 14,
                        borderRadius: 'var(--anix-radius-lg)',
                        border: '0.5px solid var(--anix-alias-border-l2)',
                        background: 'var(--anix-alias-markdown-code-block)',
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 10,
                      }}
                    >
                      <div style={{ fontSize: 13, fontWeight: 500 }}>Spawn Parallel Worker</div>
                      <input
                        type="text"
                        className="anix-modal-input"
                        style={{ height: 34, borderRadius: 'var(--anix-radius-sm)', fontSize: 12.5 }}
                        placeholder="Optional initial task prompt…"
                        value={spawnPrompt}
                        onChange={(e) => setSpawnPrompt(e.target.value)}
                      />
                      <div style={{ display: 'flex', gap: 14, fontSize: 12.5, color: 'var(--anix-alias-label-secondary)' }}>
                        <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                          <input
                            type="checkbox"
                            checked={spawnWorktree}
                            onChange={(e) => setSpawnWorktree(e.target.checked)}
                          />
                          Git worktree
                        </label>
                        <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                          <input
                            type="checkbox"
                            checked={spawnFork}
                            onChange={(e) => setSpawnFork(e.target.checked)}
                          />
                          Fork WAL
                        </label>
                      </div>
                      <button
                        type="button"
                        className="anix-btn-ghost"
                        style={{ height: 32, width: '100%' }}
                        onClick={() => {
                          onSpawnWorker(spawnPrompt.trim(), spawnWorktree, spawnFork);
                          setSpawnPrompt('');
                        }}
                      >
                        <Plus size={14} />
                        <span>Spawn Worker</span>
                      </button>
                    </div>
                  )}
                </>
              )}
            </div>
          )}

          {tab === 'hive' && (
            <div style={{ flex: 1, overflowY: 'auto', padding: 14, display: 'flex', flexDirection: 'column', gap: 12 }}>
              {hiveLoading && !hiveStatus ? (
                <div style={{ padding: 28, textAlign: 'center', color: 'var(--anix-alias-label-tertiary)' }}>
                  <Loader2 size={16} className="anix-spin" />
                </div>
              ) : !hiveStatus?.enabled ? (
                <div
                  style={{
                    padding: 14,
                    borderRadius: 'var(--anix-radius-lg)',
                    border: '0.5px solid var(--anix-alias-border-l2)',
                    background: 'var(--anix-alias-markdown-code-block)',
                    fontSize: 12.5,
                    color: 'var(--anix-alias-label-secondary)',
                    lineHeight: 1.5,
                  }}
                >
                  <div style={{ fontWeight: 500, marginBottom: 6, color: 'var(--anix-alias-label-primary)' }}>
                    Hive Mesh Not Enabled
                  </div>
                  <div>
                    {hiveStatus?.hint ||
                      'Run `anix-agent hive auth invite` (or `anix-agent daemon restart`) to expose Mesh routing and peers on this host.'}
                  </div>
                </div>
              ) : (
                <>
                  <div
                    style={{
                      padding: 12,
                      borderRadius: 'var(--anix-radius-lg)',
                      border: '0.5px solid var(--anix-alias-border-l2)',
                      background: 'var(--anix-alias-markdown-code-block)',
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 4,
                      fontSize: 12,
                    }}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                      <span style={{ fontSize: 13, fontWeight: 500 }}>{hiveStatus.node_id}</span>
                      {onOpenFullHive && (
                        <button
                          type="button"
                          className="anix-btn-ghost"
                          style={{ height: 24, padding: '0 8px', fontSize: 11.5 }}
                          onClick={onOpenFullHive}
                        >
                          Open Topology ↗
                        </button>
                      )}
                    </div>
                    <div style={{ color: 'var(--anix-alias-label-secondary)', fontFamily: 'var(--anix-font-family-code)', fontSize: 11.5 }}>
                      {(() => {
                        const adv = hiveStatus.advertise || hiveStatus.topology?.advertise || '';
                        if (!adv || adv.startsWith('local://')) {
                          return 'direct: none (outbound · relay only)';
                        }
                        return adv.includes('://') ? adv : `anixh://${adv}`;
                      })()}
                    </div>
                    {(() => {
                      const relays = hiveStatus.topology?.relays ?? [];
                      if (relays.length > 0) {
                        return (
                          <div style={{ display: 'flex', flexDirection: 'column', gap: 2, marginTop: 2 }}>
                            {relays.map((r) => {
                              const label = r.advertise_url || r.url;
                              return (
                                <div
                                  key={r.url}
                                  style={{
                                    display: 'flex',
                                    alignItems: 'center',
                                    justifyContent: 'space-between',
                                    gap: 6,
                                    fontSize: 11,
                                    fontFamily: 'var(--anix-font-family-code)',
                                    color: 'var(--anix-alias-label-tertiary)',
                                  }}
                                  title={r.advertise_url ? `${r.url} → ${r.advertise_url}` : r.url}
                                >
                                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5, minWidth: 0, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                                    <span
                                      style={{
                                        width: 6,
                                        height: 6,
                                        borderRadius: 999,
                                        flex: 'none',
                                        background: r.connected
                                          ? 'var(--anix-alias-state-success-primary)'
                                          : 'var(--anix-alias-state-error-primary)',
                                      }}
                                    />
                                    <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>
                                      relay: {label}
                                    </span>
                                  </span>
                                  <span style={{ flex: 'none' }}>
                                    {r.connected
                                      ? r.rtt_ms != null
                                        ? `${r.rtt_ms}ms`
                                        : 'ok'
                                      : 'offline'}
                                  </span>
                                </div>
                              );
                            })}
                          </div>
                        );
                      }
                      if (hiveStatus.topology?.relay_url) {
                        return (
                          <div style={{ color: 'var(--anix-alias-label-tertiary)', fontFamily: 'var(--anix-font-family-code)', fontSize: 11 }}>
                            relay: {hiveStatus.topology.relay_url}{' '}
                            ({hiveStatus.topology.relay_connected ? 'connected' : 'offline'})
                          </div>
                        );
                      }
                      return null;
                    })()}
                    <div style={{ color: 'var(--anix-alias-label-tertiary)', fontSize: 11.5 }}>
                      peers: {hiveStatus.topology?.peers.length ?? 0} · inflight: {hiveStatus.topology?.inflight ?? 0} · caps: {(hiveStatus.topology?.capabilities ?? []).join(', ') || 'none'}
                    </div>
                  </div>

                  <div
                    style={{
                      padding: 12,
                      borderRadius: 'var(--anix-radius-lg)',
                      border: '0.5px solid var(--anix-alias-border-l2)',
                      background: 'var(--anix-alias-markdown-code-block)',
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 8,
                    }}
                  >
                    <div style={{ fontSize: 12.5, fontWeight: 500 }}>Peers ({hiveStatus.topology?.peers.length ?? 0})</div>
                    {(hiveStatus.topology?.peers ?? []).length === 0 ? (
                      <div style={{ fontSize: 12, color: 'var(--anix-alias-label-tertiary)' }}>
                        No remote or local peers discovered yet.
                      </div>
                    ) : (
                      (hiveStatus.topology?.peers ?? []).map((p) => (
                        <div
                          key={p.id}
                          style={{
                            padding: 8,
                            borderRadius: 'var(--anix-radius-sm)',
                            border: '0.5px solid var(--anix-alias-border-l2)',
                            fontSize: 11.5,
                            display: 'flex',
                            flexDirection: 'column',
                            gap: 2,
                          }}
                        >
                          <div style={{ display: 'flex', justifyContent: 'space-between', fontWeight: 500 }}>
                            <span>{p.id}</span>
                            <span style={{ color: 'var(--anix-alias-label-tertiary)' }}>
                              {p.scheme}
                              {p.ewma_latency_ms > 0 &&
                              (p.successes > 0 || Math.abs(p.ewma_latency_ms - 500) > 0.5)
                                ? ` · ${Math.round(p.ewma_latency_ms)}ms`
                                : ''}
                            </span>
                          </div>
                          <div style={{ color: 'var(--anix-alias-label-secondary)', fontFamily: 'var(--anix-font-family-code)', overflow: 'hidden', textOverflow: 'ellipsis' }}>
                            {p.capabilities.join(', ') || p.endpoint}
                          </div>
                          <div style={{ color: 'var(--anix-alias-label-tertiary)' }}>
                            ok:{p.successes} err:{p.failures} inflight:{p.inflight}/{p.max_concurrency}
                          </div>
                        </div>
                      ))
                    )}
                  </div>

                  <div
                    style={{
                      padding: 12,
                      borderRadius: 'var(--anix-radius-lg)',
                      border: '0.5px solid var(--anix-alias-border-l2)',
                      background: 'var(--anix-alias-markdown-code-block)',
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 8,
                    }}
                  >
                    <div style={{ fontSize: 12.5, fontWeight: 500 }}>Send Routed Envelope</div>
                    <input
                      type="text"
                      className="anix-modal-input"
                      style={{ height: 32, borderRadius: 'var(--anix-radius-sm)', fontSize: 12 }}
                      placeholder={`peer://${hiveStatus.node_id} or cap://...`}
                      value={hiveTarget}
                      onChange={(e) => setHiveTarget(e.target.value)}
                    />
                    <input
                      type="text"
                      className="anix-modal-input"
                      style={{ height: 32, borderRadius: 'var(--anix-radius-sm)', fontSize: 12 }}
                      placeholder="Message body…"
                      value={hiveMessage}
                      onChange={(e) => setHiveMessage(e.target.value)}
                    />
                    <button
                      type="button"
                      className="anix-btn-ghost"
                      disabled={hiveSending || !hiveTarget.trim() || !hiveMessage.trim()}
                      style={{ height: 32, width: '100%' }}
                      onClick={() => {
                        setHiveSending(true);
                        setHiveResult(null);
                        sendHiveMessage(hiveTarget.trim(), hiveMessage.trim())
                          .then((res) => {
                            setHiveResult(res.ok ? (res.reply ?? 'OK') : (res.error ?? `exit=${res.exit_code}`));
                            loadHive();
                          })
                          .catch((err: Error) => setHiveResult(`Error: ${err.message}`))
                          .finally(() => setHiveSending(false));
                      }}
                    >
                      <Send size={13} />
                      <span>{hiveSending ? 'Sending…' : 'Send & Wait'}</span>
                    </button>
                    {hiveResult !== null && (
                      <pre
                        style={{
                          margin: 0,
                          padding: 8,
                          borderRadius: 'var(--anix-radius-sm)',
                          background: 'var(--anix-alias-surface-primary)',
                          fontSize: 11.5,
                          whiteSpace: 'pre-wrap',
                          wordBreak: 'break-word',
                          maxHeight: 160,
                          overflowY: 'auto',
                        }}
                      >
                        {hiveResult}
                      </pre>
                    )}
                  </div>
                </>
              )}
            </div>
          )}
        </div>
      </aside>
    </>
  );
}
