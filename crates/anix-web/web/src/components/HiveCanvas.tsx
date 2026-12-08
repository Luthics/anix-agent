import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  Copy,
  Info,
  Link2,
  Maximize2,
  Menu,
  MessageSquare,
  Minus,
  Plus,
  RefreshCw,
  RotateCcw,
  Sparkles,
  X,
} from 'lucide-react';
import type { EdgePulse, HiveSseStatus } from '../hooks/useHiveMesh';
import type { GlobalMeshNode, GlobalMeshView, HiveInviteResponse } from '../types';

interface HiveCanvasProps {
  isMobile: boolean;
  onOpenMobileMenu: () => void;
  onOpenInspector: () => void;
  mesh: GlobalMeshView | null;
  gateways: GlobalMeshNode[];
  spawnerHosts: Array<{ host: string; cap: string; online: boolean }>;
  entry: string;
  onChangeEntry: (next: string) => void;
  sseStatus: HiveSseStatus;
  refreshing: boolean;
  onRefresh: () => void;
  selectedNodeId: string | null;
  onSelectNode: (id: string) => void;
  highlightedEdge: { from: string; to: string } | null;
  pulses: EdgePulse[];
  invite: HiveInviteResponse | null;
  onLoadInvite: () => Promise<HiveInviteResponse | null>;
  onOpenSpawnModal: () => void;
  onChatOnNode: (nodeId: string | null) => void;
}

interface Point {
  x: number;
  y: number;
}

const POS_STORAGE_KEY = 'anix.hive.positions.v1';

