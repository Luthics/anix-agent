#![no_std]

//! Pure `#![no_std]` Sans-I/O routing, capability matching, loop prevention, and pheromone
//! failover engine for `anix-hive`.

extern crate alloc;

pub mod endpoint;
pub mod envelope;
pub mod headers;
pub mod peer;
pub mod router;

pub use endpoint::Endpoint;
pub use envelope::{
    MAX_EXTRA_HEADER_KEY_BYTES, MAX_EXTRA_HEADER_VAL_BYTES, MAX_EXTRA_HEADERS, MaildirEnvelope,
    MaildirHeaders, MediaAttachment, format_x_header_name, normalize_x_header_key,
};
pub use headers::{
    DEFAULT_HOP_LIMIT, KEY_ATTEMPT, KEY_BUDGET, KEY_EXCLUDE, KEY_HOP_LIMIT, KEY_ROUTE_PATH, KEY_TO,
    KEY_TRACE_ID, LogicalTarget, MAX_HOP_LIMIT, RoutingMeta, TargetError,
};
pub use peer::{MatchKind, PeerCard};
pub use router::{
    HiveRouter, PeerRuntimeState, RankedCandidate, ReplyAction, RouteAction, RouterConfig,
};

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::{
        string::{String, ToString},
        vec,
    };

    use super::*;

    fn mk_peer(id: &str, caps: &[&str], cost: u8) -> PeerCard {
        PeerCard {
            id: id.into(),
            endpoint: Endpoint::from(alloc::format!("maildir:///tmp/{id}")),
            capabilities: caps.iter().map(|s| (*s).into()).collect(),
            is_relay: false,
            cost_tier: cost,
            max_concurrency: 4,
            timeout_ms: 5_000,
            enabled: true,
        }
    }

    fn mk_req(id: &str, to: &str, hop_limit: u8, path: Option<&str>) -> MaildirEnvelope {
        let mut headers = MaildirHeaders {
            message_id: Some(id.into()),
            reply_to: Some("/tmp/caller-reply".into()),
            from: Some("caller".into()),
            ..Default::default()
        };
        headers.extra.insert(KEY_TO.into(), to.into());
        headers
            .extra
            .insert(KEY_HOP_LIMIT.into(), hop_limit.to_string());
        if let Some(p) = path {
            headers.extra.insert(KEY_ROUTE_PATH.into(), p.into());
        }
        MaildirEnvelope {
            headers,
            body: "audit diff".into(),
        }
    }

    #[test]
    fn exact_capability_beats_wildcard_and_pheromone_failover_switches_preference() {
        let mut router = HiveRouter::new("gw-1", RouterConfig::default());
        router.register_peer(mk_peer("exact-bad", &["rust.audit"], 1));
        router.register_peer(mk_peer("wild-good", &["rust.*"], 1));

        let req = mk_req("m1", "cap://rust.audit", 4, None);
        let action = router.route_inbound(req, "hop-1".into(), "/tmp/gw-reply", 100);
        let RouteAction::Forward {
            peer_id, envelope, ..
        } = action
        else {
            panic!("expected forward");
        };
        assert_eq!(peer_id, "exact-bad");
        assert_eq!(
            envelope
                .headers
                .extra
                .get(KEY_HOP_LIMIT)
                .map(String::as_str),
            Some("3")
        );
        assert_eq!(
            envelope
                .headers
                .extra
                .get(KEY_ROUTE_PATH)
                .map(String::as_str),
            Some("gw-1")
        );

        // Exact peer fails -> router decays its pheromone and reroutes to wildcard peer.
        let fail_reply = MaildirEnvelope {
            headers: MaildirHeaders {
                in_reply_to: Some("hop-1".into()),
                exit_code: Some(1),
                ..Default::default()
            },
            body: "boom".into(),
        };
        let reroute = router.handle_reply(fail_reply, "hop-2".into(), "/tmp/gw-reply", 300);
        let ReplyAction::Reroute {
            failed_peer_id,
            next_peer_id,
            envelope: env2,
            ..
        } = reroute
        else {
            panic!("expected reroute");
        };
        assert_eq!(failed_peer_id, "exact-bad");
        assert_eq!(next_peer_id, "wild-good");
        assert_eq!(
            env2.headers.extra.get(KEY_ATTEMPT).map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env2.headers.extra.get(KEY_EXCLUDE).map(String::as_str),
            Some("exact-bad")
        );

        // Wildcard peer succeeds -> completes original caller request and boosts pheromone.
        let ok_reply = MaildirEnvelope {
            headers: MaildirHeaders {
                in_reply_to: Some("hop-2".into()),
                exit_code: Some(0),
                ..Default::default()
            },
            body: "all clear".into(),
        };
        let done = router.handle_reply(ok_reply, "hop-3".into(), "/tmp/gw-reply", 500);
        assert_eq!(
            done,
            ReplyAction::Complete {
                peer_id: "wild-good".into(),
                reply_to: Some("/tmp/caller-reply".into()),
                in_reply_to: "m1".into(),
                exit_code: 0,
                body: "all clear".into(),
            }
        );
        assert!(
            router.pheromone("wild-good", "rust.audit")
                > router.pheromone("exact-bad", "rust.audit")
        );
    }

    #[test]
    fn loop_detection_and_hop_limit_guardrails() {
        let mut router = HiveRouter::new("gw-1", RouterConfig::default());
        router.register_peer(mk_peer("worker-a", &["rust.audit"], 1));

        let looped = mk_req("m-loop", "cap://rust.audit", 3, Some("gw-0,gw-1"));
        assert!(matches!(
            router.route_inbound(looped, "hop-loop".into(), "/tmp/gw-reply", 10),
            RouteAction::Reject { exit_code: 69, .. }
        ));

        let expired_ttl = mk_req("m-ttl", "cap://rust.audit", 0, None);
        assert!(matches!(
            router.route_inbound(expired_ttl, "hop-ttl".into(), "/tmp/gw-reply", 10),
            RouteAction::Reject { exit_code: 69, .. }
        ));
    }

    #[test]
    fn timeout_triggers_automatic_reroute() {
        let mut router = HiveRouter::new("gw-1", RouterConfig::default());
        router.register_peer(mk_peer("p1", &["code.review"], 1));
        router.register_peer(mk_peer("p2", &["code.review"], 2));

        let req = mk_req("m-to", "cap://code.review", 3, None);
        let RouteAction::Forward { peer_id, .. } =
            router.route_inbound(req, "hop-a".into(), "/tmp/gw-reply", 1_000)
        else {
            panic!("expected forward");
        };
        assert_eq!(peer_id, "p1");

        // Before deadline: nothing expires.
        assert!(
            router
                .expire_timeouts(5_999, || "hop-b".into(), "/tmp/gw-reply")
                .is_empty()
        );

        // At deadline (1000 + 5000 = 6000): p1 expires and auto-reroutes to p2.
        let mut seq = vec!["hop-b".to_string()].into_iter();
        let actions = router.expire_timeouts(6_000, || seq.next().unwrap(), "/tmp/gw-reply");
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            ReplyAction::Reroute {
                failed_peer_id,
                next_peer_id,
                ..
            } if failed_peer_id == "p1" && next_peer_id == "p2"
        ));
    }
}
