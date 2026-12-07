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

const LANE_COLORS = [
  'var(--dsw-static-deepseek-500)',
  'var(--dsw-static-violet-400)',
  'var(--dsw-static-green-400)',
  'var(--dsw-static-amber-400)',
  'var(--dsw-static-red-400)',
  'var(--dsw-static-blue-450)',
];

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
    else loadContext();
  };

  return (
    <>
      <div
        className={`dsh-right-sash${dragging ? ' dragging' : ''}`}
        onMouseDown={() => setDragging(true)}
      />
      <aside className="dsh-right-panel" style={{ width }}>
        <div className="dsh-dock-strip">
          <div className="dsh-dock-tabs">
            {snapshot?.capabilities.supports_wal_tree && (
              <button
                type="button"
                className={`dsh-dock-tab${tab === 'tree' ? ' active' : ''}`}
                onClick={() => onChangeTab('tree')}
              >
                <GitBranch size={13} />
                <span>Tree</span>
              </button>
            )}
            <button
              type="button"
              className={`dsh-dock-tab${tab === 'diff' ? ' active' : ''}`}
              onClick={() => onChangeTab('diff')}
            >
              <FileDiff size={13} />
              <span>Diff</span>
            </button>
            <button
              type="button"
              className={`dsh-dock-tab${tab === 'info' ? ' active' : ''}`}
              onClick={() => onChangeTab('info')}
            >
              <Activity size={13} />
              <span>Info</span>
            </button>
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 2 }}>
            <button type="button" className="dsh-icon-btn" title="Refresh" onClick={refreshCurrent}>
              <RefreshCw size={14} />
            </button>
            <button type="button" className="dsh-icon-btn" title="Close panel" onClick={onClose}>
              <X size={15} />
            </button>
          </div>
        </div>

        <div style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
          {tab === 'tree' && (
            <>
              {treeLoading ? (
                <div style={{ padding: 28, textAlign: 'center', color: 'var(--dsw-alias-label-tertiary)' }}>
                  <Loader2 size={16} className="dsh-spin" />
                </div>
              ) : !tree || !tree.supported ? (
                <div style={{ padding: 20, fontSize: 13, color: 'var(--dsw-alias-label-tertiary)' }}>
                  WAL DAG tree is available on native Anix sessions.
                </div>
              ) : nodes.length === 0 ? (
                <div style={{ padding: 20, fontSize: 13, color: 'var(--dsw-alias-label-tertiary)' }}>
                  No WAL nodes recorded yet.
                </div>
              ) : (
                <>
                  <div
                    style={{
                      padding: '8px 14px',
                      fontSize: 12,
                      color: 'var(--dsw-alias-label-tertiary)',
                      borderBottom: '0.5px solid var(--dsw-alias-border-l2)',
                      display: 'flex',
                      justifyContent: 'space-between',
                    }}
                  >
                    <span>
                      {nodes.length} / {tree.total_nodes} nodes · {tree.branch_count} branch
                      {tree.branch_count === 1 ? '' : 'es'}
                    </span>
                    {tree.active_leaf != null && (
                      <span style={{ fontFamily: 'var(--ds-font-family-code)' }}>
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
                              borderRadius: 'var(--dsw-radius-sm)',
                              cursor: 'pointer',
                              fontSize: 12.5,
                              background: isSel
                                ? 'var(--dsw-alias-interactive-bg-active)'
                                : 'transparent',
                              color: isSel
                                ? 'var(--dsw-alias-label-primary)'
                                : 'var(--dsw-alias-label-secondary)',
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
                                fill={n.is_head ? color : 'var(--dsw-alias-bg-base)'}
                                stroke={color}
                                strokeWidth={1.8}
                              />
                            </svg>
                            <span
                              style={{
                                fontFamily: 'var(--ds-font-family-code)',
                                fontSize: 11,
                                color: 'var(--dsw-alias-label-tertiary)',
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
                        borderTop: '0.5px solid var(--dsw-alias-border-l3)',
                        padding: '12px 14px',
                        background: 'var(--dsw-alias-markdown-code-block)',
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
                            fontFamily: 'var(--ds-font-family-code)',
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
                              className="dsh-btn-ghost"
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
                              className="dsh-btn-ghost"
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
                          fontFamily: 'var(--ds-font-family-code)',
                          fontSize: 11.5,
                          lineHeight: '18px',
                          whiteSpace: 'pre-wrap',
                          wordBreak: 'break-word',
                          color: 'var(--dsw-alias-label-secondary)',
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
                <div style={{ padding: 28, textAlign: 'center', color: 'var(--dsw-alias-label-tertiary)' }}>
                  <Loader2 size={16} className="dsh-spin" />
                </div>
              ) : !diff || !diff.is_git_repo ? (
                <div style={{ fontSize: 13, color: 'var(--dsw-alias-label-tertiary)' }}>
                  Not a Git repository.
                </div>
              ) : diff.files.length === 0 ? (
                <div style={{ fontSize: 13, color: 'var(--dsw-alias-label-tertiary)' }}>
                  Working tree is clean ({diff.branch}).
                </div>
              ) : (
                diff.files.map((f) => {
                  const isOpen = Boolean(openDiffFiles[f.path]);
                  return (
                    <div key={f.path} className="dsh-diff-card">
                      <button
                        type="button"
                        className="dsh-diff-head"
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
                          <span style={{ color: 'var(--dsw-alias-state-success-primary)' }}>
                            +{f.additions}
                          </span>
                          <span style={{ color: 'var(--dsw-alias-state-error-primary)' }}>
                            -{f.deletions}
                          </span>
                        </span>
                      </button>
                      {isOpen && f.diff && (
                        <div className="dsh-diff-lines">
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
                              <div key={i} className={`dsh-diff-line${cls}`}>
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
                <div style={{ padding: 28, textAlign: 'center', color: 'var(--dsw-alias-label-tertiary)' }}>
                  <Loader2 size={16} className="dsh-spin" />
                </div>
              ) : (
                <>
                  {ctxInfo && (
                    <div
                      style={{
                        padding: 14,
                        borderRadius: 'var(--dsw-radius-lg)',
                        border: '0.5px solid var(--dsw-alias-border-l2)',
                        background: 'var(--dsw-alias-markdown-code-block)',
                      }}
                    >
                      <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 13, fontWeight: 500 }}>
                        <span>
                          Context & Usage{ctxInfo.is_estimated ? ' (est.)' : ''}
                        </span>
                        <span style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12 }}>
                          {ctxInfo.context_known !== false && ctxInfo.max_tokens > 0
                            ? `${fmtTokens(ctxInfo.active_tokens)} / ${fmtTokens(ctxInfo.max_tokens)}`
                            : '—'}
                        </span>
                      </div>

                      {ctxInfo.context_known !== false && ctxInfo.max_tokens > 0 && (
                        ctxInfo.supported ? (
                          <div className="dsh-ctx-bar">
                            {[
                              ['var(--dsw-alias-chart-system)', ctxInfo.system_tokens],
                              [
                                'var(--dsw-alias-chart-messages)',
                                ctxInfo.user_tokens + ctxInfo.assistant_tokens,
                              ],
                              [
                                'var(--dsw-alias-chart-tools)',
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
                          <div className="dsh-ctx-bar">
                            <div
                              style={{
                                width: `${Math.min(100, (ctxInfo.active_tokens / ctxInfo.max_tokens) * 100)}%`,
                                background: 'var(--dsw-alias-chart-messages)',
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
                          <div style={{ color: 'var(--dsw-alias-label-tertiary)' }}>Input / Output</div>
                          <div style={{ fontFamily: 'var(--ds-font-family-code)', fontWeight: 500 }}>
                            {fmtTokens(ctxInfo.input_tokens)} / {fmtTokens(ctxInfo.output_tokens)}
                          </div>
                        </div>
                        <div>
                          <div style={{ color: 'var(--dsw-alias-label-tertiary)' }}>Cached</div>
                          <div style={{ fontFamily: 'var(--ds-font-family-code)', fontWeight: 500 }}>
                            {fmtTokens(ctxInfo.cache_read_tokens)}
                          </div>
                        </div>
                        <div>
                          <div style={{ color: 'var(--dsw-alias-label-tertiary)' }}>Turns</div>
                          <div style={{ fontFamily: 'var(--ds-font-family-code)', fontWeight: 500 }}>
                            {ctxInfo.turns}
                          </div>
                        </div>
                        <div>
                          <div style={{ color: 'var(--dsw-alias-label-tertiary)' }}>Cost</div>
                          <div style={{ fontFamily: 'var(--ds-font-family-code)', fontWeight: 500 }}>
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
                        borderRadius: 'var(--dsw-radius-lg)',
                        border: '0.5px solid var(--dsw-alias-border-l2)',
                        background: 'var(--dsw-alias-markdown-code-block)',
                      }}
                    >
                      <div style={{ fontSize: 13, fontWeight: 500, marginBottom: 8 }}>
                        Workers ({snapshot.workers.length})
                      </div>
                      {snapshot.workers.length === 0 ? (
                        <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-label-tertiary)' }}>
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
                              borderTop: '0.5px solid var(--dsw-alias-border-l1)',
                              fontSize: 12.5,
                            }}
                          >
                            <span style={{ fontFamily: 'var(--ds-font-family-code)' }}>
                              {w.worker_id} · {w.model || w.provider || 'booting'}
                            </span>
                            <span
                              style={{
                                fontSize: 11,
                                fontWeight: 500,
                                color: w.busy
                                  ? 'var(--dsw-alias-state-business-primary)'
                                  : w.alive
                                    ? 'var(--dsw-alias-state-success-primary)'
                                    : 'var(--dsw-alias-state-error-primary)',
                              }}
                            >
                              {w.busy ? 'busy' : w.alive ? 'idle' : 'exited'}
                            </span>
                          </div>
                        ))
                      )}
                    </div>
                  )}

                  {snapshot?.capabilities.supports_worktree_isolation && (
                    <div
                      style={{
                        padding: 14,
                        borderRadius: 'var(--dsw-radius-lg)',
                        border: '0.5px solid var(--dsw-alias-border-l2)',
                        background: 'var(--dsw-alias-markdown-code-block)',
                        display: 'flex',
                        flexDirection: 'column',
                        gap: 10,
                      }}
                    >
                      <div style={{ fontSize: 13, fontWeight: 500 }}>Spawn Parallel Worker</div>
                      <input
                        type="text"
                        className="dsh-modal-input"
                        style={{ height: 34, borderRadius: 'var(--dsw-radius-sm)', fontSize: 12.5 }}
                        placeholder="Optional initial task prompt…"
                        value={spawnPrompt}
                        onChange={(e) => setSpawnPrompt(e.target.value)}
                      />
                      <div style={{ display: 'flex', gap: 14, fontSize: 12.5, color: 'var(--dsw-alias-label-secondary)' }}>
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
                        className="dsh-btn-ghost"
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
        </div>
      </aside>
    </>
  );
}
