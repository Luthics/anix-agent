import { useCallback, useEffect, useRef } from 'react';
import { ApiError, postAttentionPulse } from '../api';
import { sameSpanContext } from '../lib/attentionMath';
import { computeAttentionKind, type AttentionViewKind } from '../lib/attentionTargets';
import { readStorageString, writeStorageJson, writeStorageString } from '../lib/storage';
import type {
  AttentionDevice,
  AttentionKind,
  AttentionPulseDto,
  AttentionSpanDto,
} from '../types';

const CLIENT_ID_KEY = 'anix.attention.client_id.v1';
const PENDING_SPANS_KEY = 'anix.attention.pending.v1';

/** Heartbeat interval while actively reading/interacting. */
const HEARTBEAT_MS = 20_000;
/** Stop counting after 75s without touch, scroll, pointer, selection, or keyboard activity. */
const IDLE_TIMEOUT_MS = 75_000;
/** Treat composer as `composing` for 10s after the most recent keydown inside an input. */
const TYPING_WINDOW_MS = 10_000;
/** Throttle high-frequency pointermove / touchmove / scroll activity pings. */
const ACTIVITY_THROTTLE_MS = 2_000;
/** Maximum offline spans buffered in localStorage on flaky mobile networks. */
const MAX_PENDING_SPANS = 100;
/** Minimum seconds required before buffering a closed offline span. */
const MIN_OFFLINE_SPAN_SECS = 3;
/** Backoff when talking to an older daemon that has not exposed `/api/attention/pulse` yet. */
const UNSUPPORTED_BACKOFF_MS = 5 * 60_000;

export interface AttentionContextInput {
  enabled: boolean;
  authRequired: boolean;
  isMobile: boolean;
  view: AttentionViewKind;
  nodeId: string | null;
  sessionId: string | null;
  sessionTitle: string | null;
  cwd: string | null;
  backend: string | null;
  hasPendingAction: boolean;
  /** Optional kind override for declarative/dynamic plugin attention (reading/composing/reviewing/browsing). */
  kindOverride?: AttentionKind | null;
  /** Whether to apply the 75s idle timeout (`true` default; honors `manifest.attention.track_idle`). */
  trackIdle?: boolean;
  /** Optional explicit plugin active flag (`false` pauses active span without waiting for idle timeout). */
  externalActive?: boolean | null;
}

export interface ExternalAttentionActivityOptions {
  isTyping?: boolean;
  active?: boolean;
}

interface LocalSpanTracker {
  startSec: number;
  lastSec: number;
  device: AttentionDevice;
  kind: AttentionKind;
  view: string;
  node_id: string | null;
  session_id: string | null;
  session_title: string | null;
  cwd: string | null;
  backend: string | null;
  syncedUpToSec: number;
}

function getOrCreateClientId(): string {
  const existing = readStorageString(CLIENT_ID_KEY);
  if (existing && existing.length >= 6) {
    return existing;
  }
  const rand =
    typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
      ? crypto.randomUUID().slice(0, 12)
      : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
  const id = `web-${rand}`;
  writeStorageString(CLIENT_ID_KEY, id);
  return id;
}

function detectDevice(isMobileViewport: boolean): AttentionDevice {
  if (isMobileViewport) return 'mobile';
  if (typeof window !== 'undefined') {
    const coarse = window.matchMedia?.('(pointer: coarse)').matches ?? false;
    const uaMobile =
      typeof navigator !== 'undefined' &&
      /Android|iPhone|iPad|iPod|Mobile/i.test(navigator.userAgent);
    if (coarse && uaMobile) return 'mobile';
  }
  return 'desktop';
}

function readPendingSpans(): AttentionSpanDto[] {
  const raw = readStorageString(PENDING_SPANS_KEY);
  if (!raw) return [];
  try {
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? (parsed as AttentionSpanDto[]) : [];
  } catch {
    return [];
  }
}

function writePendingSpans(spans: AttentionSpanDto[]): void {
  writeStorageJson(PENDING_SPANS_KEY, spans.slice(-MAX_PENDING_SPANS));
}

