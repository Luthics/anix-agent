import { useEffect, useState } from 'react';
import { Cpu, MessageSquare, Play, Send, Settings, Square, Terminal, X } from 'lucide-react';
import { execHiveCommand, sendHiveMessage, type HiveExecResponseDto } from '../api';
import { fmtClock as fmtTime, fmtUptime } from '../lib/format';
import { isLightNode } from '../lib/lightNode';
import type { GlobalMeshEvent, GlobalMeshNode, GlobalMeshView } from '../types';

interface HiveInspectorProps {
  width: number;
  isMobile: boolean;
  open: boolean;
  onClose: () => void;
  onResize: (w: number) => void;
  mesh: GlobalMeshView | null;
  selectedNodeId: string | null;
  onSelectNode: (id: string) => void;
  onHighlightEdge: (edge: { from: string; to: string } | null) => void;
  onTriggerPulse: (from: string, to: string, kind?: string) => void;
  onRefreshMesh: () => void;
  onChatOnNode: (nodeId: string | null) => void;
  onConfigureNode: (nodeId: string | null) => void;
  onToast: (msg: string, kind?: 'info' | 'error' | 'success') => void;
}

export function HiveInspector({
  width,
  isMobile,
  open,
  onClose,
  onResize,
  mesh,
  selectedNodeId,
  onSelectNode,
  onHighlightEdge,
  onTriggerPulse,
  onRefreshMesh,
  onChatOnNode,
  onConfigureNode,
  onToast,
}: HiveInspectorProps) {
  const [dragging, setDragging] = useState(false);
  const [sendTarget, setSendTarget] = useState('');
  const [sendBody, setSendBody] = useState('ping from anix-agent web');
  const [sending, setSending] = useState(false);
  const [sendResult, setSendResult] = useState<string | null>(null);
  const [stoppingId, setStoppingId] = useState<string | null>(null);
  const [toolMode, setToolMode] = useState<'exec' | 'route'>('exec');
  const [execCmd, setExecCmd] = useState('');
  const [execCwd, setExecCwd] = useState('');
  const [execRunning, setExecRunning] = useState(false);
  const [execResult, setExecResult] = useState<HiveExecResponseDto | null>(null);

  useEffect(() => {
    if (!dragging) return;
    const onMove = (e: MouseEvent) => {
      const next = Math.min(620, Math.max(310, window.innerWidth - e.clientX));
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

  const selectedNode: GlobalMeshNode | null =
    mesh?.nodes.find((n) => n.id === selectedNodeId) ?? mesh?.nodes[0] ?? null;
  const selectedIsLight = isLightNode(selectedNode);

  useEffect(() => {
    if (!sendTarget && selectedNode) {
      setSendTarget(`peer://${selectedNode.id}`);
    }
  }, [selectedNode, sendTarget]);

  useEffect(() => {
    if (selectedIsLight && toolMode === 'exec') {
      setToolMode('route');
    }
  }, [selectedIsLight, toolMode]);

  const canStopSpawnedAgent = Boolean(
    selectedNode &&
      selectedNode.kind === 'agent' &&
      selectedNode.host_gateway &&
      mesh?.nodes.some((n) =>
        n.capabilities.includes(`spawn.${selectedNode.host_gateway}`),
      ),
  );

  const handleStopAgent = async () => {
    if (!selectedNode || !selectedNode.host_gateway) return;
    setStoppingId(selectedNode.id);
    try {
      const target = `cap://spawn.${selectedNode.host_gateway}`;
      const res = await sendHiveMessage(
        target,
        JSON.stringify({ op: 'stop', id: selectedNode.id }),
        true,
        15,
      );
      if (res.ok) {
        onToast(`Stopped agent ${selectedNode.id}`, 'success');
        onRefreshMesh();
      } else {
        onToast(res.error || res.reply || 'Failed to stop agent', 'error');
      }
    } catch (err) {
      onToast((err as Error).message, 'error');
    } finally {
      setStoppingId(null);
    }
  };

  const handleExec = async () => {
    const targetNode =
      selectedNode?.kind === 'gateway'
        ? selectedNode.id
        : selectedNode?.host_gateway ?? mesh?.local_node_id;
    if (!targetNode || !execCmd.trim()) return;
    setExecRunning(true);
    setExecResult(null);
    try {
      const res = await execHiveCommand({
        target: targetNode,
        cmd: execCmd.trim(),
        cwd: execCwd.trim() || undefined,
        timeout_sec: 120,
      });
      setExecResult(res);
      if (mesh?.local_node_id && targetNode !== mesh.local_node_id) {
        onTriggerPulse(mesh.local_node_id, targetNode, res.ok ? 'complete' : 'reject');
      }
      onRefreshMesh();
    } catch (err) {
      setExecResult({ ok: false, error: (err as Error).message });
    } finally {
      setExecRunning(false);
    }
  };

  const handleSend = async () => {
    if (!sendTarget.trim() || !sendBody.trim()) return;
    setSending(true);
    setSendResult(null);
    try {
      const res = await sendHiveMessage(sendTarget.trim(), sendBody.trim(), true, 20);
      setSendResult(
        res.ok
          ? res.reply || 'OK'
          : res.error || res.reply || `exit=${res.exit_code ?? 1}`,
      );
      if (mesh?.local_node_id && selectedNode && selectedNode.id !== mesh.local_node_id) {
        onTriggerPulse(mesh.local_node_id, selectedNode.id, res.ok ? 'complete' : 'reject');
      }
      onRefreshMesh();
    } catch (err) {
      setSendResult(`Error: ${(err as Error).message}`);
    } finally {
      setSending(false);
    }
  };

  const handleEventClick = (ev: GlobalMeshEvent) => {
    if (ev.node_id) onSelectNode(ev.node_id);
    if (ev.node_id && ev.peer_id) {
      onHighlightEdge({ from: ev.node_id, to: ev.peer_id });
      onTriggerPulse(ev.node_id, ev.peer_id, ev.kind);
      window.setTimeout(() => onHighlightEdge(null), 2400);
    }
  };

  const pheromones = selectedNode ? Object.entries(selectedNode.pheromones ?? {}) : [];

  if (isMobile && !open) return null;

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
        className={`anix-right-panel anix-hive-inspector${isMobile ? ' mobile-sheet' : ''}`}
        style={isMobile ? undefined : { width }}
      >
        {isMobile && (
          <div className="anix-sheet-handle-row" onClick={onClose}>
            <span className="anix-sheet-handle" />
          </div>
        )}

        {/* Section 1: Node Inspector */}
        <div className="anix-hive-sec anix-hive-sec-node">
          <div className="anix-hive-sec-head">
            <span>Node Inspector</span>
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              {selectedNode && (
                <span className={`anix-hive-badge ${selectedNode.online ? 'ok' : 'err'}`}>
                  {selectedIsLight ? 'IOT' : selectedNode.kind.toUpperCase()} ·{' '}
                  {selectedNode.online ? 'ONLINE' : 'OFFLINE'}
                </span>
              )}
              {isMobile && (
                <button type="button" className="anix-icon-btn" onClick={onClose} title="Close">
                  <X size={15} />
                </button>
              )}
            </span>
          </div>

        {!selectedNode ? (
          <div className="anix-hive-muted">Click any node in the honeycomb graph to inspect.</div>
        ) : (
          <>
            <div className="anix-hive-kv">
              <span className="k">ID</span>
              <span className="v">{selectedNode.id}</span>

              <span className="k">Endpoint</span>
              <span className="v">{selectedNode.endpoint || '-'}</span>

              <span className="k">Host</span>
              <span className="v">
                {selectedNode.os
                  ? `${selectedNode.os}/${selectedNode.arch || ''}`
                  : selectedNode.host_gateway
                    ? `on ${selectedNode.host_gateway}`
                    : '-'}
              </span>

              <span className="k">Inflight</span>
              <span className="v">{selectedNode.inflight}</span>

              {selectedNode.uptime_ms != null && (
                <>
                  <span className="k">Uptime</span>
                  <span className="v">{fmtUptime(selectedNode.uptime_ms)}</span>
                </>
              )}
              {selectedNode.ewma_latency_ms != null &&
                selectedNode.ewma_latency_ms > 0 &&
                (selectedNode.successes > 0 || Math.abs(selectedNode.ewma_latency_ms - 500) > 0.5) && (
                  <>
                    <span className="k">Latency</span>
                    <span className="v">{Math.round(selectedNode.ewma_latency_ms)} ms</span>
                  </>
                )}
              {(selectedNode.successes > 0 || selectedNode.failures > 0) && (
                <>
                  <span className="k">OK / Fail</span>
                  <span className="v">
                    {selectedNode.successes} / {selectedNode.failures}
                  </span>
                </>
              )}
            </div>

            {/* Action buttons */}
            <div className="anix-hive-node-actions">
              {selectedNode.kind === 'gateway' && selectedIsLight && (
                <button
                  type="button"
                  className="anix-hive-btn primary"
                  onClick={() => onChatOnNode(selectedNode.id)}
                >
                  <Cpu size={12} />
                  <span>Open IoT Console</span>
                </button>
              )}
              {selectedNode.kind === 'gateway' && !selectedIsLight && selectedNode.online && (
                <>
                  <button
                    type="button"
                    className="anix-hive-btn primary"
                    onClick={() => onChatOnNode(selectedNode.is_local ? null : selectedNode.id)}
                  >
                    <MessageSquare size={12} />
                    <span>Chat on {selectedNode.is_local ? 'this host' : selectedNode.id}</span>
                  </button>
                  <button
                    type="button"
                    className="anix-hive-btn"
                    onClick={() => onConfigureNode(selectedNode.is_local ? null : selectedNode.id)}
                  >
                    <Settings size={12} />
                    <span>Configure</span>
                  </button>
                </>
              )}
              <button
                type="button"
                className="anix-hive-btn"
                onClick={() => setSendTarget(`peer://${selectedNode.id}`)}
              >
                Ping Peer
              </button>
              {canStopSpawnedAgent && (
                <button
                  type="button"
                  className="anix-hive-btn danger"
                  disabled={stoppingId === selectedNode.id}
                  onClick={() => void handleStopAgent()}
                >
                  <Square size={11} />
                  <span>{stoppingId === selectedNode.id ? 'Stopping…' : 'Stop'}</span>
                </button>
              )}
            </div>

            {/* Node Labels (hiding internal cap.provider.* routing keys) */}
            {(() => {
              const visibleLabels = Object.entries(selectedNode.labels ?? {}).filter(
                ([k]) => !k.startsWith('cap.provider.'),
              );
              if (visibleLabels.length === 0) return null;
              return (
                <div className="anix-hive-caps" style={{ marginTop: 4 }}>
                  {visibleLabels.map(([k, v]) => (
                    <span
                      key={k}
                      className="anix-hive-cap-pill"
                      style={{ cursor: 'default', opacity: 0.85 }}
                      title={`Label ${k}=${v}`}
                    >
                      {k}={v}
                    </span>
                  ))}
                </div>
              );
            })()}

            {/* Capabilities pills */}
            {selectedNode.capabilities.length > 0 && (
              <div className="anix-hive-caps">
                {selectedNode.capabilities.map((cap) => {
                  const isNotify = cap.startsWith('notify.') || cap.startsWith('im.');
                  const provider = selectedNode.labels?.[`cap.provider.${cap}`];
                  const isCore = ['ping', 'exec', 'notify', 'spawn', 'wf', 'describe', 'tool'].some(
                    (p) => cap === p || cap.startsWith(`${p}.`),
                  );
                  const isPluginCap = Boolean(provider) || !isCore;
                  return (
                    <button
                      key={cap}
                      type="button"
                      className={`anix-hive-cap-pill${isNotify ? ' notify' : ''}`}
                      style={
                        isPluginCap && !isNotify
                          ? {
                              borderColor:
                                'color-mix(in srgb, var(--anix-alias-brand-primary) 50%, transparent)',
                              background:
                                'color-mix(in srgb, var(--anix-alias-brand-primary) 12%, transparent)',
                              color: 'var(--anix-alias-brand-primary)',
                            }
                          : undefined
                      }
                      title={
                        provider
                          ? `Provided by ${provider} — click to target cap://${cap}`
                          : `Click to target cap://${cap}`
                      }
                      onClick={() => setSendTarget(`cap://${cap}`)}
                    >
                      {cap}
                    </button>
                  );
                })}
              </div>
            )}

            {/* Pheromone weights */}
            {pheromones.length > 0 && (
              <div className="anix-hive-pheromones">
                <div className="anix-hive-subhead">Pheromone Weights (φ)</div>
                {pheromones.slice(0, 6).map(([cap, weight]) => {
                  const pct = Math.max(4, Math.min(100, Math.round(weight * 100)));
                  return (
                    <div key={cap} className="anix-hive-ph-row">
                      <span className="anix-hive-ph-cap" title={cap}>
                        {cap}
                      </span>
                      <div className="anix-hive-ph-bar">
                        <div className="anix-hive-ph-fill" style={{ width: `${pct}%` }} />
                      </div>
                      <span className="anix-hive-ph-val">{weight.toFixed(2)}</span>
                    </div>
                  );
                })}
              </div>
            )}
          </>
        )}
      </div>

      {/* Section 2: Quick Remote Exec / Route Tester */}
      <div className="anix-hive-sec">
        <div className="anix-hive-sec-head" style={{ justifyContent: 'space-between' }}>
          <div style={{ display: 'flex', gap: 6 }}>
            <button
              type="button"
              className={`anix-hive-btn${toolMode === 'exec' ? ' primary' : ''}`}
              style={{ padding: '2px 8px', fontSize: 11 }}
              onClick={() => setToolMode('exec')}
            >
              <Terminal size={11} />
              <span>Remote Exec</span>
            </button>
            <button
              type="button"
              className={`anix-hive-btn${toolMode === 'route' ? ' primary' : ''}`}
              style={{ padding: '2px 8px', fontSize: 11 }}
              onClick={() => setToolMode('route')}
            >
              <Send size={11} />
              <span>Route / Ping</span>
            </button>
          </div>
          {toolMode === 'exec' && selectedNode && (
            <span style={{ fontSize: 10.5, fontFamily: 'var(--anix-font-family-code)', opacity: 0.75 }}>
              {selectedNode.kind === 'gateway' ? selectedNode.id : selectedNode.host_gateway}
            </span>
          )}
        </div>

        {toolMode === 'exec' ? (
          <div className="anix-hive-send-form">
            <div className="anix-hive-send-row">
              <input
                type="text"
                className="anix-modal-input anix-hive-input"
                placeholder="Command (e.g. cargo test --workspace)"
                value={execCmd}
                onChange={(e) => setExecCmd(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && !execRunning) void handleExec();
                }}
              />
              <button
                type="button"
                className="anix-hive-btn primary"
                disabled={execRunning || !execCmd.trim() || !selectedNode}
                onClick={() => void handleExec()}
              >
                <Play size={11} />
                <span>{execRunning ? '…' : 'Run'}</span>
              </button>
            </div>
            <input
              type="text"
              className="anix-modal-input anix-hive-input"
              placeholder="Optional working dir (cwd)…"
              value={execCwd}
              onChange={(e) => setExecCwd(e.target.value)}
            />
            {execResult && (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                <div
                  style={{
                    display: 'flex',
                    alignItems: 'center',
                    gap: 8,
                    fontSize: 11,
                    fontFamily: 'var(--anix-font-family-code)',
                  }}
                >
                  <span
                    style={{
                      color: execResult.ok
                        ? 'var(--anix-alias-state-success-primary, #16a34a)'
                        : 'var(--anix-alias-state-error-primary)',
                      fontWeight: 600,
                    }}
                  >
                    exit {execResult.exit_code ?? (execResult.ok ? 0 : 1)}
                    {execResult.timed_out ? ' (timeout)' : ''}
                  </span>
                  {execResult.duration_ms != null && (
                    <span style={{ opacity: 0.7 }}>{execResult.duration_ms}ms</span>
                  )}
                </div>
                <pre className="anix-hive-send-result" style={{ maxHeight: 180, overflowY: 'auto' }}>
                  {[execResult.stdout, execResult.stderr, execResult.error]
                    .filter((s) => s && s.length > 0)
                    .join('\n') || '(no output)'}
                </pre>
              </div>
            )}
          </div>
        ) : (
          <div className="anix-hive-send-form">
            <div className="anix-hive-send-row">
              <input
                type="text"
                className="anix-modal-input anix-hive-input"
                placeholder="peer://<node> or cap://..."
                value={sendTarget}
                onChange={(e) => setSendTarget(e.target.value)}
              />
              <button
                type="button"
                className="anix-hive-btn primary"
                disabled={sending || !sendTarget.trim() || !sendBody.trim()}
                onClick={() => void handleSend()}
              >
                <Send size={12} />
                <span>{sending ? '…' : 'Send'}</span>
              </button>
            </div>
            <textarea
              rows={2}
              className="anix-modal-input anix-hive-textarea"
              placeholder="Message payload…"
              value={sendBody}
              onChange={(e) => setSendBody(e.target.value)}
            />
            {sendResult !== null && <pre className="anix-hive-send-result">{sendResult}</pre>}
          </div>
        )}
      </div>

      {/* Section 3: Live Mesh Events */}
      <div className="anix-hive-events">
        <div className="anix-hive-sec-head">
          <span>Live Mesh Events</span>
          <span className="anix-hive-ev-count">{mesh?.events.length ?? 0}</span>
        </div>

        {(mesh?.events ?? []).length === 0 ? (
          <div className="anix-hive-muted">
            No routing events yet. Send a routed envelope to watch hops pulse in real time.
          </div>
        ) : (
          <div className="anix-hive-ev-list">
            {(mesh?.events ?? []).map((ev) => (
              <button
                key={`${ev.node_id}-${ev.seq}-${ev.ts_ms}`}
                type="button"
                className="anix-hive-ev-row"
                onClick={() => handleEventClick(ev)}
              >
                <div className="anix-hive-ev-head">
                  <span className={`anix-hive-ev-tag ${ev.kind}`}>{ev.kind}</span>
                  <span className="anix-hive-ev-node">
                    {ev.node_id}
                    {ev.peer_id ? ` → ${ev.peer_id}` : ''}
                  </span>
                  <span className="anix-hive-ev-time">{fmtTime(ev.ts_ms)}</span>
                </div>
                <div className="anix-hive-ev-target">{ev.target}</div>
                {ev.detail && <div className="anix-hive-ev-detail">{ev.detail}</div>}
              </button>
            ))}
          </div>
        )}
      </div>
    </aside>
    </>
  );
}
