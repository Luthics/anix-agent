//! Pure Sans-I/O adaptive pheromone pathfinding, loop prevention, and failover router.

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec::Vec,
};

use serde::{Deserialize, Serialize};

use crate::endpoint::Endpoint;
use crate::envelope::{MaildirEnvelope, MaildirHeaders};
use crate::headers::{KEY_CANCEL_TARGET, KEY_MSG_KIND, LogicalTarget, MessageKind, RoutingMeta};
use crate::peer::{MatchKind, PeerCard};

const INITIAL_PHEROMONE: f64 = 0.50;
const MIN_PHEROMONE: f64 = 0.05;
const MAX_PHEROMONE: f64 = 1.00;
const REINFORCE_ALPHA: f64 = 0.25;
const DECAY_FACTOR: f64 = 0.45;
const LATENCY_EWMA_ALPHA: f64 = 0.30;

/// Router tuning knobs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouterConfig {
    /// Max failover attempts per inbound request before returning failure to caller.
    pub max_attempts: u8,
    /// Fallback per-attempt timeout if a peer card sets `0`.
    pub default_timeout_ms: u64,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            default_timeout_ms: 60_000,
        }
    }
}

/// Runtime telemetry tracked per registered peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerRuntimeState {
    pub card: PeerCard,
    pub inflight: u32,
    pub ewma_latency_ms: f64,
    pub successes: u64,
    pub failures: u64,
    pub last_failure_ms: Option<u64>,
}

/// Ranked candidate produced by pathfinding dry-run or live selection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedCandidate {
    pub peer_id: String,
    pub endpoint: Endpoint,
    pub match_kind: MatchKind,
    pub pheromone: f64,
    pub inflight: u32,
    pub ewma_latency_ms: f64,
    pub cost_tier: u8,
    pub score: f64,
}

/// Side-effect returned when routing a newly arrived inbound message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteAction {
    /// Target resolved to this gateway node itself (e.g. `peer://<self>` or `cap://ping.<self>`).
    LocalSelf {
        target: LogicalTarget,
        reply_to: Option<String>,
        in_reply_to: String,
        body: String,
    },
    /// Deliver the rewritten envelope to the selected next-hop peer.
    Forward {
        peer_id: String,
        endpoint: Endpoint,
        hop_message_id: String,
        envelope: Box<MaildirEnvelope>,
        timeout_ms: u64,
    },
    /// Reject the message (bad header, loop detected, TTL expired, or no candidate).
    Reject {
        reason: String,
        reply_to: Option<String>,
        in_reply_to: String,
        exit_code: i32,
    },
}

/// Side-effect returned when a downstream reply arrives or an in-flight hop times out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyAction {
    /// Non-terminal streaming progress update from a running downstream worker (extends timeout lease).
    Progress {
        peer_id: String,
        reply_to: Option<String>,
        in_reply_to: String,
        trace_id: Option<String>,
        body: String,
    },
    /// Final result ready to deliver back to the original caller (if `reply_to` is present).
    Complete {
        peer_id: String,
        reply_to: Option<String>,
        in_reply_to: String,
        trace_id: Option<String>,
        exit_code: i32,
        body: String,
        /// Present when `exit_code != 0` so the gateway can archive to Dead-Letter Queue (DLQ).
        failed_envelope: Option<Box<MaildirEnvelope>>,
    },
    /// Previous candidate failed/timed out; automatically reroute to the next best candidate.
    Reroute {
        failed_peer_id: String,
        reason: String,
        next_peer_id: String,
        endpoint: Endpoint,
        hop_message_id: String,
        envelope: Box<MaildirEnvelope>,
        timeout_ms: u64,
    },
    /// Reply did not match any known in-flight request (late/duplicate reply).
    Ignored { in_reply_to: String },
}

/// Side-effect returned when an in-flight request is canceled by upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelAction {
    pub peer_id: String,
    pub endpoint: Endpoint,
    pub hop_message_id: String,
    pub original_message_id: String,
    pub reply_to: Option<String>,
    pub trace_id: Option<String>,
    pub cancel_envelope: Box<MaildirEnvelope>,
}

