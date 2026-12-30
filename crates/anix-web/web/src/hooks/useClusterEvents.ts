import { useEffect, useRef, useState } from 'react';
import { buildClusterEventsUrl, type NotificationRecordDto } from '../api';
import type { PluginBadgeDto, PluginNotifyDto, SessionListItem } from '../types';

export type ClusterEventsStatus = 'connecting' | 'live' | 'reconnecting' | 'unsupported';

interface ClusterInitEvent {
  type: 'cluster_init';
  local_node_id?: string;
  sessions_by_node?: Record<string, SessionListItem[]>;
  bots_gen_nodes?: string[];
  notifications?: NotificationRecordDto[];
  unread_notifications?: number;
  plugins_rev?: number;
  plugin_badges?: Record<string, Record<string, PluginBadgeDto>>;
}

interface NodeSessionsEvent {
  type: 'node_sessions';
  node_id: string;
  sessions: SessionListItem[];
  has_bots_gen?: boolean;
}

interface NodeOfflineEvent {
  type: 'node_offline';
  node_id: string;
}

interface NotificationsEvent {
  type: 'notifications';
  notifications: NotificationRecordDto[];
  unread_count: number;
}

interface PluginsChangedEvent {
  type: 'plugins_changed';
  rev: number;
}

interface PluginEventFrame {
  type: 'plugin_event';
  plugin_id: string;
  badges?: Record<string, PluginBadgeDto>;
  notify?: PluginNotifyDto | null;
}

interface NodeBotsChangedEvent {
  type: 'node_bots_changed';
  node_id: string;
  bots_gen: number;
}

interface StoreChangedEvent {
  type: 'store_changed';
  ns: string;
  key?: string | null;
  keys?: string[];
}

type ClusterEventFrame =
  | ClusterInitEvent
  | NodeSessionsEvent
  | NodeOfflineEvent
  | NotificationsEvent
  | PluginsChangedEvent
  | PluginEventFrame
  | NodeBotsChangedEvent
  | StoreChangedEvent;

/**
 * Persistent SSE subscription to local `GET /api/cluster/events`.
 *
 * Delivers real-time cross-node session summaries (direct + Relay), Hive notifications,
 * bot unread/activity changes, and local plugin install/remove reload signals — staying live
 * even when the browser tab is backgrounded so desktop notifications fire promptly for all nodes.
 */
