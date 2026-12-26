import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Bell,
  ChevronDown,
  Info,
  Link2,
  Maximize2,
  Menu,
  MessageSquare,
  Minus,
  Plus,
  RefreshCw,
  RotateCcw,
  Search,
  ShieldCheck,
  SlidersHorizontal,
  Sparkles,
  X,
} from 'lucide-react';
import { type DisplayPrefs, hiveWindowShortLabel } from '../hooks/useDisplayPrefs';
import type { EdgePulse, HiveSseStatus } from '../hooks/useHiveMesh';
import { cleanSessionTitle, folderBaseName } from '../lib/format';
import { isLightNode } from '../lib/lightNode';
import type { GlobalMeshEdge, GlobalMeshNode, GlobalMeshView, SessionListItem } from '../types';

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
  onSelectNode: (id: string | null) => void;
  highlightedEdge: { from: string; to: string } | null;
  pulses: EdgePulse[];
  agentsByNode: Record<string, SessionListItem[]>;
  totalActiveAgents: number;
  onOpenAgentSession: (hostNodeId: string | null, sessionId: string) => void;
  onOpenSpawnModal: () => void;
  onOpenSecurity: (tab?: 'nodes' | 'policy' | 'sessions') => void;
  unreadNotifications: number;
  onOpenNotifications: () => void;
  onOpenCommandPalette: () => void;
  onChatOnNode: (nodeId: string | null) => void;
  displayPrefs: DisplayPrefs;
  onOpenDisplaySettings: () => void;
}

interface Point {
  x: number;
  y: number;
}

interface HoveredAgentTooltip {
  hostNode: GlobalMeshNode;
  agent: SessionListItem;
  clientX: number;
  clientY: number;
}

const POS_STORAGE_KEY = 'anix.hive.positions.v2';

// Honeycomb orbital slots around a host hexagon (avoiding bottom +90deg where the nameplate sits)
const AGENT_RING1_ANGLES_DEG = [-90, -142, -38, -172, -8, 152];
const AGENT_RING2_ANGLES_DEG = [-116, -64, -158, -22, 174, 6];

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

