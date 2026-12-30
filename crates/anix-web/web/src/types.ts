export type ApprovalPolicy = 'ask' | 'auto' | 'plan';

export type PromptDelivery = 'queue' | 'steer';

export type NoticeSeverity = 'info' | 'success' | 'muted' | 'warning' | 'error' | 'accent';

export type DeltaField = 'reasoning' | 'assistant_text';

export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
  cached_tokens?: number | null;
  reasoning_tokens?: number | null;
  cost?: number | null;
}

export interface ContextWatermark {
  tokens: number;
  max_tokens: number;
}

export type BackendKind =
  | { type: 'native_anix' }
  | { type: 'acp'; profile: string };

export interface EffortControlSpec {
  config_id?: string | null;
  current?: string | null;
  available: string[];
}

export interface ModelOptionInfo {
  id: string;
  label: string;
  group?: string | null;
}

export interface ModeOptionInfo {
  id: string;
  label: string;
  description?: string | null;
  group?: string | null;
}

export interface ModeControlSpec {
  config_id?: string | null;
  current?: string | null;
  options: ModeOptionInfo[];
}

export interface BackendCapabilities {
  kind: BackendKind;
  supports_wal_tree: boolean;
  supports_rewind: boolean;
  supports_fork: boolean;
  supports_compact: boolean;
  supports_worktree_isolation: boolean;
  available_models: string[];
  model_options?: ModelOptionInfo[];
  effort?: EffortControlSpec | null;
  mode?: ModeControlSpec | null;
  external_session_id?: string | null;
  supports_load_session?: boolean;
  supports_native_steer?: boolean;
  available_commands?: string[];
}

export interface PlanStep {
  title: string;
  status: 'pending' | 'in_progress' | 'done' | 'skipped' | 'failed';
}

export interface ActiveToolSnapshot {
  id: string;
  name: string;
  cmd: string;
  elapsed_ms: number;
  category?: ToolCategory;
  backgrounded?: boolean;
  cancellable?: boolean;
  terminal_id?: string | null;
}

export interface BackgroundTaskSnapshot {
  id: string;
  kind: string;
  title: string;
  cmd: string;
  cwd?: string | null;
  status: string;
  cancellable: boolean;
  elapsed_ms: number;
}

export type AgentMessageIntent = 'request' | 'notice' | 'reply' | 'delegated_task';

export type PromptOrigin =
  | { kind: 'human' }
  | {
      kind: 'agent';
      node_id?: string | null;
      session_id?: string | null;
      hop?: number;
      intent?: AgentMessageIntent | null;
      message_id?: string | null;
      in_reply_to?: string | null;
    }
  | {
      kind: 'subagent';
      node_id?: string | null;
      session_id: string;
      event:
        | 'completed'
        | 'approval_required'
        | 'workflow_paused'
        | 'workflow_finished'
        | 'workflow_failed';
    }
  | {
      kind: 'workflow';
      run_id: string;
      step?: string;
    };

export interface QueuedPromptSnapshot {
  id: string;
  text: string;
  origin: PromptOrigin;
}

export interface ActiveSubagentSnapshot {
  id: string;
  pid?: number | null;
  agent: string;
  model: string;
  task: string;
  is_async: boolean;
  elapsed_ms: number;
}

export interface WorkerSnapshot {
  worker_id: string;
  alive: boolean;
  busy: boolean;
  compacting: boolean;
  receiving_reasoning: boolean;
  provider: string;
  model: string;
  model_label?: string | null;
  current_leaf?: number | null;
  session_usage: TokenUsage;
  session_cost_usd?: number | null;
  context?: ContextWatermark | null;
  total_turns: number;
  total_tools: number;
  last_exit_code?: number | null;
  live_tps?: number | null;
  last_ttft_ms?: number | null;
  active_tools: ActiveToolSnapshot[];
  background_tasks?: BackgroundTaskSnapshot[];
  plan_steps: PlanStep[];
  queued_prompts?: QueuedPromptSnapshot[];
  active_holds_count: number;
  active_subagents_count: number;
  active_subagents?: ActiveSubagentSnapshot[];
}

export interface ApprovalSummary {
  approval_id: string;
  session_id: string;
  worker_id: string;
  cmd: string;
  cwd: string;
  always_allow_bin?: string | null;
  editable?: boolean;
}

export type ApprovalDecision =
  | { action: 'allow_once' }
  | { action: 'allow_always_session' }
  | { action: 'allow_always_persistent' }
  | { action: 'deny'; reason: string }
  | { action: 'edit'; cmd: string }
  | { action: 'abort'; reason: string };

export interface TimelineItemBase {
  seq: number;
  id: string;
  ts: string;
}

export type ToolCategory =
  | 'read'
  | 'read_image'
  | 'write'
  | 'edit'
  | 'search'
  | 'commands'
  | 'web_search'
  | 'web_fetch'
  | 'subagents'
  | 'plan'
  | 'questions'
  | 'tools';

export type ToolChipTone = 'default' | 'warn' | 'accent';

export interface ToolParamChip {
  key: string;
  label: string;
  title?: string | null;
  tone?: ToolChipTone;
}

export type ToolCallDetail =
  | {
      type: 'shell';
      command: string;
      command_first_line: string;
      cwd?: string | null;
      unsandboxed?: boolean;
      background_label?: string | null;
      chips?: ToolParamChip[];
    }
  | {
      type: 'plan';
      steps: PlanStep[];
      summary: string;
    };

export interface ToolCallMeta {
  category: ToolCategory;
  summary?: string | null;
  detail?: ToolCallDetail | null;
}

export interface TimelineMedia {
  id: string;
  url: string;
  mime: string;
  filename: string;
}

export type MessageSenderKind = 'human' | 'bot' | 'external_bot' | 'bridge' | 'system' | string;

export interface MessageSenderDto {
  id: string;
  name: string;
  kind?: MessageSenderKind | null;
  is_self?: boolean | null;
  avatar_text?: string | null;
  badge?: string | null;
}

export type TimelineItem =
  | (TimelineItemBase & {
      kind: 'user_message';
      worker_id: string;
      text: string;
      origin?: PromptOrigin | null;
      steering?: boolean;
      media?: TimelineMedia[];
      sender?: MessageSenderDto | null;
      /** Client-only optimistic flag while awaiting authoritative server confirmation. */
      optimistic?: boolean;
      /** Client-only `Date.now()` timestamp when the optimistic bubble appeared. */
      optimistic_sent_at?: number;
      /** Client-only highest authoritative server `seq` before this optimistic bubble was inserted. */
      optimistic_after_seq?: number;
    })
  | (TimelineItemBase & {
      kind: 'reasoning';
      worker_id: string;
      text: string;
      streaming?: boolean;
      omitted_bytes?: number | null;
    })
  | (TimelineItemBase & {
      kind: 'assistant_message';
      worker_id: string;
      text: string;
      streaming?: boolean;
      model?: string | null;
      provider?: string | null;
      input_tokens?: number | null;
      output_tokens?: number | null;
    })
  | (TimelineItemBase & {
      kind: 'tool_call';
      tool_call_id: string;
      worker_id: string;
      name: string;
      cmd: string;
      input?: string | null;
      output?: string | null;
      exit_code?: number | null;
      turn_id?: number | null;
      duration_ms?: number | null;
      running?: boolean;
      waiting?: boolean;
      omitted_bytes?: number | null;
      meta?: ToolCallMeta | null;
    })
  | (TimelineItemBase & {
      kind: 'notice';
      severity: NoticeSeverity;
      worker_id?: string | null;
      text: string;
    })
  | (TimelineItemBase & {
      kind: 'compact';
      worker_id: string;
      reason: string;
      checkpoint_turn: number;
      ctx_pct?: number | null;
    })
  | (TimelineItemBase & {
      kind: 'fold';
      worker_id: string;
      from_turn: number;
      to_turn: number;
      summary: string;
    })
  | (TimelineItemBase & {
      kind: 'bot_say';
      message_id: string;
      text: string;
      title?: string | null;
      level?: string | null;
      goal_id?: string | null;
      sender?: MessageSenderDto | null;
    })
  | (TimelineItemBase & {
      kind: 'bot_rollover';
      from_session_id: string;
      note?: string | null;
    });

