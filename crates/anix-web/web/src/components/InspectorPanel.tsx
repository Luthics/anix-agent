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
  Plus,
  RefreshCw,
  RotateCcw,
  X,
} from 'lucide-react';
import { fetchContext, fetchDiff, fetchWalTree } from '../api';
import { fmtTokens } from '../lib/format';
import type {
  ContextBreakdownDto,
  DiffResponse,
  SessionSnapshot,
  WalTreeNodeDto,
  WalTreeResponse,
} from '../types';
import type { InspectorTab } from './Header';

interface InspectorPanelProps {
  tab: InspectorTab | null;
  width: number;
  onResize: (nextWidth: number) => void;
  onChangeTab: (tab: InspectorTab) => void;
  onClose: () => void;
  snapshot: SessionSnapshot | null;
  onRewindLeaf: (leafId: number) => void;
  onForkLeaf: (leafId?: number) => void;
  onSpawnWorker: (prompt: string, worktree: boolean, fork: boolean) => void;
}

const LANE_COLORS = ['#4d7cfe', '#34d399', '#fbbf24', '#c084fc', '#f87171', '#38bdf8'];

export function InspectorPanel({
  tab,
  width,
  onResize,
  onChangeTab,
  onClose,
  snapshot,
  onRewindLeaf,
  onForkLeaf,
  onSpawnWorker,
}: InspectorPanelProps) {
  const [dragging, setDragging] = useState(false);

  // WAL Tree state
  const [tree, setTree] = useState<WalTreeResponse | null>(null);
  const [treeLoading, setTreeLoading] = useState(false);
  const [selectedNode, setSelectedNode] = useState<WalTreeNodeDto | null>(null);
  const treeScrollRef = useRef<HTMLDivElement | null>(null);

  // Diff state
  const [diff, setDiff] = useState<DiffResponse | null>(null);
  const [diffLoading, setDiffLoading] = useState(false);
  const [openDiffFiles, setOpenDiffFiles] = useState<Record<string, boolean>>({});

  // Context / Info state
  const [ctxInfo, setCtxInfo] = useState<ContextBreakdownDto | null>(null);
  const [ctxLoading, setCtxLoading] = useState(false);
  const [spawnPrompt, setSpawnPrompt] = useState('');
  const [spawnWorktree, setSpawnWorktree] = useState(true);
  const [spawnFork, setSpawnFork] = useState(false);

  const sessionId = snapshot?.session_id ?? null;

  const loadTree = useCallback(() => {
    if (!sessionId) return;
    setTreeLoading(true);
    fetchWalTree(sessionId, 250)
      .then((res) => {
        setTree(res);
        setSelectedNode(null);
      })
      .catch(() => {})
      .finally(() => setTreeLoading(false));
  }, [sessionId]);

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

  useEffect(() => {
    if (!tab || !sessionId) return;
    if (tab === 'tree') loadTree();
    else if (tab === 'diff') loadDiff();
    else if (tab === 'info') loadContext();
  }, [tab, sessionId, loadTree, loadDiff, loadContext]);

  const nodes = tree?.nodes ?? [];
  const treeVirtualizer = useVirtualizer({
    count: nodes.length,
    getScrollElement: () => treeScrollRef.current,
    estimateSize: () => 30,
    overscan: 12,
    getItemKey: (i) => nodes[i]?.id ?? i,
  });

  // Resize sash drag handling
  useEffect(() => {
    if (!dragging) return;
    const onMove = (e: MouseEvent) => {
      const next = Math.min(680, Math.max(280, window.innerWidth - e.clientX));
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
    else loadContext();
  };

  return (
    <>
      <div
        className={`dsw-sash${dragging ? ' dragging' : ''}`}
        onMouseDown={() => setDragging(true)}
      />
      <aside className="dsw-inspector" style={{ width }}>
        <div className="dsw-inspector-head">
          <div className="dsw-inspector-tabs">
            {snapshot?.capabilities.supports_wal_tree && (
              <button
                type="button"
                className={`dsw-panel-toggle${tab === 'tree' ? ' active' : ''}`}
                onClick={() => onChangeTab('tree')}
              >
                <GitBranch size={13} />
                <span>Tree</span>
              </button>
            )}
            <button
              type="button"
              className={`dsw-panel-toggle${tab === 'diff' ? ' active' : ''}`}
              onClick={() => onChangeTab('diff')}
            >
              <FileDiff size={13} />
              <span>Diff</span>
            </button>
            <button
              type="button"
              className={`dsw-panel-toggle${tab === 'info' ? ' active' : ''}`}
              onClick={() => onChangeTab('info')}
            >
              <Activity size={13} />
              <span>Info</span>
            </button>
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 2 }}>
            <button type="button" className="dsw-icon-btn" title="Refresh" onClick={refreshCurrent}>
              <RefreshCw size={14} />
            </button>
            <button type="button" className="dsw-icon-btn" title="Close panel" onClick={onClose}>
              <X size={15} />
            </button>
          </div>
        </div>

        <div className="dsw-inspector-body">
          {tab === 'tree' && (
            <>
              {treeLoading ? (
                <div style={{ padding: 24, textAlign: 'center', color: 'var(--dsw-text-muted)' }}>
                  <Loader2 size={16} className="dsw-spin" />
                </div>
              ) : !tree || !tree.supported ? (
                <div style={{ padding: 20, fontSize: 12.5, color: 'var(--dsw-text-muted)' }}>
                  WAL DAG tree is available on native Anix sessions.
                </div>
              ) : nodes.length === 0 ? (
                <div style={{ padding: 20, fontSize: 12.5, color: 'var(--dsw-text-muted)' }}>
                  No WAL nodes recorded yet.
                </div>
              ) : (
                <>
                  <div
                    style={{
                      padding: '8px 12px',
                      fontSize: 11.5,
                      color: 'var(--dsw-text-muted)',
                      borderBottom: '1px solid var(--dsw-border-subtle)',
                      display: 'flex',
                      justifyContent: 'space-between',
                    }}
                  >
                    <span>
                      Showing {nodes.length} / {tree.total_nodes} nodes · {tree.branch_count} branch
                      {tree.branch_count === 1 ? '' : 'es'}
                    </span>
                    {tree.active_leaf != null && (
                      <span style={{ fontFamily: 'var(--dsw-font-mono)' }}>
                        HEAD #{tree.active_leaf}
                      </span>
                    )}
                  </div>

                  <div ref={treeScrollRef} style={{ flex: 1, overflowY: 'auto', padding: '4px 6px' }}>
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
                            className={`dsw-tree-row${isSel ? ' selected' : ''}`}
                            onClick={() => setSelectedNode(n)}
                            style={{
                              position: 'absolute',
                              top: 0,
                              left: 0,
                              width: '100%',
                              height: 30,
                              transform: `translateY(${vRow.start}px)`,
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
                                fill={n.is_head ? color : 'var(--dsw-bg-sidebar)'}
                                stroke={color}
                                strokeWidth={1.8}
                              />
                            </svg>
                            <span
                              style={{
                                fontFamily: 'var(--dsw-font-mono)',
                                fontSize: 10.5,
                                color: 'var(--dsw-text-muted)',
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
                    <div className="dsw-tree-detail">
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
                            fontFamily: 'var(--dsw-font-mono)',
                            fontSize: 11.5,
                            fontWeight: 600,
                          }}
                        >
                          Node #{selectedNode.id} · {selectedNode.kind}
                        </span>
                        <div style={{ display: 'flex', gap: 6 }}>
                          {snapshot?.capabilities.supports_rewind && (
                            <button
                              type="button"
                              className="dsw-btn-secondary"
                              style={{ height: 24, fontSize: 11, padding: '0 8px' }}
                              onClick={() => onRewindLeaf(selectedNode.id)}
                            >
                              <RotateCcw size={11} />
                              <span>Rewind</span>
                            </button>
                          )}
                          {snapshot?.capabilities.supports_fork && (
                            <button
                              type="button"
                              className="dsw-btn-secondary"
                              style={{ height: 24, fontSize: 11, padding: '0 8px' }}
                              onClick={() => onForkLeaf(selectedNode.id)}
                            >
                              <GitFork size={11} />
                              <span>Fork</span>
                            </button>
                          )}
                        </div>
                      </div>
                      <pre className="dsw-tree-detail-pre">
                        {selectedNode.full_text || selectedNode.preview}
                      </pre>
                    </div>
                  )}
                </>
              )}
            </>
          )}

          {tab === 'diff' && (
            <div className="dsw-inspector-scroll">
              {diffLoading ? (
                <div style={{ padding: 24, textAlign: 'center', color: 'var(--dsw-text-muted)' }}>
                  <Loader2 size={16} className="dsw-spin" />
                </div>
              ) : !diff || !diff.is_git_repo ? (
                <div style={{ fontSize: 12.5, color: 'var(--dsw-text-muted)' }}>
                  Not a Git repository.
                </div>
              ) : diff.files.length === 0 ? (
                <div style={{ fontSize: 12.5, color: 'var(--dsw-text-muted)' }}>
                  Working tree is clean ({diff.branch}).
                </div>
              ) : (
                diff.files.map((f) => {
                  const isOpen = Boolean(openDiffFiles[f.path]);
                  return (
                    <div key={f.path} className="dsw-diff-file">
                      <button
                        type="button"
                        className="dsw-diff-file-head"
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
                          {isOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis' }}>
                            {f.path}
                          </span>
                        </span>
                        <span style={{ flexShrink: 0, display: 'inline-flex', gap: 6 }}>
                          <span style={{ color: 'var(--dsw-success)' }}>+{f.additions}</span>
                          <span style={{ color: 'var(--dsw-danger)' }}>-{f.deletions}</span>
                        </span>
                      </button>
                      {isOpen && f.diff && (
                        <div className="dsw-diff-lines">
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
                              <div key={i} className={`dsw-diff-line${cls}`}>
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
            <div className="dsw-inspector-scroll">
              {ctxLoading ? (
                <div style={{ padding: 24, textAlign: 'center', color: 'var(--dsw-text-muted)' }}>
                  <Loader2 size={16} className="dsw-spin" />
                </div>
              ) : (
                <>
                  {ctxInfo && (
                    <div className="dsw-stat-card">
                      <div
                        style={{
                          display: 'flex',
                          justifyContent: 'space-between',
                          fontSize: 12,
                          fontWeight: 600,
                        }}
                      >
                        <span>Context & Usage</span>
                        <span style={{ fontFamily: 'var(--dsw-font-mono)' }}>
                          {fmtTokens(ctxInfo.active_tokens)} / {fmtTokens(ctxInfo.max_tokens)}
                        </span>
                      </div>

                      {ctxInfo.max_tokens > 0 && (
                        <div className="dsw-bar-track">
                          {[
                            ['#4d7cfe', ctxInfo.system_tokens],
                            ['#34d399', ctxInfo.user_tokens],
                            ['#a78bfa', ctxInfo.assistant_tokens],
                            ['#fbbf24', ctxInfo.tool_call_tokens + ctxInfo.tool_output_tokens],
                          ].map(([bg, val], i) => {
                            const pct = Math.min(100, ((val as number) / ctxInfo.max_tokens) * 100);
                            if (pct <= 0) return null;
                            return (
                              <div
                                key={i}
                                style={{ width: `${pct}%`, background: bg as string }}
                              />
                            );
                          })}
                        </div>
                      )}

                      <div className="dsw-stat-grid">
                        <div>
                          <div className="dsw-stat-label">Input / Output</div>
                          <div className="dsw-stat-val">
                            {fmtTokens(ctxInfo.input_tokens)} / {fmtTokens(ctxInfo.output_tokens)}
                          </div>
                        </div>
                        <div>
                          <div className="dsw-stat-label">Cached</div>
                          <div className="dsw-stat-val">{fmtTokens(ctxInfo.cache_read_tokens)}</div>
                        </div>
                        <div>
                          <div className="dsw-stat-label">Turns</div>
                          <div className="dsw-stat-val">{ctxInfo.turns}</div>
                        </div>
                        <div>
                          <div className="dsw-stat-label">Cost</div>
                          <div className="dsw-stat-val">{ctxInfo.cost_display || '—'}</div>
                        </div>
                      </div>
                    </div>
                  )}

                  {snapshot && (
                    <div className="dsw-stat-card">
                      <div style={{ fontSize: 12, fontWeight: 600, marginBottom: 8 }}>
                        Workers ({snapshot.workers.length})
                      </div>
                      {snapshot.workers.length === 0 ? (
                        <div style={{ fontSize: 12, color: 'var(--dsw-text-muted)' }}>
                          Worker starts on first prompt.
                        </div>
                      ) : (
                        snapshot.workers.map((w) => (
                          <div
                            key={w.worker_id}
                            style={{
                              display: 'flex',
                              alignItems: 'center',
                              justifyContent: 'space-between',
                              padding: '5px 0',
                              borderTop: '1px solid var(--dsw-border-subtle)',
                              fontSize: 12,
                            }}
                          >
                            <span style={{ fontFamily: 'var(--dsw-font-mono)' }}>
                              {w.worker_id} · {w.model || w.provider || 'booting'}
                            </span>
                            <span
                              className={`dsw-tool-badge ${
                                w.busy ? 'run' : w.alive ? 'ok' : 'err'
                              }`}
                            >
                              {w.busy ? 'busy' : w.alive ? 'idle' : 'exited'}
                            </span>
                          </div>
                        ))
                      )}
                    </div>
                  )}

                  {snapshot?.capabilities.supports_worktree_isolation && (
                    <div className="dsw-stat-card">
                      <div style={{ fontSize: 12, fontWeight: 600, marginBottom: 8 }}>
                        Spawn Parallel Worker
                      </div>
                      <input
                        type="text"
                        className="dsw-input"
                        style={{ width: '100%', marginBottom: 8, height: 30, fontSize: 12 }}
                        placeholder="Optional initial task prompt…"
                        value={spawnPrompt}
                        onChange={(e) => setSpawnPrompt(e.target.value)}
                      />
                      <div
                        style={{
                          display: 'flex',
                          gap: 12,
                          fontSize: 12,
                          color: 'var(--dsw-text-secondary)',
                          marginBottom: 10,
                        }}
                      >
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
                        className="dsw-btn-secondary"
                        style={{ width: '100%', height: 28, fontSize: 12 }}
                        onClick={() => {
                          onSpawnWorker(spawnPrompt.trim(), spawnWorktree, spawnFork);
                          setSpawnPrompt('');
                        }}
                      >
                        <Plus size={13} />
                        <span>Spawn Worker</span>
                      </button>
                    </div>
                  )}
                </>
              )}
            </div>
          )}
        </div>
      </aside>
    </>
  );
}