export function isPublicAdvertise(adv?: string | null): boolean {
  if (!adv) return false;
  const host = adv.replace(/^[a-z]+:\/\//i, '').split(':')[0];
  if (!host || host === 'localhost') return false;
  if (
    host.startsWith('10.') ||
    host.startsWith('127.') ||
    host.startsWith('192.168.') ||
    host.startsWith('100.')
  ) {
    return false;
  }
  if (host.startsWith('172.')) {
    const second = Number(host.split('.')[1]);
    if (second >= 16 && second <= 31) return false;
  }
  return /^\d+\.\d+\.\d+\.\d+$/.test(host) || host.includes('.');
}

export function computeAutoLayout(mesh: GlobalMeshView, w: number, h: number): Record<string, Point> {
  const cx = w / 2;
  const cy = h / 2;
  const next: Record<string, Point> = {};

  const gateways = [...mesh.nodes.filter((n) => n.kind === 'gateway')].sort((a, b) => {
    // Anchor public relay/infra gateways at the top, then local host, then alphabetical
    const aPub = isPublicAdvertise(a.advertise) ? 1 : 0;
    const bPub = isPublicAdvertise(b.advertise) ? 1 : 0;
    if (aPub !== bPub) return bPub - aPub;
    if (a.is_local !== b.is_local) return a.is_local ? -1 : 1;
    return a.id.localeCompare(b.id);
  });
  const satellites = mesh.nodes.filter((n) => n.kind !== 'gateway');

  if (gateways.length <= 1) {
    if (gateways[0]) next[gateways[0].id] = { x: cx, y: cy };
  } else if (gateways.length <= 8) {
    const gwRadius = Math.max(200, Math.min(w, h) * 0.31);
    gateways.forEach((gw, idx) => {
      const angle = (2 * Math.PI * idx) / gateways.length - Math.PI / 2;
      next[gw.id] = {
        x: cx + gwRadius * Math.cos(angle),
        y: cy + gwRadius * Math.sin(angle),
      };
    });
  } else {
    // Concentric honeycomb rings that scale cleanly to 100+ nodes
    let placed = 0;
    let ring = 0;
    while (placed < gateways.length) {
      const cap = ring === 0 ? 6 : 6 * (ring + 1);
      const count = Math.min(cap, gateways.length - placed);
      const radius = 210 + ring * 200;
      for (let i = 0; i < count; i++) {
        const gw = gateways[placed + i];
        const angle = (2 * Math.PI * i) / count - Math.PI / 2 + (ring % 2) * (Math.PI / count);
        next[gw.id] = {
          x: cx + radius * Math.cos(angle),
          y: cy + radius * Math.sin(angle),
        };
      }
      placed += count;
      ring += 1;
    }
  }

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

export function isMeasuredLatency(edge: GlobalMeshEdge | undefined): boolean {
  if (!edge) return false;
  if (edge.ewma_latency_ms <= 0) return false;
  if (edge.successes > 0) return true;
  // Router initializes unprobed edges with 500ms default; hide that placeholder noise
  return Math.abs(edge.ewma_latency_ms - 500) > 0.5;
}

function formatOsShort(os?: string | null): string {
  const v = (os || '').toLowerCase();
  if (v === 'macos' || v === 'darwin') return 'macOS';
  if (v === 'windows') return 'Win';
  if (v === 'linux') return 'Linux';
  return os ? os.slice(0, 6) : 'Node';
}

function formatArchShort(arch?: string | null): string {
  const v = (arch || '').toLowerCase();
  if (v === 'aarch64' || v === 'arm64') return 'arm64';
  if (v === 'x86_64' || v === 'amd64') return 'x64';
  return v.slice(0, 6);
}

function formatHostSubtitle(node: GlobalMeshNode): string {
  if (node.is_local) return 'this host';
  if (!node.advertise || node.advertise.startsWith('local://')) {
    return node.relay_connected ? 'NAT · relay' : 'outbound';
  }
  const bare = node.advertise.replace(/^[a-z]+:\/\//i, '');
  // Strip default :19001 port to keep nameplate crisp
  return bare.endsWith(':19001') ? bare.slice(0, -6) : bare;
}

function agentAccentColor(agent: SessionListItem): string {
  if (agent.has_pending_approval || agent.has_pending_elicitation) {
    return 'var(--anix-hive-rose)';
  }
  const p = (agent.acp_profile || '').toLowerCase();
  if (p === 'agy') return 'var(--anix-hive-cyan)';
  if (p === 'codex') return 'var(--anix-hive-emerald)';
  if (p) return 'var(--anix-hive-violet)';
  return 'var(--anix-hive-amber)';
}

function agentMonogram(agent: SessionListItem): string {
  const p = (agent.acp_profile || '').toLowerCase();
  if (p === 'agy') return 'AG';
  if (p === 'codex') return 'CX';
  if (p === 'claude') return 'CL';
  if (p === 'gemini') return 'GM';
  if (p) return p.slice(0, 2).toUpperCase();
  return 'NX';
}

function agentOrbitOffset(idx: number): Point {
  if (idx < AGENT_RING1_ANGLES_DEG.length) {
    const rad = (AGENT_RING1_ANGLES_DEG[idx] * Math.PI) / 180;
    return { x: Math.cos(rad) * 62, y: Math.sin(rad) * 62 };
  }
  const r2Offset = idx - AGENT_RING1_ANGLES_DEG.length;
  if (r2Offset < AGENT_RING2_ANGLES_DEG.length) {
    const rad = (AGENT_RING2_ANGLES_DEG[r2Offset] * Math.PI) / 180;
    return { x: Math.cos(rad) * 88, y: Math.sin(rad) * 88 };
  }
  // Dynamically expand concentric outer rings so arbitrary agent counts never overlap
  // while keeping a clean bottom corridor around +90deg for the host nameplate.
  let rem = r2Offset - AGENT_RING2_ANGLES_DEG.length;
  let ring = 0;
  const arcStartDeg = -205;
  const arcSpanDeg = 250;
  while (true) {
    const radius = 114 + ring * 26;
    const arcLen = ((arcSpanDeg * Math.PI) / 180) * radius;
    const capacity = Math.max(8, Math.floor(arcLen / 30));
    if (rem < capacity) {
      const deg =
        capacity <= 1
          ? -90
          : arcStartDeg + (rem * arcSpanDeg) / (capacity - 1);
      const rad = (deg * Math.PI) / 180;
      return { x: Math.cos(rad) * radius, y: Math.sin(rad) * radius };
    }
    rem -= capacity;
    ring += 1;
  }
}

interface RenderedEdge {
  key: string;
  from: string;
  to: string;
  d: string;
  lx: number;
  ly: number;
  stroke: string;
  isRelay: boolean;
  isFocused: boolean;
  isDimmed: boolean;
  isHighlighted: boolean;
  isBidirectional: boolean;
  showArrow: boolean;
  markerEnd?: string;
  markerStart?: string;
  label?: string;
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
  agentsByNode,
  totalActiveAgents,
  onOpenAgentSession,
  onOpenSpawnModal,
  onOpenSecurity,
  unreadNotifications,
  onOpenNotifications,
  onOpenCommandPalette,
  onChatOnNode,
  displayPrefs,
  onOpenDisplaySettings,
}: HiveCanvasProps) {
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const svgRef = useRef<SVGSVGElement | null>(null);
  const pickerRef = useRef<HTMLDivElement | null>(null);

  const [positions, setPositions] = useState<Record<string, Point>>(() => loadStoredPositions());
  const [viewport, setViewport] = useState<{ x: number; y: number; scale: number }>({
    x: 0,
    y: 0,
    scale: 1,
  });
  const viewportRef = useRef(viewport);
  viewportRef.current = viewport;
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pickerQuery, setPickerQuery] = useState('');
  const [pickerFilter, setPickerFilter] = useState<'all' | 'online' | 'agents'>('all');
  const [capFilter, setCapFilter] = useState<string | null>(null);
  const [capMenuOpen, setCapMenuOpen] = useState(false);
  const [hoveredAgent, setHoveredAgent] = useState<HoveredAgentTooltip | null>(null);

  const dragNodeRef = useRef<{
    id: string;
    startX: number;
    startY: number;
    origX: number;
    origY: number;
    moved: boolean;
  } | null>(null);
  const panRef = useRef<{
    startX: number;
    startY: number;
    origX: number;
    origY: number;
    moved: boolean;
  } | null>(null);
  const activePointersRef = useRef<Map<number, { x: number; y: number }>>(new Map());
  const pinchRef = useRef<{
    dist: number;
    scale: number;
    midX: number;
    midY: number;
    origX: number;
    origY: number;
  } | null>(null);

  // Close picker/capability menu on outside click; Escape exits menus or focus mode
  useEffect(() => {
    const onDocDown = (e: MouseEvent) => {
      if (
        (pickerOpen || capMenuOpen) &&
        pickerRef.current &&
        !pickerRef.current.contains(e.target as Node)
      ) {
        setPickerOpen(false);
        setCapMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        if (capMenuOpen) {
          setCapMenuOpen(false);
        } else if (pickerOpen) {
          setPickerOpen(false);
        } else if (capFilter) {
          setCapFilter(null);
        } else if (selectedNodeId) {
          onSelectNode(null);
        }
      }
    };
    document.addEventListener('mousedown', onDocDown);
    window.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDocDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [pickerOpen, capMenuOpen, capFilter, selectedNodeId, onSelectNode]);

  const didInitialFitRef = useRef(false);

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

  // Auto-fit once on initial mount when nodes fall outside the viewport (essential on mobile
  // or when restoring desktop positions on a narrower screen).
  useEffect(() => {
    if (didInitialFitRef.current || !mesh || mesh.nodes.length === 0) return;
    const rect = wrapRef.current?.getBoundingClientRect();
    if (!rect || rect.width === 0 || rect.height === 0) return;
    const allPlaced = mesh.nodes.every((n) => Boolean(positions[n.id]));
    if (!allPlaced) return;
    didInitialFitRef.current = true;
    let minX = Infinity;
    let maxX = -Infinity;
    let minY = Infinity;
    let maxY = -Infinity;
    for (const n of mesh.nodes) {
      const p = positions[n.id];
      if (!p) continue;
      minX = Math.min(minX, p.x - 105);
      maxX = Math.max(maxX, p.x + 105);
      minY = Math.min(minY, p.y - 95);
      maxY = Math.max(maxY, p.y + 95);
    }
    const overflows = minX < 0 || maxX > rect.width || minY < 0 || maxY > rect.height;
    if (overflows) {
      const bw = Math.max(maxX - minX, 220);
      const bh = Math.max(maxY - minY, 180);
      const scale = Math.max(
        0.22,
        Math.min(1.15, Math.min((rect.width - 48) / bw, (rect.height - 96) / bh)),
      );
      const cx = (minX + maxX) / 2;
      const cy = (minY + maxY) / 2;
      setViewport({
        x: rect.width / 2 - cx * scale,
        y: rect.height / 2 - cy * scale,
        scale,
      });
    }
  }, [mesh, positions]);

  const zoomAroundCenter = useCallback((factor: number) => {
    const rect = wrapRef.current?.getBoundingClientRect();
    setViewport((v) => {
      const nextScale = Math.max(0.2, Math.min(2.4, +(v.scale * factor).toFixed(2)));
      if (!rect || rect.width === 0 || rect.height === 0) {
        return { ...v, scale: nextScale };
      }
      const cx = rect.width / 2;
      const cy = rect.height / 2;
      const ratio = nextScale / v.scale;
      return {
        x: cx - (cx - v.x) * ratio,
        y: cy - (cy - v.y) * ratio,
        scale: nextScale,
      };
    });
  }, []);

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
      minX = Math.min(minX, p.x - 105);
      maxX = Math.max(maxX, p.x + 105);
      minY = Math.min(minY, p.y - 95);
      maxY = Math.max(maxY, p.y + 95);
    }
    if (!Number.isFinite(minX)) {
      setViewport({ x: 0, y: 0, scale: 1 });
      return;
    }
    const bw = Math.max(maxX - minX, 220);
    const bh = Math.max(maxY - minY, 180);
    const scale = Math.max(0.22, Math.min(1.25, Math.min((w - 80) / bw, (h - 110) / bh)));
    const cx = (minX + maxX) / 2;
    const cy = (minY + maxY) / 2;
    setViewport({
      x: w / 2 - cx * scale,
      y: h / 2 - cy * scale,
      scale,
    });
  }, [mesh, positions]);

  const centerOnNode = useCallback(
    (nodeId: string) => {
      const p = positions[nodeId];
      const rect = wrapRef.current?.getBoundingClientRect();
      if (!p || !rect) return;
      setViewport((prev) => {
        const nextScale = Math.max(prev.scale, 0.85);
        return {
          scale: nextScale,
          x: rect.width / 2 - p.x * nextScale,
          y: rect.height / 2 - p.y * nextScale,
        };
      });
    },
    [positions],
  );

  // Attach non-passive wheel & iOS Safari gesture listeners so trackpad pinch & mobile
  // two-finger pinch smoothly zoom the Honeycomb SVG instead of zooming the browser page.
  useEffect(() => {
    const svg = svgRef.current;
    if (!svg) return;
    const onNativeWheel = (e: WheelEvent) => {
      e.preventDefault();
      const rect = svg.getBoundingClientRect();
      const mx = e.clientX - rect.left;
      const my = e.clientY - rect.top;
      const factor = e.ctrlKey
        ? Math.exp(-e.deltaY * 0.01)
        : e.deltaY < 0
          ? 1.08
          : 0.92;
      setViewport((prev) => {
        const nextScale = Math.max(0.2, Math.min(2.4, prev.scale * factor));
        const ratio = nextScale / prev.scale;
        return {
          scale: nextScale,
          x: mx - (mx - prev.x) * ratio,
          y: my - (my - prev.y) * ratio,
        };
      });
    };
    const preventSafariGesture = (e: Event) => {
      e.preventDefault();
    };
    svg.addEventListener('wheel', onNativeWheel, { passive: false });
    svg.addEventListener('gesturestart', preventSafariGesture, { passive: false });
    svg.addEventListener('gesturechange', preventSafariGesture, { passive: false });
    return () => {
      svg.removeEventListener('wheel', onNativeWheel);
      svg.removeEventListener('gesturestart', preventSafariGesture);
      svg.removeEventListener('gesturechange', preventSafariGesture);
    };
  }, []);

  const beginPinchFromActivePointers = useCallback(() => {
    dragNodeRef.current = null;
    panRef.current = null;
    const pts = Array.from(activePointersRef.current.values());
    if (pts.length < 2) return;
    const rect = svgRef.current?.getBoundingClientRect();
    const dist = Math.hypot(pts[1].x - pts[0].x, pts[1].y - pts[0].y) || 1;
    const midX = (pts[0].x + pts[1].x) / 2 - (rect?.left ?? 0);
    const midY = (pts[0].y + pts[1].y) / 2 - (rect?.top ?? 0);
    const vp = viewportRef.current;
    pinchRef.current = {
      dist,
      scale: vp.scale,
      midX,
      midY,
      origX: vp.x,
      origY: vp.y,
    };
  }, []);

  const handleBgPointerDown = useCallback(
    (e: React.PointerEvent<SVGSVGElement>) => {
      if (e.button !== 0 && e.pointerType === 'mouse') return;
      activePointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
      try {
        e.currentTarget.setPointerCapture(e.pointerId);
      } catch {
        // ignore synthetic/unsupported capture
      }

      if (activePointersRef.current.size >= 2) {
        beginPinchFromActivePointers();
      } else if (activePointersRef.current.size === 1) {
        const vp = viewportRef.current;
        panRef.current = {
          startX: e.clientX,
          startY: e.clientY,
          origX: vp.x,
          origY: vp.y,
          moved: false,
        };
      }
    },
    [beginPinchFromActivePointers],
  );

  const handlePointerMove = useCallback(
    (e: React.PointerEvent<SVGSVGElement>) => {
      if (activePointersRef.current.has(e.pointerId)) {
        activePointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
      }
      if (pinchRef.current && activePointersRef.current.size >= 2) {
        const pts = Array.from(activePointersRef.current.values());
        const rect = svgRef.current?.getBoundingClientRect();
        const curDist = Math.hypot(pts[1].x - pts[0].x, pts[1].y - pts[0].y) || 1;
        const curMidX = (pts[0].x + pts[1].x) / 2 - (rect?.left ?? 0);
        const curMidY = (pts[0].y + pts[1].y) / 2 - (rect?.top ?? 0);
        const p = pinchRef.current;
        const nextScale = Math.max(0.2, Math.min(2.4, p.scale * (curDist / p.dist)));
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
        const dist = Math.hypot(e.clientX - d.startX, e.clientY - d.startY);
        if (dist > 4) d.moved = true;
        const dx = (e.clientX - d.startX) / viewport.scale;
        const dy = (e.clientY - d.startY) / viewport.scale;
        setPositions((prev) => ({
          ...prev,
          [d.id]: { x: d.origX + dx, y: d.origY + dy },
        }));
      } else if (panRef.current) {
        const p = panRef.current;
        const dist = Math.hypot(e.clientX - p.startX, e.clientY - p.startY);
        if (dist > 4) p.moved = true;
        setViewport((prev) => ({
          ...prev,
          x: p.origX + (e.clientX - p.startX),
          y: p.origY + (e.clientY - p.startY),
        }));
      }
    },
    [viewport.scale],
  );

  const handlePointerUp = useCallback(
    (e: React.PointerEvent<SVGSVGElement>) => {
      activePointersRef.current.delete(e.pointerId);
      const wasPinching = pinchRef.current !== null;
      if (activePointersRef.current.size < 2) {
        pinchRef.current = null;
      }
      if (dragNodeRef.current) {
        const dragged = dragNodeRef.current;
        dragNodeRef.current = null;
        if (dragged.moved) {
          setPositions((curr) => {
            saveStoredPositions(curr);
            return curr;
          });
        }
      } else if (panRef.current && !wasPinching) {
        const panned = panRef.current;
        if (!panned.moved && selectedNodeId) {
          // Clean click on empty canvas exits Focus Mode back to Overview
          onSelectNode(null);
        }
      }
      if (activePointersRef.current.size === 1 && wasPinching) {
        // Smooth 2->1 finger handoff back to panning without jumping.
        const [remaining] = Array.from(activePointersRef.current.values());
        const vp = viewportRef.current;
        panRef.current = {
          startX: remaining.x,
          startY: remaining.y,
          origX: vp.x,
          origY: vp.y,
          moved: true,
        };
      } else if (activePointersRef.current.size === 0) {
        panRef.current = null;
      }
    },
    [selectedNodeId, onSelectNode],
  );

  const nodeMap = useMemo(() => {
    const m = new Map<string, GlobalMeshNode>();
    for (const n of mesh?.nodes ?? []) m.set(n.id, n);
    return m;
  }, [mesh]);

  const selectedNode = selectedNodeId ? nodeMap.get(selectedNodeId) ?? null : null;

  // Deduplicated link stats & focus neighbor set
  const { stats, focusedNeighborIds, focusedLinkCount } = useMemo(() => {
    const gwOnline = gateways.filter((g) => g.online).length;
    const neighbors = new Set<string>();
    const pairTypes = new Map<string, { direct: boolean; relay: boolean }>();

    for (const edge of mesh?.edges ?? []) {
      if (edge.from === edge.to) continue;
      if (edge.kind !== 'mesh') continue;
      const [a, b] = edge.from < edge.to ? [edge.from, edge.to] : [edge.to, edge.from];
      const pk = `${a}::${b}`;
      const cur = pairTypes.get(pk) ?? { direct: false, relay: false };
      if (edge.scheme === 'anixr') cur.relay = true;
      else cur.direct = true;
      pairTypes.set(pk, cur);

      if (selectedNodeId) {
        if (edge.from === selectedNodeId) neighbors.add(edge.to);
        else if (edge.to === selectedNodeId) neighbors.add(edge.from);
      }
    }

    let directPairs = 0;
    let relayPairs = 0;
    for (const v of pairTypes.values()) {
      if (v.relay) relayPairs += 1;
      else if (v.direct) directPairs += 1;
    }

    return {
      stats: {
        gwTotal: gateways.length,
        gwOnline,
        directPairs,
        relayPairs,
      },
      focusedNeighborIds: neighbors,
      focusedLinkCount: neighbors.size,
    };
  }, [mesh, gateways, selectedNodeId]);

  // Compute clean overview edges (deduplicated per pair, zero self-loops, zero label soup)
  // and rich directional edges for the focused node!
  const { renderedEdges, pulsePathMap } = useMemo(() => {
    const out: RenderedEdge[] = [];
    const pMap = new Map<string, string>();
    if (!mesh) return { renderedEdges: out, pulsePathMap: pMap };

    // Filter out all self-loops (`from === to`)
    const validEdges = mesh.edges.filter((e) => e.from !== e.to);

    // 1. Separate mesh edges vs local/channel satellite edges
    const meshPairMap = new Map<string, { a: string; b: string; ab?: GlobalMeshEdge; ba?: GlobalMeshEdge }>();
    const nonMeshEdges: GlobalMeshEdge[] = [];

    for (const e of validEdges) {
      if (e.kind !== 'mesh') {
        nonMeshEdges.push(e);
        continue;
      }
      const [a, b] = e.from < e.to ? [e.from, e.to] : [e.to, e.from];
      const pk = `${a}::${b}`;
      const entryObj = meshPairMap.get(pk) ?? { a, b };
      if (e.from === a) entryObj.ab = e;
      else entryObj.ba = e;
      meshPairMap.set(pk, entryObj);
    }

    const buildLine = (
      fromId: string,
      toId: string,
      curveOffset: number,
      labelOffset: number,
    ) => {
      const p1 = positions[fromId];
      const p2 = positions[toId];
      if (!p1 || !p2) return null;
      const fromNode = nodeMap.get(fromId);
      const toNode = nodeMap.get(toId);
      const dx = p2.x - p1.x;
      const dy = p2.y - p1.y;
      const dist = Math.hypot(dx, dy) || 1;
      const ux = dx / dist;
      const uy = dy / dist;
      const nx = -uy;
      const ny = ux;
      const padStart = fromNode?.kind === 'gateway' ? 46 : 36;
      const padEnd = toNode?.kind === 'gateway' ? 48 : 38;
      const sx = p1.x + ux * padStart;
      const sy = p1.y + uy * padStart;
      const ex = p2.x - ux * padEnd;
      const ey = p2.y - uy * padEnd;
      const mx = (sx + ex) / 2 + nx * curveOffset;
      const my = (sy + ey) / 2 + ny * curveOffset;
      const d =
        curveOffset === 0
          ? `M ${sx.toFixed(1)} ${sy.toFixed(1)} L ${ex.toFixed(1)} ${ey.toFixed(1)}`
          : `M ${sx.toFixed(1)} ${sy.toFixed(1)} Q ${mx.toFixed(1)} ${my.toFixed(1)} ${ex.toFixed(1)} ${ey.toFixed(1)}`;
      const lx = (sx + 2 * mx + ex) / 4 + nx * labelOffset;
      const ly = (sy + 2 * my + ey) / 4 + ny * labelOffset;
      return { d, lx, ly };
    };

    const isEdgeHighlighted = (from: string, to: string) =>
      highlightedEdge?.from === from && highlightedEdge?.to === to;

    for (const pair of meshPairMap.values()) {
      const touchesFocus =
        selectedNodeId !== null && (pair.a === selectedNodeId || pair.b === selectedNodeId);

      // Register pulse paths for both directions so animated route dots always travel accurately
      const straightAB = buildLine(pair.a, pair.b, 0, 0);
      const straightBA = buildLine(pair.b, pair.a, 0, 0);
      if (straightAB) pMap.set(`${pair.a}->${pair.b}`, straightAB.d);
      if (straightBA) pMap.set(`${pair.b}->${pair.a}`, straightBA.d);

      if (!touchesFocus) {
        // Overview OR background dimmed edge: collapse pair {a, b} into 1 crisp primary link
        if (!straightAB) continue;
        const abRelay = pair.ab?.scheme === 'anixr';
        const baRelay = pair.ba?.scheme === 'anixr';
        const hasRelay = abRelay || baRelay;
        const isHi =
          isEdgeHighlighted(pair.a, pair.b) || isEdgeHighlighted(pair.b, pair.a);

        out.push({
          key: `pair:${pair.a}::${pair.b}`,
          from: pair.a,
          to: pair.b,
          d: straightAB.d,
          lx: straightAB.lx,
          ly: straightAB.ly,
          stroke: hasRelay ? 'var(--anix-hive-violet)' : 'var(--anix-hive-amber)',
          isRelay: hasRelay,
          isFocused: false,
          isDimmed: selectedNodeId !== null && !isHi,
          isHighlighted: isHi,
          isBidirectional: Boolean(pair.ab && pair.ba),
          showArrow: false,
        });
        continue;
      }

      // Focused node pair: show exact connection topology between `selectedNodeId` and `peerId`!
      const peerId = pair.a === selectedNodeId ? pair.b : pair.a;
      const outEdge = pair.a === selectedNodeId ? pair.ab : pair.ba;
      const inEdge = pair.a === selectedNodeId ? pair.ba : pair.ab;

      const outIsRelay = outEdge?.scheme === 'anixr';
      const inIsRelay = inEdge?.scheme === 'anixr';
      const touchesLightNode =
        isLightNode(nodeMap.get(selectedNodeId)) || isLightNode(nodeMap.get(peerId));
      const symmetricLightRelay =
        touchesLightNode &&
        ((Boolean(outEdge) && !inEdge && outIsRelay) ||
          (Boolean(inEdge) && !outEdge && inIsRelay));
      const symmetric =
        Boolean(outEdge && inEdge && outIsRelay === inIsRelay) || symmetricLightRelay;

      if (symmetric && (outEdge || inEdge)) {
        const geom = buildLine(selectedNodeId, peerId, 0, -10);
        if (!geom) continue;
        const isRelay = outEdge ? outIsRelay : inIsRelay;
        const rttEdge =
          outEdge && isMeasuredLatency(outEdge)
            ? outEdge
            : inEdge && isMeasuredLatency(inEdge)
              ? inEdge
              : undefined;
        const latStr = rttEdge ? ` · ${Math.round(rttEdge.ewma_latency_ms)}ms` : '';
        const label = `⇄ ${isRelay ? 'relay' : 'direct'}${latStr}`;
        const isHi =
          isEdgeHighlighted(selectedNodeId, peerId) || isEdgeHighlighted(peerId, selectedNodeId);

        out.push({
          key: `focus-sym:${selectedNodeId}::${peerId}`,
          from: selectedNodeId,
          to: peerId,
          d: geom.d,
          lx: geom.lx,
          ly: geom.ly,
          stroke: isRelay ? 'var(--anix-hive-violet)' : 'var(--anix-hive-amber)',
          isRelay,
          isFocused: true,
          isDimmed: false,
          isHighlighted: isHi,
          isBidirectional: true,
          showArrow: false,
          label,
        });
      } else {
        // Asymmetric (e.g., NAT -> CentOS direct + CentOS -> NAT relay) or unidirectional:
        // split into two clean curved directional arrows with clear pills!
        const hasBoth = Boolean(outEdge && inEdge);
        if (outEdge) {
          const geom = buildLine(selectedNodeId, peerId, hasBoth ? 24 : 0, hasBoth ? 12 : -10);
          if (geom) {
            pMap.set(`${selectedNodeId}->${peerId}`, geom.d);
            const latStr = isMeasuredLatency(outEdge)
              ? ` · ${Math.round(outEdge.ewma_latency_ms)}ms`
              : '';
            const isRelay = outEdge.scheme === 'anixr';
            out.push({
              key: `focus-out:${selectedNodeId}->${peerId}`,
              from: selectedNodeId,
              to: peerId,
              d: geom.d,
              lx: geom.lx,
              ly: geom.ly,
              stroke: isRelay ? 'var(--anix-hive-violet)' : 'var(--anix-hive-amber)',
              isRelay,
              isFocused: true,
              isDimmed: false,
              isHighlighted: isEdgeHighlighted(selectedNodeId, peerId),
              isBidirectional: false,
              showArrow: true,
              markerEnd: isRelay ? 'url(#dshArrowRelay)' : 'url(#dshArrowMesh)',
              label: `→ ${isRelay ? 'relay' : 'direct'}${latStr}`,
            });
          }
        }
        if (inEdge) {
          const geom = buildLine(peerId, selectedNodeId, hasBoth ? 24 : 0, hasBoth ? 12 : -10);
          if (geom) {
            pMap.set(`${peerId}->${selectedNodeId}`, geom.d);
            const latStr = isMeasuredLatency(inEdge)
              ? ` · ${Math.round(inEdge.ewma_latency_ms)}ms`
              : '';
            const isRelay = inEdge.scheme === 'anixr';
            out.push({
              key: `focus-in:${peerId}->${selectedNodeId}`,
              from: peerId,
              to: selectedNodeId,
              d: geom.d,
              lx: geom.lx,
              ly: geom.ly,
              stroke: isRelay ? 'var(--anix-hive-violet)' : 'var(--anix-hive-amber)',
              isRelay,
              isFocused: true,
              isDimmed: false,
              isHighlighted: isEdgeHighlighted(peerId, selectedNodeId),
              isBidirectional: false,
              showArrow: true,
              markerEnd: isRelay ? 'url(#dshArrowRelay)' : 'url(#dshArrowMesh)',
              label: `← ${isRelay ? 'relay' : 'direct'}${latStr}`,
            });
          }
        }
      }
    }

    // 2. Non-mesh satellite edges (channels / spawners / resident agents)
    for (const edge of nonMeshEdges) {
      const geom = buildLine(edge.from, edge.to, 0, -8);
      if (!geom) continue;
      pMap.set(`${edge.from}->${edge.to}`, geom.d);
      const targetNode = nodeMap.get(edge.to);
      const isChannel = targetNode?.kind === 'channel';
      const touchesFocus =
        selectedNodeId === null ||
        edge.from === selectedNodeId ||
        edge.to === selectedNodeId;
      out.push({
        key: `sat:${edge.from}->${edge.to}`,
        from: edge.from,
        to: edge.to,
        d: geom.d,
        lx: geom.lx,
        ly: geom.ly,
        stroke: isChannel ? 'var(--anix-hive-emerald)' : 'var(--anix-hive-cyan)',
        isRelay: false,
        isFocused: selectedNodeId !== null && touchesFocus,
        isDimmed: !touchesFocus,
        isHighlighted: isEdgeHighlighted(edge.from, edge.to),
        isBidirectional: isChannel,
        showArrow: true,
        markerEnd: isChannel ? 'url(#dshArrowChannel)' : 'url(#dshArrowLocal)',
        markerStart: isChannel ? 'url(#dshArrowChannel)' : undefined,
      });
    }

    // Draw dimmed edges underneath focused edges so focused lines & pills are always crisp on top
    out.sort((a, b) => Number(a.isFocused) - Number(b.isFocused));
    return { renderedEdges: out, pulsePathMap: pMap };
  }, [mesh, positions, nodeMap, highlightedEdge, selectedNodeId]);

  // Unique capabilities advertised across cluster nodes (plugin/custom capabilities sorted first).
  const clusterCapabilities = useMemo(() => {
    const corePrefixes = ['ping', 'exec', 'notify', 'spawn', 'wf', 'describe', 'tool'];
    const isCore = (cap: string) =>
      corePrefixes.some((p) => cap === p || cap.startsWith(`${p}.`));
    const counts = new Map<string, { total: number; online: number; custom: boolean }>();
    for (const node of mesh?.nodes ?? []) {
      for (const cap of node.capabilities ?? []) {
        const entry = counts.get(cap) ?? { total: 0, online: 0, custom: !isCore(cap) };
        entry.total += 1;
        if (node.online) entry.online += 1;
        counts.set(cap, entry);
      }
    }
    return Array.from(counts.entries())
      .map(([cap, info]) => ({ cap, ...info }))
      .sort((a, b) => {
        if (a.custom !== b.custom) return a.custom ? -1 : 1;
        if (a.online !== b.online) return b.online - a.online;
        return a.cap.localeCompare(b.cap);
      });
  }, [mesh]);

  const capMatchedNodeIds = useMemo(() => {
    if (!capFilter) return null;
    const set = new Set<string>();
    for (const node of mesh?.nodes ?? []) {
      if ((node.capabilities ?? []).includes(capFilter)) {
        set.add(node.id);
      }
    }
    return set;
  }, [mesh, capFilter]);

  // Scalable searchable gateway list for the Node Picker (handles 5 to 500+ machines)
  const filteredPickerGateways = useMemo(() => {
    const q = pickerQuery.trim().toLowerCase();
    return [...gateways]
      .filter((gw) => {
        const agents = agentsByNode[gw.id] ?? [];
        if (pickerFilter === 'online' && !gw.online) return false;
        if (pickerFilter === 'agents' && agents.length === 0) return false;
        if (capFilter && !(gw.capabilities ?? []).includes(capFilter)) return false;
        if (!q) return true;
        const labelHay = Object.entries(gw.labels ?? {})
          .filter(([k]) => !k.startsWith('cap.provider.'))
          .map(([k, v]) => `${k}=${v}`)
          .join(' ');
        return (
          gw.id.toLowerCase().includes(q) ||
          (gw.os || '').toLowerCase().includes(q) ||
          (gw.advertise || '').toLowerCase().includes(q) ||
          (gw.capabilities ?? []).some((c) => c.toLowerCase().includes(q)) ||
          labelHay.toLowerCase().includes(q) ||
          agents.some((a) => cleanSessionTitle(a.title, 'Untitled session').toLowerCase().includes(q))
        );
      })
      .sort((a, b) => {
        if (a.is_local !== b.is_local) return a.is_local ? -1 : 1;
        const aAg = (agentsByNode[a.id] ?? []).length;
        const bAg = (agentsByNode[b.id] ?? []).length;
        if (aAg !== bAg) return bAg - aAg;
        if (a.online !== b.online) return a.online ? -1 : 1;
        return a.id.localeCompare(b.id);
      });
  }, [gateways, agentsByNode, pickerQuery, pickerFilter]);

  return (
    <div className="anix-hive-stage">
      {/* Top Toolbar (Compact & scales cleanly to 100+ nodes) */}
      <div className="anix-hive-toolbar">
        <div className="anix-hive-toolbar-left">
          {isMobile && (
            <button
              type="button"
              className="anix-icon-btn anix-mobile-menu-btn"
              onClick={onOpenMobileMenu}
              aria-label="Open menu"
              title="Sessions & Views"
            >
              <Menu size={18} />
            </button>
          )}
          <div className="anix-hive-title-group">
            <span className="anix-hive-hex-badge" aria-hidden="true">
              <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" strokeWidth="2">
                <polygon points="12,2 21,7 21,17 12,22 3,17 3,7" fill="currentColor" fillOpacity="0.16" />
                <circle cx="12" cy="12" r="2.6" fill="currentColor" />
              </svg>
            </span>
            <span className="anix-hive-title">Hive</span>
            <span className={`anix-hive-sse-pill ${sseStatus}`}>
              <span className="anix-hive-sse-dot" />
              {sseStatus === 'live'
                ? 'Live'
                : sseStatus === 'connecting'
                  ? 'Connecting'
                  : sseStatus === 'reconnecting'
                    ? 'Reconnecting'
                    : 'Offline'}
            </span>
          </div>

          <div className="anix-hive-stats">
            <span className="anix-hive-stat-pill" title={`${stats.gwOnline} online / ${stats.gwTotal} total gateways`}>
              <b>{stats.gwOnline}</b>/{stats.gwTotal} Nodes
            </span>
            <span className="anix-hive-stat-pill" title="Active running/open agents across online nodes">
              <b>{totalActiveAgents}</b> Agents
            </span>
            <span className="anix-hive-stat-pill anix-hide-xs" title="Mesh link summary (Direct P2P / Relay)">
              <b>{stats.directPairs}</b> Direct · <b>{stats.relayPairs}</b> Relay
            </span>
          </div>
        </div>

        <div className="anix-hive-toolbar-right">
          <button
            type="button"
            className="anix-hive-btn primary"
            disabled={spawnerHosts.length === 0}
            title={
              spawnerHosts.length === 0
                ? 'Requires a host advertising cap://spawn.*'
                : 'Spawn a resident agent on any Hive host'
            }
            onClick={onOpenSpawnModal}
          >
            <Plus size={13} />
            <span className="anix-hide-xs">Spawn</span>
          </button>

          <button
            type="button"
            className="anix-hive-btn"
            onClick={() => onOpenSecurity('nodes')}
            title="Issue Post-Quantum invite ticket & manage node certificates"
          >
            <Link2 size={13} />
            <span className="anix-hide-xs">Invite</span>
          </button>

          <button
            type="button"
            className="anix-hive-btn"
            onClick={onOpenCommandPalette}
            title="Cross-node Command Palette (⌘K / Ctrl+K)"
          >
            <Search size={13} />
            <span className="anix-hide-xs">⌘K</span>
          </button>

          <button
            type="button"
            className="anix-hive-btn"
            onClick={() => onOpenSecurity('policy')}
            title="Cluster ACL Policy, Certificates & Browser Sessions"
          >
            <ShieldCheck size={13} />
            <span className="anix-hide-xs">Security</span>
          </button>

          <button
            type="button"
            className="anix-hive-btn"
            onClick={onOpenNotifications}
            title={
              unreadNotifications > 0
                ? `Hive Reports (${unreadNotifications} unread)`
                : 'Hive Reports & Notifications'
            }
            style={{ position: 'relative' }}
          >
            <Bell size={13} />
            {unreadNotifications > 0 && (
              <span
                style={{
                  position: 'absolute',
                  top: -3,
                  right: -3,
                  minWidth: 14,
                  height: 14,
                  padding: '0 3px',
                  borderRadius: 999,
                  background: 'var(--anix-alias-state-error-primary)',
                  color: '#fff',
                  fontSize: 9.5,
                  fontWeight: 700,
                  lineHeight: '14px',
                  textAlign: 'center',
                }}
              >
                {unreadNotifications > 9 ? '9+' : unreadNotifications}
              </span>
            )}
          </button>

          <button
            type="button"
            className="anix-hive-btn"
            onClick={onOpenDisplaySettings}
            title={`Hive Display Settings (window: ${hiveWindowShortLabel(displayPrefs.hiveActiveWindow)} · ${displayPrefs.hiveShowAllAgents ? 'show all' : `max ${displayPrefs.hiveMaxAgentsPerNode}`})`}
            style={{ gap: 5, padding: '0 8px', width: 'auto', fontSize: 11.5 }}
          >
            <SlidersHorizontal size={12.5} />
            <span className="anix-hide-xs">
              {hiveWindowShortLabel(displayPrefs.hiveActiveWindow)}
              {displayPrefs.hiveShowAllAgents ? '' : ` · ≤${displayPrefs.hiveMaxAgentsPerNode}`}
            </span>
          </button>

          <button
            type="button"
            className="anix-hive-btn"
            onClick={onRefresh}
            title="Refresh federated mesh topology & active agents"
          >
            <RefreshCw size={13} className={refreshing ? 'anix-spin' : undefined} />
          </button>

          <button
            type="button"
            className="anix-hive-btn"
            onClick={handleFitView}
            title="Fit graph to view"
          >
            <Maximize2 size={13} />
          </button>

          {isMobile && (
            <button
              type="button"
              className="anix-hive-btn"
              onClick={onOpenInspector}
              title="Open Node Inspector & Events"
            >
              <Info size={13} />
            </button>
          )}

          <button
            type="button"
            className="anix-hive-btn anix-hide-xs"
            onClick={handleResetLayout}
            title="Reset honeycomb layout"
          >
            <RotateCcw size={13} />
          </button>
        </div>
      </div>

      {/* Canvas Area */}
      <div className="anix-hive-canvas-wrap" ref={wrapRef}>
        {/* Scalable Top-Left Floating Command Bar (Searchable Node Picker + Focus Pill — handles 100+ nodes!) */}
        <div className="anix-hive-canvas-bar" ref={pickerRef}>
          <div style={{ position: 'relative' }}>
            <button
              type="button"
              className={`anix-hive-picker-trigger${pickerOpen ? ' open' : ''}`}
              onClick={() => setPickerOpen((v) => !v)}
              title="Search and jump to any node in the Hive"
            >
              <Search size={13} />
              <span>Nodes ({gateways.length})</span>
              <ChevronDown size={13} style={{ opacity: 0.7 }} />
            </button>

            {pickerOpen && (
              <div className="anix-hive-picker-popover">
                <div className="anix-hive-picker-search">
                  <Search size={13} style={{ opacity: 0.6, flex: 'none' }} />
                  <input
                    type="text"
                    autoFocus
                    placeholder="Filter nodes, OS, IP, or agent…"
                    value={pickerQuery}
                    onChange={(e) => setPickerQuery(e.target.value)}
                  />
                  {pickerQuery && (
                    <button
                      type="button"
                      className="anix-hive-picker-clear"
                      onClick={() => setPickerQuery('')}
                      aria-label="Clear filter"
                    >
                      <X size={12} />
                    </button>
                  )}
                </div>

                <div className="anix-hive-picker-tabs">
                  <button
                    type="button"
                    className={pickerFilter === 'all' ? 'active' : undefined}
                    onClick={() => setPickerFilter('all')}
                  >
                    All ({gateways.length})
                  </button>
                  <button
                    type="button"
                    className={pickerFilter === 'online' ? 'active' : undefined}
                    onClick={() => setPickerFilter('online')}
                  >
                    Online ({stats.gwOnline})
                  </button>
                  <button
                    type="button"
                    className={pickerFilter === 'agents' ? 'active' : undefined}
                    onClick={() => setPickerFilter('agents')}
                  >
                    Active Agents ({totalActiveAgents})
                  </button>
                </div>

                <div className="anix-hive-picker-list">
                  {filteredPickerGateways.length === 0 ? (
                    <div className="anix-hive-picker-empty">No matching nodes</div>
                  ) : (
                    filteredPickerGateways.map((gw) => {
                      const isSel = gw.id === selectedNodeId;
                      const isEntry =
                        (entry === '' && gw.is_local) ||
                        (entry !== '' &&
                          (gw.advertise === entry || `anixh://${gw.advertise}` === entry));
                      const gwAgents = agentsByNode[gw.id] ?? [];
                      const busyCount = gwAgents.filter((a) => a.is_busy).length;
                      return (
                        <div
                          key={gw.id}
                          role="button"
                          tabIndex={0}
                          className={`anix-hive-picker-row${isSel ? ' selected' : ''}`}
                          onClick={() => {
                            onSelectNode(gw.id);
                            centerOnNode(gw.id);
                            setPickerOpen(false);
                          }}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter' || e.key === ' ') {
                              e.preventDefault();
                              onSelectNode(gw.id);
                              centerOnNode(gw.id);
                              setPickerOpen(false);
                            }
                          }}
                          title="Click to focus node on canvas"
                        >
                          <span className={`anix-hive-dot ${gw.online ? 'ok' : 'err'}`} />
                          <div className="anix-hive-picker-row-main">
                            <div className="anix-hive-picker-row-name">
                              <span>{gw.id}</span>
                              {gw.is_local && <span className="anix-hive-chip-tag">THIS</span>}
                              {isEntry && !gw.is_local && (
                                <span className="anix-hive-chip-tag">ENTRY</span>
                              )}
                            </div>
                            <div className="anix-hive-picker-row-sub">
                              {formatOsShort(gw.os)} · {formatHostSubtitle(gw)}
                            </div>
                          </div>
                          {!isEntry &&
                            (gw.is_local ||
                              (Boolean(gw.advertise) &&
                                !gw.advertise!.startsWith('local://'))) && (
                            <button
                              type="button"
                              className="anix-hive-picker-entry-btn"
                              title="Use this node as topology crawl entry"
                              onClick={(e) => {
                                e.stopPropagation();
                                if (gw.is_local) onChangeEntry('');
                                else if (gw.advertise) onChangeEntry(gw.advertise);
                                setPickerOpen(false);
                              }}
                            >
                              Entry
                            </button>
                          )}
                          {gwAgents.length > 0 && (
                            <span
                              className={`anix-hive-picker-agent-badge${busyCount > 0 ? ' busy' : ''}`}
                              title={`${gwAgents.length} active agent(s) (${busyCount} running)`}
                            >
                              {gwAgents.length}
                            </span>
                          )}
                        </div>
                      );
                    })
                  )}
                </div>
              </div>
            )}
          </div>

          {/* Capability Filter Picker */}
          {clusterCapabilities.length > 0 && (
            <div style={{ position: 'relative' }}>
              <button
                type="button"
                className={`anix-hive-picker-trigger${capMenuOpen || capFilter ? ' open' : ''}`}
                onClick={() => {
                  setCapMenuOpen((v) => !v);
                  setPickerOpen(false);
                }}
                title="Filter Hive nodes by advertised capability tag"
              >
                <Sparkles size={13} />
                <span>
                  {capFilter
                    ? `${capFilter} (${capMatchedNodeIds?.size ?? 0})`
                    : `Capabilities (${clusterCapabilities.filter((c) => c.custom).length || clusterCapabilities.length})`}
                </span>
                {capFilter ? (
                  <span
                    role="button"
                    tabIndex={0}
                    aria-label="Clear capability filter"
                    onClick={(e) => {
                      e.stopPropagation();
                      setCapFilter(null);
                      setCapMenuOpen(false);
                    }}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' || e.key === ' ') {
                        e.stopPropagation();
                        setCapFilter(null);
                        setCapMenuOpen(false);
                      }
                    }}
                    style={{ display: 'inline-flex', alignItems: 'center', marginLeft: 2 }}
                  >
                    <X size={12} />
                  </span>
                ) : (
                  <ChevronDown size={13} style={{ opacity: 0.7 }} />
                )}
              </button>

              {capMenuOpen && (
                <div className="anix-hive-picker-popover" style={{ minWidth: 230 }}>
                  <div className="anix-hive-picker-list" style={{ maxHeight: 280 }}>
                    {capFilter && (
                      <div
                        role="button"
                        tabIndex={0}
                        className="anix-hive-picker-row"
                        onClick={() => {
                          setCapFilter(null);
                          setCapMenuOpen(false);
                        }}
                      >
                        <span style={{ fontSize: 12, opacity: 0.75 }}>Show all nodes</span>
                      </div>
                    )}
                    {clusterCapabilities.map((item) => (
                      <div
                        key={item.cap}
                        role="button"
                        tabIndex={0}
                        className={`anix-hive-picker-row${capFilter === item.cap ? ' selected' : ''}`}
                        onClick={() => {
                          setCapFilter((cur) => (cur === item.cap ? null : item.cap));
                          setCapMenuOpen(false);
                        }}
                      >
                        <span
                          style={{
                            fontFamily: 'var(--anix-font-family-code)',
                            fontSize: 12,
                            color: item.custom
                              ? 'var(--anix-alias-brand-primary)'
                              : 'var(--anix-alias-label-primary)',
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                          }}
                        >
                          {item.cap}
                        </span>
                        <span className="anix-hive-picker-agent-badge" title={`${item.online} online / ${item.total} total`}>
                          {item.online}
                        </span>
                      </div>
                    ))}
                  </div>
                </div>
              )}
            </div>
          )}

          {/* Focused Node Pill (only visible when focusing a single node) */}
          {selectedNode && (
            <div className="anix-hive-focus-pill">
              <span className={`anix-hive-dot ${selectedNode.online ? 'ok' : 'err'}`} />
              <span className="anix-hive-focus-name">{selectedNode.id}</span>
              <span className="anix-hive-focus-meta">
                {focusedLinkCount} {focusedLinkCount === 1 ? 'link' : 'links'}
              </span>
              <button
                type="button"
                className="anix-hive-focus-exit"
                onClick={() => onSelectNode(null)}
                title="Exit focus mode (Esc)"
                aria-label="Exit focus mode"
              >
                <X size={12} />
              </button>
            </div>
          )}
        </div>

        {/* Crawl errors banner */}
        {mesh && mesh.errors.length > 0 && (
          <div className="anix-hive-err-banner">{mesh.errors.slice(0, 2).join(' · ')}</div>
        )}

        {/* Interactive Honeycomb SVG */}
        <svg
          ref={svgRef}
          className="anix-hive-svg"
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
                stroke="var(--anix-hive-grid)"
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
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--anix-hive-amber)" />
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
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--anix-hive-violet)" />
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
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--anix-hive-cyan)" />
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
              <path d="M 0 1 L 10 5 L 0 9 z" fill="var(--anix-hive-emerald)" />
            </marker>
          </defs>

          <rect width="100%" height="100%" fill="url(#dshHexGrid)" />

          <g
            transform={`translate(${viewport.x.toFixed(1)}, ${viewport.y.toFixed(1)}) scale(${viewport.scale.toFixed(3)})`}
          >
            {/* Edges Layer */}
            <g>
              {renderedEdges.map((item) => {
                const opacity = item.isHighlighted
                  ? 1
                  : item.isFocused
                    ? 0.94
                    : item.isDimmed
                      ? 0.09
                      : item.isRelay
                        ? 0.52
                        : 0.42;
                const width = item.isHighlighted
                  ? 3.2
                  : item.isFocused
                    ? 2.4
                    : item.isDimmed
                      ? 1.2
                      : 1.65;
                const labelWidth = item.label ? Math.max(58, item.label.length * 6.4 + 14) : 0;

                return (
                  <g key={item.key} style={{ transition: 'opacity 180ms ease' }}>
                    {(item.isHighlighted || item.isFocused) && (
                      <path
                        d={item.d}
                        fill="none"
                        stroke={item.stroke}
                        strokeOpacity={item.isHighlighted ? 0.34 : 0.16}
                        strokeWidth={item.isHighlighted ? 7.5 : 6}
                      />
                    )}
                    <path
                      d={item.d}
                      fill="none"
                      stroke={item.stroke}
                      strokeOpacity={opacity}
                      strokeWidth={width}
                      markerEnd={item.showArrow ? item.markerEnd : undefined}
                      markerStart={item.showArrow ? item.markerStart : undefined}
                      className={item.isRelay && !item.isDimmed ? 'anix-hive-edge-flow' : undefined}
                      strokeDasharray={item.isRelay && item.isDimmed ? '5 6' : undefined}
                    />
                    {item.label && (
                      <g
                        transform={`translate(${item.lx.toFixed(1)}, ${item.ly.toFixed(1)})`}
                        style={{ pointerEvents: 'none' }}
                      >
                        <rect
                          x={(-labelWidth / 2).toFixed(1)}
                          y="-9.5"
                          width={labelWidth.toFixed(1)}
                          height="19"
                          rx="9.5"
                          fill="var(--anix-hive-node-bg)"
                          fillOpacity="0.92"
                          stroke={item.stroke}
                          strokeOpacity="0.45"
                          strokeWidth="0.9"
                        />
                        <text
                          y="3.5"
                          textAnchor="middle"
                          className="anix-hive-edge-pill-text"
                          fill={item.stroke}
                        >
                          {item.label}
                        </text>
                      </g>
                    )}
                  </g>
                );
              })}

              {/* Live Animated Route Pulses */}
              {pulses.map((p) => {
                const pathD = pulsePathMap.get(`${p.from}->${p.to}`);
                if (!pathD) return null;
                const fill =
                  p.kind === 'reject'
                    ? 'var(--anix-hive-rose)'
                    : p.kind === 'complete' || p.kind === 'local_self'
                      ? 'var(--anix-hive-emerald)'
                      : p.kind === 'reroute'
                        ? 'var(--anix-hive-violet)'
                        : 'var(--anix-hive-amber)';
                return (
                  <g key={p.id}>
                    <circle r="4.5" fill={fill} opacity="0.96">
                      <animateMotion dur="0.9s" repeatCount="1" path={pathD} />
                    </circle>
                    <circle r="9" fill={fill} opacity="0.28">
                      <animateMotion dur="0.9s" repeatCount="1" path={pathD} />
                    </circle>
                  </g>
                );
              })}
            </g>

            {/* Nodes Layer (Gateways + Orbiting Active Agent Mini-Hexagons) */}
            <g>
              {(mesh?.nodes ?? []).map((node) => {
                const pos = positions[node.id];
                if (!pos) return null;
                const isSelected = node.id === selectedNodeId;
                const isConnectedToFocus =
                  selectedNodeId === null || isSelected || focusedNeighborIds.has(node.id);
                const matchesCapFilter =
                  capMatchedNodeIds === null || capMatchedNodeIds.has(node.id);
                const nodeOpacity = !matchesCapFilter ? 0.2 : isConnectedToFocus ? 1 : 0.28;
                const isGw = node.kind === 'gateway';
                const isCh = node.kind === 'channel';
                const isSp = node.kind === 'spawner';

                const stroke = isGw
                  ? node.online
                    ? 'var(--anix-hive-amber)'
                    : 'var(--anix-hive-rose)'
                  : isCh
                    ? 'var(--anix-hive-emerald)'
                    : isSp
                      ? 'var(--anix-hive-violet)'
                      : 'var(--anix-hive-cyan)';

                const nodeAgents = isGw ? agentsByNode[node.id] ?? [] : [];
                const agentLimit = displayPrefs.hiveShowAllAgents
                  ? nodeAgents.length
                  : Math.max(1, displayPrefs.hiveMaxAgentsPerNode);
                const visibleAgents = nodeAgents.slice(0, agentLimit);
                const overflowAgents = Math.max(0, nodeAgents.length - visibleAgents.length);
                const nameplateLabel =
                  node.id.length > 20 ? `${node.id.slice(0, 19)}…` : node.id;
                const subtitle = formatHostSubtitle(node);
                const plateWidth = Math.max(
                  96,
                  Math.max(nameplateLabel.length * 6.8, subtitle.length * 5.6) + 22,
                );

                return (
                  <g
                    key={node.id}
                    className="anix-hive-node"
                    opacity={nodeOpacity}
                    style={{ transition: 'opacity 180ms ease' }}
                    transform={`translate(${pos.x.toFixed(1)}, ${pos.y.toFixed(1)})`}
                    onPointerDown={(e) => {
                      e.stopPropagation();
                      activePointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });
                      try {
                        svgRef.current?.setPointerCapture(e.pointerId);
                      } catch {
                        // ignore unsupported capture
                      }
                      if (activePointersRef.current.size >= 2) {
                        // Second finger touched a node -> transition seamlessly into 2-finger pinch-zoom!
                        beginPinchFromActivePointers();
                        return;
                      }
                      onSelectNode(node.id);
                      dragNodeRef.current = {
                        id: node.id,
                        startX: e.clientX,
                        startY: e.clientY,
                        origX: pos.x,
                        origY: pos.y,
                        moved: false,
                      };
                    }}
                  >
                    {isGw ? (
                      <>
                        {/* Orbiting Active Agent Mini-Hexagons (move with host node!) */}
                        {visibleAgents.map((agent, idx) => {
                          const offset = agentOrbitOffset(idx);
                          const accent = agentAccentColor(agent);
                          const isBusy = agent.is_busy;
                          const needsAttn =
                            agent.has_pending_approval || Boolean(agent.has_pending_elicitation);
                          return (
                            <g key={agent.id}>
                              {/* Delicate honeycomb tether */}
                              <line
                                x1={(offset.x * 0.62).toFixed(1)}
                                y1={(offset.y * 0.62).toFixed(1)}
                                x2={(offset.x * 0.84).toFixed(1)}
                                y2={(offset.y * 0.84).toFixed(1)}
                                stroke={accent}
                                strokeOpacity={isBusy || needsAttn ? 0.65 : 0.32}
                                strokeWidth="1.2"
                              />
                              <g
                                className="anix-hive-agent-hex"
                                transform={`translate(${offset.x.toFixed(1)}, ${offset.y.toFixed(1)})`}
                                onPointerDown={(e) => {
                                  e.stopPropagation();
                                }}
                                onClick={(e) => {
                                  e.stopPropagation();
                                  setHoveredAgent(null);
                                  onOpenAgentSession(node.is_local ? null : node.id, agent.id);
                                }}
                                onMouseEnter={(e) => {
                                  setHoveredAgent({
                                    hostNode: node,
                                    agent,
                                    clientX: e.clientX,
                                    clientY: e.clientY,
                                  });
                                }}
                                onMouseMove={(e) => {
                                  setHoveredAgent((prev) =>
                                    prev && prev.agent.id === agent.id
                                      ? { ...prev, clientX: e.clientX, clientY: e.clientY }
                                      : prev,
                                  );
                                }}
                                onMouseLeave={() => {
                                  setHoveredAgent((prev) =>
                                    prev && prev.agent.id === agent.id ? null : prev,
                                  );
                                }}
                              >
                                {(isBusy || needsAttn) && (
                                  <polygon
                                    points={hexPoints(17.5)}
                                    fill="none"
                                    stroke={accent}
                                    strokeWidth="1.8"
                                    className="anix-hive-agent-pulse"
                                  />
                                )}
                                <polygon
                                  points={hexPoints(13.5)}
                                  fill="var(--anix-hive-node-bg)"
                                  stroke={accent}
                                  strokeWidth={isBusy || needsAttn ? '2' : '1.4'}
                                />
                                <text
                                  y="3.2"
                                  textAnchor="middle"
                                  className="anix-hive-agent-glyph"
                                  fill={accent}
                                >
                                  {agentMonogram(agent)}
                                </text>
                                {isBusy && (
                                  <circle cx="8" cy="-8" r="2.6" fill={accent} />
                                )}
                              </g>
                            </g>
                          );
                        })}

                        {/* Overflow mini-hex (+N) when `+N collapse` is enabled in Display settings */}
                        {overflowAgents > 0 && (() => {
                          const offset = agentOrbitOffset(visibleAgents.length);
                          return (
                            <g
                              className="anix-hive-agent-hex"
                              transform={`translate(${offset.x.toFixed(1)}, ${offset.y.toFixed(1)})`}
                              onPointerDown={(e) => e.stopPropagation()}
                              onClick={(e) => {
                                e.stopPropagation();
                                onChatOnNode(node.is_local ? null : node.id);
                              }}
                            >
                              <polygon
                                points={hexPoints(13)}
                                fill="var(--anix-hive-node-bg)"
                                stroke="var(--anix-alias-border-l3)"
                                strokeWidth="1.2"
                              />
                              <text
                                y="3.2"
                                textAnchor="middle"
                                className="anix-hive-agent-glyph"
                                fill="var(--anix-alias-label-secondary)"
                              >
                                +{overflowAgents}
                              </text>
                            </g>
                          );
                        })()}

                        {/* Primary Gateway Hexagon (clean iconic interior, zero text overflow) */}
                        {isSelected && (
                          <polygon
                            points={hexPoints(47)}
                            fill="none"
                            stroke={stroke}
                            strokeOpacity={0.34}
                            strokeWidth="4.5"
                          />
                        )}
                        <polygon
                          points={hexPoints(40)}
                          fill={
                            isSelected
                              ? 'var(--anix-hive-node-selected-amber)'
                              : 'var(--anix-hive-node-bg)'
                          }
                          stroke={stroke}
                          strokeWidth={isSelected ? '2.6' : '2'}
                        />
                        {node.is_local && (
                          <polygon
                            points={hexPoints(34)}
                            fill="none"
                            stroke={stroke}
                            strokeOpacity={0.36}
                            strokeWidth="1"
                            strokeDasharray="3 3"
                          />
                        )}

                        <text y="-6" textAnchor="middle" className="anix-hive-node-os" fill={stroke}>
                          {formatOsShort(node.os)}
                        </text>
                        <text y="9" textAnchor="middle" className="anix-hive-node-arch">
                          {formatArchShort(node.arch) || 'gw'}
                        </text>
                        {nodeAgents.length > 0 ? (
                          <text
                            y="22"
                            textAnchor="middle"
                            className="anix-hive-node-agent-cnt"
                            fill="var(--anix-hive-cyan)"
                          >
                            {nodeAgents.length} ag
                          </text>
                        ) : isLightNode(node) ? (
                          <text
                            y="22"
                            textAnchor="middle"
                            className="anix-hive-node-agent-cnt"
                            fill="var(--anix-hive-cyan)"
                          >
                            IOT
                          </text>
                        ) : null}

                        {/* Online / Offline status dot */}
                        <circle
                          cx="24"
                          cy="-24"
                          r="4.5"
                          fill={node.online ? 'var(--anix-hive-emerald)' : 'var(--anix-hive-rose)'}
                          stroke="var(--anix-hive-node-bg)"
                          strokeWidth="1.5"
                        />

                        {/* External Nameplate Pill directly beneath the hexagon (never clips!) */}
                        <g transform="translate(0, 56)">
                          <rect
                            x={(-plateWidth / 2).toFixed(1)}
                            y="-13"
                            width={plateWidth.toFixed(1)}
                            height="32"
                            rx="9"
                            fill="var(--anix-hive-node-bg)"
                            fillOpacity="0.92"
                            stroke={isSelected ? stroke : 'var(--anix-alias-border-l2)'}
                            strokeWidth={isSelected ? '1.2' : '0.7'}
                          />
                          <text y="0" textAnchor="middle" className="anix-hive-node-title">
                            {nameplateLabel}
                          </text>
                          <text y="13" textAnchor="middle" className="anix-hive-node-sub">
                            {subtitle}
                          </text>
                        </g>
                      </>
                    ) : (
                      <>
                        <rect
                          x="-68"
                          y="-25"
                          width="136"
                          height="50"
                          rx={isCh ? 20 : isSp ? 12 : 9}
                          fill={
                            isSelected ? 'var(--anix-hive-node-selected)' : 'var(--anix-hive-node-bg)'
                          }
                          stroke={stroke}
                          strokeWidth={isSelected ? '2.5' : '1.7'}
                        />
                        <text y="-7" textAnchor="middle" className="anix-hive-node-kicker" fill={stroke}>
                          {isCh ? 'CHANNEL' : isSp ? 'SPAWNER' : 'AGENT'}
                        </text>
                        <text y="11" textAnchor="middle" className="anix-hive-node-title">
                          {node.id.length > 17 ? `${node.id.slice(0, 16)}…` : node.id}
                        </text>
                        <circle
                          cx="54"
                          cy="-14"
                          r="4"
                          fill={node.online ? 'var(--anix-hive-emerald)' : 'var(--anix-hive-rose)'}
                        />
                      </>
                    )}
                  </g>
                );
              })}
            </g>
          </g>
        </svg>

        {/* Floating Tooltip for Hovered Active Agent Mini-Hexagon */}
        {hoveredAgent && (
          <div
            className="anix-hive-agent-tooltip"
            style={{
              left: Math.min(
                hoveredAgent.clientX - (wrapRef.current?.getBoundingClientRect().left ?? 0) + 14,
                Math.max(16, (wrapRef.current?.clientWidth ?? 600) - 255),
              ),
              top: Math.max(
                14,
                hoveredAgent.clientY - (wrapRef.current?.getBoundingClientRect().top ?? 0) - 68,
              ),
            }}
          >
            <div className="anix-hive-agent-tooltip-head">
              <span
                className="anix-hive-dot"
                style={{ background: agentAccentColor(hoveredAgent.agent) }}
              />
              <span className="anix-hive-agent-tooltip-title">
                {cleanSessionTitle(hoveredAgent.agent.title, 'Untitled session')}
              </span>
            </div>
            <div className="anix-hive-agent-tooltip-meta">
              <span>{hoveredAgent.hostNode.id}</span>
              <span>·</span>
              <span>
                {hoveredAgent.agent.acp_profile
                  ? `acp:${hoveredAgent.agent.acp_profile}`
                  : 'native'}
              </span>
              <span>·</span>
              <span>
                {hoveredAgent.agent.has_pending_approval ||
                hoveredAgent.agent.has_pending_elicitation
                  ? 'approval needed'
                  : hoveredAgent.agent.is_busy
                    ? 'running'
                    : hoveredAgent.agent.has_unread
                      ? 'new reply'
                      : 'open'}
              </span>
            </div>
            {hoveredAgent.agent.cwd && (
              <div className="anix-hive-agent-tooltip-cwd">
                {folderBaseName(hoveredAgent.agent.cwd, '')} · Click to open chat
              </div>
            )}
          </div>
        )}

        {/* Empty state when Hive disabled */}
        {mesh && !mesh.ok && mesh.nodes.length === 0 && (
          <div className="anix-hive-empty">
            <Sparkles size={20} style={{ color: 'var(--anix-hive-amber)' }} />
            <div style={{ fontWeight: 500, fontSize: 14 }}>Hive Mesh Not Active</div>
            <div
              style={{
                fontSize: 12.5,
                color: 'var(--anix-alias-label-secondary)',
                maxWidth: 360,
              }}
            >
              Run <code>anix-agent daemon restart</code> or <code>anix-agent hive auth invite</code>{' '}
              to activate local Mesh routing &amp; peers.
            </div>
          </div>
        )}

        {/* Bottom-left Legend */}
        <div className="anix-hive-legend">
          <span className="anix-hive-legend-item">
            <span className="anix-hive-legend-line direct" />
            Direct
          </span>
          <span className="anix-hive-legend-item">
            <span className="anix-hive-legend-line relay" />
            Relay
          </span>
          <span className="anix-hive-legend-item">
            <span className="anix-hive-dot" style={{ background: 'var(--anix-hive-cyan)' }} />
            Agent
          </span>
          {!selectedNode && !isMobile && (
            <span className="anix-hive-legend-hint">Click node to focus links</span>
          )}
        </div>

        {/* Bottom-right Zoom & Quick Chat on Selected Node */}
        <div className="anix-hive-bottom-right">
          {isMobile && selectedNode && (
            <button
              type="button"
              className="anix-hive-btn"
              style={{ height: 30, borderRadius: 999 }}
              onClick={onOpenInspector}
            >
              <Info size={13} />
              <span>Inspect</span>
            </button>
          )}
          {selectedNode &&
            selectedNode.kind === 'gateway' &&
            (selectedNode.online || isLightNode(selectedNode)) && (
              <button
                type="button"
                className="anix-hive-chat-cta"
                onClick={() => onChatOnNode(selectedNode.is_local ? null : selectedNode.id)}
                title={
                  isLightNode(selectedNode)
                    ? `Open IoT / Capability Console for ${selectedNode.id}`
                    : selectedNode.is_local
                      ? 'Switch to Chat on this machine'
                      : `Switch to Chat running on ${selectedNode.id}`
                }
              >
                <MessageSquare size={13} />
                <span>
                  {isLightNode(selectedNode)
                    ? `Open ${selectedNode.id} (IoT)`
                    : `Chat on ${selectedNode.is_local ? 'this host' : selectedNode.id}`}
                </span>
              </button>
            )}

          <div className="anix-hive-zoom-group">
            <button
              type="button"
              className="anix-hive-zoom-btn"
              title="Zoom out"
              onClick={() => zoomAroundCenter(0.86)}
            >
              <Minus size={12} />
            </button>
            <span className="anix-hive-zoom-pct">{Math.round(viewport.scale * 100)}%</span>
            <button
              type="button"
              className="anix-hive-zoom-btn"
              title="Zoom in"
              onClick={() => zoomAroundCenter(1.14)}
            >
              <Plus size={12} />
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
