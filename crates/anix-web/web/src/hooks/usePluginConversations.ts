import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  applyConversationWsEvent,
  canonicalPluginConvOrderKey,
  collectConversationProviderPlugins,
  mergeConversationMessages,
  pluginConvSelectionKey,
  resolveConversationEndpoint,
  resolveConversationWsUrl,
  type PluginConversationItem,
} from '../lib/conversationBus';
import type {
  ConversationEntryDto,
  ConversationMessageDto,
  ConversationMessagesResponseDto,
  ConversationSendResponseDto,
  ConversationWsEventDto,
  InstalledPluginDto,
} from '../types';

export interface ActivePluginConversationSelection {
  pluginId: string;
  conversationId: string;
  hostNodeId: string | null;
}

export interface PluginConversationMessagesBucket {
  items: ConversationMessageDto[];
  hasMore: boolean;
  loading: boolean;
  loadingOlder: boolean;
}

interface UsePluginConversationsParams {
  installedPlugins: InstalledPluginDto[];
  localGatewayId: string | null;
  activeSelection: ActivePluginConversationSelection | null;
  onToast?: (text: string, kind?: 'info' | 'error' | 'success') => void;
}

export function usePluginConversations({
  installedPlugins,
  localGatewayId,
  activeSelection,
  onToast,
}: UsePluginConversationsParams) {
  const providersRaw = useMemo(
    () => collectConversationProviderPlugins(installedPlugins),
    [installedPlugins],
  );
  const providersSig = useMemo(
    () =>
      providersRaw
        .map(
          ({ plugin, provider }) =>
            `${plugin.id}:${provider.list_path}:${provider.messages_path}:${provider.send_path}:${provider.mark_read_path ?? ''}:${provider.events_ws_path ?? ''}`,
        )
        .join('|'),
    [providersRaw],
  );
  const providers = useMemo(() => providersRaw, [providersSig]); // eslint-disable-line react-hooks/exhaustive-deps
  const hasProviders = providers.length > 0;
  const effectiveNodeId = localGatewayId || 'local';

  const [conversations, setConversations] = useState<PluginConversationItem[]>([]);
  const [loading, setLoading] = useState(false);
  const [messagesByKey, setMessagesByKey] = useState<
    Record<string, PluginConversationMessagesBucket>
  >({});

  const activeSelectionKey = activeSelection
    ? pluginConvSelectionKey(
        activeSelection.hostNodeId,
        activeSelection.pluginId,
        activeSelection.conversationId,
      )
    : null;
  const activeSelectionKeyRef = useRef<string | null>(activeSelectionKey);
  activeSelectionKeyRef.current = activeSelectionKey;

  const conversationsRef = useRef(conversations);
  conversationsRef.current = conversations;

  const providersRef = useRef(providers);
  providersRef.current = providers;

  const refreshAll = useCallback(async () => {
    const list = providersRef.current;
    if (list.length === 0) {
      setConversations([]);
      setLoading(false);
      return;
    }
    setLoading(true);
    try {
      const results = await Promise.all(
        list.map(async ({ plugin, provider }) => {
          const url = resolveConversationEndpoint(plugin.id, provider.list_path, null, null);
          if (!url) return [] as PluginConversationItem[];
          try {
            const res = await fetch(url, { credentials: 'same-origin' });
            if (!res.ok) return [] as PluginConversationItem[];
            const data = (await res.json()) as
              | { items?: ConversationEntryDto[]; conversations?: ConversationEntryDto[] }
              | ConversationEntryDto[];
            const rawItems = Array.isArray(data)
              ? data
              : Array.isArray(data.items)
                ? data.items
                : Array.isArray(data.conversations)
                  ? data.conversations
                  : [];
            return rawItems
              .filter((c): c is ConversationEntryDto => Boolean(c && typeof c.id === 'string' && c.id.trim()))
              .map((conv) => {
                const selKey = pluginConvSelectionKey(null, plugin.id, conv.id);
                const isViewing = activeSelectionKeyRef.current === selKey;
                return {
                  orderKey: canonicalPluginConvOrderKey(effectiveNodeId, plugin.id, conv.id),
                  selectionKey: selKey,
                  pluginId: plugin.id,
                  pluginName: plugin.name,
                  hostNodeId: null,
                  nodeId: effectiveNodeId,
                  provider,
                  conversation: isViewing ? { ...conv, unread_count: 0 } : conv,
                };
              });
          } catch {
            return [] as PluginConversationItem[];
          }
        }),
      );
      setConversations(results.flat());
    } finally {
      setLoading(false);
    }
  }, [effectiveNodeId]);

  // Zero-footprint invariant: when NO plugin declares `conversation_provider`, emit 0 fetches,
  // 0 WebSockets, and 0 polling timers. When providers exist, run initial `list_path` fetch first
  // (warming lazy plugin services cleanly before opening `events_ws_path`), then subscribe via WS
  // or fall back to visibility-aware 30s refresh ONLY for providers without `events_ws_path`.
  useEffect(() => {
    if (!hasProviders) {
      setConversations([]);
      setMessagesByKey({});
      setLoading(false);
      return;
    }
    let disposed = false;
    const sockets: WebSocket[] = [];
    const reconnectTimers: number[] = [];

    const connectProviderWs = (pluginId: string, wsPath: string) => {
      const wsUrl = resolveConversationWsUrl(pluginId, wsPath, null);
      if (!wsUrl) return;
      let attempt = 0;

      const openSocket = () => {
        if (disposed) return;
        let ws: WebSocket;
        try {
          ws = new WebSocket(wsUrl);
        } catch {
          return;
        }
        sockets.push(ws);

        ws.onopen = () => {
          attempt = 0;
        };

        ws.onmessage = (ev) => {
          if (disposed || typeof ev.data !== 'string') return;
          try {
            const parsed = JSON.parse(ev.data) as ConversationWsEventDto;
            if (!parsed || typeof parsed !== 'object' || typeof parsed.type !== 'string') return;
            const curMessagesMap: Record<string, ConversationMessageDto[]> = {};
            setMessagesByKey((prevBuckets) => {
              for (const [k, b] of Object.entries(prevBuckets)) {
                curMessagesMap[k] = b.items;
              }
              const reduced = applyConversationWsEvent(
                { conversations: conversationsRef.current, messagesByKey: curMessagesMap },
                pluginId,
                null,
                parsed,
                activeSelectionKeyRef.current,
              );
              setConversations(reduced.conversations);
              const nextBuckets = { ...prevBuckets };
              for (const [k, items] of Object.entries(reduced.messagesByKey)) {
                if (items !== curMessagesMap[k]) {
                  const prevBucket = prevBuckets[k];
                  nextBuckets[k] = {
                    items,
                    hasMore: prevBucket?.hasMore ?? false,
                    loading: false,
                    loadingOlder: prevBucket?.loadingOlder ?? false,
                  };
                }
              }
              return nextBuckets;
            });
          } catch {
            // Ignore malformed WS payloads cleanly.
          }
        };

        ws.onclose = () => {
          if (disposed) return;
          const delayMs = Math.min(30_000, 1_500 * Math.pow(2, Math.min(attempt, 4)));
          attempt += 1;
          const tid = window.setTimeout(openSocket, delayMs);
          reconnectTimers.push(tid);
        };
      };

      openSocket();
    };

    const wsProviders = providers.filter((p) => Boolean(p.provider.events_ws_path));
    const hasNonWsProvider = providers.some((p) => !p.provider.events_ws_path);

    void refreshAll().then(() => {
      if (disposed) return;
      for (const { plugin, provider } of wsProviders) {
        if (provider.events_ws_path) {
          connectProviderWs(plugin.id, provider.events_ws_path);
        }
      }
    });

    let pollTimer: number | null = null;
    const onFocusOrVis = () => {
      if (!document.hidden) void refreshAll();
    };
    if (hasNonWsProvider) {
      window.addEventListener('focus', onFocusOrVis);
      document.addEventListener('visibilitychange', onFocusOrVis);
      pollTimer = window.setInterval(() => {
        if (!document.hidden) void refreshAll();
      }, 30_000);
    }

    return () => {
      disposed = true;
      for (const t of reconnectTimers) window.clearTimeout(t);
      for (const ws of sockets) {
        try {
          ws.close();
        } catch {
          // ignore
        }
      }
      if (pollTimer !== null) window.clearInterval(pollTimer);
      if (hasNonWsProvider) {
        window.removeEventListener('focus', onFocusOrVis);
        document.removeEventListener('visibilitychange', onFocusOrVis);
      }
    };
  }, [hasProviders, providers, refreshAll]);

  const loadMessages = useCallback(
    async (
      pluginId: string,
      conversationId: string,
      opts?: { before?: string; limit?: number; hostNodeId?: string | null },
    ) => {
      const match = providersRef.current.find((p) => p.plugin.id === pluginId);
      if (!match) return;
      const hostNodeId = opts?.hostNodeId ?? null;
      const selKey = pluginConvSelectionKey(hostNodeId, pluginId, conversationId);
      const isOlder = Boolean(opts?.before);
      const url = resolveConversationEndpoint(
        pluginId,
        match.provider.messages_path,
        conversationId,
        hostNodeId,
        {
          before: opts?.before ?? null,
          limit: opts?.limit ?? 50,
        },
      );
      if (!url) return;

      setMessagesByKey((prev) => {
        const cur = prev[selKey];
        return {
          ...prev,
          [selKey]: {
            items: cur?.items ?? [],
            hasMore: cur?.hasMore ?? false,
            loading: !isOlder && (!cur || cur.items.length === 0),
            loadingOlder: isOlder,
          },
        };
      });

      try {
        const res = await fetch(url, { credentials: 'same-origin' });
        if (!res.ok) return;
        const data = (await res.json()) as ConversationMessagesResponseDto;
        const fetched = Array.isArray(data.items) ? data.items : [];
        const hasMore = Boolean(data.has_more);
        setMessagesByKey((prev) => {
          const cur = prev[selKey];
          const merged = isOlder
            ? mergeConversationMessages(cur?.items ?? [], fetched, true)
            : mergeConversationMessages(fetched, cur?.items ?? [], false);
          return {
            ...prev,
            [selKey]: {
              items: merged,
              hasMore,
              loading: false,
              loadingOlder: false,
            },
          };
        });
      } catch {
        setMessagesByKey((prev) => {
          const cur = prev[selKey];
          if (!cur) return prev;
          return {
            ...prev,
            [selKey]: { ...cur, loading: false, loadingOlder: false },
          };
        });
      }
    },
    [],
  );

  const markRead = useCallback(
    async (pluginId: string, conversationId: string, hostNodeId: string | null = null) => {
      const selKey = pluginConvSelectionKey(hostNodeId, pluginId, conversationId);
      setConversations((prev) =>
        prev.map((item) =>
          item.selectionKey === selKey
            ? { ...item, conversation: { ...item.conversation, unread_count: 0 } }
            : item,
        ),
      );
      const match = providersRef.current.find((p) => p.plugin.id === pluginId);
      if (!match?.provider.mark_read_path) return;
      const url = resolveConversationEndpoint(
        pluginId,
        match.provider.mark_read_path,
        conversationId,
        hostNodeId,
      );
      if (!url) return;
      try {
        await fetch(url, {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ conversation_id: conversationId }),
        });
      } catch {
        // Ignore transient mark-read network failures.
      }
    },
    [],
  );

  const sendMessage = useCallback(
    async (
      pluginId: string,
      conversationId: string,
      text: string,
      opts?: { clientMessageId?: string; mediaIds?: string[]; hostNodeId?: string | null },
    ): Promise<boolean> => {
      const match = providersRef.current.find((p) => p.plugin.id === pluginId);
      if (!match) return false;
      const hostNodeId = opts?.hostNodeId ?? null;
      const url = resolveConversationEndpoint(
        pluginId,
        match.provider.send_path,
        conversationId,
        hostNodeId,
      );
      if (!url) return false;

      const selKey = pluginConvSelectionKey(hostNodeId, pluginId, conversationId);
      try {
        const res = await fetch(url, {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({
            text,
            client_message_id: opts?.clientMessageId,
            attachments: opts?.mediaIds ?? [],
          }),
        });
        if (!res.ok) {
          onToast?.(`Send failed (${res.status})`, 'error');
          return false;
        }
        const data = (await res.json()) as ConversationSendResponseDto;
        if (data.ok === false) {
          onToast?.(data.error || 'Send failed', 'error');
          return false;
        }
        if (data.message && data.message.id) {
          const sentMsg = data.message;
          setMessagesByKey((prev) => {
            const cur = prev[selKey];
            return {
              ...prev,
              [selKey]: {
                items: mergeConversationMessages(cur?.items ?? [], [sentMsg], false),
                hasMore: cur?.hasMore ?? false,
                loading: false,
                loadingOlder: cur?.loadingOlder ?? false,
              },
            };
          });
          const preview = sentMsg.text.replace(/\s+/g, ' ').trim().slice(0, 80);
          setConversations((prev) =>
            prev.map((item) =>
              item.selectionKey === selKey
                ? {
                    ...item,
                    conversation: {
                      ...item.conversation,
                      last_preview: preview || item.conversation.last_preview,
                      last_message_at: sentMsg.ts || item.conversation.last_message_at,
                      unread_count: 0,
                    },
                  }
                : item,
            ),
          );
        }
        return true;
      } catch (err) {
        onToast?.(err instanceof Error ? err.message : 'Send failed', 'error');
        return false;
      }
    },
    [onToast],
  );

  // Auto-load messages and mark read whenever active plugin conversation selection changes.
  useEffect(() => {
    if (!activeSelection || !hasProviders) return;
    void loadMessages(activeSelection.pluginId, activeSelection.conversationId, {
      hostNodeId: activeSelection.hostNodeId,
    });
    void markRead(
      activeSelection.pluginId,
      activeSelection.conversationId,
      activeSelection.hostNodeId,
    );
  }, [
    activeSelection?.pluginId,
    activeSelection?.conversationId,
    activeSelection?.hostNodeId,
    hasProviders,
    loadMessages,
    markRead,
  ]);

  return {
    hasProviders,
    conversations,
    loading,
    messagesByKey,
    refreshAll,
    loadMessages,
    sendMessage,
    markRead,
  };
}