function loadStoredPositions(): Record<string, Point> {
  try {
    const raw = localStorage.getItem(POS_STORAGE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as Record<string, Point>;
    return parsed && typeof parsed === 'object' ? parsed : {};
  } catch {
    return {};
  }
}

function saveStoredPositions(map: Record<string, Point>) {
  try {
    localStorage.setItem(POS_STORAGE_KEY, JSON.stringify(map));
  } catch {
    // Ignore quota errors
  }
}

function hexPoints(r: number): string {
  const pts: string[] = [];
  for (let i = 0; i < 6; i++) {
    const a = (Math.PI / 3) * i - Math.PI / 6;
    pts.push(`${(r * Math.cos(a)).toFixed(1)},${(r * Math.sin(a)).toFixed(1)}`);
  }
  return pts.join(' ');
}

function computeAutoLayout(mesh: GlobalMeshView, w: number, h: number): Record<string, Point> {
  const cx = w / 2;
  const cy = h / 2;
  const next: Record<string, Point> = {};

  const gateways = mesh.nodes.filter((n) => n.kind === 'gateway');
  const satellites = mesh.nodes.filter((n) => n.kind !== 'gateway');

  const gwRadius = gateways.length <= 1 ? 0 : Math.min(w, h) * 0.27;
  gateways.forEach((gw, idx) => {
    const angle = (2 * Math.PI * idx) / Math.max(gateways.length, 1) - Math.PI / 2;
    next[gw.id] = {
      x: cx + gwRadius * Math.cos(angle),
      y: cy + gwRadius * Math.sin(angle),
    };
  });

  const satByHost = new Map<string, GlobalMeshNode[]>();
  for (const s of satellites) {
    const host = s.host_gateway || gateways[0]?.id || '_root';
    const list = satByHost.get(host);
    if (list) list.push(s);
    else satByHost.set(host, [s]);
  }

  satByHost.forEach((list, hostId) => {
    const hostPos = next[hostId] ?? { x: cx, y: cy };
    const baseAngle =
      gateways.length <= 1 ? -Math.PI / 2 : Math.atan2(hostPos.y - cy, hostPos.x - cx);
    const orbit = 165;
    list.forEach((node, idx) => {
      const a =
        gateways.length <= 1
          ? (2 * Math.PI * idx) / Math.max(list.length, 1) - Math.PI / 2
          : baseAngle + (list.length === 1 ? 0 : (idx / (list.length - 1) - 0.5) * 1.45);
      next[node.id] = {
        x: hostPos.x + orbit * Math.cos(a),
        y: hostPos.y + orbit * Math.sin(a),
      };
    });
  });

  return next;
}

export function HiveCanvas({
  isMobile,
  onOpenMobileMenu,
  onOpenInspector,
  mesh,
  gateways,
  spawnerHosts,
  entry,
  onChangeEntry,
  sseStatus,
  refreshing,
  onRefresh,
  selectedNodeId,
  onSelectNode,
  highlightedEdge,
  pulses,
  invite,
  onLoadInvite,
  onOpenSpawnModal,
  onChatOnNode,
}: HiveCanvasProps) {
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const svgRef = useRef<SVGSVGElement | null>(null);

  const [positions, setPositions] = useState<Record<string, Point>>(() => loadStoredPositions());
  const [viewport, setViewport] = useState<{ x: number; y: number; scale: number }>({
    x: 0,
    y: 0,
    scale: 1,
  });
  const [inviteOpen, setInviteOpen] = useState(false);
  const [copiedCmd, setCopiedCmd] = useState(false);

  const dragNodeRef = useRef<{ id: string; startX: number; startY: number; origX: number; origY: number } | null>(null);
  const panRef = useRef<{ startX: number; startY: number; origX: number; origY: number } | null>(null);
  const activePointersRef = useRef<Map<number, { x: number; y: number }>>(new Map());
  const pinchRef = useRef<{ dist: number; scale: number; midX: number; midY: number; origX: number; origY: number } | null>(null);

  // Fill in positions for any newly discovered nodes without disturbing dragged nodes
  useEffect(() => {
    if (!mesh || mesh.nodes.length === 0) return;
    const rect = wrapRef.current?.getBoundingClientRect();
    const w = Math.max(rect?.width ?? 860, 560);
    const h = Math.max(rect?.height ?? 560, 420);
    setPositions((prev) => {
      const missing = mesh.nodes.some((n) => !prev[n.id]);
      if (!missing) return prev;
      const auto = computeAutoLayout(mesh, w, h);
      const merged = { ...auto, ...prev };
      saveStoredPositions(merged);
      return merged;
    });
  }, [mesh]);

  const handleResetLayout = useCallback(() => {
    if (!mesh) return;
    const rect = wrapRef.current?.getBoundingClientRect();
    const w = Math.max(rect?.width ?? 860, 560);
    const h = Math.max(rect?.height ?? 560, 420);
    const fresh = computeAutoLayout(mesh, w, h);
    setPositions(fresh);
    saveStoredPositions(fresh);
    setViewport({ x: 0, y: 0, scale: 1 });
  }, [mesh]);

  const handleFitView = useCallback(() => {
    if (!mesh || mesh.nodes.length === 0) {
      setViewport({ x: 0, y: 0, scale: 1 });
      return;
    }
    const rect = wrapRef.current?.getBoundingClientRect();
    const w = rect?.width ?? 860;
    const h = rect?.height ?? 560;
    let minX = Infinity;
    let maxX = -Infinity;
    let minY = Infinity;
    let maxY = -Infinity;
    for (const n of mesh.nodes) {
      const p = positions[n.id];
      if (!p) continue;
      minX = Math.min(minX, p.x - 85);
      maxX = Math.max(maxX, p.x + 85);
      minY = Math.min(minY, p.y - 60);
      maxY = Math.max(maxY, p.y + 60);
    }
    if (!Number.isFinite(minX)) {
      setViewport({ x: 0, y: 0, scale: 1 });
      return;
    }
    const bw = Math.max(maxX - minX, 200);
    const bh = Math.max(maxY - minY, 160);
    const scale = Math.max(0.55, Math.min(1.25, Math.min((w - 80) / bw, (h - 100) / bh)));
    const cx = (minX + maxX) / 2;
    const cy = (minY + maxY) / 2;
    setViewport({
      x: w / 2 - cx * scale,
      y: h / 2 - cy * scale,
      scale,
    });
  }, [mesh, positions]);

  const handleWheel = useCallback((e: React.WheelEvent<SVGSVGElement>) => {
    e.preventDefault();
    const rect = svgRef.current?.getBoundingClientRect();
    if (!rect) return;
    const mx = e.clientX - rect.left;
    const my = e.clientY - rect.top;
    const factor = e.deltaY < 0 ? 1.08 : 0.92;
    setViewport((prev) => {
      const nextScale = Math.max(0.45, Math.min(2.2, prev.scale * factor));
      const ratio = nextScale / prev.scale;
      return {
        scale: nextScale,
        x: mx - (mx - prev.x) * ratio,
        y: my - (my - prev.y) * ratio,
      };
    });
  }, []);

  const handleBgPointerDown = useCallback(
    (e: React.PointerEvent<SVGSVGElement>) => {
      if (e.button !== 0 && e.pointerType === 'mouse') return;
      activePointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
      e.currentTarget.setPointerCapture(e.pointerId);

      if (activePointersRef.current.size === 2) {
        dragNodeRef.current = null;
        panRef.current = null;
        const pts = Array.from(activePointersRef.current.values());
        const rect = svgRef.current?.getBoundingClientRect();
        const dist = Math.hypot(pts[1].x - pts[0].x, pts[1].y - pts[0].y) || 1;
        const midX = (pts[0].x + pts[1].x) / 2 - (rect?.left ?? 0);
        const midY = (pts[0].y + pts[1].y) / 2 - (rect?.top ?? 0);
        pinchRef.current = {
          dist,
          scale: viewport.scale,
          midX,
          midY,
          origX: viewport.x,
          origY: viewport.y,
        };
      } else if (activePointersRef.current.size === 1) {
        panRef.current = {
          startX: e.clientX,
          startY: e.clientY,
          origX: viewport.x,
          origY: viewport.y,
        };
      }
    },
    [viewport.scale, viewport.x, viewport.y],
  );

  const handlePointerMove = useCallback(
    (e: React.PointerEvent<SVGSVGElement>) => {
      if (activePointersRef.current.has(e.pointerId)) {
        activePointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
      }
      if (pinchRef.current && activePointersRef.current.size === 2) {
        const pts = Array.from(activePointersRef.current.values());
        const rect = svgRef.current?.getBoundingClientRect();
        const curDist = Math.hypot(pts[1].x - pts[0].x, pts[1].y - pts[0].y) || 1;
        const curMidX = (pts[0].x + pts[1].x) / 2 - (rect?.left ?? 0);
        const curMidY = (pts[0].y + pts[1].y) / 2 - (rect?.top ?? 0);
        const p = pinchRef.current;
        const nextScale = Math.max(0.45, Math.min(2.2, p.scale * (curDist / p.dist)));
        const ratio = nextScale / p.scale;
        setViewport({
          scale: nextScale,
          x: curMidX - (p.midX - p.origX) * ratio,
          y: curMidY - (p.midY - p.origY) * ratio,
        });
        return;
      }
      if (dragNodeRef.current) {
        const d = dragNodeRef.current;
        const dx = (e.clientX - d.startX) / viewport.scale;
        const dy = (e.clientY - d.startY) / viewport.scale;
        setPositions((prev) => ({
          ...prev,
          [d.id]: { x: d.origX + dx, y: d.origY + dy },
        }));
      } else if (panRef.current) {
        const p = panRef.current;
        setViewport((prev) => ({
          ...prev,
          x: p.origX + (e.clientX - p.startX),
          y: p.origY + (e.clientY - p.startY),
        }));
      }
    },
    [viewport.scale],
  );

  const handlePointerUp = useCallback((e: React.PointerEvent<SVGSVGElement>) => {
    activePointersRef.current.delete(e.pointerId);
    if (activePointersRef.current.size < 2) {
      pinchRef.current = null;
    }
    if (dragNodeRef.current) {
      dragNodeRef.current = null;
      setPositions((curr) => {
        saveStoredPositions(curr);
        return curr;
      });
    }
    if (activePointersRef.current.size === 0) {
      panRef.current = null;
    }
  }, []);

  const stats = useMemo(() => {
    if (!mesh) return { gw: 0, peers: 0, caps: 0, links: 0 };
    const capSet = new Set<string>();
    let gw = 0;
    let peers = 0;
    for (const n of mesh.nodes) {
      if (n.kind === 'gateway') gw += 1;
      else peers += 1;
      for (const c of n.capabilities) capSet.add(c);
    }
    return { gw, peers, caps: capSet.size, links: mesh.edges.length };
  }, [mesh]);

  const nodeMap = useMemo(() => {
    const m = new Map<string, GlobalMeshNode>();
    for (const n of mesh?.nodes ?? []) m.set(n.id, n);
    return m;
  }, [mesh]);

  const selectedNode = selectedNodeId ? nodeMap.get(selectedNodeId) ?? null : null;

  // Precompute SVG path strings for every edge so pulses can travel on the exact same curve
  const computedEdges = useMemo(() => {
    if (!mesh) return [];
    return mesh.edges
      .map((edge) => {
        const p1 = positions[edge.from];
        const p2 = positions[edge.to];
        if (!p1 || !p2) return null;

        const hasReverse = mesh.edges.some((e) => e.from === edge.to && e.to === edge.from);
        const fromNode = nodeMap.get(edge.from);
        const targetNode = nodeMap.get(edge.to);
        const isChannelLink = targetNode?.kind === 'channel';
        const isMesh = edge.kind === 'mesh';
        const isRelay = Boolean(edge.is_relay);

        const dx = p2.x - p1.x;
        const dy = p2.y - p1.y;
        const dist = Math.hypot(dx, dy) || 1;
        const ux = dx / dist;
        const uy = dy / dist;
        const nx = -uy;
        const ny = ux;
        const curveOffset = hasReverse ? 30 : 0;

        const padStart = fromNode?.kind === 'gateway' ? 48 : 38;
        const padEnd = targetNode?.kind === 'gateway' ? 50 : 40;
        const sx = p1.x + ux * padStart;
        const sy = p1.y + uy * padStart;
        const ex = p2.x - ux * padEnd;
        const ey = p2.y - uy * padEnd;
        const mx = (sx + ex) / 2 + nx * curveOffset;
        const my = (sy + ey) / 2 + ny * curveOffset;

        const d = `M ${sx.toFixed(1)} ${sy.toFixed(1)} Q ${mx.toFixed(1)} ${my.toFixed(1)} ${ex.toFixed(1)} ${ey.toFixed(1)}`;
        const lx = (sx + 2 * mx + ex) / 4 + nx * (hasReverse ? 12 : 0);
        const ly = (sy + 2 * my + ey) / 4 + ny * (hasReverse ? 12 : -10);

        const isHighlighted =
          highlightedEdge?.from === edge.from && highlightedEdge?.to === edge.to;

        return {
          edge,
          key: `${edge.from}->${edge.to}`,
          d,
          lx,
          ly,
          isMesh,
          isRelay,
          isChannelLink,
          hasReverse,
          isHighlighted,
        };
      })
      .filter((x): x is NonNullable<typeof x> => x !== null);
  }, [mesh, positions, nodeMap, highlightedEdge]);

  const edgePathMap = useMemo(() => {
    const m = new Map<string, string>();
    for (const item of computedEdges) {
      m.set(item.key, item.d);
    }
    return m;
  }, [computedEdges]);

  const toggleInvite = () => {
    const next = !inviteOpen;
    setInviteOpen(next);
    if (next) void onLoadInvite();
  };

  return (
    <div className="dsh-hive-stage">
      {/* Top Toolbar */}
      <div className="dsh-hive-toolbar">
        <div className="dsh-hive-toolbar-left">
          {isMobile && (
            <button
              type="button"
              className="dsh-icon-btn dsh-mobile-menu-btn"
              onClick={onOpenMobileMenu}
              aria-label="Open menu"
              title="Sessions & Views"
            >
              <Menu size={18} />
            </button>
          )}
          <div className="dsh-hive-title-group">
            <span className="dsh-hive-hex-badge" aria-hidden="true">
              <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" strokeWidth="2">
                <polygon points="12,2 21,7 21,17 12,22 3,17 3,7" fill="currentColor" fillOpacity="0.16" />
                <circle cx="12" cy="12" r="2.6" fill="currentColor" />
              </svg>
            </span>
            <span className="dsh-hive-title">Hive Mesh</span>
            <span className={`dsh-hive-sse-pill ${sseStatus}`}>
              <span className="dsh-hive-sse-dot" />
              {sseStatus === 'live'
                ? 'Live'
                : sseStatus === 'connecting'
                  ? 'Connecting'
                  : sseStatus === 'reconnecting'
                    ? 'Reconnecting'
                    : 'Offline'}
            </span>
          </div>

          <div className="dsh-hive-stats">
            <span className="dsh-hive-stat-pill">
              <b>{stats.gw}</b> GW
            </span>
            <span className="dsh-hive-stat-pill">
              <b>{stats.peers}</b> Peers
            </span>
            <span className="dsh-hive-stat-pill">
              <b>{stats.caps}</b> Caps
            </span>
            <span className="dsh-hive-stat-pill">
              <b>{stats.links}</b> Links
            </span>
          </div>
        </div>

        <div className="dsh-hive-toolbar-right">
          <button
            type="button"
            className="dsh-hive-btn primary"
            disabled={spawnerHosts.length === 0}
            title={
              spawnerHosts.length === 0
                ? 'Requires a host advertising cap://spawn.*'
                : 'Spawn a resident agent on any Hive host'
            }
            onClick={onOpenSpawnModal}
          >
            <Plus size={13} />
            <span className="dsh-hide-xs">Spawn Agent</span>
          </button>

          <div style={{ position: 'relative' }}>
            <button
              type="button"
              className={`dsh-hive-btn${inviteOpen ? ' active' : ''}`}
              onClick={toggleInvite}
              title="Invite another machine into this Hive mesh"
            >
              <Link2 size={13} />
              <span className="dsh-hide-xs">Invite</span>
            </button>

            {inviteOpen && (
              <div className="dsh-hive-popover">
                <div className="dsh-hive-popover-head">
                  <span>Connect Another Device</span>
                  <button type="button" className="dsh-icon-btn" onClick={() => setInviteOpen(false)}>
                    <X size={13} />
                  </button>
                </div>
                {!invite || !invite.ok ? (
                  <div className="dsh-hive-popover-muted">
                    {invite?.error || 'Loading invite details…'}
                  </div>
                ) : (
                  <>
                    <div className="dsh-hive-popover-muted">
                      Run on another Mac / Linux / Windows machine with <code>anix-agent</code>:
                    </div>
                    <div className="dsh-hive-invite-box">
                      <code>{invite.join_cmd}</code>
                      <button
                        type="button"
                        className="dsh-icon-btn"
                        title="Copy command"
                        onClick={() => {
                          if (!invite.join_cmd) return;
                          void navigator.clipboard.writeText(invite.join_cmd).then(() => {
                            setCopiedCmd(true);
                            window.setTimeout(() => setCopiedCmd(false), 1600);
                          });
                        }}
                      >
                        {copiedCmd ? <Check size={13} /> : <Copy size={13} />}
                      </button>
                    </div>
                    <div className="dsh-hive-popover-meta">
                      <span>URI: {invite.direct_uri}</span>
                      <span>
                        Auth: {invite.token_configured ? 'Shared token' : 'Open (set ANIX_HIVE_TOKEN for LAN/WAN)'}
                      </span>
                    </div>
                  </>
                )}
              </div>
            )}
          </div>

          <button
            type="button"
            className="dsh-hive-btn"
            onClick={onRefresh}
            title="Refresh federated mesh topology"
          >
            <RefreshCw size={13} className={refreshing ? 'dsh-spin' : undefined} />
          </button>

          <button
            type="button"
            className="dsh-hive-btn"
            onClick={handleFitView}
            title="Fit graph to view"
          >
            <Maximize2 size={13} />
          </button>

          {isMobile && (
            <button
              type="button"
              className="dsh-hive-btn"
              onClick={onOpenInspector}
              title="Open Node Inspector & Events"
            >
              <Info size={13} />
            </button>
          )}

          <button
            type="button"
            className="dsh-hive-btn dsh-hide-xs"
            onClick={handleResetLayout}
            title="Reset honeycomb layout"
          >
            <RotateCcw size={13} />
          </button>
        </div>
      </div>

      {/* Canvas Area */}
      <div className="dsh-hive-canvas-wrap" ref={wrapRef}>
        {/* Gateway Chips */}
        {gateways.length > 0 && (
          <div className="dsh-hive-gw-chips">
            {gateways.map((gw) => {
              const isSelected = gw.id === selectedNodeId;
              const isEntry =
                (entry === '' && gw.is_local) ||
                (entry !== '' && (gw.advertise === entry || `anixh://${gw.advertise}` === entry));
              return (
                <button
                  key={gw.id}
                  type="button"
                  className={`dsh-hive-gw-chip${isSelected ? ' selected' : ''}${isEntry ? ' entry' : ''}`}
                  title={gw.advertise ? `Click to inspect · Double-click to switch crawl entry (${gw.advertise})` : gw.id}
                  onClick={() => onSelectNode(gw.id)}
                  onDoubleClick={() => {
                    if (gw.is_local) onChangeEntry('');
                    else if (gw.advertise) onChangeEntry(gw.advertise);
                  }}
                >
                  <span className={`dsh-hive-dot ${gw.online ? 'ok' : 'err'}`} />
                  <span>{gw.id}</span>
                  {gw.is_local && <span className="dsh-hive-chip-tag">THIS</span>}
                  {gw.ewma_latency_ms != null && !gw.is_local && (
                    <span className="dsh-hive-chip-lat">{Math.round(gw.ewma_latency_ms)}ms</span>
                  )}
                </button>
              );
            })}
          </div>
        )}

        {/* Crawl errors banner */}
        {mesh && mesh.errors.length > 0 && (
          <div className="dsh-hive-err-banner">
            {mesh.errors.slice(0, 2).join(' · ')}
          </div>
        )}

        {/* Interactive Honeycomb SVG */}
        <svg
          ref={svgRef}
          className="dsh-hive-svg"
          onWheel={handleWheel}
          onPointerDown={handleBgPointerDown}
          onPointerMove={handlePointerMove}
          onPointerUp={handlePointerUp}
          onPointerCancel={handlePointerUp}
        >
          <defs>
            <pattern
              id="dshHexGrid"
              width="48"
              height="41.57"
              patternUnits="userSpaceOnUse"
              patternTransform={`translate(${viewport.x} ${viewport.y}) scale(${viewport.scale})`}
            >
              <path
                d="M24 0 L48 13.86 L48 41.57 M24 0 L0 13.86 L0 41.57"
                fill="none"
                stroke="var(--dsh-hive-grid)"
                strokeWidth="1"
              />
            </pattern>
            <marker
              id="dshArrowMesh"
              viewBox="0 0 10 10"
              refX="8"
              refY="5"
              markerWidth="6"
              markerHeight="6"
              orient="auto-start-reverse"
            >
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--dsh-hive-amber)" />
            </marker>
            <marker
              id="dshArrowRelay"
              viewBox="0 0 10 10"
              refX="8"
              refY="5"
              markerWidth="6"
              markerHeight="6"
              orient="auto-start-reverse"
            >
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--dsh-hive-violet)" />
            </marker>
            <marker
              id="dshArrowLocal"
              viewBox="0 0 10 10"
              refX="8"
              refY="5"
              markerWidth="5"
              markerHeight="5"
              orient="auto-start-reverse"
            >
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--dsh-hive-cyan)" />
            </marker>
            <marker
              id="dshArrowChannel"
              viewBox="0 0 10 10"
              refX="8"
              refY="5"
              markerWidth="5"
              markerHeight="5"
              orient="auto-start-reverse"
            >
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--dsh-hive-emerald)" />
            </marker>
          </defs>

          <rect width="100%" height="100%" fill="url(#dshHexGrid)" />

          <g transform={`translate(${viewport.x.toFixed(1)}, ${viewport.y.toFixed(1)}) scale(${viewport.scale.toFixed(3)})`}>
            {/* Edges Layer */}
            <g>
              {computedEdges.map(
                ({
                  edge,
                  key,
                  d,
                  lx,
                  ly,
                  isMesh,
                  isRelay,
                  isChannelLink,
                  hasReverse,
                  isHighlighted,
                }) => {
                  const stroke = isMesh
                    ? isRelay
                      ? 'var(--dsh-hive-violet)'
                      : 'var(--dsh-hive-amber)'
                    : isChannelLink
                      ? 'var(--dsh-hive-emerald)'
                      : 'var(--dsh-hive-cyan)';
                  const markerEnd = isMesh
                    ? isRelay
                      ? 'url(#dshArrowRelay)'
                      : 'url(#dshArrowMesh)'
                    : isChannelLink
                      ? 'url(#dshArrowChannel)'
                      : 'url(#dshArrowLocal)';
                  const lat = Math.round(edge.ewma_latency_ms || 0);
                  const dirHint = isChannelLink ? '⇄ ' : hasReverse ? `${edge.from}→ ` : '';
                  const label = `${dirHint}${edge.scheme}${isRelay ? '·relay' : ''} · φ${edge.pheromone_avg.toFixed(2)} · ${lat}ms`;

                  return (
                    <g key={key}>
                      {isHighlighted && (
                        <path
                          d={d}
                          fill="none"
                          stroke={stroke}
                          strokeOpacity={0.32}
                          strokeWidth={7}
                        />
                      )}
                      <path
                        d={d}
                        fill="none"
                        stroke={stroke}
                        strokeOpacity={edge.enabled ? (isHighlighted ? 1 : 0.72) : 0.25}
                        strokeWidth={isHighlighted ? 3 : isMesh ? 2.2 : 1.7}
                        markerEnd={markerEnd}
                        markerStart={isChannelLink ? 'url(#dshArrowChannel)' : undefined}
                        className={isMesh ? 'dsh-hive-edge-flow' : undefined}
                      />
                      <text
                        x={lx.toFixed(1)}
                        y={ly.toFixed(1)}
                        textAnchor="middle"
                        className="dsh-hive-edge-label"
                      >
                        {label}
                      </text>
                    </g>
                  );
                },
              )}

              {/* Live Animated Route Pulses */}
              {pulses.map((p) => {
                const pathD = edgePathMap.get(`${p.from}->${p.to}`);
                if (!pathD) return null;
                const fill =
                  p.kind === 'reject'
                    ? 'var(--dsh-hive-rose)'
                    : p.kind === 'complete' || p.kind === 'local_self'
                      ? 'var(--dsh-hive-emerald)'
                      : p.kind === 'reroute'
                        ? 'var(--dsh-hive-violet)'
                        : 'var(--dsh-hive-amber)';
                return (
                  <g key={p.id}>
                    <circle r="5" fill={fill} opacity="0.95">
                      <animateMotion dur="0.95s" repeatCount="1" path={pathD} />
                    </circle>
                    <circle r="9" fill={fill} opacity="0.28">
                      <animateMotion dur="0.95s" repeatCount="1" path={pathD} />
                    </circle>
                  </g>
                );
              })}
            </g>

            {/* Nodes Layer */}
            <g>
              {(mesh?.nodes ?? []).map((node) => {
                const pos = positions[node.id];
                if (!pos) return null;
                const isSelected = node.id === selectedNodeId;
                const isGw = node.kind === 'gateway';
                const isCh = node.kind === 'channel';
                const isSp = node.kind === 'spawner';

                const stroke = isGw
                  ? node.online
                    ? 'var(--dsh-hive-amber)'
                    : 'var(--dsh-hive-rose)'
                  : isCh
                    ? 'var(--dsh-hive-emerald)'
                    : isSp
                      ? 'var(--dsh-hive-violet)'
                      : 'var(--dsh-hive-cyan)';

                return (
                  <g
                    key={node.id}
                    className="dsh-hive-node"
                    transform={`translate(${pos.x.toFixed(1)}, ${pos.y.toFixed(1)})`}
                    onPointerDown={(e) => {
                      e.stopPropagation();
                      onSelectNode(node.id);
                      dragNodeRef.current = {
                        id: node.id,
                        startX: e.clientX,
                        startY: e.clientY,
                        origX: pos.x,
                        origY: pos.y,
                      };
                      svgRef.current?.setPointerCapture(e.pointerId);
                    }}
                  >
                    {isGw ? (
                      <>
                        {isSelected && (
                          <polygon
                            points={hexPoints(53)}
                            fill="none"
                            stroke={stroke}
                            strokeOpacity={0.28}
                            strokeWidth="4"
                          />
                        )}
                        <polygon
                          points={hexPoints(46)}
                          fill={isSelected ? 'var(--dsh-hive-node-selected-amber)' : 'var(--dsh-hive-node-bg)'}
                          stroke={stroke}
                          strokeWidth={isSelected ? '2.8' : '2'}
                        />
                        {node.is_local && (
                          <polygon
                            points={hexPoints(40)}
                            fill="none"
                            stroke={stroke}
                            strokeOpacity={0.32}
                            strokeWidth="1"
                            strokeDasharray="3 3"
                          />
                        )}
                        <text y="-14" textAnchor="middle" className="dsh-hive-node-kicker" fill={stroke}>
                          {node.os ? `${node.os}/${node.arch || ''}` : 'gateway'}
                        </text>
                        <text y="4" textAnchor="middle" className="dsh-hive-node-title">
                          {node.id.length > 15 ? `${node.id.slice(0, 14)}…` : node.id}
                        </text>
                        <text y="19" textAnchor="middle" className="dsh-hive-node-sub">
                          {node.is_local ? 'this host' : node.advertise || ''}
                        </text>
                        {node.capabilities.some((c) => c.startsWith('spawn.')) && (
                          <text
                            y="33"
                            textAnchor="middle"
                            className="dsh-hive-node-kicker"
                            fill="var(--dsh-hive-violet)"
                            style={{ fontSize: '8.5px' }}
                          >
                            SPAWN
                          </text>
                        )}
                        <circle
                          cx="28"
                          cy="-28"
                          r="4.5"
                          fill={node.online ? 'var(--dsh-hive-emerald)' : 'var(--dsh-hive-rose)'}
                        />
                      </>
                    ) : (
                      <>
                        <rect
                          x="-68"
                          y="-25"
                          width="136"
                          height="50"
                          rx={isCh ? 20 : isSp ? 12 : 9}
                          fill={isSelected ? 'var(--dsh-hive-node-selected)' : 'var(--dsh-hive-node-bg)'}
                          stroke={stroke}
                          strokeWidth={isSelected ? '2.5' : '1.7'}
                        />
                        <text y="-7" textAnchor="middle" className="dsh-hive-node-kicker" fill={stroke}>
                          {isCh ? 'CHANNEL' : isSp ? 'SPAWNER' : 'AGENT'}
                        </text>
                        <text y="11" textAnchor="middle" className="dsh-hive-node-title">
                          {node.id.length > 17 ? `${node.id.slice(0, 16)}…` : node.id}
                        </text>
                        <circle
                          cx="54"
                          cy="-14"
                          r="4"
                          fill={node.online ? 'var(--dsh-hive-emerald)' : 'var(--dsh-hive-rose)'}
                        />
                      </>
                    )}
                  </g>
                );
              })}
            </g>
          </g>
        </svg>

        {/* Empty state when Hive disabled */}
        {mesh && !mesh.ok && mesh.nodes.length === 0 && (
          <div className="dsh-hive-empty">
            <Sparkles size={20} style={{ color: 'var(--dsh-hive-amber)' }} />
            <div style={{ fontWeight: 500, fontSize: 14 }}>Hive Mesh Not Active</div>
            <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-label-secondary)', maxWidth: 360 }}>
              Run <code>anix-agent daemon restart</code> or <code>anix-agent hive invite</code> to activate local Mesh routing & peers.
            </div>
          </div>
        )}

        {/* Bottom-left Legend */}
        <div className="dsh-hive-legend">
          <span className="dsh-hive-legend-item">
            <span className="dsh-hive-dot" style={{ background: 'var(--dsh-hive-amber)' }} />
            Gateway
          </span>
          <span className="dsh-hive-legend-item">
            <span className="dsh-hive-dot" style={{ background: 'var(--dsh-hive-emerald)' }} />
            Channel
          </span>
          <span className="dsh-hive-legend-item">
            <span className="dsh-hive-dot" style={{ background: 'var(--dsh-hive-cyan)' }} />
            Agent
          </span>
        </div>

        {/* Bottom-right Zoom & Quick Chat on Selected Node */}
        <div className="dsh-hive-bottom-right">
          {isMobile && selectedNode && (
            <button
              type="button"
              className="dsh-hive-btn"
              style={{ height: 30, borderRadius: 999 }}
              onClick={onOpenInspector}
            >
              <Info size={13} />
              <span>Inspect</span>
            </button>
          )}
          {selectedNode && selectedNode.kind === 'gateway' && selectedNode.online && (
            <button
              type="button"
              className="dsh-hive-chat-cta"
              onClick={() => onChatOnNode(selectedNode.is_local ? null : selectedNode.id)}
              title={
                selectedNode.is_local
                  ? 'Switch to Chat on this machine'
                  : `Switch to Chat running on ${selectedNode.id}`
              }
            >
              <MessageSquare size={13} />
              <span>Chat on {selectedNode.is_local ? 'this host' : selectedNode.id}</span>
            </button>
          )}

          <div className="dsh-hive-zoom-group">
            <button
              type="button"
              className="dsh-hive-zoom-btn"
              title="Zoom out"
              onClick={() =>
                setViewport((v) => ({ ...v, scale: Math.max(0.45, +(v.scale * 0.88).toFixed(2)) }))
              }
            >
              <Minus size={12} />
            </button>
            <span className="dsh-hive-zoom-pct">{Math.round(viewport.scale * 100)}%</span>
            <button
              type="button"
              className="dsh-hive-zoom-btn"
              title="Zoom in"
              onClick={() =>
                setViewport((v) => ({ ...v, scale: Math.min(2.2, +(v.scale * 1.12).toFixed(2)) }))
              }
            >
              <Plus size={12} />
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