export type TimelinePatch =
  | { op: 'append'; item: TimelineItem }
  | { op: 'append_delta'; seq: number; id: string; field: DeltaField; delta: string }
  | { op: 'finalize'; seq: number; id: string }
  | {
      op: 'update_assistant_meta';
      seq: number;
      id: string;
      model?: string | null;
      provider?: string | null;
      input_tokens?: number | null;
      output_tokens?: number | null;
    }
  | {
      op: 'update_tool_input';
      seq: number;
      id: string;
      cmd?: string | null;
      input?: string | null;
      meta?: ToolCallMeta | null;
    }
  | { op: 'update_tool_output'; seq: number; id: string; raw_output: string }
  | { op: 'set_tool_waiting'; seq: number; id: string; waiting: boolean }
  | { op: 'finish_tool'; seq: number; id: string; exit_code: number; turn_id: number; duration_ms: number }
  | { op: 'reset'; seq: number; items: TimelineItem[] };

export type ElicitationMode = 'form' | 'url';

export interface ElicitationSummary {
  elicitation_id: string;
  session_id: string;
  worker_id: string;
  tool_call_id?: string | null;
  mode: ElicitationMode;
  message: string;
  url?: string | null;
  requested_schema?: Record<string, unknown> | null;
}

export type ElicitationDecision =
  | { action: 'accept'; content: Record<string, unknown> }
  | { action: 'decline' }
  | { action: 'cancel' };

export type TimelineView = 'full' | 'bot_pure';

export interface TimelineSnapshot {
  seq: number;
  items: TimelineItem[];
  total_items?: number;
  truncated?: boolean;
  view?: TimelineView;
}

export interface SessionSnapshot {
  session_id: string;
  title: string;
  cwd: string;
  persisted: boolean;
  focused_worker: string;
  policy: ApprovalPolicy;
  acp_mode?: string | null;
  capabilities: BackendCapabilities;
  acp_replay_pending: boolean;
  draft_model?: string;
  draft_provider?: string;
  draft_effort?: string | null;
  draft_text?: string;
  draft_rev?: number;
  /** Client-local provenance stamped from live `draft_updated` frames (`null` on authoritative clear). */
  draft_source_client_id?: string | null;
  import_source?: string | null;
  parent_session_id?: string | null;
  parent_node?: string | null;
  delegated_by?: string | null;
  workspace_mode?: string | null;
  worktree_branch?: string | null;
  workflow_run_id?: string | null;
  workflow_step_key?: string | null;
  source?: string | null;
  muted_in_sidebar?: boolean;
  workers: WorkerSnapshot[];
  pending_approvals: ApprovalSummary[];
  pending_elicitations?: ElicitationSummary[];
  timeline: TimelineSnapshot;
}

export interface SessionListItem {
  id: string;
  title: string;
  cwd: string;
  is_current_project: boolean;
  created_at?: string;
  updated_at: string;
  model?: string | null;
  provider?: string | null;
  acp_profile?: string | null;
  acp_session_id?: string | null;
  import_source?: string | null;
  parent_session_id?: string | null;
  parent_node?: string | null;
  delegated_by?: string | null;
  workspace_mode?: string | null;
  policy?: ApprovalPolicy | null;
  acp_mode?: string | null;
  worktree_branch?: string | null;
  worktree_repo_root?: string | null;
  workflow_run_id?: string | null;
  workflow_step_key?: string | null;
  source?: string | null;
  muted_in_sidebar?: boolean;
  turn_count: number;
  is_open: boolean;
  is_busy: boolean;
  has_pending_approval: boolean;
  has_pending_elicitation?: boolean;
  has_unread?: boolean;
  last_preview?: string | null;
  draft_preview?: string | null;
  active_activity?: string | null;
}

export interface CustomSlashCommandDto {
  name: string;
  description: string;
  source: string;
}

export interface AcpProfileStatusDto {
  id: string;
  title: string;
  command: string;
  installed: boolean;
  resolved_path?: string | null;
  installable: boolean;
  install_command?: string | null;
  install_hint?: string | null;
  builtin: boolean;
}

export interface InstallAcpProfileResponse {
  ok: boolean;
  profile: string;
  installed: boolean;
  resolved_path?: string | null;
  command_ran?: string | null;
  output?: string;
  error?: string | null;
}

export interface HostInfo {
  version: string;
  cwd: string;
  hostname: string;
  git_branch?: string | null;
  git_dirty: boolean;
  acp_available: boolean;
  acp_profiles?: AcpProfileStatusDto[];
  open_sessions: string[];
  active_session_id: string;
  known_models: string[];
  recent_models?: string[];
  model_efforts?: Record<string, string>;
  configured_providers: string[];
  acp_models?: Record<string, ModelOptionInfo[]>;
  custom_commands?: CustomSlashCommandDto[];
  default_pinned_nav?: string[] | null;
}

export interface CreateSessionRequest {
  model?: string;
  provider?: string;
  acp_profile?: string;
  acp_resume_session?: string;
  acp_mode?: string;
  cwd?: string;
  policy?: ApprovalPolicy;
  title?: string;
  source?: string;
  muted_in_sidebar?: boolean;
  background?: boolean;
}

export interface ExternalSessionDto {
  source: string;
  acp_profile: string;
  id: string;
  title: string;
  cwd?: string | null;
  updated_at?: string | null;
  model?: string | null;
  message_count: number;
}

export interface WalTreeNodeDto {
  id: number;
  parent_id?: number | null;
  kind: string;
  ts: string;
  preview: string;
  full_text: string;
  depth: number;
  lane: number;
  prefix: string;
  on_active_lineage: boolean;
  is_head: boolean;
  is_branch_point: boolean;
}

export interface WalTreeResponse {
  session_id: string;
  supported: boolean;
  active_leaf?: number | null;
  total_nodes: number;
  branch_count: number;
  nodes: WalTreeNodeDto[];
}

