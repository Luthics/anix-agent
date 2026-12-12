//! Stateful `cap://llm.egress`. Send only the latest input. Route subsequent
//! turns to `peer://<owner_node>` while reachable, then re-establish via anycast.

use alloc::string::String;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EgressInput {
    User { text: String },
    ToolOutput { call_id: String, output: Value },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressChatRequest {
    pub session_id: String,
    pub input: EgressInput,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_node: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressChatResponse {
    pub session_id: String,
    pub owner_node: String,
    /// Text or structured tool calls.
    pub output: Value,
}

/// Coalesced updates inside WsServerText. The enclosing tunnel stream ID
/// identifies the turn and WsClose cancels an active stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressStreamChunk {
    pub session_id: String,
    pub owner_node: String,
    pub delta: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
