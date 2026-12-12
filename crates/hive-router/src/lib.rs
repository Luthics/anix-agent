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
    DEFAULT_HOP_LIMIT, KEY_ATTEMPT, KEY_BUDGET, KEY_CANCEL_TARGET, KEY_EXCLUDE, KEY_HOP_LIMIT,
    KEY_IDEMPOTENCY_KEY, KEY_MSG_KIND, KEY_ROUTE_PATH, KEY_TO, KEY_TRACE_ID, LogicalTarget,
    MAX_HOP_LIMIT, MessageKind, RoutingMeta, TargetError,
};
pub use peer::{MatchKind, PeerCard};
pub use router::{
    CancelAction, HiveRouter, PeerRuntimeState, RankedCandidate, ReplyAction, RouteAction,
    RouterConfig,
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
            labels: alloc::collections::BTreeMap::new(),
            taints: alloc::vec::Vec::new(),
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
                trace_id: None,
                exit_code: 0,
                body: "all clear".into(),
                failed_envelope: None,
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

    #[test]
    fn label_selectors_and_taint_tolerations_govern_scheduling() {
        let mut router = HiveRouter::new("gw-sched", RouterConfig::default());

        let mut mac = mk_peer("mac-node", &["rust.build"], 1);
        mac.labels.insert("os".into(), "macos".into());
        mac.labels.insert("gpu".into(), "m3".into());

        let mut linux_prod = mk_peer("linux-prod", &["rust.build"], 0);
        linux_prod.labels.insert("os".into(), "linux".into());
        linux_prod.taints.push("prod:NoSchedule".into());

        router.register_peer(mac);
        router.register_peer(linux_prod);

        // Without toleration, tainted `linux-prod` is skipped even though cost_tier=0.
        let req1 = mk_req("m1", "cap://rust.build", 4, None);
        let RouteAction::Forward { peer_id, .. } =
            router.route_inbound(req1, "h1".into(), "/tmp/r", 10)
        else {
            panic!("expected forward to mac-node");
        };
        assert_eq!(peer_id, "mac-node");

        // Label selector `os=linux` without toleration finds no candidate.
        let req2 = mk_req("m2", "cap://rust.build?os=linux", 4, None);
        assert!(matches!(
            router.route_inbound(req2, "h2".into(), "/tmp/r", 20),
            RouteAction::Reject { .. }
        ));

        // Explicit toleration lands on `linux-prod`.
        let req3 = mk_req(
            "m3",
            "cap://rust.build?os=linux&tolerate=prod:NoSchedule",
            4,
            None,
        );
        let RouteAction::Forward { peer_id, .. } =
            router.route_inbound(req3, "h3".into(), "/tmp/r", 30)
        else {
            panic!("expected forward to linux-prod");
        };
        assert_eq!(peer_id, "linux-prod");
    }

    #[test]
    fn progress_extends_lease_and_cancel_clears_inflight() {
        let mut r = HiveRouter::new("gw", RouterConfig::default());
        r.register_peer(mk_peer("worker-a", &["work.long"], 1));

        let mut req = mk_req("orig-1", "cap://work.long", 4, None);
        req.headers
            .extra
            .insert(KEY_TRACE_ID.into(), "tr-123".into());
        req.headers
            .extra
            .insert(KEY_IDEMPOTENCY_KEY.into(), "idem-abc".into());

        let RouteAction::Forward { hop_message_id, .. } =
            r.route_inbound(req, "hop-1".into(), "/tmp/rep", 1_000)
        else {
            panic!("expected forward");
        };
        assert_eq!(r.inflight_count(), 1);

        // Progress at t=4500 extends deadline from 6000 -> 9500 (timeout_ms=5000).
        let mut prog_hdrs = MaildirHeaders {
            in_reply_to: Some(hop_message_id.clone()),
            ..Default::default()
        };
        prog_hdrs
            .extra
            .insert(KEY_MSG_KIND.into(), MessageKind::Progress.as_str().into());
        let prog = MaildirEnvelope {
            headers: prog_hdrs,
            body: "step 1/3 done".into(),
        };
        match r.handle_reply(prog, "unused".into(), "/tmp/rep", 4_500) {
            ReplyAction::Progress {
                peer_id,
                in_reply_to,
                trace_id,
                body,
                ..
            } => {
                assert_eq!(peer_id, "worker-a");
                assert_eq!(in_reply_to, "orig-1");
                assert_eq!(trace_id.as_deref(), Some("tr-123"));
                assert_eq!(body, "step 1/3 done");
            }
            other => panic!("expected progress, got {other:?}"),
        }
        assert_eq!(r.inflight_count(), 1);
        // At t=7000 (past original 6000 deadline), hop is STILL alive thanks to progress renewal!
        assert!(
            r.expire_timeouts(7_000, || "h-exp".into(), "/tmp/rep")
                .is_empty()
        );

        // Upstream cancel clears inflight and emits a Cancel control envelope.
        let cancel = r
            .cancel_inflight("orig-1", "cancel-1".into())
            .expect("expected cancel action");
        assert_eq!(cancel.peer_id, "worker-a");
        assert_eq!(cancel.hop_message_id, hop_message_id);
        assert_eq!(
            MessageKind::from_headers(&cancel.cancel_envelope.headers),
            MessageKind::Cancel
        );
        assert_eq!(r.inflight_count(), 0);
    }

    #[test]
    fn hitl_is_node_pinned_with_an_independent_capability_and_no_failover() {
        let target = LogicalTarget::parse("CAP://HITL.Phone-1?os=android").expect("valid target");
        assert_eq!(target.pinned_node(), Some("phone-1"));
        assert_eq!(target.pheromone_key(), "hitl.phone-1");
        for prefix in ["notify", "tool", "exec", "describe", "ping", "spawn"] {
            let other =
                LogicalTarget::parse(&alloc::format!("cap://{prefix}.phone-1")).expect("target");
            assert_eq!(target.pinned_node(), other.pinned_node());
            assert_ne!(target.pheromone_key(), other.pheromone_key());
        }
        for uri in [
            "cap://hitl",
            "cap://hitl.?os=android",
            "cap://hitlist.phone-1",
            "swarm://hitl.phone-1",
        ] {
            assert_eq!(
                LogicalTarget::parse(uri).expect("target").pinned_node(),
                None
            );
        }

        let mut router = HiveRouter::new("host", RouterConfig::default());
        let mut phone = mk_peer("Phone-1", &["notify.phone-1"], 9);
        phone.labels.insert("os".into(), "android".into());
        router.register_peer(phone);
        router.register_peer(mk_peer("impostor", &["hitl.phone-1", "hitl.*", "*"], 0));
        let mut relay = mk_peer("relay", &[], 0);
        relay.is_relay = true;
        router.register_peer(relay);
        let req = mk_req("approval", &target.to_uri(), 4, None);
        let meta = RoutingMeta::from_headers(&req.headers).expect("routing metadata");
        assert!(
            router
                .rank_candidates(&target, &meta, &["phone-1".into()])
                .is_empty()
        );
        let mismatched = LogicalTarget::parse("cap://hitl.phone-1?os=ios").expect("target");
        assert!(router.rank_candidates(&mismatched, &meta, &[]).is_empty());
        let RouteAction::Forward {
            peer_id,
            hop_message_id,
            envelope,
            ..
        } = router.route_inbound(req, "hop".into(), "/tmp/reply", 100)
        else {
            panic!("expected phone")
        };
        assert_eq!(peer_id, "Phone-1");
        assert_eq!(envelope.headers.extra[KEY_TO], target.to_uri());
        let denied = MaildirEnvelope {
            headers: MaildirHeaders {
                in_reply_to: Some(hop_message_id),
                exit_code: Some(77),
                ..Default::default()
            },
            body: "denied".into(),
        };
        assert!(matches!(
            router.handle_reply(denied, "retry".into(), "/tmp/reply", 200),
            ReplyAction::Complete { exit_code: 77, .. }
        ));
    }

    #[test]
    fn node_pinned_targets_never_detour_or_poison_pheromone_on_app_exit() {
        assert_eq!(
            LogicalTarget::parse("peer://luthics-yii")
                .unwrap()
                .pinned_node(),
            Some("luthics-yii")
        );
        assert_eq!(
            LogicalTarget::parse("cap://exec.luthics-yii")
                .unwrap()
                .pinned_node(),
            Some("luthics-yii")
        );
        assert_eq!(
            LogicalTarget::parse("cap://tool.esp32-s3?os=espidf")
                .unwrap()
                .pinned_node(),
            Some("esp32-s3")
        );
        assert_eq!(
            LogicalTarget::parse("cap://spawn.win-1")
                .unwrap()
                .pinned_node(),
            Some("win-1")
        );
        assert_eq!(
            LogicalTarget::parse("cap://spawn.agent")
                .unwrap()
                .pinned_node(),
            None
        );
        assert_eq!(
            LogicalTarget::parse("cap://rust.audit")
                .unwrap()
                .pinned_node(),
            None
        );

        let mut r = HiveRouter::new("mac-host", RouterConfig::default());
        r.register_peer(mk_peer("luthics-yii", &["ping.luthics-yii"], 1));
        let mut relay = mk_peer("vm-relay", &[], 1);
        relay.is_relay = true;
        r.register_peer(relay);

        // Even when `luthics-yii` only advertised `ping.luthics-yii`, node-pinned `cap://exec.luthics-yii`
        // resolves deterministically to `luthics-yii` and never to `vm-relay`.
        let req = mk_req("m-exec-1", "cap://exec.luthics-yii", 4, None);
        let RouteAction::Forward {
            peer_id,
            hop_message_id,
            ..
        } = r.route_inbound(req, "hop-exec-1".into(), "/tmp/rep", 1_000)
        else {
            panic!("expected forward to luthics-yii");
        };
        assert_eq!(peer_id, "luthics-yii");

        let ph_before = r.pheromone("luthics-yii", "exec.luthics-yii");

        // Remote shell command exits with code 1 -> MUST complete directly (no reroute to vm-relay!),
        // MUST NOT poison pheromone, MUST NOT increment transport failures, and MUST NOT emit DLQ.
        let app_err_reply = MaildirEnvelope {
            headers: MaildirHeaders {
                in_reply_to: Some(hop_message_id),
                exit_code: Some(1),
                ..Default::default()
            },
            body: r#"{"ok":false,"exit_code":1}"#.into(),
        };
        let action = r.handle_reply(app_err_reply, "hop-unused".into(), "/tmp/rep", 1_200);
        assert_eq!(
            action,
            ReplyAction::Complete {
                peer_id: "luthics-yii".into(),
                reply_to: Some("/tmp/caller-reply".into()),
                in_reply_to: "m-exec-1".into(),
                trace_id: None,
                exit_code: 1,
                body: r#"{"ok":false,"exit_code":1}"#.into(),
                failed_envelope: None,
            }
        );
        assert_eq!(r.pheromone("luthics-yii", "exec.luthics-yii"), ph_before);
        let st = r
            .peer_states()
            .into_iter()
            .find(|p| p.card.id == "luthics-yii")
            .unwrap();
        assert_eq!(st.failures, 0);

        // Even on a hard transport delivery error (`69`), MUST NOT detour to `vm-relay` because
        // `luthics-yii` is a known direct peer!
        let req2 = mk_req("m-exec-2", "cap://exec.luthics-yii", 4, None);
        let RouteAction::Forward {
            hop_message_id: hop2,
            ..
        } = r.route_inbound(req2, "hop-exec-2".into(), "/tmp/rep", 2_000)
        else {
            panic!("expected forward");
        };
        let err_action = r.report_delivery_error(
            &hop2,
            "connection refused",
            "hop-unused-2".into(),
            "/tmp/rep",
            2_100,
        );
        assert!(matches!(
            err_action,
            ReplyAction::Complete {
                peer_id,
                exit_code: 69,
                failed_envelope: Some(_),
                ..
            } if peer_id == "luthics-yii"
        ));
    }
}