export interface ContextBreakdownDto {
  supported: boolean;
  context_known?: boolean;
  is_estimated?: boolean;
  active_tokens: number;
  max_tokens: number;
  system_tokens: number;
  user_tokens: number;
  assistant_tokens: number;
  thinking_tokens: number;
  tool_call_tokens: number;
  tool_output_tokens: number;
  turns: number;
  cache_read_tokens: number;
  input_tokens: number;
  output_tokens: number;
  cost_display?: string | null;
}

export interface DiffFileDto {
  path: string;
  status: string;
  additions: number;
  deletions: number;
  diff: string;
}

export interface DiffResponse {
  cwd: string;
  branch?: string | null;
  is_git_repo: boolean;
  files: DiffFileDto[];
  raw_diff: string;
}

export interface UploadedMediaDto {
  id: string;
  mime: string;
  filename: string;
  bytes: number;
  url: string;
}

export interface TimelineHistoryPage {
  session_id: string;
  items: TimelineItem[];
  total_items: number;
  has_more: boolean;
}

export type ClientCommand =
  | {
      type: 'subscribe';
      session_id: string;
      since_seq?: number;
      limit_turns?: number;
      limit_items?: number;
      slim?: boolean;
      view?: TimelineView;
    }
  | {
      type: 'send_prompt';
      session_id: string;
      worker_id?: string;
      text: string;
      media_ids?: string[];
      delivery?: PromptDelivery;
      visual_ui?: boolean;
      client_message_id?: string;
    }
  | { type: 'steer_queued'; session_id: string; worker_id?: string; message_id?: string }
  | { type: 'cancel_queued'; session_id: string; worker_id?: string; message_id: string }
  | { type: 'interrupt'; session_id: string; worker_id?: string }
  | { type: 'resolve_approval'; session_id: string; approval_id: string; decision: ApprovalDecision }
  | {
      type: 'resolve_elicitation';
      session_id: string;
      elicitation_id: string;
      decision: ElicitationDecision;
    }
  | { type: 'set_policy'; session_id: string; policy: ApprovalPolicy; mode?: string }
  | { type: 'set_model'; session_id: string; model: string; effort?: string }
  | { type: 'focus_worker'; session_id: string; worker_id: string }
  | { type: 'compact'; session_id: string; worker_id?: string }
  | { type: 'rewind_leaf'; session_id: string; leaf_id: number }
  | { type: 'fork_leaf'; session_id: string; leaf_id?: number; name?: string }
  | { type: 'spawn_worker'; session_id: string; prompt?: string; worktree?: boolean; fork?: boolean }
  | { type: 'rename_session'; session_id: string; title: string }
  | { type: 'set_draft'; session_id: string; text: string; client_id?: string };

export type ServerEvent = (
  | { type: 'snapshot'; snapshot: SessionSnapshot }
  | { type: 'timeline_patches'; session_id: string; patches: TimelinePatch[] }
  | {
      type: 'workers_updated';
      session_id: string;
      focused_worker: string;
      policy: ApprovalPolicy;
      capabilities: BackendCapabilities;
      acp_replay_pending: boolean;
      workers: WorkerSnapshot[];
    }
  | { type: 'approval_requested'; session_id: string; approval: ApprovalSummary; pending_count: number }
  | { type: 'approval_resolved'; session_id: string; approval_id: string; remaining_count: number }
  | {
      type: 'elicitation_requested';
      session_id: string;
      elicitation: ElicitationSummary;
      pending_count: number;
    }
  | {
      type: 'elicitation_resolved';
      session_id: string;
      elicitation_id: string;
      remaining_count: number;
    }
  | {
      type: 'draft_updated';
      session_id: string;
      text: string;
      rev: number;
      source_client_id?: string | null;
    }
  | { type: 'sessions_changed' }
  | { type: 'host_changed' }
  | { type: 'error'; session_id?: string | null; message: string }
) & { _seq?: number };

export interface HivePeerView {
  id: string;
  endpoint: string;
  scheme: string;
  capabilities: string[];
  is_relay: boolean;
  dynamic: boolean;
  enabled: boolean;
  cost_tier: number;
  max_concurrency: number;
  inflight: number;
  ewma_latency_ms: number;
  successes: number;
  failures: number;
}

export interface HiveRouteEvent {
  seq: number;
  ts_ms: number;
  kind: string;
  node_id: string;
  target: string;
  peer_id?: string | null;
  exit_code?: number | null;
  detail: string;
}

export interface HiveRelayEndpointStatus {
  url: string;
  advertise_url?: string | null;
  connected: boolean;
  rtt_ms?: number | null;
  peer_count?: number;
}

export interface HiveTopologySnapshot {
  ok: boolean;
  node_id: string;
  advertise: string;
  listen?: string | null;
  relay_url?: string | null;
  relay_connected?: boolean;
  relays?: HiveRelayEndpointStatus[];
  os: string;
  arch: string;
  uptime_ms: number;
  inflight: number;
  capabilities: string[];
  peers: HivePeerView[];
  recent_events: HiveRouteEvent[];
}

export interface HiveStatusResponse {
  enabled: boolean;
  hint?: string;
  node_id?: string;
  advertise?: string;
  gateway_inbox?: string;
  topology?: HiveTopologySnapshot;
}

export interface HiveSendResponse {
  ok: boolean;
  exit_code?: number;
  reply?: string;
  error?: string;
}

export interface GlobalMeshNode {
  node_kind?: string;
  id: string;
  kind: 'gateway' | 'channel' | 'spawner' | 'agent' | string;
  online: boolean;
  is_local?: boolean;
  workbench_available?: boolean;
  relay_connected?: boolean;
  legacy_health_only: boolean;
  host_gateway?: string | null;
  advertise?: string | null;
  endpoint?: string | null;
  os?: string | null;
  arch?: string | null;
  uptime_ms?: number | null;
  inflight: number;
  capabilities: string[];
  labels?: Record<string, string>;
  taints?: string[];
  cost_tier?: number | null;
  successes: number;
  failures: number;
  ewma_latency_ms?: number | null;
  pheromones: Record<string, number>;
}

export interface GlobalMeshEdge {
  from: string;
  to: string;
  kind: 'mesh' | 'local' | string;
  scheme: string;
  is_relay?: boolean;
  dynamic: boolean;
  enabled: boolean;
  inflight: number;
  ewma_latency_ms: number;
  successes: number;
  failures: number;
  pheromone_avg: number;
}

export interface GlobalMeshEvent {
  seq: number;
  ts_ms: number;
  kind: string;
  node_id: string;
  target: string;
  peer_id?: string | null;
  exit_code?: number | null;
  detail: string;
}

export interface GlobalMeshView {
  ok: boolean;
  entry: string;
  local_node_id?: string | null;
  crawled_at_ms: number;
  gateways_crawled: number;
  errors: string[];
  nodes: GlobalMeshNode[];
  edges: GlobalMeshEdge[];
  events: GlobalMeshEvent[];
}

export interface HiveInviteResponse {
  ok: boolean;
  node_id?: string;
  advertise?: string;
  direct_uri?: string;
  relay_url?: string | null;
  relay_connected?: boolean;
  token_configured?: boolean;
  join_cmd?: string;
  error?: string;
}

export interface UsageBucketDto {
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  cache_write_tokens: number;
  reasoning_tokens: number;
  cost_usd: number;
  turns: number;
  sessions: number;
}

