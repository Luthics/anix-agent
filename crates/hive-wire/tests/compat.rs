//! Golden JSON captured from the field layouts of relay.rs, server.rs,
//! Android wire.rs/session.rs and ESP32 hive_relay.rs/tools.rs.
//! Keys and identifiers are placeholders, not cryptographic test vectors.
use hive_wire::{
    device::{NodeCapabilityAction, NodeDescribeSchema, ToolInvokeRequest, ToolInvokeResponse},
    egress::{EgressChatRequest, EgressChatResponse, EgressStreamChunk},
    enrollment::{EnrollPlaintext, EnrolledBundle, EnrollmentTicket},
    hitl::{HitlApprovalChallenge, HitlDecision, HitlPairingRegistration, HitlSignedReceipt},
    relay::{RelayFrame, RelayPeerInfo, RelayTunnelPayload},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, from_str, json, to_string, to_value};

fn golden<T: DeserializeOwned + Serialize>(json: &str) -> T {
    let item: T = from_str(json).expect("decode fixture");
    assert_eq!(to_string(&item).expect("encode fixture"), json);
    item
}

fn schema<T: DeserializeOwned + Serialize>(json: Value) -> T {
    let item: T = serde_json::from_value(json.clone()).expect("decode fixture");
    assert_eq!(to_value(&item).expect("encode fixture"), json);
    item
}

