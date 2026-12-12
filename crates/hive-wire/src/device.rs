//! Device discovery and direct invocation via describe.<node> and tool.<node>.

use alloc::{collections::BTreeMap, string::String, vec::Vec};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn default_true() -> bool {
    true
}

fn default_schema_version() -> u32 {
    1
}

fn default_action_kind() -> String {
    "action".into()
}

fn default_node_kind() -> String {
    "iot".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeActionUiHint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub widget: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_refresh_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCapabilityAction {
    pub name: String,
    #[serde(default = "default_action_kind")]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<NodeActionUiHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_presence: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_query: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_allowed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Android currently nests the safety fields, including its execution backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety: Option<ToolSafetyMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeDescribeSchema {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub node_id: String,
    #[serde(default = "default_node_kind", alias = "node_kind")]
    pub kind: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default = "default_true")]
    pub supports_chat: bool,
    #[serde(default)]
    pub supports_tool_direct: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_history: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_set_model: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub actions: Vec<NodeCapabilityAction>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolSafetyMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_presence: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_query: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_allowed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolInvokeRequest {
    #[serde(default)]
    pub args: Value,
    pub tool: String,
    /// Web gateway only. Direct device requests omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<u64>,
}

/// Gateway response. Raw tool output can be non-JSON, in which case result is null.
/// Device-specific response fields are preserved for direct JSON replies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolInvokeResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// Direct telemetry and GPIO reads omit this field. The gateway always sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(
        default,
        deserialize_with = "present_result",
        skip_serializing_if = "Option::is_none"
    )]
    pub result: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn present_result<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}
