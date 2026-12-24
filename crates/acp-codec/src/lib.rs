//! Pure `#![no_std]` + `alloc` Sans-I/O JSON-RPC 2.0 + Agent Client Protocol (ACP) client codec.
//!
//! Zero OS I/O, zero threads, zero async runtime:
//! - Outbound requests/notifications/responses are encoded into single-line NDJSON (`\n`-terminated).
//! - Inbound stdout bytes are fed incrementally via [`AcpClient::feed_bytes`], emitting structured
//!   [`AcpEvent`]s (responses, `session/update` notifications, and server-initiated requests such as
//!   `session/request_permission`, `fs/*`, and `terminal/*`).

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::{
    borrow::ToOwned,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec::Vec,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;

/// Default ACP protocol version negotiated during `initialize`.
pub const DEFAULT_PROTOCOL_VERSION: u32 = 1;

/// Errors returned by pure Sans-I/O ACP framing and encoding.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodecError {
    #[error("failed to serialize JSON-RPC frame: {0}")]
    Serialize(String),
}

/// JSON-RPC 2.0 request identifier (integer or string).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    Num(i64),
    Str(String),
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Filesystem capabilities declared by the ACP client during `initialize`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCapabilities {
    pub read_text_file: bool,
    pub write_text_file: bool,
}

/// Elicitation capabilities advertised by interactive ACP clients during `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElicitationCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<Value>,
}

impl ElicitationCapabilities {
    /// Advertise support for both `form` (JSON Schema) and `url` elicitation modes.
    pub fn form_and_url() -> Self {
        Self {
            form: Some(json!({})),
            url: Some(json!({})),
        }
    }
}

/// Client capabilities advertised to the ACP agent during `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    #[serde(default)]
    pub fs: FsCapabilities,
    #[serde(default)]
    pub terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<ElicitationCapabilities>,
}

/// Optional client metadata sent during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

/// MCP server definition passed in `session/new` (`mcpServers`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerSpec {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<EnvVarSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVarSpec {
    pub name: String,
    pub value: String,
}

/// Content block sent in `session/prompt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// Permission option offered by the agent inside `session/request_permission`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

/// Agent-initiated `session/request_permission` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub session_id: String,
    pub tool_call: Value,
    pub options: Vec<PermissionOption>,
    pub raw: Value,
}

/// Outcome sent back in response to `session/request_permission`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionOutcome {
    Selected { option_id: String },
    Cancelled,
}

impl PermissionOutcome {
    pub fn to_result_value(&self) -> Value {
        match self {
            Self::Selected { option_id } => json!({
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id
                }
            }),
            Self::Cancelled => json!({
                "outcome": {
                    "outcome": "cancelled"
                }
            }),
        }
    }
}

/// Agent-initiated `elicitation/create` interactive form/URL prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationRequest {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub mode: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_schema: Option<Value>,
    pub raw: Value,
}

/// Response sent back to an ACP agent for `elicitation/create`.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationOutcome {
    Accept { content: Map<String, Value> },
    Decline,
    Cancel,
}

impl ElicitationOutcome {
    pub fn to_result_value(&self) -> Value {
        match self {
            Self::Accept { content } => json!({
                "action": "accept",
                "content": Value::Object(content.clone()),
            }),
            Self::Decline => json!({ "action": "decline" }),
            Self::Cancel => json!({ "action": "cancel" }),
        }
    }
}