export function useClusterEvents(enabled = true) {
  const [status, setStatus] = useState<ClusterEventsStatus>('connecting');
  const [localNodeId, setLocalNodeId] = useState<string | null>(null);
  const [sessionsByNode, setSessionsByNode] = useState<Record<string, SessionListItem[]>>({});
  const [botsGenNodes, setBotsGenNodes] = useState<string[]>([]);
  const [notifications, setNotifications] = useState<NotificationRecordDto[] | null>(null);
  const [unreadNotifications, setUnreadNotifications] = useState<number>(0);
  const [pluginsRev, setPluginsRev] = useState<number>(0);
  const [pluginBadges, setPluginBadges] = useState<
    Record<string, Record<string, PluginBadgeDto>>
  >({});
  const [lastPluginNotify, setLastPluginNotify] = useState<{
    seq: number;
    pluginId: string;
    notify: PluginNotifyDto;
  } | null>(null);
  const [lastBotsChanged, setLastBotsChanged] = useState<{
    seq: number;
    nodeId: string;
    botsGen: number;
  } | null>(null);
  const [lastNodeSessionsUpdated, setLastNodeSessionsUpdated] = useState<{
    seq: number;
    nodeId: string;
    hasBotsGen: boolean;
  } | null>(null);
  const [lastStoreChanged, setLastStoreChanged] = useState<{
    seq: number;
    ns: string;
    key: string | null;
    keys: string[];
  } | null>(null);
  const notifySeqRef = useRef(0);
  const botsChangedSeqRef = useRef(0);
  const nodeSessionsSeqRef = useRef(0);
  const storeChangedSeqRef = useRef(0);
  const hasEverOpenedRef = useRef(false);

  useEffect(() => {
    if (!enabled || typeof EventSource === 'undefined') {
      return;
    }

    let closed = false;
    let es: EventSource | null = null;
    let retryTimer: number | null = null;
    let attempt = 0;

    const connect = () => {
      if (closed) return;
      setStatus(attempt === 0 ? 'connecting' : 'reconnecting');
      const url = buildClusterEventsUrl();
      es = new EventSource(url);

      es.onopen = () => {
        if (closed) return;
        hasEverOpenedRef.current = true;
        attempt = 0;
        setStatus('live');
      };

      es.onmessage = (ev) => {
        if (closed) return;
        let parsed: ClusterEventFrame;
        try {
          parsed = JSON.parse(ev.data as string) as ClusterEventFrame;
        } catch {
          return;
        }
        switch (parsed.type) {
          case 'cluster_init': {
            if (parsed.local_node_id) {
              setLocalNodeId(parsed.local_node_id);
            }
            if (parsed.sessions_by_node && typeof parsed.sessions_by_node === 'object') {
              setSessionsByNode(parsed.sessions_by_node);
            }
            if (Array.isArray(parsed.bots_gen_nodes)) {
              setBotsGenNodes(
                parsed.bots_gen_nodes.filter(
                  (id): id is string => typeof id === 'string' && id.length > 0,
                ),
              );
            }
            if (Array.isArray(parsed.notifications)) {
              setNotifications(parsed.notifications);
              setUnreadNotifications(
                typeof parsed.unread_notifications === 'number'
                  ? parsed.unread_notifications
                  : parsed.notifications.filter((n) => !n.read).length,
              );
            }
            if (typeof parsed.plugins_rev === 'number') {
              setPluginsRev(parsed.plugins_rev);
            }
            if (parsed.plugin_badges && typeof parsed.plugin_badges === 'object') {
              setPluginBadges(parsed.plugin_badges);
            }
            setStatus('live');
            break;
          }
          case 'node_sessions': {
            if (parsed.node_id && Array.isArray(parsed.sessions)) {
              setSessionsByNode((prev) => ({
                ...prev,
                [parsed.node_id]: parsed.sessions,
              }));
              nodeSessionsSeqRef.current += 1;
              setLastNodeSessionsUpdated({
                seq: nodeSessionsSeqRef.current,
                nodeId: parsed.node_id,
                hasBotsGen: parsed.has_bots_gen === true,
              });
            }
            break;
          }
          case 'node_bots_changed': {
            if (parsed.node_id && typeof parsed.bots_gen === 'number') {
              botsChangedSeqRef.current += 1;
              setLastBotsChanged({
                seq: botsChangedSeqRef.current,
                nodeId: parsed.node_id,
                botsGen: parsed.bots_gen,
              });
            }
            break;
          }
          case 'store_changed': {
            if (parsed.ns && typeof parsed.ns === 'string') {
              const keys = Array.isArray(parsed.keys)
                ? parsed.keys.filter((k): k is string => typeof k === 'string')
                : typeof parsed.key === 'string' && parsed.key
                  ? [parsed.key]
                  : [];
              storeChangedSeqRef.current += 1;
              setLastStoreChanged({
                seq: storeChangedSeqRef.current,
                ns: parsed.ns,
                key: typeof parsed.key === 'string' ? parsed.key : (keys[0] ?? null),
                keys,
              });
            }
            break;
          }
          case 'node_offline': {
            if (parsed.node_id) {
              setSessionsByNode((prev) => {
                if (!(parsed.node_id in prev)) return prev;
                const next = { ...prev };
                delete next[parsed.node_id];
                return next;
              });
            }
            break;
          }
          case 'notifications': {
            if (Array.isArray(parsed.notifications)) {
              setNotifications(parsed.notifications);
              setUnreadNotifications(
                typeof parsed.unread_count === 'number'
                  ? parsed.unread_count
                  : parsed.notifications.filter((n) => !n.read).length,
              );
            }
            break;
          }
          case 'plugins_changed': {
            if (typeof parsed.rev === 'number') {
              setPluginsRev(parsed.rev);
            }
            break;
          }
          case 'plugin_event': {
            if (parsed.plugin_id) {
              if (parsed.badges && typeof parsed.badges === 'object') {
                setPluginBadges((prev) => {
                  const next = { ...prev };
                  if (Object.keys(parsed.badges!).length === 0) {
                    delete next[parsed.plugin_id];
                  } else {
                    next[parsed.plugin_id] = parsed.badges!;
                  }
                  return next;
                });
              }
              if (parsed.notify && typeof parsed.notify.title === 'string') {
                notifySeqRef.current += 1;
                setLastPluginNotify({
                  seq: notifySeqRef.current,
                  pluginId: parsed.plugin_id,
                  notify: parsed.notify,
                });
              }
            }
            break;
          }
        }
      };

      es.onerror = () => {
        if (es) {
          es.close();
          es = null;
        }
        if (closed) return;
        attempt += 1;
        // Older daemon without `/api/cluster/events`: after 3 consecutive boot failures before
        // ever opening, mark unsupported so legacy polling fallback stays active seamlessly.
        if (!hasEverOpenedRef.current && attempt >= 3) {
          setStatus('unsupported');
          return;
        }
        setStatus('reconnecting');
        const delay = Math.min(10_000, 1200 * Math.pow(1.5, Math.min(attempt, 6)));
        retryTimer = window.setTimeout(connect, delay);
      };
    };

    connect();
    return () => {
      closed = true;
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      es?.close();
    };
  }, [enabled]);

  return {
    status,
    streamLive: status === 'live',
    streamUnsupported: status === 'unsupported',
    localNodeId,
    sessionsByNode,
    botsGenNodes,
    notifications,
    unreadNotifications,
    pluginsRev,
    pluginBadges,
    lastPluginNotify,
    lastBotsChanged,
    lastNodeSessionsUpdated,
    lastStoreChanged,
  };
}