export interface DailyUsagePointDto {
  date: string;
  totals: UsageBucketDto;
  by_backend: Record<string, number>;
  by_model: Record<string, number>;
}

export interface NamedUsageBucketDto {
  name: string;
  usage: UsageBucketDto;
}

export interface ModelUsageBucketDto {
  model: string;
  backend: string;
  usage: UsageBucketDto;
}

export interface SessionUsageRankDto {
  id: string;
  anix_session_id?: string | null;
  title: string;
  backend: string;
  model?: string | null;
  cwd?: string | null;
  updated_at: string;
  usage: UsageBucketDto;
}

export interface CalendarDayPointDto {
  date: string;
  tokens: number;
  cost_usd: number;
  turns: number;
}

export interface NodeUsageStatsDto {
  node_id: string;
  generated_at: string;
  range_days?: number | null;
  include_external: boolean;
  usd_to_cny: number;
  totals: UsageBucketDto;
  daily: DailyUsagePointDto[];
  calendar_daily?: CalendarDayPointDto[];
  by_backend: NamedUsageBucketDto[];
  by_model: ModelUsageBucketDto[];
  top_sessions: SessionUsageRankDto[];
  active_days: number;
  current_streak: number;
  longest_streak: number;
  scanned_files: number;
  cache_hits: number;
}

export type AttentionDevice = 'desktop' | 'mobile';
export type AttentionKind = 'reading' | 'composing' | 'reviewing' | 'browsing';

export interface AttentionPulseDto {
  ts: number;
  source?: string;
  client_id: string;
  device: AttentionDevice;
  kind: AttentionKind;
  view: string;
  node_id?: string | null;
  session_id?: string | null;
  session_title?: string | null;
  cwd?: string | null;
  backend?: string | null;
  active: boolean;
}

export interface AttentionSpanDto {
  start: number;
  end: number;
  activated_at?: number | null;
  source: string;
  client_id: string;
  device: AttentionDevice;
  kind: AttentionKind;
  view: string;
  node_id?: string | null;
  session_id?: string | null;
  session_title?: string | null;
  cwd?: string | null;
  backend?: string | null;
}

export interface AttentionIngestRequestDto {
  pulse?: AttentionPulseDto | null;
  spans?: AttentionSpanDto[];
}

export interface AttentionIngestResultDto {
  ok: boolean;
  accepted_pulse: boolean;
  persisted_spans: number;
  open_clients: number;
}

export interface AttentionSessionRankDto {
  session_id: string;
  node_id?: string | null;
  title: string;
  cwd?: string | null;
  backend?: string | null;
  total_secs: number;
  reading_secs: number;
  composing_secs: number;
  reviewing_secs: number;
  desktop_secs: number;
  mobile_secs: number;
  visits: number;
  first_seen: number;
  last_seen: number;
}

export interface AttentionReportDto {
  node_id: string;
  generated_at: string;
  from_unix: number;
  to_unix: number;
  range_days?: number | null;
  total_secs: number;
  raw_secs: number;
  desktop_secs: number;
  mobile_secs: number;
  by_kind: Record<string, number>;
  context_switches: number;
  avg_focus_secs: number;
  longest_focus_secs: number;
  active_sessions: number;
  top_sessions: AttentionSessionRankDto[];
  total_spans?: number;
  truncated?: boolean;
  spans: AttentionSpanDto[];
}

export interface LocaleSummaryDto {
  code: string;
  name: string;
  version: number;
  key_count: number;
  updated_at: string;
}

export interface LocaleListResponseDto {
  ok: boolean;
  locales_dir: string;
  locales: LocaleSummaryDto[];
}

export interface LocalePackDto {
  code: string;
  name: string;
  version: number;
  messages: Record<string, string>;
}

// ---------------------------------------------------------------------------
// Durable Workflows (`/api/workflows/*`)
// ---------------------------------------------------------------------------

export interface WorkflowInputSpecDto {
  name: string;
  required: boolean;
  default?: string | null;
  description?: string | null;
}

export interface WorkflowMetadataDto {
  name?: string | null;
  description?: string | null;
  interpreter?: string | null;
  on_interrupt?: 'fail' | 'resume';
  inputs: WorkflowInputSpecDto[];
}

export interface DiscoveredWorkflowDto {
  name: string;
  path: string;
  scope: 'project' | 'user' | 'adhoc';
  metadata: WorkflowMetadataDto;
}

export interface WorkflowTriggerDto {
  name: string;
  path: string;
  cwd?: string | null;
  enabled: boolean;
  schedule?: string | null;
  concurrency: 'skip' | 'queue' | 'replace';
  missed_trigger: 'skip' | 'catch_up_once';
  webhook?: {
    slug: string;
    path: string;
    configured: boolean;
  } | null;
  hive?: {
    allow: string[];
    max_policy?: string | null;
  } | null;
  store?: {
    namespace: string;
    key_prefix?: string | null;
    include_deletes?: boolean;
    allow_self_trigger?: boolean;
    debounce_secs?: number;
    max_wait_secs?: number;
  } | null;
  max_policy?: string | null;
}

export interface WorkflowsListResponseDto {
  workflows: DiscoveredWorkflowDto[];
  triggers: WorkflowTriggerDto[];
  config_path: string;
}

export type WorkflowAskKindDto =
  | { kind: 'approve' }
  | { kind: 'choices'; choices: string[] }
  | { kind: 'schema'; schema: unknown };

export interface WaitingAskStateDto {
  step_id: string;
  prompt: string;
  ask: WorkflowAskKindDto;
  allow_agent: boolean;
  created_at: string;
  ask_unavailable: boolean;
  assurance: 'signed' | 'session' | 'any';
  epoch: number;
}

export interface WorkflowDriftInfoDto {
  step_id: string;
  old_argv: string[];
  new_argv: string[];
  old_hash: string;
  new_hash: string;
  hint?: string | null;
}

export type WorkflowRunStatus =
  | 'running'
  | 'waiting'
  | 'drift_detected'
  | 'interrupted'
  | 'completed'
  | 'failed'
  | 'cancelled';

export interface WorkflowRunMetaDto {
  run_id: string;
  name: string;
  status: WorkflowRunStatus;
  script_path: string;
  cwd: string;
  scope: 'project' | 'user' | 'adhoc';
  trigger_kind: string;
  inputs: Record<string, string>;
  created_at: string;
  updated_at: string;
  runner_pid?: number | null;
  attempt_seq: number;
  waiting_ask?: WaitingAskStateDto | null;
  drift?: WorkflowDriftInfoDto | null;
  stop_reason?: string | null;
  exit_code?: number | null;
  parent_session_id?: string | null;
  max_policy?: string | null;
  caller_node?: string | null;
  waiting_until_unix?: number | null;
  waiting_wait_step_id?: string | null;
  linked_sessions?: string[];
  queued?: boolean;
}

export interface WorkflowLinkedApprovalDto {
  session_id: string;
  title: string;
  has_pending_approval: boolean;
  has_pending_elicitation: boolean;
  is_busy: boolean;
}

export interface WorkflowRunSummaryDto {
  meta: WorkflowRunMetaDto;
  step_count: number;
  linked_session_approvals: WorkflowLinkedApprovalDto[];
}