#[derive(Debug, Clone)]
struct InflightRoute {
    original_message_id: String,
    original_reply_to: Option<String>,
    original_envelope: MaildirEnvelope,
    meta: RoutingMeta,
    current_peer_id: String,
    tried_peers: Vec<String>,
    started_at_ms: u64,
    deadline_ms: u64,
}

/// Pure deterministic Hive router & adaptive pathfinding state machine.
#[derive(Debug, Clone)]
pub struct HiveRouter {
    node_id: String,
    config: RouterConfig,
    peers: BTreeMap<String, PeerRuntimeState>,
    /// Keyed by `(peer_id, target_key)` -> pheromone strength in `[MIN_PHEROMONE, MAX_PHEROMONE]`.
    pheromones: BTreeMap<(String, String), f64>,
    /// Keyed by outbound `hop_message_id`.
    inflight: BTreeMap<String, InflightRoute>,
}

impl HiveRouter {
    pub fn new(node_id: impl Into<String>, config: RouterConfig) -> Self {
        Self {
            node_id: node_id.into(),
            config,
            peers: BTreeMap::new(),
            pheromones: BTreeMap::new(),
            inflight: BTreeMap::new(),
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn register_peer(&mut self, card: PeerCard) {
        let id = card.id.clone();
        if let Some(existing) = self.peers.get_mut(&id) {
            existing.card = card;
        } else {
            self.peers.insert(
                id,
                PeerRuntimeState {
                    card,
                    inflight: 0,
                    ewma_latency_ms: 500.0,
                    successes: 0,
                    failures: 0,
                    last_failure_ms: None,
                },
            );
        }
    }

    pub fn remove_peer(&mut self, peer_id: &str) -> bool {
        self.peers.remove(peer_id).is_some()
    }

    pub fn peer_states(&self) -> Vec<&PeerRuntimeState> {
        self.peers.values().collect()
    }

    pub fn inflight_count(&self) -> usize {
        self.inflight.len()
    }

    pub fn pheromone(&self, peer_id: &str, key: &str) -> f64 {
        self.pheromones
            .get(&(peer_id.to_string(), key.to_string()))
            .copied()
            .unwrap_or(INITIAL_PHEROMONE)
    }

    /// Snapshot of all non-default pheromone weights for a given peer (`target_key -> weight`).
    pub fn peer_pheromones(&self, peer_id: &str) -> BTreeMap<String, f64> {
        self.pheromones
            .iter()
            .filter(|((pid, _), _)| pid == peer_id)
            .map(|((_, key), &val)| (key.clone(), val))
            .collect()
    }

    /// Rank all eligible candidates for `target`, honoring `route_path`, `exclude`, and `extra_exclude`.
    pub fn rank_candidates(
        &self,
        target: &LogicalTarget,
        meta: &RoutingMeta,
        extra_exclude: &[String],
    ) -> Vec<RankedCandidate> {
        let is_blocked = |candidate_id: &str| -> bool {
            candidate_id.eq_ignore_ascii_case(&self.node_id)
                || meta
                    .route_path
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(candidate_id))
                || meta
                    .exclude
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(candidate_id))
                || extra_exclude
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(candidate_id))
        };

        let ph_key = target.pheromone_key();
        let (base_cap, selectors, tolerations) = target.parse_selectors();
        let mut ranked = Vec::new();