/// Background work item advertised by ACP v2 `state_update.background`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackgroundWorkItem {
    ToolCall {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
    Terminal {
        #[serde(rename = "terminalId")]
        terminal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
    Subagent {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
    Other {
        kind: String,
        raw: Value,
    },
}

/// Parsed `session/update` notification variants (with raw fallback for unknown/unstable updates).
#[derive(Debug, Clone, PartialEq)]
pub enum SessionUpdate {
    UserMessageChunk {
        text: String,
    },
    AgentMessageChunk {
        text: String,
    },
    AgentThoughtChunk {
        text: String,
    },
    ToolCall {
        tool_call_id: String,
        title: String,
        kind: Option<String>,
        status: Option<String>,
        raw_input: Option<Value>,
        raw: Value,
    },
    ToolCallUpdate {
        tool_call_id: String,
        status: Option<String>,
        title: Option<String>,
        content: Option<Value>,
        raw_output: Option<Value>,
        raw: Value,
    },
    /// ACP v2 `state_update` reporting session run state and active background work list.
    StateUpdate {
        state: String,
        stop_reason: Option<String>,
        background: Option<Vec<BackgroundWorkItem>>,
        raw: Value,
    },
    /// ACP v2 `terminal_update` / `terminal_output_chunk` reporting managed terminal lifecycle.
    TerminalUpdate {
        terminal_id: String,
        command: Option<String>,
        cwd: Option<String>,
        output: Option<String>,
        exit_code: Option<i32>,
        signal: Option<String>,
        cancellable: Option<bool>,
        raw: Value,
    },
    /// Adapter async-task / subagent lifecycle update (`async_task_*`, `subagent_*`).
    AsyncTaskUpdate {
        kind: String,
        task_id: String,
        status: Option<String>,
        title: Option<String>,
        raw: Value,
    },
    Plan {
        entries: Vec<Value>,
    },
    AvailableCommands {
        commands: Vec<String>,
        raw: Value,
    },
    UsageUpdate {
        used: Option<u64>,
        size: Option<u64>,
        cost: Option<Value>,
        raw: Value,
    },
    SessionInfoUpdate {
        title: Option<String>,
        raw: Value,
    },
    Other {
        kind: String,
        raw: Value,
    },
}

/// Events emitted by [`AcpClient::feed_bytes`] as JSON-RPC frames arrive from the ACP server.
#[derive(Debug, Clone, PartialEq)]
pub enum AcpEvent {
    Initialized {
        id: RpcId,
        protocol_version: Option<u64>,
        agent_capabilities: Value,
        auth_methods: Vec<Value>,
        raw: Value,
    },
    SessionCreated {
        id: RpcId,
        session_id: String,
        raw: Value,
    },
    SessionLoaded {
        id: RpcId,
        raw: Value,
    },
    SessionModelSet {
        id: RpcId,
        raw: Value,
    },
    SessionConfigSet {
        id: RpcId,
        raw: Value,
    },
    PromptDone {
        id: RpcId,
        stop_reason: String,
        usage: Option<Value>,
        raw: Value,
    },
    SteeringDone {
        id: RpcId,
        outcome: String,
        reason: Option<String>,
        raw: Value,
    },
    /// Response to ACP v2 `tool_call/cancel` or `terminal/cancel`.
    TaskCancelled {
        id: RpcId,
        method: String,
        raw: Value,
    },
    ResponseError {
        id: RpcId,
        method: Option<String>,
        error: RpcError,
    },
    UnknownResponse {
        id: RpcId,
        result: Value,
    },
    SessionUpdate {
        session_id: String,
        update: SessionUpdate,
    },
    PermissionRequested {
        id: RpcId,
        request: PermissionRequest,
    },
    ElicitationRequested {
        id: RpcId,
        request: ElicitationRequest,
    },
    FsReadTextFile {
        id: RpcId,
        session_id: String,
        path: String,
        line: Option<u64>,
        limit: Option<u64>,
    },
    FsWriteTextFile {
        id: RpcId,
        session_id: String,
        path: String,
        content: String,
    },
    TerminalCreate {
        id: RpcId,
        session_id: String,
        command: String,
        args: Vec<String>,
        cwd: Option<String>,
        env: Vec<EnvVarSpec>,
        output_byte_limit: Option<u64>,
    },
    TerminalOutput {
        id: RpcId,
        session_id: String,
        terminal_id: String,
    },
    TerminalWaitForExit {
        id: RpcId,
        session_id: String,
        terminal_id: String,
    },
    TerminalKill {
        id: RpcId,
        session_id: String,
        terminal_id: String,
    },
    TerminalRelease {
        id: RpcId,
        session_id: String,
        terminal_id: String,
    },
    AgentRequest {
        id: RpcId,
        method: String,
        params: Value,
    },
    AgentNotification {
        method: String,
        params: Value,
    },
    ProtocolWarning {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingMethod {
    Initialize,
    SessionNew,
    SessionLoad,
    SessionResume,
    SessionFork,
    SessionSetModel,
    SessionSetConfigOption,
    SessionPrompt,
    SessionSteering,
    ToolCallCancel,
    TerminalCancel,
    Custom,
}

impl PendingMethod {
    const fn name(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::SessionNew => "session/new",
            Self::SessionLoad => "session/load",
            Self::SessionResume => "session/resume",
            Self::SessionFork => "session/fork",
            Self::SessionSetModel => "session/set_model",
            Self::SessionSetConfigOption => "session/set_config_option",
            Self::SessionPrompt => "session/prompt",
            Self::SessionSteering => "_session/steering",
            Self::ToolCallCancel => "tool_call/cancel",
            Self::TerminalCancel => "terminal/cancel",
            Self::Custom => "custom",
        }
    }
}

/// Incremental NDJSON byte framer (handles arbitrary byte chunks and multi-byte UTF-8 splits).
#[derive(Debug, Default)]
pub struct NdjsonFramer {
    buf: Vec<u8>,
}

impl NdjsonFramer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed<F>(&mut self, chunk: &[u8], mut on_line: F)
    where
        F: FnMut(&str),
    {
        for &byte in chunk {
            if byte == b'\n' {
                if self.buf.last() == Some(&b'\r') {
                    self.buf.pop();
                }
                if !self.buf.is_empty() {
                    let line = String::from_utf8_lossy(&self.buf);
                    on_line(line.trim());
                    self.buf.clear();
                }
            } else {
                self.buf.push(byte);
            }
        }
    }

    pub fn finish<F>(&mut self, mut on_line: F)
    where
        F: FnMut(&str),
    {
        if !self.buf.is_empty() {
            if self.buf.last() == Some(&b'\r') {
                self.buf.pop();
            }
            let line = String::from_utf8_lossy(&self.buf);
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                on_line(trimmed);
            }
            self.buf.clear();
        }
    }
}

/// Sans-I/O ACP JSON-RPC 2.0 client state machine.
#[derive(Debug, Default)]
pub struct AcpClient {
    next_id: i64,
    pending: BTreeMap<RpcId, PendingMethod>,
    framer: NdjsonFramer,
}

impl AcpClient {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            pending: BTreeMap::new(),
            framer: NdjsonFramer::new(),
        }
    }

    fn alloc_id(&mut self, method: PendingMethod) -> RpcId {
        let id = RpcId::Num(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.pending.insert(id.clone(), method);
        id
    }

    /// Encode an `initialize` request frame.
    pub fn encode_initialize(
        &mut self,
        protocol_version: u32,
        capabilities: ClientCapabilities,
        client_info: Option<ClientInfo>,
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::Initialize);
        let mut params = Map::new();
        params.insert("protocolVersion".into(), Value::from(protocol_version));
        params.insert(
            "clientCapabilities".into(),
            serde_json::to_value(capabilities).map_err(|e| CodecError::Serialize(e.to_string()))?,
        );
        if let Some(info) = client_info {
            params.insert(
                "clientInfo".into(),
                serde_json::to_value(info).map_err(|e| CodecError::Serialize(e.to_string()))?,
            );
        }
        let line = encode_request_line(&id, "initialize", Value::Object(params))?;
        Ok((id, line))
    }

    /// Encode a `session/new` request frame.
    pub fn encode_session_new(
        &mut self,
        cwd: &str,
        mcp_servers: &[McpServerSpec],
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::SessionNew);
        let params = json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        let line = encode_request_line(&id, "session/new", params)?;
        Ok((id, line))
    }

    /// Encode a `session/load` request frame.
    pub fn encode_session_load(
        &mut self,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServerSpec],
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::SessionLoad);
        let params = json!({
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        let line = encode_request_line(&id, "session/load", params)?;
        Ok((id, line))
    }

    /// Encode a `session/resume` request frame (ACP `sessionCapabilities.resume`).
    pub fn encode_session_resume(
        &mut self,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServerSpec],
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::SessionResume);
        let params = json!({
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        let line = encode_request_line(&id, "session/resume", params)?;
        Ok((id, line))
    }

    /// Encode a `session/fork` request frame (ACP `sessionCapabilities.fork`).
    pub fn encode_session_fork(
        &mut self,
        session_id: &str,
        cwd: &str,
        mcp_servers: &[McpServerSpec],
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::SessionFork);
        let params = json!({
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        let line = encode_request_line(&id, "session/fork", params)?;
        Ok((id, line))
    }

    /// Encode a `session/prompt` request frame.
    pub fn encode_session_prompt(
        &mut self,
        session_id: &str,
        prompt: &[ContentBlock],
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::SessionPrompt);
        let params = json!({
            "sessionId": session_id,
            "prompt": prompt,
        });
        let line = encode_request_line(&id, "session/prompt", params)?;
        Ok((id, line))
    }

    /// Encode a `session/set_model` request frame.
    pub fn encode_session_set_model(
        &mut self,
        session_id: &str,
        model_id: &str,
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::SessionSetModel);
        let params = json!({
            "sessionId": session_id,
            "modelId": model_id,
        });
        let line = encode_request_line(&id, "session/set_model", params)?;
        Ok((id, line))
    }

    /// Encode a `session/set_config_option` request frame.
    pub fn encode_session_set_config_option(
        &mut self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::SessionSetConfigOption);
        let params = json!({
            "sessionId": session_id,
            "configId": config_id,
            "value": value,
        });
        let line = encode_request_line(&id, "session/set_config_option", params)?;
        Ok((id, line))
    }

    /// Encode a `_session/steering` mid-turn lossless injection request (advertised via
    /// `initialize._meta.steering.supported`, e.g. `codex-acp` and `claude-agent-acp`).
    pub fn encode_session_steering(
        &mut self,
        session_id: &str,
        prompt: &[ContentBlock],
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::SessionSteering);
        let params = json!({
            "sessionId": session_id,
            "prompt": prompt,
            "_meta": {
                "steering": {
                    "idleBehavior": "promptRequired"
                }
            }
        });
        let line = encode_request_line(&id, "_session/steering", params)?;
        Ok((id, line))
    }

    /// Encode a `session/cancel` one-way notification frame.
    pub fn encode_session_cancel(&self, session_id: &str) -> Result<String, CodecError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": session_id,
            }
        });
        encode_ndjson(&frame)
    }

    /// Encode an ACP v2 `tool_call/cancel` request to cancel a single background or foreground tool call.
    pub fn encode_tool_call_cancel(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::ToolCallCancel);
        let params = json!({
            "sessionId": session_id,
            "toolCallId": tool_call_id,
        });
        let line = encode_request_line(&id, "tool_call/cancel", params)?;
        Ok((id, line))
    }

    /// Encode an ACP v2 `terminal/cancel` request to cancel a single background or foreground terminal.
    pub fn encode_terminal_cancel(
        &mut self,
        session_id: &str,
        terminal_id: &str,
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::TerminalCancel);
        let params = json!({
            "sessionId": session_id,
            "terminalId": terminal_id,
        });
        let line = encode_request_line(&id, "terminal/cancel", params)?;
        Ok((id, line))
    }

    /// Encode an arbitrary custom JSON-RPC request (useful for probing vendor extensions).
    pub fn encode_custom_request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(RpcId, String), CodecError> {
        let id = self.alloc_id(PendingMethod::Custom);
        let line = encode_request_line(&id, method, params)?;
        Ok((id, line))
    }

    /// Encode a JSON-RPC success response to an agent-initiated request.
    pub fn encode_response_ok(&self, id: &RpcId, result: Value) -> Result<String, CodecError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        encode_ndjson(&frame)
    }

    /// Encode a JSON-RPC error response to an agent-initiated request.
    pub fn encode_response_err(
        &self,
        id: &RpcId,
        code: i64,
        message: &str,
    ) -> Result<String, CodecError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            }
        });
        encode_ndjson(&frame)
    }

    /// Encode a `session/request_permission` response.
    pub fn encode_permission_response(
        &self,
        id: &RpcId,
        outcome: &PermissionOutcome,
    ) -> Result<String, CodecError> {
        self.encode_response_ok(id, outcome.to_result_value())
    }

    /// Encode an `elicitation/create` response.
    pub fn encode_elicitation_response(
        &self,
        id: &RpcId,
        outcome: &ElicitationOutcome,
    ) -> Result<String, CodecError> {
        self.encode_response_ok(id, outcome.to_result_value())
    }

    /// Feed raw bytes from the ACP server's stdout and emit decoded [`AcpEvent`]s.
    pub fn feed_bytes(&mut self, chunk: &[u8], out: &mut Vec<AcpEvent>) {
        let pending = &mut self.pending;
        self.framer.feed(chunk, |line| {
            if !line.is_empty() {
                dispatch_line(line, pending, out);
            }
        });
    }

    /// Flush any trailing buffered bytes on EOF.
    pub fn finish(&mut self, out: &mut Vec<AcpEvent>) {
        let pending = &mut self.pending;
        self.framer.finish(|line| {
            if !line.is_empty() {
                dispatch_line(line, pending, out);
            }
        });
    }
}

