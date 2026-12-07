//! Offline Sans-I/O protocol tests for `acp-codec`.

use acp_codec::{
    AcpClient, AcpEvent, ClientCapabilities, ClientInfo, ContentBlock, DEFAULT_PROTOCOL_VERSION,
    FsCapabilities, PermissionOption, PermissionOutcome, RpcId, SessionUpdate,
};
use serde_json::{Value, json};

#[test]
fn round_trips_full_acp_lifecycle_under_tiny_byte_chunks() {
    let mut client = AcpClient::new();
    let (init_id, init_line) = client
        .encode_initialize(
            DEFAULT_PROTOCOL_VERSION,
            ClientCapabilities {
                fs: FsCapabilities {
                    read_text_file: true,
                    write_text_file: true,
                },
                terminal: true,
            },
            Some(ClientInfo {
                name: "anix-acp".into(),
                version: "0.0.1".into(),
            }),
        )
        .expect("encode init");
    let init_json: Value = serde_json::from_str(init_line.trim()).expect("valid json");
    assert_eq!(init_json["method"], "initialize");
    assert_eq!(init_json["params"]["protocolVersion"], 1);
    assert_eq!(
        init_json["params"]["clientCapabilities"]["fs"]["writeTextFile"],
        true
    );

    let (sess_id, sess_line) = client
        .encode_session_new("/tmp/proj", &[])
        .expect("encode session/new");
    let sess_json: Value = serde_json::from_str(sess_line.trim()).expect("valid json");
    assert_eq!(sess_json["method"], "session/new");

    let (prompt_id, prompt_line) = client
        .encode_session_prompt(
            "sess_1",
            &[ContentBlock::Text {
                text: "检查 README".into(),
            }],
        )
        .expect("encode prompt");
    assert!(prompt_line.ends_with('\n'));

    let server_stream = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{\"loadSession\":true}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"sess_1\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"sess_1\",\"update\":{\"sessionUpdate\":\"agent_thought_chunk\",\"content\":{\"type\":\"text\",\"text\":\"思考中🧠\"}}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"sess_1\",\"update\":{\"sessionUpdate\":\"tool_call\",\"toolCallId\":\"tc_1\",\"title\":\"Read README.md\",\"kind\":\"read\",\"status\":\"pending\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":\"perm-7\",\"method\":\"session/request_permission\",\"params\":{\"sessionId\":\"sess_1\",\"toolCall\":{\"toolCallId\":\"tc_1\"},\"options\":[{\"optionId\":\"allow-once\",\"name\":\"Allow once\",\"kind\":\"allow_once\"}]}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"fs/read_text_file\",\"params\":{\"sessionId\":\"sess_1\",\"path\":\"README.md\",\"line\":1,\"limit\":20}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"sess_1\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"你好，完成！\"}}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"sess_1\",\"update\":{\"sessionUpdate\":\"usage_update\",\"used\":1200,\"size\":200000}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"stopReason\":\"end_turn\"}}\n"
    );

    let mut events = Vec::new();
    for chunk in server_stream.as_bytes().chunks(5) {
        client.feed_bytes(chunk, &mut events);
    }
    client.finish(&mut events);

    assert_eq!(events.len(), 9);
    assert!(matches!(
        &events[0],
        AcpEvent::Initialized { id, protocol_version: Some(1), .. } if id == &init_id
    ));
    assert!(matches!(
        &events[1],
        AcpEvent::SessionCreated { id, session_id, .. } if id == &sess_id && session_id == "sess_1"
    ));
    assert_eq!(
        events[2],
        AcpEvent::SessionUpdate {
            session_id: "sess_1".into(),
            update: SessionUpdate::AgentThoughtChunk {
                text: "思考中🧠".into()
            },
        }
    );
    assert!(matches!(
        &events[3],
        AcpEvent::SessionUpdate {
            update: SessionUpdate::ToolCall { tool_call_id, kind: Some(k), .. },
            ..
        } if tool_call_id == "tc_1" && k == "read"
    ));
    assert!(matches!(
        &events[4],
        AcpEvent::PermissionRequested { id: RpcId::Str(s), request }
            if s == "perm-7" && request.options == vec![PermissionOption {
                option_id: "allow-once".into(),
                name: "Allow once".into(),
                kind: "allow_once".into(),
            }]
    ));
    assert!(matches!(
        &events[5],
        AcpEvent::FsReadTextFile { id: RpcId::Num(99), path, line: Some(1), limit: Some(20), .. }
            if path == "README.md"
    ));
    assert_eq!(
        events[6],
        AcpEvent::SessionUpdate {
            session_id: "sess_1".into(),
            update: SessionUpdate::AgentMessageChunk {
                text: "你好，完成！".into()
            },
        }
    );
    assert!(matches!(
        &events[7],
        AcpEvent::SessionUpdate {
            update: SessionUpdate::UsageUpdate {
                used: Some(1200),
                size: Some(200000),
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        &events[8],
        AcpEvent::PromptDone { id, stop_reason, .. } if id == &prompt_id && stop_reason == "end_turn"
    ));

    let resp_line = client
        .encode_permission_response(
            &RpcId::Str("perm-7".into()),
            &PermissionOutcome::Selected {
                option_id: "allow-once".into(),
            },
        )
        .expect("encode perm response");
    let resp_json: Value = serde_json::from_str(resp_line.trim()).expect("valid json");
    assert_eq!(
        resp_json,
        json!({
            "jsonrpc": "2.0",
            "id": "perm-7",
            "result": {
                "outcome": {
                    "outcome": "selected",
                    "optionId": "allow-once"
                }
            }
        })
    );
}

#[test]
fn parses_observed_agy_acp_session_info_and_usage_fields() {
    let mut client = AcpClient::new();
    let (_init_id, _) = client
        .encode_initialize(
            DEFAULT_PROTOCOL_VERSION,
            ClientCapabilities::default(),
            None,
        )
        .expect("init");
    let (_sess_id, _) = client.encode_session_new("/tmp/proj", &[]).expect("new");
    let (prompt_id, _) = client
        .encode_session_prompt("s1", &[ContentBlock::Text { text: "hi".into() }])
        .expect("prompt");

    let stream = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{\"loadSession\":true,\"promptCapabilities\":{\"image\":true,\"embeddedContext\":true}},\"agentInfo\":{\"name\":\"Antigravity ACP Server\",\"version\":\"1.5.25\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"s1\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s1\",\"update\":{\"sessionUpdate\":\"available_commands_update\",\"availableCommands\":[{\"name\":\"compact\",\"description\":\"Compact\"},{\"name\":\"plan\",\"description\":\"Plan\"}]}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s1\",\"update\":{\"sessionUpdate\":\"session_info_update\",\"title\":\"Read Cargo.toml\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":\"1\",\"method\":\"session/request_permission\",\"params\":{\"sessionId\":\"s1\",\"toolCall\":{\"toolCallId\":\"c1\",\"kind\":\"execute\",\"title\":\"echo hi\"},\"options\":[{\"optionId\":\"allow\",\"name\":\"Allow\",\"kind\":\"allow_once\"},{\"optionId\":\"deny\",\"name\":\"Deny\",\"kind\":\"reject_once\"}]}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"stopReason\":\"end_turn\",\"usage\":{\"inputTokens\":16821,\"outputTokens\":223,\"cachedReadTokens\":11668,\"thoughtTokens\":134,\"totalTokens\":28712}}}\n"
    );

    let mut events = Vec::new();
    client.feed_bytes(stream.as_bytes(), &mut events);
    client.finish(&mut events);

    assert_eq!(events.len(), 6);
    assert!(matches!(
        &events[2],
        AcpEvent::SessionUpdate {
            update: SessionUpdate::AvailableCommands { commands, .. },
            ..
        } if commands == &vec!["compact".to_owned(), "plan".to_owned()]
    ));
    assert!(matches!(
        &events[3],
        AcpEvent::SessionUpdate {
            update: SessionUpdate::SessionInfoUpdate { title: Some(t), .. },
            ..
        } if t == "Read Cargo.toml"
    ));
    assert!(matches!(
        &events[4],
        AcpEvent::PermissionRequested { id: RpcId::Str(id), request }
            if id == "1" && request.options.len() == 2
    ));
    assert!(matches!(
        &events[5],
        AcpEvent::PromptDone { id, stop_reason, usage: Some(u), .. }
            if id == &prompt_id && stop_reason == "end_turn" && u["totalTokens"] == 28712
    ));
}