export interface WorkflowStepDto {
  step_id: string;
  kind: 'step' | 'ask' | 'wait';
  status: string;
  exit_code?: number;
  keep_exit?: boolean;
  duration_ms?: number;
  argv?: string[];
  answer?: string;
  wake_at_unix?: number;
  output_omitted?: boolean;
  has_stdout?: boolean;
}

export interface WorkflowDriftPreviewStepDto {
  step_id: string;
  argv: string[];
  exit_code: number;
  risk?: string | null;
}

export interface WorkflowDriftPreviewDto {
  drift_step?: string | null;
  affected_steps: WorkflowDriftPreviewStepDto[];
}

export interface WorkflowRunDetailDto {
  meta: WorkflowRunMetaDto;
  steps: WorkflowStepDto[];
  plan_steps: PlanStep[];
  incomplete_steps: Record<string, string[]>;
  stderr_tail: string;
  linked_session_approvals: WorkflowLinkedApprovalDto[];
  drift_preview?: WorkflowDriftPreviewDto | null;
}

export interface WorkflowStepOutputDto {
  ok: boolean;
  run_id: string;
  step_id: string;
  output_omitted: boolean;
  stdout: string;
  total_bytes: number;
  truncated: boolean;
}

export interface UpsertWorkflowTriggerRequestDto {
  path: string;
  cwd?: string | null;
  enabled?: boolean;
  schedule?: string | null;
  concurrency?: 'skip' | 'queue' | 'replace';
  missed_trigger?: 'skip' | 'catch_up_once';
  webhook_slug?: string | null;
  webhook_secret?: string | null;
  rotate_webhook_secret?: boolean;
  clear_webhook?: boolean;
  hive_allow?: string[];
  store_namespace?: string | null;
  store_key_prefix?: string | null;
  store_include_deletes?: boolean;
  store_allow_self?: boolean;
  store_debounce_secs?: number;
  store_max_wait_secs?: number;
  max_policy?: 'plan' | 'ask' | 'auto' | null;
}

export interface WorkflowGcResultDto {
  ok: boolean;
  dry_run: boolean;
  count: number;
  removed: string[];
}

export interface StoreRecordDto {
  ns: string;
  key: string;
  ts_ms: number;
  origin_node: string;
  deleted?: boolean;
  value: unknown;
}

export interface NamespaceDigestDto {
  ns: string;
  total_count: number;
  live_count: number;
  max_ts_ms: number;
  checksum: string;
}

export interface NamespaceSummaryDto {
  ns: string;
  live_count: number;
  total_count: number;
  max_ts_ms: number;
  checksum: string;
  sync_enabled: boolean;
}

export interface StoreNamespacesResponseDto {
  ok: boolean;
  node_id: string;
  hive_active: boolean;
  online_peers: number;
  sync_namespaces: string[];
  namespaces: NamespaceSummaryDto[];
}

export interface StoreRecordsResponseDto {
  ok: boolean;
  ns: string;
  node_id: string;
  sync_enabled: boolean;
  digest: NamespaceDigestDto;
  records: StoreRecordDto[];
}

export interface StoreMutateResponseDto {
  ok: boolean;
  sync_enabled: boolean;
  record: StoreRecordDto;
}

export interface StorePolicyResponseDto {
  ok: boolean;
  sync_namespaces: string[];
}

export interface PeerSyncReportDto {
  peers_checked: number;
  namespaces_synced: number;
  merged_from_peers: number;
  pushed_to_peers: number;
  errors: string[];
}

export interface StoreSyncResponseDto {
  ok: boolean;
  report: PeerSyncReportDto;
}

export interface PluginMentionSpecDto {
  prefix: string;
  namespace?: string | null;
  key_prefix?: string | null;
}

export interface PluginPermissionSpecDto {
  scope: string;
  label: string;
  description: string;
  access: 'read' | 'write';
}

export interface PluginMenuSpecDto {
  id: string;
  label: string;
  icon?: string | null;
  entry: string;
  route?: string | null;
  description?: string;
  default_pinned?: boolean;
}

export interface PluginStatusSpecDto {
  path: string;
  interval_secs: number;
}

export interface PluginBadgeDto {
  count?: number | null;
  dot?: boolean;
  tone?: 'danger' | 'accent' | 'warn' | 'success' | 'neutral' | string | null;
  label?: string | null;
}

export interface PluginNotifyDto {
  plugin_id?: string;
  title: string;
  body?: string | null;
  menu_id?: string | null;
  subpath?: string | null;
  tone?: 'info' | 'success' | 'error' | string | null;
}

export interface PluginProvidesStatusDto {
  advertised_capabilities: string[];
  advertised_labels: Record<string, string>;
  healthy: boolean;
  reasons?: string[];
}

export interface HiveCapabilityMatchDto {
  node_id: string;
  is_local: boolean;
  online: boolean;
  matched_capabilities: string[];
  labels: Record<string, string>;
  provider_plugin_id?: string | null;
  provider_kind?: string | null;
  service_url?: string | null;
  ewma_latency_ms?: number | null;
  transport?: string | null;
}

export interface HiveFindResponseDto {
  ok: boolean;
  matches: HiveCapabilityMatchDto[];
}

export type ThemeBaseKind = 'dark' | 'light' | 'both' | 'common';

export interface ColorThemeDto {
  id: string;
  slug: string;
  label: string;
  base: ThemeBaseKind;
  source: 'plugin' | 'user';
  plugin_id?: string | null;
  removable: boolean;
  tokens: Record<string, string>;
  dark_tokens?: Record<string, string>;
  light_tokens?: Record<string, string>;
}

export interface ThemesListResponseDto {
  ok: boolean;
  themes_dir: string;
  themes: ColorThemeDto[];
}

export interface PluginAttentionSpecDto {
  default_kind?: AttentionKind | null;
  label?: string | null;
  track_idle?: boolean;
}

export type PluginComposerActionKind = 'post' | 'popover_iframe' | 'navigate';

export interface PluginComposerActionSlotDto {
  id: string;
  label: string;
  icon?: string | null;
  tooltip?: string | null;
  align?: 'left' | 'right' | null;
  mobile_pinned?: boolean;
  when?: string | null;
  kind: PluginComposerActionKind;
  endpoint?: string | null;
  prompt_placeholder?: string | null;
  entry_path?: string | null;
  width?: number | null;
  height?: number | null;
  permissions?: string[];
  path?: string | null;
  menu_id?: string | null;
}

export interface PluginComposerFileIngestSlotDto {
  endpoint: string;
  accept: string[];
  mode?: 'intercept' | 'mirror';
  when?: string | null;
}

export interface PluginComposerSlashSlotDto {
  command: string;
  description: string;
  endpoint: string;
  when?: string | null;
}

export interface PluginStatusBarSlotDto {
  path: string;
  interval_secs?: number;
  when?: string | null;
}

export interface PluginConversationProviderSpecDto {
  list_path: string;
  messages_path: string;
  send_path: string;
  mark_read_path?: string | null;
  events_ws_path?: string | null;
}

export type ConversationEntryKind = 'human' | 'group' | 'external_bot' | 'channel';