function isEditableElement(el: Element | null): boolean {
  if (!el) return false;
  const tag = el.tagName;
  if (tag === 'TEXTAREA' || tag === 'INPUT') return true;
  return (el as HTMLElement).isContentEditable === true;
}

/**
 * Tracks real human attention (pure reading, composing, reviewing approvals, browsing) on
 * both desktop browsers and mobile Safari / Chrome / PWA without counting locked screens or
 * idle background tabs.
 *
 * Returns a stable `notifyExternalActivity` callback so same-origin plugin iframes can keep
 * attention alive and report typing state without being cut off at the 75s idle boundary.
 */
export function useAttentionTracker(
  input: AttentionContextInput,
): (opts?: ExternalAttentionActivityOptions) => void {
  const ctxRef = useRef<AttentionContextInput>(input);
  ctxRef.current = input;

  const clientIdRef = useRef<string | null>(null);
  const lastInteractionMsRef = useRef<number>(Date.now());
  const lastTypingMsRef = useRef<number>(0);
  const lastExternalTypingMsRef = useRef<number>(0);
  const lastThrottleMsRef = useRef<number>(0);
  const localSpanRef = useRef<LocalSpanTracker | null>(null);
  const unsupportedUntilRef = useRef<number>(0);
  const inFlightRef = useRef<boolean>(false);

  // Store helper callbacks in a ref so DOM listeners & context effects stay rock-steady.
  const actionsRef = useRef<{
    sendPulse: (active: boolean, tsMs?: number, keepalive?: boolean) => void;
    closeIfStale: (nowMs: number) => void;
    isFocusedAndVisible: () => boolean;
  } | null>(null);

  if (!actionsRef.current) {
    const isFocusedAndVisible = (): boolean => {
      if (typeof document === 'undefined') return false;
      if (document.visibilityState !== 'visible') return false;
      // On desktop, require window focus so side-by-side unfocused windows don't count.
      // On mobile Safari/Chrome/PWA, `visibilityState === 'visible'` is authoritative.
      if (
        detectDevice(ctxRef.current.isMobile) === 'desktop' &&
        typeof document.hasFocus === 'function'
      ) {
        return document.hasFocus();
      }
      return true;
    };

    const computeKind = (ctx: AttentionContextInput, nowMs: number): AttentionKind => {
      const hostTyping =
        nowMs - lastTypingMsRef.current <= TYPING_WINDOW_MS &&
        typeof document !== 'undefined' &&
        isEditableElement(document.activeElement);
      const iframeTyping =
        ctx.view === 'plugin' && nowMs - lastExternalTypingMsRef.current <= TYPING_WINDOW_MS;
      return computeAttentionKind({
        view: ctx.view,
        hasPendingAction: ctx.hasPendingAction,
        isTyping: hostTyping || iframeTyping,
        kindOverride: ctx.kindOverride ?? null,
      });
    };

    const bufferUnsyncedTail = (span: LocalSpanTracker, clientId: string): void => {
      const start = Math.max(span.startSec, span.syncedUpToSec);
      const end = span.lastSec;
      if (end - start < MIN_OFFLINE_SPAN_SECS) return;
      const pending = readPendingSpans();
      pending.push({
        start,
        end,
        source: 'webui',
        client_id: clientId,
        device: span.device,
        kind: span.kind,
        view: span.view,
        node_id: span.node_id,
        session_id: span.session_id,
        session_title: span.session_title,
        cwd: span.cwd,
        backend: span.backend,
      });
      writePendingSpans(pending);
    };

    const sendPulse = (active: boolean, tsMs = Date.now(), keepalive = false): void => {
      const ctx = ctxRef.current;
      if (ctx.authRequired) return;
      if (!ctx.enabled && active) return;
      if (Date.now() < unsupportedUntilRef.current) return;

      const clientId = clientIdRef.current ?? (clientIdRef.current = getOrCreateClientId());
      const tsSec = Math.floor(tsMs / 1000);
      const device = detectDevice(ctx.isMobile);
      const kind = computeKind(ctx, tsMs);
      const view = ctx.view;

      const isIndexedView =
        ctx.view === 'chat' || ctx.view === 'bots' || ctx.view === 'plugin';
      const curDesc = {
        device,
        kind,
        view,
        node_id: ctx.nodeId,
        session_id: isIndexedView ? ctx.sessionId : null,
        session_title: isIndexedView ? ctx.sessionTitle : null,
        cwd: isIndexedView ? ctx.cwd : null,
        backend: isIndexedView ? ctx.backend : null,
      };

      const prevSpan = localSpanRef.current;
      let pulse: AttentionPulseDto;

      if (!active) {
        if (!prevSpan) return;
        const closeSec = Math.max(prevSpan.lastSec, Math.min(tsSec, prevSpan.lastSec + 90));
        prevSpan.lastSec = closeSec;
        pulse = {
          ts: closeSec,
          source: 'webui',
          client_id: clientId,
          device: prevSpan.device,
          kind: prevSpan.kind,
          view: prevSpan.view,
          node_id: prevSpan.node_id,
          session_id: prevSpan.session_id,
          session_title: prevSpan.session_title,
          cwd: prevSpan.cwd,
          backend: prevSpan.backend,
          active: false,
        };
        const closingSnapshot = prevSpan;
        localSpanRef.current = null;
        const pending = readPendingSpans();
        void postAttentionPulse(
          { pulse, spans: pending.length > 0 ? pending : undefined },
          { keepalive },
        )
          .then((res) => {
            if (res?.ok && pending.length > 0) {
              writePendingSpans([]);
            } else if (!res && !keepalive) {
              bufferUnsyncedTail(closingSnapshot, clientId);
            }
          })
          .catch((err: unknown) => {
            if (err instanceof ApiError && err.status === 404) {
              unsupportedUntilRef.current = Date.now() + UNSUPPORTED_BACKOFF_MS;
              return;
            }
            bufferUnsyncedTail(closingSnapshot, clientId);
          });
        return;
      }

      // Active pulse: maintain local mirror for offline recovery.
      if (prevSpan && sameSpanContext(prevSpan, curDesc) && tsSec - prevSpan.lastSec <= 90) {
        prevSpan.lastSec = Math.max(prevSpan.lastSec, tsSec);
        if (curDesc.session_title) prevSpan.session_title = curDesc.session_title;
        if (curDesc.cwd) prevSpan.cwd = curDesc.cwd;
      } else {
        if (prevSpan && prevSpan.lastSec > prevSpan.syncedUpToSec) {
          bufferUnsyncedTail(prevSpan, clientId);
        }
        localSpanRef.current = {
          startSec: tsSec,
          lastSec: tsSec,
          syncedUpToSec: tsSec,
          ...curDesc,
        };
      }

      pulse = {
        ts: tsSec,
        source: 'webui',
        client_id: clientId,
        device: curDesc.device,
        kind: curDesc.kind,
        view: curDesc.view,
        node_id: curDesc.node_id,
        session_id: curDesc.session_id,
        session_title: curDesc.session_title,
        cwd: curDesc.cwd,
        backend: curDesc.backend,
        active: true,
      };

      if (inFlightRef.current && !keepalive) return;
      const pending = readPendingSpans();
      inFlightRef.current = true;
      const activeSpanRef = localSpanRef.current;

      void postAttentionPulse(
        { pulse, spans: pending.length > 0 ? pending : undefined },
        { keepalive },
      )
        .then((res) => {
          if (res?.ok) {
            if (pending.length > 0) {
              writePendingSpans([]);
            }
            if (activeSpanRef && localSpanRef.current === activeSpanRef) {
              activeSpanRef.syncedUpToSec = Math.max(activeSpanRef.syncedUpToSec, tsSec);
            }
          }
        })
        .catch((err: unknown) => {
          if (err instanceof ApiError && err.status === 404) {
            unsupportedUntilRef.current = Date.now() + UNSUPPORTED_BACKOFF_MS;
          }
        })
        .finally(() => {
          inFlightRef.current = false;
        });
    };

    const closeIfStale = (nowMs: number): void => {
      if (ctxRef.current.trackIdle === false) return;
      if (localSpanRef.current && nowMs - lastInteractionMsRef.current > IDLE_TIMEOUT_MS) {
        sendPulse(false, lastInteractionMsRef.current, false);
      }
    };

    actionsRef.current = { sendPulse, closeIfStale, isFocusedAndVisible };
  }

  const notifyExternalActivity = useCallback((opts?: ExternalAttentionActivityOptions): void => {
    const ctx = ctxRef.current;
    if (!ctx.enabled || ctx.authRequired) return;
    const now = Date.now();
    if (opts?.active === false) {
      if (localSpanRef.current) {
        actionsRef.current?.sendPulse(false, now, false);
      }
      return;
    }
    if (opts?.isTyping) {
      lastExternalTypingMsRef.current = now;
    }
    actionsRef.current?.closeIfStale(now);
    const wasIdle = !localSpanRef.current;
    lastInteractionMsRef.current = now;
    if (
      (wasIdle || opts?.isTyping) &&
      ctx.externalActive !== false &&
      actionsRef.current?.isFocusedAndVisible()
    ) {
      actionsRef.current?.sendPulse(true, now);
    }
  }, []);

  // Primary lifecycle, interaction listeners, and periodic heartbeat timer.
  useEffect(() => {
    if (!input.enabled || input.authRequired) {
      // Immediately close any open span when tracking is turned off or session logs out.
      if (localSpanRef.current) {
        actionsRef.current?.sendPulse(false, lastInteractionMsRef.current, true);
      }
      return;
    }

    const isFocusedAndVisible = (): boolean => {
      if (typeof document === 'undefined') return false;
      if (document.visibilityState !== 'visible') return false;
      // On desktop, require window focus so side-by-side unfocused windows don't count.
      // On mobile Safari/Chrome/PWA, `visibilityState === 'visible'` is authoritative.
      if (detectDevice(ctxRef.current.isMobile) === 'desktop' && typeof document.hasFocus === 'function') {
        return document.hasFocus();
      }
      return true;
    };

    const recordActivity = (isKeydown = false): void => {
      const now = Date.now();
      if (isKeydown && isEditableElement(document.activeElement)) {
        lastTypingMsRef.current = now;
      }
      // Guard against iOS/mobile timer suspension: close any stale pre-sleep span before starting fresh.
      actionsRef.current?.closeIfStale(now);
      const wasIdle = !localSpanRef.current;
      lastInteractionMsRef.current = now;
      if (wasIdle && isFocusedAndVisible()) {
        actionsRef.current?.sendPulse(true, now);
      }
    };

    const onThrottledActivity = (): void => {
      const now = Date.now();
      if (now - lastThrottleMsRef.current < ACTIVITY_THROTTLE_MS) return;
      lastThrottleMsRef.current = now;
      recordActivity(false);
    };

    const onImmediateTouchOrPointer = (): void => {
      recordActivity(false);
    };

    const onKeydown = (): void => {
      recordActivity(true);
    };

    const onVisibilityChange = (): void => {
      const now = Date.now();
      if (document.visibilityState === 'hidden') {
        actionsRef.current?.sendPulse(false, Math.min(now, lastInteractionMsRef.current + 5_000), true);
      } else {
        // Waking from mobile lock screen or tab switch: never bridge across sleep.
        actionsRef.current?.closeIfStale(now);
        lastInteractionMsRef.current = now;
        if (isFocusedAndVisible()) {
          actionsRef.current?.sendPulse(true, now);
        }
      }
    };

    const onWindowFocus = (): void => {
      const now = Date.now();
      actionsRef.current?.closeIfStale(now);
      lastInteractionMsRef.current = now;
      if (isFocusedAndVisible()) {
        actionsRef.current?.sendPulse(true, now);
      }
    };

    const onWindowBlur = (): void => {
      const now = Date.now();
      if (detectDevice(ctxRef.current.isMobile) === 'desktop') {
        actionsRef.current?.sendPulse(false, now, true);
      }
    };

    const onPageHide = (): void => {
      actionsRef.current?.sendPulse(false, Date.now(), true);
    };

    const onOnline = (): void => {
      const pending = readPendingSpans();
      if (pending.length > 0 && !ctxRef.current.authRequired) {
        void postAttentionPulse({ spans: pending })
          .then((res) => {
            if (res?.ok) writePendingSpans([]);
          })
          .catch(() => {});
      }
    };

    // Kick off immediately if the user is looking at the page right now.
    if (isFocusedAndVisible()) {
      lastInteractionMsRef.current = Date.now();
      actionsRef.current?.sendPulse(true, Date.now());
    }

    const timer = window.setInterval(() => {
      const now = Date.now();
      const ctx = ctxRef.current;
      if (ctx.externalActive === false) {
        if (localSpanRef.current) {
          actionsRef.current?.sendPulse(false, now);
        }
        return;
      }
      if (!isFocusedAndVisible()) {
        if (localSpanRef.current) {
          actionsRef.current?.sendPulse(false, Math.min(now, lastInteractionMsRef.current + 5_000));
        }
        return;
      }
      if (ctx.trackIdle !== false && now - lastInteractionMsRef.current > IDLE_TIMEOUT_MS) {
        actionsRef.current?.sendPulse(false, lastInteractionMsRef.current);
        return;
      }
      actionsRef.current?.sendPulse(true, now);
    }, HEARTBEAT_MS);

    window.addEventListener('pointerdown', onImmediateTouchOrPointer, { passive: true });
    window.addEventListener('touchstart', onImmediateTouchOrPointer, { passive: true });
    window.addEventListener('pointermove', onThrottledActivity, { passive: true });
    window.addEventListener('touchmove', onThrottledActivity, { passive: true });
    window.addEventListener('wheel', onThrottledActivity, { passive: true });
    // Capture scroll on inner chat containers (critical for mobile & desktop pure reading).
    document.addEventListener('scroll', onThrottledActivity, { passive: true, capture: true });
    document.addEventListener('selectionchange', onThrottledActivity, { passive: true });
    window.addEventListener('keydown', onKeydown, { passive: true });
    document.addEventListener('visibilitychange', onVisibilityChange);
    window.addEventListener('focus', onWindowFocus);
    window.addEventListener('blur', onWindowBlur);
    window.addEventListener('pagehide', onPageHide);
    window.addEventListener('online', onOnline);

    return () => {
      window.clearInterval(timer);
      window.removeEventListener('pointerdown', onImmediateTouchOrPointer);
      window.removeEventListener('touchstart', onImmediateTouchOrPointer);
      window.removeEventListener('pointermove', onThrottledActivity);
      window.removeEventListener('touchmove', onThrottledActivity);
      window.removeEventListener('wheel', onThrottledActivity);
      document.removeEventListener('scroll', onThrottledActivity, true);
      document.removeEventListener('selectionchange', onThrottledActivity);
      window.removeEventListener('keydown', onKeydown);
      document.removeEventListener('visibilitychange', onVisibilityChange);
      window.removeEventListener('focus', onWindowFocus);
      window.removeEventListener('blur', onWindowBlur);
      window.removeEventListener('pagehide', onPageHide);
      window.removeEventListener('online', onOnline);
    };
  }, [input.enabled, input.authRequired]);

  // Immediately emit a context transition pulse when the user switches view, node, session, bot,
  // plugin item, or approval state.
  useEffect(() => {
    if (!input.enabled || input.authRequired) return;
    const now = Date.now();
    if (input.externalActive === false) {
      if (localSpanRef.current) {
        actionsRef.current?.sendPulse(false, now);
      }
      return;
    }
    if (typeof document === 'undefined' || document.visibilityState !== 'visible') return;
    if (
      detectDevice(input.isMobile) === 'desktop' &&
      typeof document.hasFocus === 'function' &&
      !document.hasFocus()
    ) {
      return;
    }
    actionsRef.current?.closeIfStale(now);
    lastInteractionMsRef.current = now;
    actionsRef.current?.sendPulse(true, now);
  }, [
    input.enabled,
    input.authRequired,
    input.isMobile,
    input.view,
    input.nodeId,
    input.sessionId,
    input.sessionTitle,
    input.hasPendingAction,
    input.kindOverride,
    input.externalActive,
  ]);

  return notifyExternalActivity;
}