fn encode_request_line(id: &RpcId, method: &str, params: Value) -> Result<String, CodecError> {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    encode_ndjson(&frame)
}

fn encode_ndjson(val: &Value) -> Result<String, CodecError> {
    let mut s = serde_json::to_string(val).map_err(|e| CodecError::Serialize(e.to_string()))?;
    s.push('\n');
    Ok(s)
}

fn dispatch_line(
    line: &str,
    pending: &mut BTreeMap<RpcId, PendingMethod>,
    out: &mut Vec<AcpEvent>,
) {
    let val: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            out.push(AcpEvent::ProtocolWarning {
                message: format!(
                    "non-JSON line from ACP server ({err}): {}",
                    truncate(line, 160)
                ),
            });
            return;
        }
    };

    let has_method = val.get("method").and_then(Value::as_str);
    let has_id = val.get("id").and_then(parse_rpc_id);

    match (has_method, has_id) {
        // Server -> Client JSON-RPC Request (requires a response with matching `id`)
        (Some(method), Some(id)) => {
            let params = val.get("params").cloned().unwrap_or(Value::Null);
            dispatch_agent_request(id, method, params, out);
        }
        // Server -> Client JSON-RPC Notification
        (Some(method), None) => {
            let params = val.get("params").cloned().unwrap_or(Value::Null);
            dispatch_agent_notification(method, params, out);
        }
        // Server -> Client JSON-RPC Response
        (None, Some(id)) => {
            let pending_method = pending.remove(&id);
            if let Some(err_val) = val.get("error").filter(|v| !v.is_null()) {
                let error = RpcError {
                    code: err_val
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or(-32000),
                    message: err_val
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown JSON-RPC error")
                        .to_owned(),
                    data: err_val.get("data").cloned(),
                };
                out.push(AcpEvent::ResponseError {
                    id,
                    method: pending_method.map(|m| m.name().to_owned()),
                    error,
                });
                return;
            }
            let result = val.get("result").cloned().unwrap_or(Value::Null);
            match pending_method {
                Some(PendingMethod::Initialize) => {
                    let protocol_version = result.get("protocolVersion").and_then(Value::as_u64);
                    let agent_capabilities = result
                        .get("agentCapabilities")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let auth_methods = result
                        .get("authMethods")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    out.push(AcpEvent::Initialized {
                        id,
                        protocol_version,
                        agent_capabilities,
                        auth_methods,
                        raw: result,
                    });
                }
                Some(PendingMethod::SessionNew | PendingMethod::SessionFork) => {
                    let session_id = result
                        .get("sessionId")
                        .or_else(|| result.get("session_id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    out.push(AcpEvent::SessionCreated {
                        id,
                        session_id,
                        raw: result,
                    });
                }
                Some(PendingMethod::SessionLoad | PendingMethod::SessionResume) => {
                    out.push(AcpEvent::SessionLoaded { id, raw: result });
                }
                Some(PendingMethod::SessionSetModel) => {
                    out.push(AcpEvent::SessionModelSet { id, raw: result });
                }
                Some(PendingMethod::SessionSetConfigOption) => {
                    out.push(AcpEvent::SessionConfigSet { id, raw: result });
                }
                Some(PendingMethod::SessionPrompt) => {
                    let stop_reason = result
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .unwrap_or("end_turn")
                        .to_owned();
                    let usage = result.get("usage").cloned();
                    out.push(AcpEvent::PromptDone {
                        id,
                        stop_reason,
                        usage,
                        raw: result,
                    });
                }
                Some(PendingMethod::SessionSteering) => {
                    let outcome = result
                        .get("outcome")
                        .and_then(Value::as_str)
                        .unwrap_or("injected")
                        .to_owned();
                    let reason = result
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    out.push(AcpEvent::SteeringDone {
                        id,
                        outcome,
                        reason,
                        raw: result,
                    });
                }
                Some(PendingMethod::ToolCallCancel) => {
                    out.push(AcpEvent::TaskCancelled {
                        id,
                        method: "tool_call/cancel".to_owned(),
                        raw: result,
                    });
                }
                Some(PendingMethod::TerminalCancel) => {
                    out.push(AcpEvent::TaskCancelled {
                        id,
                        method: "terminal/cancel".to_owned(),
                        raw: result,
                    });
                }
                Some(PendingMethod::Custom) | None => {
                    out.push(AcpEvent::UnknownResponse { id, result });
                }
            }
        }
        (None, None) => {
            out.push(AcpEvent::ProtocolWarning {
                message: format!(
                    "JSON-RPC frame missing both `method` and `id`: {}",
                    truncate(line, 160)
                ),
            });
        }
    }
}