export interface ConversationEntryDto {
  id: string;
  kind: ConversationEntryKind | string;
  name: string;
  avatar_text?: string | null;
  subtitle?: string | null;
  unread_count?: number;
  last_preview?: string | null;
  last_message_at?: string | null;
  online?: boolean;
  busy?: boolean;
  badge?: string | null;
}

export interface ConversationMessageDto {
  id: string;
  ts: string;
  text: string;
  sender: MessageSenderDto;
  media?: TimelineMedia[];
}

export interface ConversationMessagesResponseDto {
  items: ConversationMessageDto[];
  has_more?: boolean;
}

export interface ConversationSendResponseDto {
  ok: boolean;
  message?: ConversationMessageDto | null;
  error?: string;
}

export type ConversationWsEventDto =
  | {
      type: 'message_created';
      conversation_id: string;
      message: ConversationMessageDto;
    }
  | {
      type: 'conversation_updated';
      conversation: ConversationEntryDto;
    }
  | {
      type: 'typing';
      conversation_id: string;
      busy: boolean;
    };

export interface PluginUiSlotsSpecDto {
  composer_actions?: PluginComposerActionSlotDto[];
  composer_file_ingest?: PluginComposerFileIngestSlotDto | null;
  composer_slash?: PluginComposerSlashSlotDto[];
  status_bar?: PluginStatusBarSlotDto | null;
  conversation_provider?: PluginConversationProviderSpecDto | null;
}

export interface PluginStatusBarPopoverItemDto {
  label: string;
  detail?: string | null;
  badge?: string | number | null;
  action_navigate?: string | null;
  action_post?: {
    url: string;
    body?: Record<string, unknown>;
    broadcast_event?: string | null;
  } | null;
}

export interface PluginStatusBarItemActionDto {
  kind: 'navigate' | 'post' | 'popover';
  path?: string | null;
  target?: string | null;
  url?: string | null;
  body?: Record<string, unknown>;
  broadcast_event?: string | null;
  popover_title?: string | null;
  popover_items?: PluginStatusBarPopoverItemDto[];
}

export interface PluginStatusBarItemDto {
  id: string;
  text: string;
  icon?: string | null;
  tooltip?: string | null;
  align?: 'left' | 'right' | null;
  tone?: 'neutral' | 'ok' | 'warn' | 'error' | 'accent' | null;
  badge?: string | number | null;
  action?: PluginStatusBarItemActionDto | null;
}

export interface PluginIngestedAttachment {
  id: string;
  pluginId: string;
  label: string;
  summary?: string;
  ref_text?: string;
  url?: string;
}

export interface InstalledPluginDto {
  id: string;
  name: string;
  version: string;
  description: string;
  icon?: string | null;
  entry?: string | null;
  menus?: PluginMenuSpecDto[];
  themes?: Array<{ id: string; label: string; base: ThemeBaseKind; file: string }>;
  default_pinned?: boolean;
  status?: PluginStatusSpecDto | null;
  attention?: PluginAttentionSpecDto | null;
  ui_slots?: PluginUiSlotsSpecDto | null;
  bin?: string | null;
  context?: string | null;
  auto_context?: boolean;
  mention?: PluginMentionSpecDto | null;
  namespaces: string[];
  synced_namespaces?: string[];
  permissions?: PluginPermissionSpecDto[];
  granted_scopes?: string[];
  provides?: Array<{
    capabilities: string[];
    labels?: Record<string, string>;
    required_scope?: string | null;
  }>;
  provides_allowed?: boolean;
  provides_status?: PluginProvidesStatusDto | null;
  badges?: Record<string, PluginBadgeDto> | null;
  service_autostart?: boolean;
  service_autostart_allowed?: boolean;
  has_ui: boolean;
  has_bin?: boolean;
  has_service?: boolean;
  local_can_edit_permissions?: boolean;
}

export interface PluginsListResponseDto {
  ok: boolean;
  plugins_dir: string;
  local_can_edit_permissions?: boolean;
  plugins: InstalledPluginDto[];
}

export interface MentionCandidateDto {
  id: string;
  kind: 'bot' | 'plugin' | 'plugin_record' | 'skill';
  label: string;
  insert_value: string;
  description: string;
  badge?: string;
}

export interface MentionsListResponseDto {
  ok: boolean;
  items: MentionCandidateDto[];
}

export interface OsProcessTaskDto {
  pid: number;
  ppid: number;
  root_pid: number;
  root_kind: 'worker' | 'acp' | 'mux' | string;
  name: string;
  cmdline: string;
  active_child_cmdline?: string | null;
  cwd?: string | null;
  elapsed_secs: number;
  total_rss_kb: number;
  total_cpu_pct: number;
  state: string;
  child_count: number;
  stalled: boolean;
  attribution: 'exact' | 'cwd' | 'shared' | string;
  matched_tool_id?: string | null;
  pool_key?: string | null;
  killable: boolean;
}

export interface SessionTaskItemDto {
  id: string;
  worker_id: string;
  kind: 'tool_call' | 'terminal' | 'subagent' | 'background' | string;
  name: string;
  cmd: string;
  cwd?: string | null;
  status: string;
  elapsed_ms: number;
  stalled: boolean;
  backgrounded: boolean;
  cancellable: boolean;
  terminal_id?: string | null;
  matched_pid?: number | null;
  matched_process?: OsProcessTaskDto | null;
}

export interface SessionSubagentTaskDto {
  id: string;
  worker_id: string;
  pid?: number | null;
  agent: string;
  model?: string | null;
  task: string;
  is_async: boolean;
  elapsed_ms: number;
  stalled: boolean;
}

export interface SessionRuntimeTasksDto {
  session_id: string;
  title: string;
  cwd: string;
  backend: string;
  acp_profile?: string | null;
  parent_session_id?: string | null;
  busy: boolean;
  tasks: SessionTaskItemDto[];
  subagents: SessionSubagentTaskDto[];
  processes: OsProcessTaskDto[];
  stalled_count: number;
}

export interface WorkflowTaskDto {
  run_id: string;
  workflow_name: string;
  status: string;
  runner_pid?: number | null;
  runner_alive: boolean;
  created_at: string;
  updated_at: string;
  waiting_prompt?: string | null;
  waiting_until_unix?: number | null;
  waiting_session_id?: string | null;
  linked_sessions?: string[];
}

export interface PluginServiceTaskDto {
  plugin_id: string;
  pid: number;
  port: number;
  manifest_version: string;
  uptime_secs: number;
  idle_secs: number;
  active_ws: number;
  rss_kb: number;
  cpu_pct: number;
  child_count: number;
}

export interface RuntimeTasksTotalsDto {
  active_sessions: number;
  agent_tasks: number;
  processes: number;
  subagents: number;
  workflows: number;
  plugin_services: number;
  stalled: number;
}

export interface RuntimeTasksSnapshotDto {
  ok: boolean;
  node_id: string;
  os: string;
  arch: string;
  daemon_pid: number;
  sampled_at_ms: number;
  sessions: SessionRuntimeTasksDto[];
  shared_processes: OsProcessTaskDto[];
  workflows: WorkflowTaskDto[];
  plugin_services: PluginServiceTaskDto[];
  totals: RuntimeTasksTotalsDto;
}

