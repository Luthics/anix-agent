export type AppRoute =
  | {
      view: 'bots';
      nodeId: string | null;
      botId: string | null;
    }
  | {
      view: 'conversation';
      nodeId: string | null;
      pluginId: string;
      conversationId: string;
    }
  | {
      view: 'schedules';
      scheduleNodeId: string | null;
    }
  | {
      view: 'hive';
      selectedHiveNodeId: string | null;
    }
  | {
      view: 'usage';
      usageNodeId: string | null;
    }
  | {
      view: 'workflows';
      workflowRunId: string | null;
    }
  | {
      view: 'tasks';
      tasksNodeId: string | null;
    }
  | {
      view: 'plugin';
      pluginId: string;
      menuId: string | null;
      subpath: string | null;
    }
  | {
      view: 'iot';
      lightNodeId: string;
    }
  | {
      view: 'chat';
      nodeId: string | null;
      sessionId: string | null;
    };

function safeDecode(seg: string): string {
  try {
    return decodeURIComponent(seg);
  } catch {
    return seg;
  }
}

/**
 * Parse browser `pathname` (and legacy `#/hive` hash) into a canonical `AppRoute`.
 *
 * Supported paths:
 * - `/hive` or `/hive/:nodeId` (also legacy `#/hive`)
 * - `/iot/:nodeId`
 * - `/nodes/:nodeId`
 * - `/nodes/:nodeId/s/:sessionId`
 * - `/s/:sessionId`
 * - `/`
 */
export function parseAppRoute(pathname: string, hash = ''): AppRoute {
  const cleanHash = hash.trim();
  if (cleanHash === '#/hive' || cleanHash.startsWith('#/hive/')) {
    const rest = cleanHash.slice('#/hive'.length).replace(/^\/+/, '');
    return {
      view: 'hive',
      selectedHiveNodeId: rest ? safeDecode(rest.split('/')[0]) : null,
    };
  }

  const segs = pathname
    .split('/')
    .filter((s) => s.length > 0)
    .map(safeDecode);

  if (segs[0] === 'bots') {
    return {
      view: 'bots',
      nodeId: null,
      botId: segs[1] || null,
    };
  }

  if (segs[0] === 'conversations' && segs[1] && segs[2]) {
    return {
      view: 'conversation',
      nodeId: null,
      pluginId: segs[1],
      conversationId: segs[2],
    };
  }

  if (segs[0] === 'schedules' || segs[0] === 'triggers') {
    return {
      view: 'schedules',
      scheduleNodeId: segs[1] || null,
    };
  }

  if (segs[0] === 'hive') {
    return {
      view: 'hive',
      selectedHiveNodeId: segs[1] || null,
    };
  }

  if (segs[0] === 'usage') {
    return {
      view: 'usage',
      usageNodeId: segs[1] || null,
    };
  }

  if (segs[0] === 'workflows') {
    return {
      view: 'workflows',
      workflowRunId: segs[1] || null,
    };
  }

  if (segs[0] === 'tasks') {
    return {
      view: 'tasks',
      tasksNodeId: segs[1] || null,
    };
  }

  if (segs[0] === 'p' && segs[1]) {
    const menuId = segs[2] || null;
    const subpath = segs.length > 3 ? segs.slice(3).join('/') : null;
    return {
      view: 'plugin',
      pluginId: segs[1],
      menuId,
      subpath,
    };
  }

  if (segs[0] === 'iot' && segs[1]) {
    return {
      view: 'iot',
      lightNodeId: segs[1],
    };
  }

  if (segs[0] === 'nodes' && segs[1]) {
    const nodeId = segs[1];
    if (segs[2] === 'bots') {
      return {
        view: 'bots',
        nodeId,
        botId: segs[3] || null,
      };
    }
    if (segs[2] === 'conversations' && segs[3] && segs[4]) {
      return {
        view: 'conversation',
        nodeId,
        pluginId: segs[3],
        conversationId: segs[4],
      };
    }
    const sessionId = segs[2] === 's' && segs[3] ? segs[3] : null;
    return {
      view: 'chat',
      nodeId,
      sessionId,
    };
  }

  if (segs[0] === 's' && segs[1]) {
    return {
      view: 'chat',
      nodeId: null,
      sessionId: segs[1],
    };
  }

  return {
    view: 'chat',
    nodeId: null,
    sessionId: null,
  };
}

/** Serialize an `AppRoute` back to a clean root-relative URL path. */
export function formatAppRoute(route: AppRoute): string {
  if (route.view === 'bots') {
    if (route.nodeId) {
      const base = `/nodes/${encodeURIComponent(route.nodeId)}/bots`;
      return route.botId ? `${base}/${encodeURIComponent(route.botId)}` : base;
    }
    return route.botId ? `/bots/${encodeURIComponent(route.botId)}` : '/bots';
  }
  if (route.view === 'conversation') {
    const suffix = `/conversations/${encodeURIComponent(route.pluginId)}/${encodeURIComponent(route.conversationId)}`;
    return route.nodeId ? `/nodes/${encodeURIComponent(route.nodeId)}${suffix}` : suffix;
  }
  if (route.view === 'schedules') {
    return route.scheduleNodeId
      ? `/schedules/${encodeURIComponent(route.scheduleNodeId)}`
      : '/schedules';
  }
  if (route.view === 'hive') {
    return route.selectedHiveNodeId
      ? `/hive/${encodeURIComponent(route.selectedHiveNodeId)}`
      : '/hive';
  }
  if (route.view === 'usage') {
    return route.usageNodeId
      ? `/usage/${encodeURIComponent(route.usageNodeId)}`
      : '/usage';
  }
  if (route.view === 'workflows') {
    return route.workflowRunId
      ? `/workflows/${encodeURIComponent(route.workflowRunId)}`
      : '/workflows';
  }
  if (route.view === 'tasks') {
    return route.tasksNodeId
      ? `/tasks/${encodeURIComponent(route.tasksNodeId)}`
      : '/tasks';
  }
  if (route.view === 'plugin') {
    const base = `/p/${encodeURIComponent(route.pluginId)}`;
    if (!route.menuId) return base;
    const withMenu = `${base}/${encodeURIComponent(route.menuId)}`;
    if (!route.subpath) return withMenu;
    const encodedSub = route.subpath
      .split('/')
      .filter((s) => s.length > 0)
      .map(encodeURIComponent)
      .join('/');
    return encodedSub ? `${withMenu}/${encodedSub}` : withMenu;
  }
  if (route.view === 'iot') {
    return `/iot/${encodeURIComponent(route.lightNodeId)}`;
  }
  if (route.nodeId) {
    return route.sessionId
      ? `/nodes/${encodeURIComponent(route.nodeId)}/s/${encodeURIComponent(route.sessionId)}`
      : `/nodes/${encodeURIComponent(route.nodeId)}`;
  }
  return route.sessionId ? `/s/${encodeURIComponent(route.sessionId)}` : '/';
}
