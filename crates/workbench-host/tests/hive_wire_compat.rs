//! Differential tests live on the host so the wire crate never needs a desktop
//! dependency, even for tests. Placeholder keys exercise serialization only.
use anix_hive::hive_auth as auth;
use hive_wire::{enrollment, relay};
use serde::{Serialize, de::DeserializeOwned};

fn roundtrip<T: DeserializeOwned + Serialize>(json: &str) -> String {
    let decoded: T = serde_json::from_str(json).expect("decode fixture");
    serde_json::to_string(&decoded).expect("encode fixture")
}

#[test]
fn every_authenticated_desktop_frame_matches_byte_for_byte() {
    type HostFrame = relay::RelayFrame<
        auth::NodeCert,
        auth::RelayRegisterProof,
        auth::RelaySealedEnvelope,
        auth::EnrollRequest,
    >;
    for line in include_str!("../../hive-wire/tests/relay.jsonl").lines() {
        assert_eq!(roundtrip::<anix_hive::RelayFrame>(line), line);
        assert_eq!(roundtrip::<HostFrame>(line), line);
        assert_eq!(roundtrip::<relay::RelayFrame<auth::NodeCert>>(line), line);
    }
}

#[test]
fn enrollment_matches_hive_auth_byte_for_byte() {
    for ticket in [
        r#"{"v":1,"id":"t","a":"host:1","fp":"f","s":"cw","e":2}"#,
        r#"{"v":1,"id":"t","a":"","r":"wss://hub","n":"host","fp":"f","s":"cw","e":2}"#,
    ] {
        assert_eq!(roundtrip::<auth::EnrollmentTicket>(ticket), ticket);
        assert_eq!(roundtrip::<enrollment::EnrollmentTicket>(ticket), ticket);
    }
    let reply = r#"{"version":1,"kem_ct_b64":"aw","nonce_b64":"bg","ciphertext_b64":"Yw"}"#;
    assert_eq!(roundtrip::<auth::EnrollResponse>(reply), reply);
    assert_eq!(roundtrip::<enrollment::EnrollResponse>(reply), reply);
}