        // Deterministic addressing for node-pinned targets (`peer://<id>`, `cap://exec.<id>`,
        // `cap://ping.<id>`, `cap://notify.<id>`, `cap://describe.<id>`, `cap://tool.<id>`,
        // `cap://spawn.<id>`): when the target node is known locally, NEVER detour to any
        // other peer or relay regardless of pheromone or exclusion state.
        if let Some(wanted_node) = target.pinned_node() {
            let targets_local_node = wanted_node.eq_ignore_ascii_case(&self.node_id);
            let known_direct = targets_local_node
                || self
                    .peers
                    .keys()
                    .any(|id| id.eq_ignore_ascii_case(wanted_node));

            for (id, st) in &self.peers {
                if !st.card.enabled || is_blocked(id) {
                    continue;
                }
                let exact_match = id.eq_ignore_ascii_case(wanted_node)
                    || (targets_local_node
                        && st.card.match_capability(base_cap) == MatchKind::Exact);
                let match_kind = if exact_match {
                    if (selectors.is_empty() && tolerations.is_empty())
                        || st.card.matches_scheduling(&selectors, &tolerations)
                    {
                        MatchKind::Exact
                    } else {
                        MatchKind::None
                    }
                } else if !known_direct && st.card.is_relay {
                    MatchKind::Relay
                } else {
                    MatchKind::None
                };
                if match_kind == MatchKind::None {
                    continue;
                }

                let ph = self.pheromone(id, ph_key);
                let max_c = st.card.max_concurrency.max(1) as f64;
                let inflight_penalty = (st.inflight as f64 / max_c) * 20.0;
                let latency_penalty = (st.ewma_latency_ms / 1000.0).min(20.0);
                let cost_penalty = (st.card.cost_tier as f64) * 5.0;
                let score = match_kind.bonus() + ph * 40.0
                    - inflight_penalty
                    - latency_penalty
                    - cost_penalty;

                ranked.push(RankedCandidate {
                    peer_id: id.clone(),
                    endpoint: st.card.endpoint.clone(),
                    match_kind,
                    pheromone: ph,
                    inflight: st.inflight,
                    ewma_latency_ms: st.ewma_latency_ms,
                    cost_tier: st.card.cost_tier,
                    score,
                });
            }

            ranked.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.peer_id.cmp(&b.peer_id))
            });
            return ranked;
        }

        for (id, st) in &self.peers {
            if !st.card.enabled || is_blocked(id) {
                continue;
            }
            let match_kind = match target {
                LogicalTarget::Peer(_) => MatchKind::None,
                LogicalTarget::Capability(_) | LogicalTarget::Swarm(_) => {
                    let kind = st.card.match_capability(base_cap);
                    if kind == MatchKind::None {
                        MatchKind::None
                    } else if kind == MatchKind::Relay
                        || st.card.matches_scheduling(&selectors, &tolerations)
                    {
                        kind
                    } else if st.card.is_relay {
                        MatchKind::Relay
                    } else {
                        MatchKind::None
                    }
                }
            };
            if match_kind == MatchKind::None {
                continue;
            }

            let ph = self.pheromone(id, ph_key);
            let max_c = st.card.max_concurrency.max(1) as f64;
            let inflight_penalty = (st.inflight as f64 / max_c) * 20.0;
            let latency_penalty = (st.ewma_latency_ms / 1000.0).min(20.0);
            let cost_penalty = (st.card.cost_tier as f64) * 5.0;
            let score =
                match_kind.bonus() + ph * 40.0 - inflight_penalty - latency_penalty - cost_penalty;

            ranked.push(RankedCandidate {
                peer_id: id.clone(),
                endpoint: st.card.endpoint.clone(),
                match_kind,
                pheromone: ph,
                inflight: st.inflight,
                ewma_latency_ms: st.ewma_latency_ms,
                cost_tier: st.card.cost_tier,
                score,
            });
        }

        ranked.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.peer_id.cmp(&b.peer_id))
        });
        ranked
    }

    /// Route an inbound Maildir envelope from the local gateway inbox.
    pub fn route_inbound(
        &mut self,
        envelope: MaildirEnvelope,
        hop_message_id: String,
        reply_inbox_endpoint: &str,
        now_ms: u64,
    ) -> RouteAction {
        let orig_msg_id = envelope.message_id().to_string();
        let orig_reply_to = envelope.headers.reply_to.clone();

        let meta = match RoutingMeta::from_headers(&envelope.headers) {
            Ok(m) => m,
            Err(err) => {
                return RouteAction::Reject {
                    reason: err.to_string(),
                    reply_to: orig_reply_to,
                    in_reply_to: orig_msg_id,
                    exit_code: 2,
                };
            }
        };

        let self_ping_cap = format!("ping.{}", self.node_id.to_ascii_lowercase());
        let targets_self = match &meta.target {
            LogicalTarget::Peer(id) => id.eq_ignore_ascii_case(&self.node_id),
            LogicalTarget::Capability(cap) => cap == &self_ping_cap,
            LogicalTarget::Swarm(_) => false,
        };
        if targets_self {
            return RouteAction::LocalSelf {
                target: meta.target,
                reply_to: orig_reply_to,
                in_reply_to: orig_msg_id,
                body: envelope.body,
            };
        }

        if meta
            .route_path
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&self.node_id))
        {
            return RouteAction::Reject {
                reason: format!(
                    "routing loop detected: node `{}` already in Anix-X-Route-Path",
                    self.node_id
                ),
                reply_to: orig_reply_to,
                in_reply_to: orig_msg_id,
                exit_code: 69,
            };
        }

        if meta.hop_limit == 0 {
            return RouteAction::Reject {
                reason: "Anix-X-Hop-Limit exhausted (0 hops remaining)".into(),
                reply_to: orig_reply_to,
                in_reply_to: orig_msg_id,
                exit_code: 69,
            };
        }

        let candidates = self.rank_candidates(&meta.target, &meta, &[]);
        let Some(chosen) = candidates.into_iter().next() else {
            return RouteAction::Reject {
                reason: format!("no eligible peer found for `{}`", meta.target.to_uri()),
                reply_to: orig_reply_to,
                in_reply_to: orig_msg_id,
                exit_code: 69,
            };
        };

        let mut next_meta = meta.clone();
        next_meta.hop_limit = meta.hop_limit.saturating_sub(1);
        next_meta.route_path.push(self.node_id.clone());

        let outbound = build_outbound_envelope(
            &envelope,
            &next_meta,
            &hop_message_id,
            reply_inbox_endpoint,
            &self.node_id,
        );

        let timeout_ms = self.peer_timeout_ms(&chosen.peer_id);
        self.inc_inflight(&chosen.peer_id);

        self.inflight.insert(
            hop_message_id.clone(),
            InflightRoute {
                original_message_id: orig_msg_id,
                original_reply_to: orig_reply_to,
                original_envelope: envelope,
                meta,
                current_peer_id: chosen.peer_id.clone(),
                tried_peers: alloc::vec![chosen.peer_id.clone()],
                started_at_ms: now_ms,
                deadline_ms: now_ms.saturating_add(timeout_ms),
            },
        );

        RouteAction::Forward {
            peer_id: chosen.peer_id,
            endpoint: chosen.endpoint,
            hop_message_id,
            envelope: Box::new(outbound),
            timeout_ms,
        }
    }

    /// Process a reply envelope delivered to the router's internal reply inbox.
    pub fn handle_reply(
        &mut self,
        reply: MaildirEnvelope,
        next_hop_message_id: String,
        reply_inbox_endpoint: &str,
        now_ms: u64,
    ) -> ReplyAction {
        let Some(corr_id) = reply.headers.in_reply_to.clone() else {
            return ReplyAction::Ignored {
                in_reply_to: String::new(),
            };
        };

        // Non-terminal progress update: extend deadline lease and forward upstream without closing hop.
        if MessageKind::from_headers(&reply.headers) == MessageKind::Progress {
            let Some((peer_id, reply_to, in_reply_to, trace_id)) =
                self.inflight.get(&corr_id).map(|r| {
                    (
                        r.current_peer_id.clone(),
                        r.original_reply_to.clone(),
                        r.original_message_id.clone(),
                        r.meta.trace_id.clone(),
                    )
                })
            else {
                return ReplyAction::Ignored {
                    in_reply_to: corr_id,
                };
            };
            let lease_ms = self.peer_timeout_ms(&peer_id);
            if let Some(route) = self.inflight.get_mut(&corr_id) {
                route.deadline_ms = now_ms.saturating_add(lease_ms);
            }
            return ReplyAction::Progress {
                peer_id,
                reply_to,
                in_reply_to,
                trace_id,
                body: reply.body,
            };
        }

        let Some(route) = self.inflight.remove(&corr_id) else {
            return ReplyAction::Ignored {
                in_reply_to: corr_id,
            };
        };

        let peer_id = route.current_peer_id.clone();
        self.dec_inflight(&peer_id);
        let elapsed_ms = now_ms.saturating_sub(route.started_at_ms);
        let exit_code = reply.headers.exit_code.unwrap_or(0);
        let ph_key = route.meta.target.pheromone_key().to_string();

        if exit_code == 0 {
            self.record_success(&peer_id, &ph_key, elapsed_ms);
            return ReplyAction::Complete {
                peer_id,
                reply_to: route.original_reply_to,
                in_reply_to: route.original_message_id,
                trace_id: route.meta.trace_id,
                exit_code: 0,
                body: reply.body,
                failed_envelope: None,
            };
        }

        // Separate transport/routing/timeout failures (69=EX_UNAVAILABLE, 124=timeout) from
        // application-level command exit codes and ACL rejections (77=EX_NOPERM).
        // When a node-pinned target (`peer://<id>`, `cap://exec.<id>`, etc.) actually answered,
        // never poison its pheromone or reroute to another peer!
        let is_transport_failure_code = matches!(exit_code, 69 | 124);
        let pinned_target_reached = route.meta.target.pinned_node().is_some_and(|wanted| {
            peer_id.eq_ignore_ascii_case(wanted) || wanted.eq_ignore_ascii_case(&self.node_id)
        });

        if pinned_target_reached {
            if is_transport_failure_code {
                self.record_failure(&peer_id, &ph_key, now_ms);
            } else {
                self.record_latency_only(&peer_id, elapsed_ms);
            }
            return ReplyAction::Complete {
                peer_id,
                reply_to: route.original_reply_to,
                in_reply_to: route.original_message_id,
                trace_id: route.meta.trace_id,
                exit_code,
                body: reply.body,
                failed_envelope: is_transport_failure_code
                    .then(|| Box::new(route.original_envelope)),
            };
        }

        if exit_code != 77 {
            self.record_failure(&peer_id, &ph_key, now_ms);
        } else {
            self.record_latency_only(&peer_id, elapsed_ms);
        }
        let reason = format!("peer `{peer_id}` exited with code {exit_code}");
        self.failover_or_complete(
            route,
            peer_id,
            reason,
            exit_code,
            reply.body,
            next_hop_message_id,
            reply_inbox_endpoint,
            now_ms,
        )
    }

    /// Check all in-flight routes against `now_ms`; expire timed-out hops and trigger rerouting.
    pub fn expire_timeouts(
        &mut self,
        now_ms: u64,
        mut next_hop_id: impl FnMut() -> String,
        reply_inbox_endpoint: &str,
    ) -> Vec<ReplyAction> {
        let expired_ids: Vec<String> = self
            .inflight
            .iter()
            .filter_map(|(id, r)| (now_ms >= r.deadline_ms).then_some(id.clone()))
            .collect();

        let mut actions = Vec::with_capacity(expired_ids.len());
        for hop_id in expired_ids {
            let Some(route) = self.inflight.remove(&hop_id) else {
                continue;
            };
            let peer_id = route.current_peer_id.clone();
            self.dec_inflight(&peer_id);
            let ph_key = route.meta.target.pheromone_key().to_string();
            self.record_failure(&peer_id, &ph_key, now_ms);

            let reason = format!("peer `{peer_id}` timed out");
            let fallback_body = format!("[anix-hive] {reason}");
            let next_id = next_hop_id();
            actions.push(self.failover_or_complete(
                route,
                peer_id,
                reason,
                124,
                fallback_body,
                next_id,
                reply_inbox_endpoint,
                now_ms,
            ));
        }
        actions
    }

    /// Cancel an active in-flight route matching `target_message_id` (original or hop message ID)
    /// and emit a downstream `Anix-X-Msg-Kind: cancel` control envelope.
    pub fn cancel_inflight(
        &mut self,
        target_message_id: &str,
        cancel_msg_id: String,
    ) -> Option<CancelAction> {
        let hop_key = if self.inflight.contains_key(target_message_id) {
            target_message_id.to_string()
        } else {
            self.inflight
                .iter()
                .find(|(_, r)| r.original_message_id == target_message_id)
                .map(|(k, _)| k.clone())?
        };
        let route = self.inflight.remove(&hop_key)?;
        let peer_id = route.current_peer_id.clone();
        self.dec_inflight(&peer_id);
        let endpoint = self
            .peers
            .get(&peer_id)
            .map(|st| st.card.endpoint.clone())
            .unwrap_or_else(|| Endpoint::from(format!("peer://{peer_id}")));

        let mut headers = MaildirHeaders {
            message_id: Some(cancel_msg_id),
            from: Some(self.node_id.clone()),
            in_reply_to: Some(hop_key.clone()),
            control: Some("cancel".into()),
            ..Default::default()
        };
        headers
            .extra
            .insert(KEY_MSG_KIND.into(), MessageKind::Cancel.as_str().into());
        headers
            .extra
            .insert(KEY_CANCEL_TARGET.into(), hop_key.clone());
        if let Some(ref tid) = route.meta.trace_id {
            headers
                .extra
                .insert(crate::headers::KEY_TRACE_ID.into(), tid.clone());
        }
        Some(CancelAction {
            peer_id,
            endpoint,
            hop_message_id: hop_key,
            original_message_id: route.original_message_id,
            reply_to: route.original_reply_to,
            trace_id: route.meta.trace_id,
            cancel_envelope: Box::new(MaildirEnvelope {
                headers,
                body: "canceled by upstream".into(),
            }),
        })
    }

    /// Record an immediate transport-layer delivery error for an in-flight hop and trigger failover.
    pub fn report_delivery_error(
        &mut self,
        hop_message_id: &str,
        error: &str,
        next_hop_message_id: String,
        reply_inbox_endpoint: &str,
        now_ms: u64,
    ) -> ReplyAction {
        let Some(route) = self.inflight.remove(hop_message_id) else {
            return ReplyAction::Ignored {
                in_reply_to: hop_message_id.to_string(),
            };
        };
        let peer_id = route.current_peer_id.clone();
        self.dec_inflight(&peer_id);
        let ph_key = route.meta.target.pheromone_key().to_string();
        self.record_failure(&peer_id, &ph_key, now_ms);

        let reason = format!("delivery to `{peer_id}` failed: {error}");
        let body = format!("[anix-hive] {reason}");
        self.failover_or_complete(
            route,
            peer_id,
            reason,
            69,
            body,
            next_hop_message_id,
            reply_inbox_endpoint,
            now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn failover_or_complete(
        &mut self,
        mut route: InflightRoute,
        failed_peer_id: String,
        reason: String,
        last_exit_code: i32,
        last_body: String,
        next_hop_message_id: String,
        reply_inbox_endpoint: &str,
        now_ms: u64,
    ) -> ReplyAction {
        let attempts_done = route.tried_peers.len() as u8;
        if attempts_done < self.config.max_attempts {
            let candidates =
                self.rank_candidates(&route.meta.target, &route.meta, &route.tried_peers);
            if let Some(next_peer) = candidates.into_iter().next() {
                let mut next_meta = route.meta.clone();
                next_meta.hop_limit = route.meta.hop_limit.saturating_sub(1);
                next_meta.route_path.push(self.node_id.clone());
                next_meta.attempt = attempts_done;
                for tried in &route.tried_peers {
                    if !next_meta.exclude.contains(tried) {
                        next_meta.exclude.push(tried.clone());
                    }
                }

                let outbound = build_outbound_envelope(
                    &route.original_envelope,
                    &next_meta,
                    &next_hop_message_id,
                    reply_inbox_endpoint,
                    &self.node_id,
                );

                let timeout_ms = self.peer_timeout_ms(&next_peer.peer_id);
                self.inc_inflight(&next_peer.peer_id);

                route.current_peer_id = next_peer.peer_id.clone();
                route.tried_peers.push(next_peer.peer_id.clone());
                route.started_at_ms = now_ms;
                route.deadline_ms = now_ms.saturating_add(timeout_ms);
                self.inflight.insert(next_hop_message_id.clone(), route);

                return ReplyAction::Reroute {
                    failed_peer_id,
                    reason,
                    next_peer_id: next_peer.peer_id,
                    endpoint: next_peer.endpoint,
                    hop_message_id: next_hop_message_id,
                    envelope: Box::new(outbound),
                    timeout_ms,
                };
            }
        }

        ReplyAction::Complete {
            peer_id: failed_peer_id,
            reply_to: route.original_reply_to,
            in_reply_to: route.original_message_id,
            trace_id: route.meta.trace_id,
            exit_code: last_exit_code,
            body: last_body,
            failed_envelope: Some(Box::new(route.original_envelope)),
        }
    }

    fn peer_timeout_ms(&self, peer_id: &str) -> u64 {
        self.peers
            .get(peer_id)
            .map(|p| p.card.timeout_ms)
            .filter(|&ms| ms > 0)
            .unwrap_or(self.config.default_timeout_ms)
    }

    fn inc_inflight(&mut self, peer_id: &str) {
        if let Some(st) = self.peers.get_mut(peer_id) {
            st.inflight = st.inflight.saturating_add(1);
        }
    }

    fn dec_inflight(&mut self, peer_id: &str) {
        if let Some(st) = self.peers.get_mut(peer_id) {
            st.inflight = st.inflight.saturating_sub(1);
        }
    }

    fn record_success(&mut self, peer_id: &str, key: &str, elapsed_ms: u64) {
        let entry = self
            .pheromones
            .entry((peer_id.to_string(), key.to_string()))
            .or_insert(INITIAL_PHEROMONE);
        *entry = (*entry + REINFORCE_ALPHA * (MAX_PHEROMONE - *entry))
            .clamp(MIN_PHEROMONE, MAX_PHEROMONE);
        if let Some(st) = self.peers.get_mut(peer_id) {
            let was_unmeasured = st.successes == 0 && (st.ewma_latency_ms - 500.0).abs() < 0.01;
            st.successes = st.successes.saturating_add(1);
            let sample = (elapsed_ms.max(1)) as f64;
            st.ewma_latency_ms = if was_unmeasured {
                sample
            } else {
                (1.0 - LATENCY_EWMA_ALPHA) * st.ewma_latency_ms + LATENCY_EWMA_ALPHA * sample
            };
        }
    }

    fn record_latency_only(&mut self, peer_id: &str, elapsed_ms: u64) {
        if let Some(st) = self.peers.get_mut(peer_id) {
            let was_unmeasured = st.successes == 0 && (st.ewma_latency_ms - 500.0).abs() < 0.01;
            let sample = (elapsed_ms.max(1)) as f64;
            st.ewma_latency_ms = if was_unmeasured {
                sample
            } else {
                (1.0 - LATENCY_EWMA_ALPHA) * st.ewma_latency_ms + LATENCY_EWMA_ALPHA * sample
            };
        }
    }

    /// Update a peer's observed network RTT from an out-of-band gossip or health probe without
    /// altering pheromone scores or RPC success counters.
    pub fn record_probe_latency(&mut self, peer_id: &str, elapsed_ms: u64) {
        self.record_latency_only(peer_id, elapsed_ms);
    }

    fn record_failure(&mut self, peer_id: &str, key: &str, now_ms: u64) {
        let entry = self
            .pheromones
            .entry((peer_id.to_string(), key.to_string()))
            .or_insert(INITIAL_PHEROMONE);
        *entry = (*entry * DECAY_FACTOR).clamp(MIN_PHEROMONE, MAX_PHEROMONE);
        if let Some(st) = self.peers.get_mut(peer_id) {
            st.failures = st.failures.saturating_add(1);
            st.last_failure_ms = Some(now_ms);
        }
    }
}

fn build_outbound_envelope(
    original: &MaildirEnvelope,
    next_meta: &RoutingMeta,
    hop_message_id: &str,
    reply_inbox_endpoint: &str,
    node_id: &str,
) -> MaildirEnvelope {
    let mut headers = MaildirHeaders {
        message_id: Some(hop_message_id.to_string()),
        reply_to: Some(reply_inbox_endpoint.to_string()),
        in_reply_to: original.headers.in_reply_to.clone(),
        from: original
            .headers
            .from
            .clone()
            .or_else(|| Some(node_id.to_string())),
        control: original.headers.control.clone(),
        exit_code: None,
        media: original.headers.media.clone(),
        extra: original.headers.extra.clone(),
    };
    next_meta.write_to_headers(&mut headers);
    MaildirEnvelope {
        headers,
        body: original.body.clone(),
    }
}