export interface SessionTasksResponseDto {
  ok: boolean;
  node_id: string;
  session_id: string;
  active: boolean;
  busy: boolean;
  sampled_at_ms: number;
  tasks: SessionTaskItemDto[];
  subagents: SessionSubagentTaskDto[];
  processes: OsProcessTaskDto[];
  shared_processes: OsProcessTaskDto[];
  stalled_count: number;
}

export interface ClusterNodeTasksEntryDto {
  node_id: string;
  is_local: boolean;
  online: boolean;
  supported: boolean;
  os: string;
  arch: string;
  error?: string | null;
  snapshot?: RuntimeTasksSnapshotDto | null;
}

export interface ClusterTasksResponseDto {
  ok: boolean;
  local_node_id: string;
  sampled_at_ms: number;
  nodes: ClusterNodeTasksEntryDto[];
  totals: RuntimeTasksTotalsDto;
}

export interface CancelSessionTaskRequestDto {
  kind: 'tool_call' | 'terminal' | 'process' | 'subagent';
  worker_id?: string;
  task_id?: string;
  pid?: number;
  force?: boolean;
}

export interface KillRuntimeTaskRequestDto {
  target_type: 'process' | 'session_task' | 'session' | 'plugin_service' | 'workflow';
  pid?: number;
  force?: boolean;
  session_id?: string;
  worker_id?: string;
  task_kind?: 'tool_call' | 'terminal';
  task_id?: string;
  plugin_id?: string;
  run_id?: string;
}

export type OutboxLevel = 'digest' | 'ambient' | 'interrupt';

export type BotRuntimeState = 'disabled' | 'running' | 'awake' | 'sleeping';

export interface BotSkillSpecDto {
  id: string;
  name: string;
  description: string;
  tags?: string[];
}

export interface BotBindingSpecDto {
  acp_profile?: string | null;
  model?: string | null;
  provider?: string | null;
  effort?: string | null;
  cwd?: string | null;
  policy: 'ask' | 'auto' | 'plan';
  acp_mode?: string | null;
  session_mode: 'persistent' | 'per_context';
  idle_sleep_secs: number;
  muted_in_sidebar: boolean;
}

export type PrincipalDto =
  | { kind: 'local_owner' }
  | { kind: 'node'; node_id: string; role: string; tags?: string[]; trust_domain: string }
  | {
      kind: 'user';
      issuer: string;
      subject: string;
      display_name?: string;
      email?: string | null;
      roles?: string[];
      org?: string | null;
      trust_domain: string;
      provider?: string;
    };

export interface AuthProviderDescriptorDto {
  id: string;
  kind: 'pairing' | 'redirect' | 'proxy' | 'forward' | string;
  label: string;
  icon?: string | null;
  login_url?: string | null;
}

export interface BotSpecDto {
  id: string;
  name: string;
  description: string;
  instructions: string;
  enabled: boolean;
  export: 'private' | 'federated' | 'public';
  skills?: BotSkillSpecDto[];
  tags?: string[];
  approvers?: string[];
  allowed_members?: string[];
  binding: BotBindingSpecDto;
  inbound_filters?: string[];
  outbound_filters?: string[];
  session_id?: string | null;
  previous_session_ids?: string[];
  created_at: string;
  updated_at: string;
  last_wake_at?: string | null;
  wake_count: number;
}

export type BotTimerActionDto =
  | { kind: 'wake' }
  | {
      kind: 'say';
      text: string;
      title?: string | null;
      level?: string | null;
      goal_id?: string | null;
      silent?: boolean;
      if_goal_open?: string | null;
      also_wake_prompt?: string | null;
    }
  | {
      kind: 'say_file';
      path: string;
      title?: string | null;
      level?: string | null;
      goal_id?: string | null;
      silent?: boolean;
      if_goal_open?: string | null;
      also_wake_prompt?: string | null;
    };

export interface BotEnvelopeDto {
  id: string;
  bot_id: string;
  kind: string;
  trust: string;
  source: string;
  created_at_unix: number;
  fire_at_unix?: number | null;
  prompt: string;
  action?: BotTimerActionDto;
  payload?: unknown;
  dedup_key?: string | null;
}

export interface UnifiedTriggerDto {
  name: string;
  target_kind: 'bot' | 'bot_say' | 'workflow';
  target:
    | { kind: 'bot'; bot_id: string; prompt: string }
    | {
        kind: 'bot_say';
        bot_id: string;
        text: string;
        file?: string | null;
        title?: string | null;
        level?: string | null;
        goal_id?: string | null;
        silent?: boolean;
        if_goal_open?: string | null;
      }
    | { kind: 'workflow'; path: string; cwd?: string | null };
  path?: string | null;
  cwd?: string | null;
  enabled: boolean;
  schedule?: string | null;
  fire_at_unix?: number | null;
  fired_at_unix?: number | null;
  next_fire_unix?: number | null;
  concurrency: 'skip' | 'queue' | 'replace';
  missed_trigger: 'skip' | 'catch_up_once';
  webhook?: {
    slug: string;
    path: string;
    legacy_path?: string;
    configured: boolean;
  } | null;
  hive?: { allow: string[]; max_policy?: string | null } | null;
  store?: {
    namespace: string;
    key_prefix?: string | null;
    include_deletes: boolean;
    allow_self_trigger: boolean;
    debounce_secs?: number;
    max_wait_secs?: number;
  } | null;
  max_policy?: string | null;
}

export type BotRequestKind = 'ask' | 'propose';

export type BotRequestStatus =
  | 'pending'
  | 'executing'
  | 'resolved'
  | 'rejected'
  | 'expired'
  | 'cancelled';

export interface BotRequestActionDto {
  cmd: string;
  cwd?: string | null;
}

export interface BotRequestResolutionDto {
  decision: string;
  answer?: string | null;
  resolved_by: string;
  resolved_at_unix: number;
  exit_code?: number | null;
  output?: string | null;
}

export interface BotRequestDto {
  id: string;
  bot_id: string;
  kind: BotRequestKind;
  status: BotRequestStatus;
  human_only: boolean;
  title: string;
  prompt: string;
  choices?: string[];
  action?: BotRequestActionDto | null;
  created_at_unix: number;
  expires_at_unix?: number | null;
  dedup_key?: string | null;
  resolution?: BotRequestResolutionDto | null;
  can_approve?: boolean;
}

export type AsyncQuestionStatus = 'pending' | 'answered' | 'cancelled' | 'expired';

export interface AsyncQuestionDto {
  id: string;
  session_id: string;
  bot_id?: string | null;
  title: string;
  prompt: string;
  choices?: string[];
  status: AsyncQuestionStatus;
  created_at_unix: number;
  expires_at_unix?: number | null;
  answer?: string | null;
  answered_by?: string | null;
  resolved_at_unix?: number | null;
  can_approve?: boolean;
}

export type BotGoalStatus = 'active' | 'waiting' | 'blocked' | 'done' | 'parked' | 'abandoned';

export type WatchTriggerDto =
  | 'exit_zero'
  | 'exit_non_zero'
  | 'output_change'
  | { match_substring: string };

