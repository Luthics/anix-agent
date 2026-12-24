//! Live ACP capability & mediation probe (`anix-acp probe`).
//!
//! Advertises full client capabilities (`fs.readTextFile`, `fs.writeTextFile`, `terminal`)
//! against any ACP server and outputs a structured JSON report of negotiated capabilities,
//! available commands, mediation callbacks observed, and reply output.

use std::path::PathBuf;
use std::time::Duration;

use acp_codec::{AcpEvent, ClientCapabilities, ContentBlock, FsCapabilities, SessionUpdate};
use serde::Serialize;

use crate::client::{
    AcpProcess, InitializeReport, MediationMetrics, PermissionPolicy, SessionInitReport,
};

#[derive(Debug, Clone)]
pub struct ProbeOptions {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub prompt: Option<String>,
    pub permission: PermissionPolicy,
    pub timeout_sec: u64,
    pub show_stderr: bool,
    pub raw_trace: bool,
}

#[derive(Debug, Serialize)]
pub struct ProbeReport {
    pub command: Vec<String>,
    pub initialize: InitializeReport,
    pub session: SessionInitReport,
    pub observed_update_kinds: Vec<String>,
    pub stop_reason: Option<String>,
    pub reply_preview: Option<String>,
    pub thought_len: usize,
    pub prompt_usage: Option<serde_json::Value>,
    pub mediation: MediationMetrics,
}

pub fn run_probe(opts: &ProbeOptions) -> Result<ProbeReport, String> {
    let mut proc = AcpProcess::spawn(
        &opts.command,
        &opts.args,
        &opts.cwd,
        opts.permission,
        false,
        opts.show_stderr,
        opts.raw_trace,
    )?;

    let timeout = Duration::from_secs(opts.timeout_sec.max(5));
    let caps = ClientCapabilities {
        fs: FsCapabilities {
            read_text_file: true,
            write_text_file: true,
        },
        terminal: true,
        elicitation: None,
    };

    let init = proc.initialize(caps, timeout)?;
    let session = proc.new_session(&[], timeout)?;

    let mut update_kinds: Vec<String> = Vec::new();
    let mut push_kind = |k: &str| {
        if !update_kinds.iter().any(|x| x == k) {
            update_kinds.push(k.to_owned());
        }
    };

    let (stop_reason, reply_preview, thought_len, prompt_usage) = if let Some(prompt_text) =
        opts.prompt.as_deref()
    {
        let turn = proc.run_prompt(
            &session.session_id,
            &[ContentBlock::Text {
                text: prompt_text.to_owned(),
            }],
            timeout,
            |ev| match ev {
                AcpEvent::SessionUpdate { update, .. } => match update {
                    SessionUpdate::UserMessageChunk { .. } => push_kind("user_message_chunk"),
                    SessionUpdate::AgentMessageChunk { .. } => push_kind("agent_message_chunk"),
                    SessionUpdate::AgentThoughtChunk { .. } => push_kind("agent_thought_chunk"),
                    SessionUpdate::ToolCall { .. } => push_kind("tool_call"),
                    SessionUpdate::ToolCallUpdate { .. } => push_kind("tool_call_update"),
                    SessionUpdate::StateUpdate { .. } => push_kind("state_update"),
                    SessionUpdate::TerminalUpdate { .. } => push_kind("terminal_update"),
                    SessionUpdate::AsyncTaskUpdate { kind, .. } => push_kind(kind),
                    SessionUpdate::Plan { .. } => push_kind("plan"),
                    SessionUpdate::AvailableCommands { .. } => {
                        push_kind("available_commands_update")
                    }
                    SessionUpdate::UsageUpdate { .. } => push_kind("usage_update"),
                    SessionUpdate::SessionInfoUpdate { .. } => push_kind("session_info_update"),
                    SessionUpdate::Other { kind, .. } => push_kind(kind),
                },
                AcpEvent::PermissionRequested { .. } => push_kind("req:session/request_permission"),
                AcpEvent::FsReadTextFile { .. } => push_kind("req:fs/read_text_file"),
                AcpEvent::FsWriteTextFile { .. } => push_kind("req:fs/write_text_file"),
                AcpEvent::TerminalCreate { .. } => push_kind("req:terminal/create"),
                _ => {}
            },
        )?;
        let preview: String = turn.text.chars().take(500).collect();
        (
            Some(turn.stop_reason),
            Some(preview),
            turn.thought.len(),
            turn.usage,
        )
    } else {
        (None, None, 0, None)
    };

    let mediation = proc.metrics.clone();
    proc.shutdown();

    let mut full_cmd = vec![opts.command.clone()];
    full_cmd.extend(opts.args.iter().cloned());

    Ok(ProbeReport {
        command: full_cmd,
        initialize: init,
        session,
        observed_update_kinds: update_kinds,
        stop_reason,
        reply_preview,
        thought_len,
        prompt_usage,
        mediation,
    })
}
