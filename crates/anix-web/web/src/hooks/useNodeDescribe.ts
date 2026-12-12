import { useCallback, useEffect, useRef, useState } from 'react';
import { pruneChatStorage } from '../lib/deviceTools';
import { fetchHiveNodeDescribe, type HiveNodeDescribeResponseDto } from '../api';

// Both consumers are keyed by node ID. Discard late probes after refresh or unmount.
export function useNodeDescribe(nodeId: string, online: boolean, forceProbe = false) {
  const [response, setResponse] = useState<HiveNodeDescribeResponseDto | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');
  const version = useRef(0);
  const refresh = useCallback(async (force = true) => {
    const current = ++version.current;
    setLoading(true);
    setError('');
    try {
      const result = await fetchHiveNodeDescribe(nodeId, force);
      if (version.current === current) setResponse(result);
    } catch (err) {
      if (version.current === current) setError((err as Error).message);
    } finally {
      if (version.current === current) setLoading(false);
    }
  }, [nodeId]);

  useEffect(() => {
    // Purge pre-scope chats even if the device is offline or describe fails.
    try {
      pruneChatStorage(window.localStorage, null, forceProbe ? nodeId : undefined);
    } catch {
      // Storage can be disabled by the browser.
    }
  }, [nodeId, forceProbe]);

  useEffect(() => {
    if (online || !forceProbe) void refresh(forceProbe);
    else setLoading(false);
    return () => { ++version.current; };
  }, [online, refresh, forceProbe]);

  return { response, loading, error, refresh };
}