export type GoalWakeContractDto =
  | { kind: 'none' }
  | {
      kind: 'wait_for';
      wait_kind: string;
      ref_id?: string | null;
      summary?: string;
    }
  | {
      kind: 'watch_cmd';
      cmd: string;
      cwd?: string | null;
      interval_secs: number;
      timeout_at_unix: number;
      last_checked_unix?: number;
      last_exit_code?: number | null;
      last_output_hash?: string | null;
      trigger?: WatchTriggerDto;
    }
  | {
      kind: 'next_check_at';
      fire_at_unix: number;
      backoff_secs: number;
      max_stale_checks: number;
      stale_checks: number;
    };

export interface BotGoalDto {
  id: string;
  title: string;
  desired_state: string;
  status: BotGoalStatus;
  note: string;
  wake_contract?: GoalWakeContractDto | null;
  closed_by?: string | null;
  evidence?: string | null;
  created_at_unix: number;
  updated_at_unix: number;
  completed_at_unix?: number | null;
}

export type BotMessageKind = 'proactive' | 'rollover';

export interface BotMessageDto {
  id: string;
  bot_id: string;
  kind: BotMessageKind;
  text: string;
  title?: string | null;
  level?: string | null;
  goal_id?: string | null;
  session_id?: string | null;
  previous_session_id?: string | null;
  created_at_unix: number;
  ts: string;
}

export interface BotListItemDto {
  bot: BotSpecDto;
  state: BotRuntimeState;
  worker_alive: boolean;
  busy: boolean;
  pending_inbox: number;
  pending_requests?: number;
  open_goals_count?: number;
  scheduled_timers: number;
  trigger_count: number;
  memory_bytes: number;
  unread_count?: number;
  last_message_id?: string | null;
  last_message_at?: string | null;
  last_message_preview?: string | null;
  can_approve?: boolean;
  can_manage?: boolean;
}

export type BotDreamMode = 'light' | 'deep';

export interface BotDreamPolicyDto {
  enabled: boolean;
  idle_compact_secs: number;
  compact_token_threshold: number;
  compact_cooldown_secs: number;
  idle_light_dream_secs: number;
  light_dream_interval_secs: number;
  light_dream_min_turns: number;
  light_dream_turn_trigger: number;
  idle_deep_dream_secs: number;
  rollover_token_threshold: number;
  rollover_turn_threshold: number;
  rollover_max_session_age_secs: number;
  rollover_cooldown_secs: number;
}

export interface BotDreamStateDto {
  last_dream_session_id?: string | null;
  last_dream_seq: number;
  last_dream_at_unix: number;
  last_dream_turn_count?: number;
  last_mode?: BotDreamMode | null;
  last_summary?: string | null;
  last_error?: string | null;
  last_compact_at_unix: number;
  last_compact_tokens?: number | null;
  last_rollover_at_unix: number;
  consecutive_failures: number;
  backoff_until_unix: number;
}

export interface SessionIdleMetricsDto {
  busy: boolean;
  compacting: boolean;
  pending_approvals_count: number;
  pending_elicitations_count: number;
  last_context_tokens?: number | null;
  last_context_max_tokens?: number | null;
  turn_count: number;
  created_at_unix: number;
  last_activity_unix: number;
  supports_compact: boolean;
}

export interface BotDreamStatusDto {
  ok: boolean;
  bot_id: string;
  dream_state: BotDreamStateDto;
  policy: BotDreamPolicyDto;
  metrics?: SessionIdleMetricsDto | null;
  running: boolean;
  running_mode?: BotDreamMode | null;
  running_started_at_unix?: number | null;
}

export interface BotDreamApplyReportDto {
  summary: string;
  snapshot_dir?: string | null;
  applied_memory_md: boolean;
  memory_md_bytes?: number | null;
  written_topics?: string[];
  deleted_topics?: string[];
  applied_handoff_md: boolean;
  handoff_truncated: boolean;
  updated_goals?: string[];
  rejected_reasons?: string[];
}

export interface BotDreamRunOutcomeDto {
  ok: boolean;
  bot_id: string;
  mode: BotDreamMode;
  status: string;
  dry_run: boolean;
  report?: BotDreamApplyReportDto | null;
  rollover?: {
    bot: BotSpecDto;
    previous_session_id?: string | null;
    session_id: string;
    archived_messages: number;
  } | null;
  dream_state: BotDreamStateDto;
  error?: string | null;
}

export interface BotDetailDto extends BotListItemDto {
  memory: string;
  goals?: BotGoalDto[];
  messages?: BotMessageDto[];
  timers: BotEnvelopeDto[];
  requests?: BotRequestDto[];
  triggers: UnifiedTriggerDto[];
  agent_card: Record<string, unknown>;
  dream_status?: BotDreamStatusDto | null;
}

export interface BotBindingPatchDto {
  acp_profile?: string;
  model?: string;
  provider?: string;
  effort?: string;
  cwd?: string;
  policy?: 'ask' | 'auto' | 'plan';
  acp_mode?: string;
  session_mode?: 'persistent' | 'per_context';
  idle_sleep_secs?: number;
  muted_in_sidebar?: boolean;
}

export interface CreateBotRequestDto {
  id: string;
  name?: string;
  description?: string;
  instructions?: string;
  enabled?: boolean;
  export?: 'private' | 'federated' | 'public';
  tags?: string[];
  approvers?: string[];
  allowed_members?: string[];
  binding?: BotBindingPatchDto;
  memory?: string;
}

export interface UpdateBotRequestDto {
  name?: string;
  description?: string;
  instructions?: string;
  enabled?: boolean;
  export?: 'private' | 'federated' | 'public';
  tags?: string[];
  approvers?: string[];
  allowed_members?: string[];
  binding?: BotBindingPatchDto;
}

export interface BotScheduledTimerItemDto {
  id: string;
  bot_id: string;
  bot_name: string;
  fire_at_unix?: number | null;
  created_at_unix: number;
  source: string;
  prompt: string;
  action?: BotTimerActionDto;
}

export interface TriggersListResponseDto {
  triggers: UnifiedTriggerDto[];
  bot_timers?: BotScheduledTimerItemDto[];
  config_path: string;
}

export interface UpsertTriggerRequestDto {
  target_kind: 'bot' | 'bot_say' | 'workflow';
  bot_id?: string;
  prompt?: string;
  text?: string;
  file?: string | null;
  title?: string | null;
  level?: string | null;
  goal_id?: string | null;
  silent?: boolean;
  if_goal_open?: string | null;
  path?: string;
  cwd?: string;
  enabled?: boolean;
  schedule?: string | null;
  fire_at_unix?: number | null;
  delay_secs?: number | null;
  concurrency?: 'skip' | 'queue' | 'replace';
  webhook_slug?: string | null;
  rotate_webhook_secret?: boolean;
  clear_webhook?: boolean;
  hive_allow?: string[];
  store_namespace?: string | null;
  store_key_prefix?: string | null;
  store_include_deletes?: boolean;
  store_allow_self?: boolean;
  store_debounce_secs?: number;
  store_max_wait_secs?: number;
  max_policy?: string | null;
}