#[test]
fn all_frames_and_peer_defaults() {
    // Opaque certificates are JSON values here. The host tests additionally
    // compare signed field order using concrete hive-auth certificate types.
    for line in include_str!("relay.jsonl").lines() {
        schema::<RelayFrame>(from_str(line).expect("frame"));
        if !line.contains("\"cert\"") && !line.contains("\"sender_cert\"") {
            golden::<RelayFrame>(line);
        }
    }
    let minimal: RelayPeerInfo = from_str(r#"{"node_id":"esp"}"#).expect("peer");
    assert_eq!(
        to_string(&minimal).expect("defaults"),
        r#"{"node_id":"esp","direct_reachable":false,"capabilities":[],"labels":{},"taints":[],"os":"","arch":"","last_seen_sec":0,"session_epoch":0}"#
    );
    let register: RelayFrame =
        from_str(r#"{"type":"register_auth","proof":{"cert":{},"sig_b64":"cw"}}"#).expect("proof");
    assert_eq!(
        to_string(&register).expect("defaults"),
        r#"{"type":"register_auth","proof":{"cert":{},"sig_b64":"cw"},"direct_reachable":false,"capabilities":[],"labels":{},"taints":[],"os":"","arch":""}"#
    );
    for invalid in [
        r#"{"type":"register","node_id":"esp"}"#,
        r#"{"type":"deliver","from_node":"a","to_node":"b","envelope":{}}"#,
        r#"{"type":"reply","from_node":"a","to_node":"b","envelope":{}}"#,
        r#"{"kind":"challenge","nonce_b64":"n"}"#,
        r#"{"type":"sealed_tunnel","from_node":"a","to_node":"b","sealed":{}}"#,
        r#"{"type":"register_auth"}"#,
        r#"{"type":"directory","peers":[{}]}"#,
    ] {
        assert!(from_str::<RelayFrame>(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn every_tunnel_kind_and_android_request_defaults() {
    for fixture in [
        r#"{"kind":"http_request","req_id":"q","method":"POST","path_and_query":"/api/sessions?x=1","headers":[["x","1"],["x","2"]],"body_b64":"e30"}"#,
        r#"{"kind":"http_response","req_id":"q","status":201,"headers":[],"body_b64":""}"#,
        r#"{"kind":"ws_open","stream_id":"s","query":"since_seq=42"}"#,
        r#"{"kind":"ws_opened","stream_id":"s","ok":true}"#,
        r#"{"kind":"ws_opened","stream_id":"s","ok":false,"error":"denied"}"#,
        r#"{"kind":"ws_client_text","stream_id":"s","text":"{}"}"#,
        r#"{"kind":"ws_server_text","stream_id":"s","text":"hello"}"#,
        r#"{"kind":"ws_close","stream_id":"s"}"#,
        r#"{"kind":"trust_sync"}"#,
        r#"{"kind":"trust_sync","ring_updates":[{"epoch":1}],"crl":{"rev":2},"policy":{"rev":3}}"#,
    ] {
        golden::<RelayTunnelPayload>(fixture);
    }
    let ws: RelayTunnelPayload = from_str(r#"{"kind":"ws_open","stream_id":"s"}"#).expect("open");
    assert_eq!(
        to_string(&ws).expect("query"),
        r#"{"kind":"ws_open","stream_id":"s","query":""}"#
    );
    let http: RelayTunnelPayload =
        from_str(r#"{"kind":"http_request","req_id":"q","method":"GET","path_and_query":"/"}"#)
            .expect("get");
    assert_eq!(
        to_string(&http).expect("headers"),
        r#"{"kind":"http_request","req_id":"q","method":"GET","path_and_query":"/","headers":[],"body_b64":""}"#
    );
    assert!(from_str::<RelayTunnelPayload>(r#"{"type":"ws_close","stream_id":"s"}"#).is_err());
}

#[test]
fn compact_ticket_and_join_payloads() {
    golden::<EnrollmentTicket>(
        r#"{"v":1,"id":"t","a":"","r":"wss://hub","n":"admin","fp":"fp","s":"cw","e":99}"#,
    );
    golden::<EnrollmentTicket>(r#"{"v":1,"id":"t","a":"seed:1","fp":"fp","s":"cw","e":99}"#);
    golden::<EnrollPlaintext>(
        r#"{"node_id":"phone","sign_pk_b64":"cw","kem_pk_b64":"aw","pop_sig_b64":"cA"}"#,
    );
    golden::<EnrolledBundle>(r#"{"trust_chain":{},"node_cert":{},"crl":{}}"#);
    golden::<EnrolledBundle>(r#"{"trust_chain":{},"node_cert":{},"crl":{},"policy":{}}"#);
}

#[test]
fn web_defaults_and_flat_safety_metadata() {
    let node: NodeDescribeSchema = from_str(r#"{"actions":[{"name":"read"}]}"#).expect("minimal");
    assert_eq!(
        to_string(&node).expect("schema"),
        r#"{"schema_version":1,"node_id":"","kind":"iot","runtime":"","os":"","arch":"","supports_chat":true,"supports_tool_direct":null,"labels":{},"capabilities":[],"actions":[{"name":"read","kind":"action","description":"","parameters":null}]}"#
    );
    assert_eq!(node.actions[0].auto_query, None);
    golden::<NodeCapabilityAction>(
        r#"{"name":"clipboard_read","kind":"query","description":"read","parameters":{},"ui":{"widget":"text","auto_refresh_ms":500,"confirm":true,"icon":"clip"},"sensitivity":"high","side_effect":false,"requires_presence":true,"auto_query":false,"background_allowed":false,"approval":"prompt_owner"}"#,
    );
}

#[test]
fn android_and_esp32_describe_keep_device_specific_fields() {
    let android = schema::<NodeDescribeSchema>(json!({
        "schema_version":1,"node_id":"phone","kind":"device","runtime":"anix-android",
        "os":"android","arch":"aarch64","supports_chat":true,"supports_tool_direct":true,
        "supports_history":true,"supports_set_model":false,"model":"m","dialect":"openai-compat",
        "labels":{},"capabilities":["tool.phone"],"actions":[{
            "name":"reset_session","kind":"control","description":"Reset session",
            "parameters":{"type":"object","properties":{},"additionalProperties":false},
            "ui":{"confirm":true},"safety":{"sensitivity":"low","side_effect":true,
            "requires_presence":false,"auto_query":false,"background_allowed":true,
            "approval":"allow","backend":"framework"}
        }]
    }));
    assert_eq!(
        android.actions[0]
            .safety
            .as_ref()
            .expect("safety")
            .auto_query,
        Some(false)
    );
    schema::<NodeDescribeSchema>(json!({
        "schema_version":1,"node_id":"esp","kind":"iot","runtime":"anix-esp32-hive",
        "os":"espidf","arch":"xtensa","model":"m","dialect":"openai-compat",
        "supports_chat":true,"supports_tool_direct":true,"supports_history":true,"supports_set_model":true,
        "labels":{"board":"s3"},"capabilities":["esp32s3","rgb_led","gpio","device_info"],
        "actions":[{"name":"device_info","kind":"query","description":"Telemetry",
        "parameters":{"type":"object","properties":{},"additionalProperties":false},
        "ui":{"auto_refresh_ms":5000}},{"name":"rgb_led","kind":"action","description":"RGB",
        "parameters":{"required":["r","g","b"]},"ui":{"widget":"rgb_sliders"}}]
    }));
}

#[test]
fn direct_tool_and_web_gateway_replies() {
    golden::<ToolInvokeRequest>(r#"{"args":{"pin":1},"tool":"gpio_read"}"#);
    schema::<ToolInvokeRequest>(json!({"tool":"reset_session","args":{},"timeout_sec":15}));
    let empty: ToolInvokeRequest = from_str(r#"{"tool":"device_info"}"#).expect("no args");
    assert!(empty.args.is_null());
    assert_eq!(empty.timeout_sec, None);
    golden::<ToolInvokeResponse>(
        r#"{"exit_code":0,"latency_ms":12,"ok":true,"raw":"hello","result":null}"#,
    );
    golden::<ToolInvokeResponse>(
        r#"{"exit_code":0,"latency_ms":1,"ok":true,"raw":"{}","result":{}}"#,
    );
    golden::<ToolInvokeResponse>(r#"{"error":"denied","ok":false}"#);
    schema::<ToolInvokeResponse>(json!({"ok":true,"session_namespace":"peer","wal_cleared":true}));
    schema::<ToolInvokeResponse>(json!({"pin":1,"level":0}));
    schema::<ToolInvokeResponse>(
        json!({"ok":true,"model":"m","dialect":"anthropic","persisted":true}),
    );
}

#[test]
fn egress_incremental_turns_owner_and_coalesced_deltas() {
    golden::<EgressChatRequest>(
        r#"{"session_id":"s","input":{"kind":"user","text":"hi"},"stream":false}"#,
    );
    golden::<EgressChatRequest>(
        r#"{"session_id":"s","input":{"kind":"tool_output","call_id":"1","output":{"level":1}},"stream":true,"model":"m","owner_node":"a"}"#,
    );
    golden::<EgressChatResponse>(r#"{"session_id":"s","owner_node":"a","output":"hi"}"#);
    golden::<EgressStreamChunk>(r#"{"session_id":"s","owner_node":"a","delta":"hi","done":false}"#);
    golden::<EgressStreamChunk>(
        r#"{"session_id":"s","owner_node":"a","delta":"","done":true,"error":"cancelled"}"#,
    );
}

#[test]
fn hitl_v1_closed_decision_set_and_transcript_vector() {
    let nonce = [0x31; 32];
    let digest = [0x32; 32];
    let challenge = schema::<HitlApprovalChallenge>(json!({
        "cluster_fp":"c","host_node_id":"雪","approval_id":"a\u{0}b",
        "raw_payload":"echo","challenge_nonce":nonce,"raw_payload_sha256":digest,
        "expires_at":0x01020304
    }));
    let expected = b"anix-hitl-v1\0\0\0\0\0\0\0\0\x01c\0\0\0\0\0\0\0\x03\xe9\x9b\xaa\0\0\0\0\0\0\0\x03a\0b1111111111111111111111111111111122222222222222222222222222222222\x01\0\0\0\0\x01\x02\x03\x04";
    assert_eq!(
        challenge.signing_transcript(HitlDecision::AllowOnce),
        expected
    );
    let mut deny = *expected;
    deny[expected.len() - 9] = 0;
    assert_eq!(challenge.signing_transcript(HitlDecision::Deny), deny);
    golden::<HitlPairingRegistration>(r#"{"public_key_sec1":[4,1,2]}"#);
    for decision in ["allow_once", "deny"] {
        let mut receipt = json!({"approval_id":"a","challenge_nonce":nonce,"raw_payload_sha256":digest,
            "decision":decision,"signer_key_id":digest,"signature_der":[48,2]});
        schema::<HitlSignedReceipt>(receipt.clone());
        receipt["always"] = json!(true);
        assert!(serde_json::from_value::<HitlSignedReceipt>(receipt).is_err());
    }
    for invalid in [
        "allow",
        "*",
        "allow_always_session",
        "allow_always_persistent",
        "edit",
        "abort",
    ] {
        assert!(serde_json::from_value::<HitlDecision>(json!(invalid)).is_err());
    }
    let mut malformed = to_value(&challenge).expect("json");
    malformed["challenge_nonce"] = json!([0, 1]);
    assert!(serde_json::from_value::<HitlApprovalChallenge>(malformed).is_err());
}