fn dispatch_agent_notification(method: &str, params: Value, out: &mut Vec<AcpEvent>) {
    if method != "session/update" {
        out.push(AcpEvent::AgentNotification {
            method: method.to_owned(),
            params,
        });
        return;
    }

    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let update_val = params.get("update").cloned().unwrap_or(Value::Null);
    let kind = update_val
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .or_else(|| update_val.get("type").and_then(Value::as_str))
        .unwrap_or("unknown");

    let update = match kind {
        "user_message_chunk" => SessionUpdate::UserMessageChunk {
            text: extract_chunk_text(&update_val),
        },
        "agent_message_chunk" => SessionUpdate::AgentMessageChunk {
            text: extract_chunk_text(&update_val),
        },
        "agent_thought_chunk" => SessionUpdate::AgentThoughtChunk {
            text: extract_chunk_text(&update_val),
        },
        "tool_call" => SessionUpdate::ToolCall {
            tool_call_id: update_val
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            title: update_val
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            kind: update_val
                .get("kind")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            status: update_val
                .get("status")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            raw_input: update_val.get("rawInput").cloned(),
            raw: update_val,
        },
        "tool_call_update" => SessionUpdate::ToolCallUpdate {
            tool_call_id: update_val
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            status: update_val
                .get("status")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            title: update_val
                .get("title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            content: update_val.get("content").cloned(),
            raw_output: update_val.get("rawOutput").cloned(),
            raw: update_val,
        },
        "plan" | "plan_update" => {
            let entries = update_val
                .get("entries")
                .or_else(|| update_val.get("steps"))
                .or_else(|| update_val.get("plan").and_then(|p| p.get("entries")))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            SessionUpdate::Plan { entries }
        }
        "plan_removed" => SessionUpdate::Plan {
            entries: Vec::new(),
        },
        "available_commands_update" => {
            let commands = update_val
                .get("availableCommands")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| {
                            c.get("name").and_then(Value::as_str).map(ToOwned::to_owned)
                        })
                        .collect()
                })
                .unwrap_or_default();
            SessionUpdate::AvailableCommands {
                commands,
                raw: update_val,
            }
        }
        "usage_update" => SessionUpdate::UsageUpdate {
            used: update_val.get("used").and_then(Value::as_u64),
            size: update_val.get("size").and_then(Value::as_u64),
            cost: update_val.get("cost").cloned(),
            raw: update_val,
        },
        "session_info_update" => SessionUpdate::SessionInfoUpdate {
            title: update_val
                .get("title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            raw: update_val,
        },
        "state_update" => {
            let state = update_val
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let stop_reason = update_val
                .get("stopReason")
                .or_else(|| update_val.get("stop_reason"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let background = update_val
                .get("background")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(parse_background_work_item).collect());
            SessionUpdate::StateUpdate {
                state,
                stop_reason,
                background,
                raw: update_val,
            }
        }
        "terminal_update" | "terminal_output_chunk" => {
            let terminal_id = update_val
                .get("terminalId")
                .or_else(|| update_val.get("terminal_id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let command = update_val
                .get("command")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let cwd = update_val
                .get("cwd")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let output = update_val
                .get("output")
                .and_then(|o| {
                    o.as_str()
                        .or_else(|| o.get("data").and_then(Value::as_str))
                        .or_else(|| o.get("text").and_then(Value::as_str))
                })
                .or_else(|| update_val.get("data").and_then(Value::as_str))
                .map(ToOwned::to_owned);
            let exit_obj = update_val
                .get("exitStatus")
                .or_else(|| update_val.get("exit_status"));
            let exit_code = exit_obj
                .and_then(|e| {
                    e.get("exitCode")
                        .or_else(|| e.get("exit_code"))
                        .or_else(|| e.get("code"))
                        .and_then(Value::as_i64)
                })
                .or_else(|| update_val.get("exitCode").and_then(Value::as_i64))
                .map(|c| c as i32);
            let signal = exit_obj
                .and_then(|e| e.get("signal").and_then(Value::as_str))
                .map(ToOwned::to_owned);
            let cancellable = update_val
                .get("capabilities")
                .and_then(|c| c.get("cancel"))
                .map(|v| !v.is_null() && v.as_bool() != Some(false));
            SessionUpdate::TerminalUpdate {
                terminal_id,
                command,
                cwd,
                output,
                exit_code,
                signal,
                cancellable,
                raw: update_val,
            }
        }
        "async_task_spawned"
        | "async_task_progress"
        | "async_task_state_update"
        | "subagent_spawned"
        | "subagent_state_update"
        | "subagent_update" => {
            let task_id = update_val
                .get("taskId")
                .or_else(|| update_val.get("task_id"))
                .or_else(|| update_val.get("sessionId"))
                .or_else(|| update_val.get("session_id"))
                .or_else(|| update_val.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let status = update_val
                .get("status")
                .or_else(|| update_val.get("state"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let title = update_val
                .get("title")
                .or_else(|| update_val.get("description"))
                .or_else(|| update_val.get("task"))
                .or_else(|| update_val.get("label"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            SessionUpdate::AsyncTaskUpdate {
                kind: kind.to_owned(),
                task_id,
                status,
                title,
                raw: update_val,
            }
        }
        other => SessionUpdate::Other {
            kind: other.to_owned(),
            raw: update_val,
        },
    };

    out.push(AcpEvent::SessionUpdate { session_id, update });
}

fn dispatch_agent_request(id: RpcId, method: &str, params: Value, out: &mut Vec<AcpEvent>) {
    match method {
        "session/request_permission" => {
            let session_id = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let tool_call = params.get("toolCall").cloned().unwrap_or(Value::Null);
            let options = params
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|o| {
                            Some(PermissionOption {
                                option_id: o.get("optionId")?.as_str()?.to_owned(),
                                name: o.get("name")?.as_str()?.to_owned(),
                                kind: o
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("allow_once")
                                    .to_owned(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push(AcpEvent::PermissionRequested {
                id,
                request: PermissionRequest {
                    session_id,
                    tool_call,
                    options,
                    raw: params,
                },
            });
        }
        "elicitation/create" => {
            let session_id = str_field(&params, "sessionId");
            let tool_call_id = params
                .get("toolCallId")
                .or_else(|| params.get("tool_call_id"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let requested_schema = params
                .get("requestedSchema")
                .or_else(|| params.get("requested_schema"))
                .cloned();
            let mode = params
                .get("mode")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    if url.is_some() && requested_schema.is_none() {
                        "url".to_owned()
                    } else {
                        "form".to_owned()
                    }
                });
            let message = str_field(&params, "message");
            out.push(AcpEvent::ElicitationRequested {
                id,
                request: ElicitationRequest {
                    session_id,
                    tool_call_id,
                    mode,
                    message,
                    url,
                    requested_schema,
                    raw: params,
                },
            });
        }
        "fs/read_text_file" => {
            out.push(AcpEvent::FsReadTextFile {
                id,
                session_id: str_field(&params, "sessionId"),
                path: str_field(&params, "path"),
                line: params.get("line").and_then(Value::as_u64),
                limit: params.get("limit").and_then(Value::as_u64),
            });
        }
        "fs/write_text_file" => {
            out.push(AcpEvent::FsWriteTextFile {
                id,
                session_id: str_field(&params, "sessionId"),
                path: str_field(&params, "path"),
                content: str_field(&params, "content"),
            });
        }
        "terminal/create" => {
            let args = params
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let env = match params.get("env") {
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| {
                        Some(EnvVarSpec {
                            name: v.get("name")?.as_str()?.to_owned(),
                            value: v.get("value")?.as_str()?.to_owned(),
                        })
                    })
                    .collect(),
                Some(Value::Object(map)) => map
                    .iter()
                    .filter_map(|(k, v)| {
                        Some(EnvVarSpec {
                            name: k.clone(),
                            value: v.as_str()?.to_owned(),
                        })
                    })
                    .collect(),
                _ => Vec::new(),
            };
            out.push(AcpEvent::TerminalCreate {
                id,
                session_id: str_field(&params, "sessionId"),
                command: str_field(&params, "command"),
                args,
                cwd: params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                env,
                output_byte_limit: params.get("outputByteLimit").and_then(Value::as_u64),
            });
        }
        "terminal/output" => {
            out.push(AcpEvent::TerminalOutput {
                id,
                session_id: str_field(&params, "sessionId"),
                terminal_id: str_field(&params, "terminalId"),
            });
        }
        "terminal/wait_for_exit" => {
            out.push(AcpEvent::TerminalWaitForExit {
                id,
                session_id: str_field(&params, "sessionId"),
                terminal_id: str_field(&params, "terminalId"),
            });
        }
        "terminal/kill" => {
            out.push(AcpEvent::TerminalKill {
                id,
                session_id: str_field(&params, "sessionId"),
                terminal_id: str_field(&params, "terminalId"),
            });
        }
        "terminal/release" => {
            out.push(AcpEvent::TerminalRelease {
                id,
                session_id: str_field(&params, "sessionId"),
                terminal_id: str_field(&params, "terminalId"),
            });
        }
        _ => {
            out.push(AcpEvent::AgentRequest {
                id,
                method: method.to_owned(),
                params,
            });
        }
    }
}

fn parse_background_work_item(val: &Value) -> BackgroundWorkItem {
    let kind = val.get("type").and_then(Value::as_str).unwrap_or("unknown");
    match kind {
        "tool_call" => BackgroundWorkItem::ToolCall {
            tool_call_id: val
                .get("toolCallId")
                .or_else(|| val.get("tool_call_id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            raw: Some(val.clone()),
        },
        "terminal" => BackgroundWorkItem::Terminal {
            terminal_id: val
                .get("terminalId")
                .or_else(|| val.get("terminal_id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            raw: Some(val.clone()),
        },
        "subagent" => BackgroundWorkItem::Subagent {
            session_id: val
                .get("sessionId")
                .or_else(|| val.get("session_id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            raw: Some(val.clone()),
        },
        other => BackgroundWorkItem::Other {
            kind: other.to_owned(),
            raw: val.clone(),
        },
    }
}

fn str_field(val: &Value, key: &str) -> String {
    val.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn extract_chunk_text(update_val: &Value) -> String {
    if let Some(content) = update_val.get("content") {
        if let Some(t) = content.get("text").and_then(Value::as_str) {
            return t.to_owned();
        }
        if let Some(t) = content.as_str() {
            return t.to_owned();
        }
    }
    update_val
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn parse_rpc_id(val: &Value) -> Option<RpcId> {
    if let Some(n) = val.as_i64() {
        Some(RpcId::Num(n))
    } else {
        val.as_str().map(|s| RpcId::Str(s.to_owned()))
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ndjson_framer_handles_crlf_split_utf8_and_trailing_finish() {
        let mut framer = NdjsonFramer::new();
        let mut lines = Vec::new();
        // Split a 3-byte UTF-8 CJK character ('你' = E4 BD A0) across chunks with CRLF.
        framer.feed(&[b'{', b'"', b'k', b'"', b':', b'"', 0xE4, 0xBD], |l| {
            lines.push(l.to_owned())
        });
        assert!(lines.is_empty());
        framer.feed(&[0xA0, b'"', b'}', b'\r', b'\n', b'x', b'y'], |l| {
            lines.push(l.to_owned())
        });
        assert_eq!(lines, vec!["{\"k\":\"你\"}".to_owned()]);
        // Unterminated trailing line emitted on finish().
        let mut trailing = Vec::new();
        framer.finish(|l| trailing.push(l.to_owned()));
        assert_eq!(trailing, vec!["xy".to_owned()]);
        trailing.clear();
        framer.finish(|l| trailing.push(l.to_owned()));
        assert!(trailing.is_empty());
    }

    #[test]
    fn parse_rpc_id_and_extract_chunk_text_cover_variants() {
        assert_eq!(parse_rpc_id(&json!(42)), Some(RpcId::Num(42)));
        assert_eq!(
            parse_rpc_id(&json!("req-7")),
            Some(RpcId::Str("req-7".into()))
        );
        assert_eq!(parse_rpc_id(&json!(null)), None);

        assert_eq!(
            extract_chunk_text(&json!({"content": {"text": "abc"}})),
            "abc"
        );
        assert_eq!(extract_chunk_text(&json!({"content": "raw"})), "raw");
        assert_eq!(extract_chunk_text(&json!({"text": "fallback"})), "fallback");
    }

    #[test]
    fn client_ignores_non_json_banner_lines_and_handles_string_rpc_ids() {
        let mut client = AcpClient::new();
        let mut events = Vec::new();
        client.feed_bytes(
            b"not json stderr banner\n{\"jsonrpc\":\"2.0\",\"id\":\"srv-1\",\"method\":\"fs/read_text_file\",\"params\":{\"sessionId\":\"s1\",\"path\":\"/tmp/a.rs\",\"line\":5,\"limit\":20}}\n",
            &mut events,
        );
        assert!(events.iter().any(|e| matches!(
            e,
            AcpEvent::FsReadTextFile { id: RpcId::Str(s), path, line: Some(5), limit: Some(20), .. }
            if s == "srv-1" && path == "/tmp/a.rs"
        )));
    }

    #[test]
    fn acp_v2_background_updates_and_task_cancel_roundtrip() {
        let mut client = AcpClient::new();
        let (tc_id, tc_frame) = client.encode_tool_call_cancel("s1", "call_99").unwrap();
        let (tm_id, tm_frame) = client.encode_terminal_cancel("s1", "term_7").unwrap();
        assert!(tc_frame.contains("\"method\":\"tool_call/cancel\""));
        assert!(tm_frame.contains("\"method\":\"terminal/cancel\""));

        let wire = format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "state_update",
                        "state": "running",
                        "background": [
                            { "type": "tool_call", "toolCallId": "call_99" },
                            { "type": "terminal", "terminalId": "term_7" },
                            { "type": "subagent", "sessionId": "sub_1" }
                        ]
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "terminal_update",
                        "terminalId": "term_7",
                        "command": "npm run dev",
                        "cwd": "/tmp/app",
                        "capabilities": { "cancel": true }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "async_task_spawned",
                        "taskId": "bg_1",
                        "title": "Build index",
                        "status": "running"
                    }
                }
            }),
            json!({ "jsonrpc": "2.0", "id": tc_id, "result": {} }),
            json!({ "jsonrpc": "2.0", "id": tm_id, "result": {} }),
        );
        let mut events = Vec::new();
        client.feed_bytes(wire.as_bytes(), &mut events);

        assert!(events.iter().any(|e| matches!(
            e,
            AcpEvent::SessionUpdate {
                update: SessionUpdate::StateUpdate { state, background: Some(bg), .. },
                ..
            } if state == "running" && bg.len() == 3
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AcpEvent::SessionUpdate {
                update: SessionUpdate::TerminalUpdate { terminal_id, command: Some(cmd), cancellable: Some(true), .. },
                ..
            } if terminal_id == "term_7" && cmd == "npm run dev"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AcpEvent::SessionUpdate {
                update: SessionUpdate::AsyncTaskUpdate { task_id, title: Some(t), .. },
                ..
            } if task_id == "bg_1" && t == "Build index"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AcpEvent::TaskCancelled { method, .. } if method == "tool_call/cancel"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AcpEvent::TaskCancelled { method, .. } if method == "terminal/cancel"
        )));
    }
}
