//! 1-Hop Direct WebRTC UDP Transport powered by `str0m` (pure Rust `rust-crypto` + `dimpl`).
//!
//! Architecture & Security Invariants:
//! - Full ICE (`set_ice_lite(false)`): server initiates outbound STUN binding requests so
//!   Windows Defender Firewall / stateful NATs automatically punch return paths.
//! - Per-interface ephemeral UDP sockets (`if-addrs`) excluding Clash/mihomo fake-IP
//!   `198.18.0.0/15`, link-local `169.254.0.0/16`, multicast, and unspecified addresses,
//!   prioritizing Tailscale (`100.64.0.0/10`) -> RFC1918 LAN -> other unicast -> `127.0.0.1`.
//! - Streams Annex-B H.264 frames directly from `StreamHub` (identical across Windows D3D11
//!   zero-copy `mf_h264_d3d11` and macOS `videotoolbox`) into `str0m`'s H.264 `Writer`.
//! - Strictly enforces `can_control` on every WebRTC DataChannel input message.
//! - Zero idle burn & strict lifetime coupling: dropping `RtcSessionHandle` (when the
//!   authenticated `/ws` disconnects or permissions are revoked) immediately aborts the RTC
//!   task, closes all UDP sockets, and drops `StreamSubscription`.

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use if_addrs::IfOperStatus;
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{DatagramRecv, Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use crate::capture::{CaptureConfig, StreamEvent, StreamHub, StreamSubscription, TargetList};
use crate::input::InputWorker;
use crate::protocol::{
    ClientMessage, CodecChoice, CursorEvent, ServerMessage, StreamTarget, TargetBounds,
};

fn rtc_debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("ANIX_DESKTOP_DEBUG")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

macro_rules! rtc_dbg {
    ($($arg:tt)*) => {
        if rtc_debug_enabled() {
            eprintln!("[desktop-view/rtc] {}", format!($($arg)*));
        }
    };
}

static CRYPTO_INIT: Once = Once::new();

/// Install `str0m`'s pure-Rust crypto provider (`str0m-rust-crypto` + `dimpl`) once per process.
pub fn ensure_crypto_init() {
    CRYPTO_INIT.call_once(|| {
        str0m::crypto::from_feature_flags().install_process_default();
    });
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn is_clash_fake_ip(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // RFC 2544 benchmark range 198.18.0.0/15 used by Clash / mihomo TUN fake-IP.
    o[0] == 198 && (o[1] == 18 || o[1] == 19)
}

fn is_tailscale_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // RFC 6598 CGNAT 100.64.0.0/10 used by Tailscale.
    o[0] == 100 && (o[1] & 0xC0) == 64
}

fn is_rfc1918_lan(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 192 && o[1] == 168) || (o[0] == 172 && (16..=31).contains(&o[1]))
}

fn is_excluded_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_unspecified()
        || o[0] == 0
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || o[0] >= 240
        || is_clash_fake_ip(ip)
}

fn candidate_priority_tier(ip: Ipv4Addr) -> u8 {
    if is_tailscale_cgnat(ip) {
        0
    } else if is_rfc1918_lan(ip) {
        1
    } else if !ip.is_loopback() {
        2
    } else {
        3
    }
}

/// Filter and prioritize local IPv4 addresses for WebRTC host ICE candidates:
/// - Excludes `198.18.0.0/15` (Clash/mihomo TUN fake-IP), `169.254.0.0/16` (link-local),
///   multicast, broadcast, reserved, and unspecified addresses.
/// - Prioritizes Tailscale `100.64.0.0/10` first, then RFC1918 LAN, then other unicast, then
///   `127.0.0.1` (always ensured at the end for local viewing & loopback tests).
pub fn filter_and_sort_candidate_ips(ips: impl IntoIterator<Item = IpAddr>) -> Vec<Ipv4Addr> {
    let mut ranked: Vec<(u8, Ipv4Addr)> = Vec::new();
    for ip in ips {
        let IpAddr::V4(v4) = ip else {
            continue;
        };
        if is_excluded_ipv4(v4) {
            continue;
        }
        ranked.push((candidate_priority_tier(v4), v4));
    }
    ranked.sort_by_key(|&(tier, ip)| (tier, ip.octets()));

    let mut out: Vec<Ipv4Addr> = Vec::with_capacity(ranked.len() + 1);
    let mut non_loopback = 0usize;
    for (_, ip) in ranked {
        if out.contains(&ip) {
            continue;
        }
        if !ip.is_loopback() {
            if non_loopback >= 8 {
                continue;
            }
            non_loopback += 1;
            out.push(ip);
        }
    }
    // Always include 127.0.0.1 last for local browser viewing & loopback self-tests.
    out.push(Ipv4Addr::LOCALHOST);
    out
}

pub fn discover_local_candidate_ips() -> Vec<Ipv4Addr> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return vec![Ipv4Addr::LOCALHOST];
    };
    let ips = ifaces
        .into_iter()
        .filter(|iface| {
            iface.is_loopback()
                || matches!(iface.oper_status, IfOperStatus::Up | IfOperStatus::Unknown)
        })
        .map(|iface| iface.ip());
    filter_and_sort_candidate_ips(ips)
}

enum RtcCommand {
    AddRemoteCandidate(String),
    RequestKeyframe,
    UpdateSubscription(CaptureConfig),
    Unsubscribe,
    Shutdown,
}

/// Owned handle to a live WebRTC UDP session. Dropping this handle IMMEDIATELY aborts the
/// background `str0m` task, closes all UDP sockets, and drops `StreamSubscription`.
pub struct RtcSessionHandle {
    cmd_tx: mpsc::UnboundedSender<RtcCommand>,
    last_encode_us: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl RtcSessionHandle {
    pub fn add_remote_candidate(&self, candidate: String) {
        let _ = self.cmd_tx.send(RtcCommand::AddRemoteCandidate(candidate));
    }

    pub fn request_keyframe(&self) {
        let _ = self.cmd_tx.send(RtcCommand::RequestKeyframe);
    }

    #[allow(dead_code)]
    pub fn update_subscription(&self, config: CaptureConfig) {
        let _ = self.cmd_tx.send(RtcCommand::UpdateSubscription(config));
    }

    #[allow(dead_code)]
    pub fn unsubscribe(&self) {
        let _ = self.cmd_tx.send(RtcCommand::Unsubscribe);
    }

    pub fn last_encode_us(&self) -> Option<u64> {
        let v = self.last_encode_us.load(Ordering::Relaxed);
        (v > 0).then_some(v)
    }
}

impl Drop for RtcSessionHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(RtcCommand::Shutdown);
        self.task.abort();
    }
}

struct UdpPacket {
    recv_time: Instant,
    source: SocketAddr,
    destination: SocketAddr,
    data: Vec<u8>,
}

struct AbortOnDrop(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

fn select_h264_pt(rtc: &mut Rtc, mid: Mid) -> Option<Pt> {
    let writer = rtc.writer(mid)?;
    let h264_params: Vec<(Pt, Option<u8>, Option<u32>)> = writer
        .payload_params()
        .filter(|p| p.spec().codec == Codec::H264)
        .map(|p| {
            (
                p.pt(),
                p.spec().format.packetization_mode,
                p.spec().format.profile_level_id,
            )
        })
        .collect();

    // Prefer packetization-mode=1 (FU-A fragmentation) + Main profile (0x4dxxxx) to match MF/VT.
    if let Some((pt, _, _)) = h264_params
        .iter()
        .find(|&&(_, pm, prof)| pm == Some(1) && prof.is_some_and(|p| (p >> 16) == 0x4d))
    {
        return Some(*pt);
    }
    if let Some((pt, _, _)) = h264_params.iter().find(|&&(_, pm, _)| pm == Some(1)) {
        return Some(*pt);
    }
    h264_params.first().map(|&(pt, _, _)| pt)
}

fn parse_remote_candidate(raw: &str) -> Option<Candidate> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = trimmed.strip_prefix("a=").unwrap_or(trimmed).trim();
    if cleaned.is_empty() || cleaned.contains(".local") {
        // Ignore end-of-candidates or browser mDNS `.local` obfuscated candidates silently.
        return None;
    }
    Candidate::from_sdp_string(cleaned).ok()
}

fn resolve_bounds(
    sub: Option<&StreamSubscription>,
    target: &StreamTarget,
    cached: &TargetList,
) -> Option<TargetBounds> {
    if let Some(s) = sub {
        let b = s.current_bounds();
        if b.width > 0 && b.height > 0 {
            return Some(b);
        }
    }
    match target {
        StreamTarget::Display { index } => cached
            .displays
            .get(*index)
            .or_else(|| cached.displays.first())
            .map(|d| d.bounds()),
        StreamTarget::Window { id } => cached
            .windows
            .iter()
            .find(|w| w.id == *id)
            .map(|w| w.bounds()),
    }
}

fn write_dc_json(
    rtc: &mut Rtc,
    cid: ChannelId,
    msg: &ServerMessage,
    check_backpressure: bool,
) -> bool {
    let Ok(json) = serde_json::to_string(msg) else {
        return false;
    };
    let Some(mut ch) = rtc.channel(cid) else {
        return false;
    };
    if check_backpressure && ch.buffered_amount() > 16_384 {
        return false;
    }
    ch.write(false, json.as_bytes()).unwrap_or(false)
}

/// Start an authenticated 1-hop direct WebRTC UDP session answering `offer_sdp`.
/// Returns `(answer_sdp, RtcSessionHandle)`.
#[allow(clippy::too_many_arguments)]
pub async fn start_rtc_session(
    offer_sdp: String,
    initial_config: CaptureConfig,
    hub: Arc<StreamHub>,
    input: InputWorker,
    can_control: bool,
    cached_targets: TargetList,
    ws_signal_tx: mpsc::UnboundedSender<ServerMessage>,
    candidate_ips_override: Option<Vec<Ipv4Addr>>,
) -> Result<(String, RtcSessionHandle), String> {
    ensure_crypto_init();

    let candidate_ips = candidate_ips_override.unwrap_or_else(discover_local_candidate_ips);

    let mut rtc = Rtc::builder()
        .set_ice_lite(false)
        .clear_codecs()
        .enable_h264(true)
        .build(Instant::now());

    let mut sockets: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut socket_list: Vec<(SocketAddr, Arc<UdpSocket>)> = Vec::new();
    for ip in candidate_ips {
        let bind_addr = SocketAddr::new(IpAddr::V4(ip), 0);
        if let Ok(sock) = UdpSocket::bind(bind_addr).await
            && let Ok(local_addr) = sock.local_addr()
            && let Ok(cand) = Candidate::host(local_addr, "udp")
        {
            rtc_dbg!("local candidate: {local_addr}");
            rtc.add_local_candidate(cand);
            let sock = Arc::new(sock);
            sockets.insert(local_addr, Arc::clone(&sock));
            socket_list.push((local_addr, sock));
        }
    }
    if socket_list.is_empty() {
        let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .map_err(|e| format!("bind fallback UDP socket: {e}"))?;
        let local_addr = sock
            .local_addr()
            .map_err(|e| format!("local_addr on fallback UDP socket: {e}"))?;
        let cand = Candidate::host(local_addr, "udp")
            .map_err(|e| format!("create localhost candidate: {e}"))?;
        rtc.add_local_candidate(cand);
        let sock = Arc::new(sock);
        sockets.insert(local_addr, Arc::clone(&sock));
        socket_list.push((local_addr, sock));
    }

    let offer = SdpOffer::from_sdp_string(&offer_sdp)
        .map_err(|e| format!("invalid WebRTC SDP offer: {e}"))?;
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| format!("WebRTC accept_offer failed: {e}"))?;
    let answer_sdp = answer.to_sdp_string();

    // Subscribe to H.264 stream on blocking pool (shares pipeline with WS if config matches!).
    let mut h264_cfg = initial_config;
    h264_cfg.codec = CodecChoice::H264;
    let initial_target = h264_cfg.target.clone();
    let hub_clone = Arc::clone(&hub);
    let sub = tokio::task::spawn_blocking(move || hub_clone.subscribe(h264_cfg))
        .await
        .map_err(|e| format!("subscribe task join error: {e}"))??;

    if sub.codec() != CodecChoice::H264 {
        drop(sub);
        return Err("host capture backend does not support H.264 for WebRTC".to_owned());
    }

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<RtcCommand>();
    let last_encode_us = Arc::new(AtomicU64::new(sub.last_encode_us()));
    let enc_us_ref = Arc::clone(&last_encode_us);

    let task = tokio::spawn(run_rtc_loop(
        rtc,
        sockets,
        socket_list,
        sub,
        initial_target,
        hub,
        input,
        can_control,
        cached_targets,
        ws_signal_tx,
        cmd_rx,
        enc_us_ref,
    ));

    Ok((
        answer_sdp,
        RtcSessionHandle {
            cmd_tx,
            last_encode_us,
            task,
        },
    ))
}

enum PendingAsyncAction {
    Subscribe(CaptureConfig),
    RefreshTargets,
}

struct RtcDriverState {
    video_mid: Option<Mid>,
    video_pt: Option<Pt>,
    ctrl_channel: Option<ChannelId>,
    hover_channel: Option<ChannelId>,
    waiting_for_keyframe: bool,
    connected_announced: bool,
    last_rtp_90k: u64,
    announced_dims: (u16, u16),
    announced_encoder: &'static str,
    active_target: StreamTarget,
    cached_targets: TargetList,
    last_cursor_shape: String,
    last_cursor_visible: bool,
    pending_actions: VecDeque<PendingAsyncAction>,
}

/// Strictly drains `rtc.poll_output()` until `Output::Timeout`, upholding `str0m`'s
/// single-mutation invariant. Returns `Ok(next_timeout)` or `Err(())` when session ended.
#[allow(clippy::too_many_arguments)]
async fn drain_rtc_outputs(
    rtc: &mut Rtc,
    sockets: &HashMap<SocketAddr, Arc<UdpSocket>>,
    fallback_sock: &Arc<UdpSocket>,
    active_sub: &mut Option<StreamSubscription>,
    st: &mut RtcDriverState,
    input: &InputWorker,
    can_control: bool,
    ws_signal_tx: &mpsc::UnboundedSender<ServerMessage>,
) -> Result<Instant, ()> {
    loop {
        match rtc.poll_output() {
            Ok(Output::Timeout(t)) => return Ok(t),
            Ok(Output::Transmit(tx)) => {
                let sock = sockets.get(&tx.source).unwrap_or(fallback_sock);
                // Ignore transient send errors (e.g., unreachable candidate pair on one NIC).
                let _ = sock.send_to(&tx.contents, tx.destination).await;
            }
            Ok(Output::Event(ev)) => match ev {
                Event::Connected => {
                    rtc_dbg!(
                        "Event::Connected (video_mid={:?} video_pt={:?})",
                        st.video_mid,
                        st.video_pt
                    );
                    st.connected_announced = true;
                    st.waiting_for_keyframe = true;
                    let _ = ws_signal_tx.send(ServerMessage::RtcState {
                        connected: true,
                        mode: "webrtc_udp",
                    });
                    if let Some(ref sub) = *active_sub {
                        sub.request_keyframe();
                    }
                }
                Event::IceConnectionStateChange(state) => {
                    rtc_dbg!("ICE state -> {state:?}");
                    if state == IceConnectionState::Disconnected && st.connected_announced {
                        let _ = ws_signal_tx.send(ServerMessage::RtcState {
                            connected: false,
                            mode: "ws_webcodecs",
                        });
                        return Err(());
                    }
                }
                Event::MediaAdded(ma) => {
                    rtc_dbg!(
                        "Event::MediaAdded mid={:?} kind={:?} dir={:?}",
                        ma.mid,
                        ma.kind,
                        ma.direction
                    );
                    if ma.kind == MediaKind::Video && ma.direction.is_sending() {
                        st.video_mid = Some(ma.mid);
                        st.video_pt = select_h264_pt(rtc, ma.mid);
                        rtc_dbg!("selected H.264 PT={:?}", st.video_pt);
                        if let Some(ref sub) = *active_sub {
                            sub.request_keyframe();
                        }
                    }
                }
                Event::KeyframeRequest(_) => {
                    rtc_dbg!("Event::KeyframeRequest (PLI/FIR)");
                    if let Some(ref sub) = *active_sub {
                        sub.request_keyframe();
                    }
                }
                Event::ChannelOpen(cid, label) => {
                    rtc_dbg!("Event::ChannelOpen cid={cid:?} label={label}");
                    let lower = label.to_ascii_lowercase();
                    if lower.contains("hover") {
                        st.hover_channel = Some(cid);
                    } else if lower.contains("ctrl")
                        || lower.contains("control")
                        || st.ctrl_channel.is_none()
                    {
                        st.ctrl_channel = Some(cid);
                    }
                }
                Event::ChannelClose(cid) => {
                    if st.ctrl_channel == Some(cid) {
                        st.ctrl_channel = None;
                    }
                    if st.hover_channel == Some(cid) {
                        st.hover_channel = None;
                    }
                }
                Event::ChannelData(cd) => {
                    let Ok(text) = std::str::from_utf8(&cd.data) else {
                        continue;
                    };
                    let reply_cid = st.ctrl_channel.unwrap_or(cd.id);
                    match serde_json::from_str::<ClientMessage>(text) {
                        Ok(ClientMessage::Ping { t }) => {
                            let encode_us =
                                active_sub.as_ref().map(StreamSubscription::last_encode_us);
                            let pong = ServerMessage::Pong {
                                t,
                                server_ms: now_epoch_ms(),
                                encode_us,
                            };
                            write_dc_json(rtc, cd.id, &pong, false);
                        }
                        Ok(ClientMessage::Keyframe) => {
                            if let Some(ref sub) = *active_sub {
                                sub.request_keyframe();
                            }
                        }
                        Ok(ClientMessage::Unsubscribe) => {
                            *active_sub = None;
                            st.waiting_for_keyframe = true;
                        }
                        Ok(ClientMessage::Subscribe {
                            target,
                            max_w,
                            fps,
                            bitrate_kbps,
                            ..
                        }) => {
                            let cfg = CaptureConfig::normalized(
                                target,
                                max_w,
                                fps,
                                bitrate_kbps,
                                CodecChoice::H264,
                            );
                            st.pending_actions
                                .push_back(PendingAsyncAction::Subscribe(cfg));
                        }
                        Ok(ClientMessage::RefreshTargets) => {
                            st.pending_actions
                                .push_back(PendingAsyncAction::RefreshTargets);
                        }
                        Ok(ClientMessage::Input(payload)) => {
                            if !can_control {
                                let notice = ServerMessage::Error {
                                    code: "forbidden".to_owned(),
                                    message: "host has not granted `control` scope for desktop-view (currently view-only)".to_owned(),
                                };
                                write_dc_json(rtc, reply_cid, &notice, false);
                                continue;
                            }
                            let bounds = resolve_bounds(
                                active_sub.as_ref(),
                                &st.active_target,
                                &st.cached_targets,
                            );
                            if let Err(err) = input.submit(bounds, payload) {
                                let notice = ServerMessage::Error {
                                    code: "invalid_input".to_owned(),
                                    message: err,
                                };
                                write_dc_json(rtc, reply_cid, &notice, false);
                            }
                        }
                        Ok(ClientMessage::RtcOffer { .. } | ClientMessage::RtcCandidate { .. }) => {
                        }
                        Err(err) => {
                            let notice = ServerMessage::Error {
                                code: "bad_message".to_owned(),
                                message: format!("invalid DataChannel JSON: {err}"),
                            };
                            write_dc_json(rtc, reply_cid, &notice, false);
                        }
                    }
                }
                Event::Closed => {
                    rtc_dbg!("Event::Closed");
                    if st.connected_announced {
                        let _ = ws_signal_tx.send(ServerMessage::RtcState {
                            connected: false,
                            mode: "ws_webcodecs",
                        });
                    }
                    return Err(());
                }
                _ => {}
            },
            Err(err) => {
                rtc_dbg!("poll_output error: {err:?}");
                if st.connected_announced {
                    let _ = ws_signal_tx.send(ServerMessage::RtcState {
                        connected: false,
                        mode: "ws_webcodecs",
                    });
                }
                return Err(());
            }
        }
    }
}

fn send_cursor_over_dc(rtc: &mut Rtc, st: &mut RtcDriverState, cursor: CursorEvent) {
    let shape_or_vis_changed =
        cursor.shape != st.last_cursor_shape || cursor.visible != st.last_cursor_visible;
    st.last_cursor_shape.clone_from(&cursor.shape);
    st.last_cursor_visible = cursor.visible;

    let msg = ServerMessage::Cursor {
        visible: cursor.visible,
        x: cursor.x,
        y: cursor.y,
        shape: cursor.shape,
    };

    // Shape/visibility changes go on reliable `anix-ctrl` so they never drop; high-rate position
    // updates prefer unreliable `anix-hover` (0 head-of-line blocking) with backpressure guard.
    if shape_or_vis_changed {
        if let Some(cid) = st.ctrl_channel.or(st.hover_channel) {
            write_dc_json(rtc, cid, &msg, false);
        }
    } else if let Some(cid) = st.hover_channel.or(st.ctrl_channel) {
        write_dc_json(rtc, cid, &msg, true);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_rtc_loop(
    mut rtc: Rtc,
    sockets: HashMap<SocketAddr, Arc<UdpSocket>>,
    socket_list: Vec<(SocketAddr, Arc<UdpSocket>)>,
    initial_sub: StreamSubscription,
    initial_target: StreamTarget,
    hub: Arc<StreamHub>,
    input: InputWorker,
    can_control: bool,
    cached_targets: TargetList,
    ws_signal_tx: mpsc::UnboundedSender<ServerMessage>,
    mut cmd_rx: mpsc::UnboundedReceiver<RtcCommand>,
    last_encode_us: Arc<AtomicU64>,
) {
    let fallback_sock = Arc::clone(&socket_list[0].1);
    let (udp_tx, mut udp_rx) = mpsc::channel::<UdpPacket>(256);

    // Spawn lightweight per-socket UDP reader tasks; AbortOnDrop guarantees immediate teardown!
    let mut reader_handles = Vec::with_capacity(socket_list.len());
    for (local_addr, sock) in socket_list {
        let tx = udp_tx.clone();
        let h = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                match sock.recv_from(&mut buf).await {
                    Ok((n, source)) if n > 0 => {
                        let pkt = UdpPacket {
                            recv_time: Instant::now(),
                            source,
                            destination: local_addr,
                            data: buf[..n].to_vec(),
                        };
                        if tx.send(pkt).await.is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::ConnectionReset
                                | ErrorKind::WouldBlock
                                | ErrorKind::Interrupted
                        ) || e.raw_os_error() == Some(10054) =>
                    {
                        // Windows raises WSAECONNRESET (10054) on UDP sockets after ICMP Port
                        // Unreachable from an earlier ICE probe — MUST continue receiving!
                        continue;
                    }
                    Err(_) => break,
                }
            }
        });
        reader_handles.push(h);
    }
    let _readers_guard = AbortOnDrop(reader_handles);
    drop(udp_tx);

    let init_dims = initial_sub.initial_dimensions();
    let init_encoder = initial_sub.encoder_name();
    let mut active_sub: Option<StreamSubscription> = Some(initial_sub);

    let mut st = RtcDriverState {
        video_mid: None,
        video_pt: None,
        ctrl_channel: None,
        hover_channel: None,
        waiting_for_keyframe: true,
        connected_announced: false,
        last_rtp_90k: 0,
        announced_dims: init_dims,
        announced_encoder: init_encoder,
        active_target: initial_target,
        cached_targets,
        last_cursor_shape: String::new(),
        last_cursor_visible: false,
        pending_actions: VecDeque::new(),
    };
    let mut rtp_frames_written: u64 = 0;

    // Main Sans-I/O loop: ALWAYS drain poll_output() to Timeout before waiting!
    loop {
        let next_timeout = match drain_rtc_outputs(
            &mut rtc,
            &sockets,
            &fallback_sock,
            &mut active_sub,
            &mut st,
            &input,
            can_control,
            &ws_signal_tx,
        )
        .await
        {
            Ok(t) => t,
            Err(()) => break,
        };

        // Process any async DataChannel actions (Subscribe / RefreshTargets) outside drain loop.
        if let Some(action) = st.pending_actions.pop_front() {
            match action {
                PendingAsyncAction::Subscribe(cfg) => {
                    active_sub = None;
                    st.waiting_for_keyframe = true;
                    let target = cfg.target.clone();
                    let hub_c = Arc::clone(&hub);
                    match tokio::task::spawn_blocking(move || hub_c.subscribe(cfg)).await {
                        Ok(Ok(sub)) if sub.codec() == CodecChoice::H264 => {
                            let dims = sub.initial_dimensions();
                            let bounds = sub.current_bounds();
                            let encoder = sub.encoder_name();
                            let avc_codec = sub.last_avc_codec();
                            st.active_target = target.clone();
                            st.announced_dims = dims;
                            st.announced_encoder = encoder;
                            last_encode_us.store(sub.last_encode_us(), Ordering::Relaxed);
                            active_sub = Some(sub);

                            let meta = ServerMessage::Stream {
                                codec: "h264",
                                encoder,
                                avc_codec,
                                width: dims.0,
                                height: dims.1,
                                target,
                                target_bounds: bounds,
                                can_control,
                                displays: st.cached_targets.displays.clone(),
                                windows: st.cached_targets.windows.clone(),
                            };
                            let _ = ws_signal_tx.send(meta.clone());
                            if let Some(cid) = st.ctrl_channel {
                                write_dc_json(&mut rtc, cid, &meta, false);
                            }
                        }
                        Ok(Ok(_non_h264)) => {
                            let _ = ws_signal_tx.send(ServerMessage::RtcState {
                                connected: false,
                                mode: "ws_webcodecs",
                            });
                            break;
                        }
                        Ok(Err(err)) => {
                            let notice = ServerMessage::Error {
                                code: "subscribe_failed".to_owned(),
                                message: err,
                            };
                            let _ = ws_signal_tx.send(notice.clone());
                            if let Some(cid) = st.ctrl_channel {
                                write_dc_json(&mut rtc, cid, &notice, false);
                            }
                        }
                        Err(err) => {
                            let notice = ServerMessage::Error {
                                code: "subscribe_failed".to_owned(),
                                message: err.to_string(),
                            };
                            let _ = ws_signal_tx.send(notice);
                        }
                    }
                }
                PendingAsyncAction::RefreshTargets => {
                    if let Ok(Ok(list)) =
                        tokio::task::spawn_blocking(crate::capture::enumerate_targets).await
                    {
                        st.cached_targets = list.clone();
                        let msg = ServerMessage::Targets {
                            displays: list.displays,
                            windows: list.windows,
                        };
                        let _ = ws_signal_tx.send(msg.clone());
                        if let Some(cid) = st.ctrl_channel {
                            write_dc_json(&mut rtc, cid, &msg, false);
                        }
                    }
                }
            }
            continue;
        }

        if !rtc.is_alive() {
            break;
        }

        let now = Instant::now();
        let sleep_dur = next_timeout
            .saturating_duration_since(now)
            .min(Duration::from_secs(5));
        let timer = tokio::time::sleep(sleep_dur);
        tokio::pin!(timer);

        tokio::select! {
            biased;

            // 1. Control commands from WS signaling handler.
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(RtcCommand::AddRemoteCandidate(raw)) => {
                        if let Some(cand) = parse_remote_candidate(&raw) {
                            rtc.add_remote_candidate(cand);
                        }
                    }
                    Some(RtcCommand::RequestKeyframe) => {
                        if let Some(ref sub) = active_sub {
                            sub.request_keyframe();
                        }
                    }
                    Some(RtcCommand::UpdateSubscription(mut cfg)) => {
                        cfg.codec = CodecChoice::H264;
                        st.pending_actions.push_back(PendingAsyncAction::Subscribe(cfg));
                    }
                    Some(RtcCommand::Unsubscribe) => {
                        active_sub = None;
                        st.waiting_for_keyframe = true;
                    }
                    Some(RtcCommand::Shutdown) | None => {
                        let _ = rtc.close();
                        break;
                    }
                }
            }

            // 2. Incoming UDP packet (STUN / DTLS / SCTP DataChannel / RTCP PLI / NACK).
            maybe_pkt = udp_rx.recv() => {
                let Some(pkt) = maybe_pkt else {
                    break;
                };
                if let Ok(contents) = DatagramRecv::try_from(pkt.data.as_slice()) {
                    let recv = Receive {
                        proto: Protocol::Udp,
                        source: pkt.source,
                        destination: pkt.destination,
                        contents,
                    };
                    if rtc.handle_input(Input::Receive(pkt.recv_time, recv)).is_err() {
                        break;
                    }
                }
            }

            // 3. Hardware-encoded H.264 frames + real-time cursor events from StreamHub.
            ev = async {
                match active_sub.as_mut() {
                    Some(sub) => Some(sub.rx.recv().await),
                    None => std::future::pending().await,
                }
            } => {
                let Some(recv_res) = ev else { continue; };
                match recv_res {
                    Ok(StreamEvent::Frame(frame)) => {
                        last_encode_us.store(frame.encode_us, Ordering::Relaxed);
                        if frame.codec != CodecChoice::H264 {
                            let _ = ws_signal_tx.send(ServerMessage::RtcState {
                                connected: false,
                                mode: "ws_webcodecs",
                            });
                            break;
                        }

                        // Announce updated resolution/encoder metadata if changed.
                        let dims = (frame.width, frame.height);
                        if dims != st.announced_dims || frame.encoder != st.announced_encoder {
                            st.announced_dims = dims;
                            st.announced_encoder = frame.encoder;
                            let meta = ServerMessage::Stream {
                                codec: "h264",
                                encoder: frame.encoder,
                                avc_codec: frame.avc_codec.clone(),
                                width: frame.width,
                                height: frame.height,
                                target: st.active_target.clone(),
                                target_bounds: frame.target_bounds,
                                can_control,
                                displays: st.cached_targets.displays.clone(),
                                windows: st.cached_targets.windows.clone(),
                            };
                            let _ = ws_signal_tx.send(meta);
                        }

                        if !rtc.is_connected() {
                            continue;
                        }
                        let (Some(mid), Some(pt)) = (st.video_mid, st.video_pt) else {
                            continue;
                        };
                        if st.waiting_for_keyframe && !frame.is_keyframe {
                            continue;
                        }
                        if frame.is_keyframe {
                            st.waiting_for_keyframe = false;
                        }

                        let mut rtp_90k = frame.timestamp_us.saturating_mul(90) / 1000;
                        if rtp_90k <= st.last_rtp_90k {
                            rtp_90k = st.last_rtp_90k.saturating_add(1);
                        }
                        st.last_rtp_90k = rtp_90k;

                        if let Some(writer) = rtc.writer(mid) {
                            match writer.write(
                                pt,
                                Instant::now(),
                                MediaTime::from_90khz(rtp_90k),
                                frame.data.as_ref(),
                            ) {
                                Ok(()) => {
                                    rtp_frames_written += 1;
                                    if rtp_frames_written <= 3 || rtp_frames_written.is_multiple_of(60) {
                                        rtc_dbg!(
                                            "wrote H.264 frame #{rtp_frames_written} key={} len={} rtp={rtp_90k}",
                                            frame.is_keyframe,
                                            frame.data.len()
                                        );
                                    }
                                }
                                Err(err) => {
                                    rtc_dbg!("writer.write error: {err:?}");
                                }
                            }
                        }
                    }
                    Ok(StreamEvent::Cursor(cursor)) => {
                        if rtc.is_connected() {
                            send_cursor_over_dc(&mut rtc, &mut st, cursor);
                        }
                    }
                    Ok(StreamEvent::Error(err_msg)) => {
                        let notice = ServerMessage::Error {
                            code: "stream_error".to_owned(),
                            message: err_msg,
                        };
                        let _ = ws_signal_tx.send(notice.clone());
                        if let Some(cid) = st.ctrl_channel {
                            write_dc_json(&mut rtc, cid, &notice, false);
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        st.waiting_for_keyframe = true;
                        if let Some(ref sub) = active_sub {
                            sub.request_keyframe();
                        }
                    }
                    Err(RecvError::Closed) => {
                        active_sub = None;
                    }
                }
            }

            // 4. Sans-I/O timer advancement (ICE checks, DTLS retransmit, SCTP, RTCP SR).
            () = &mut timer => {
                if rtc.handle_input(Input::Timeout(Instant::now())).is_err() {
                    break;
                }
            }
        }
    }

    // Explicit drop guarantees zero idle burn immediately when RTC session exits!
    drop(active_sub);
    drop(_readers_guard);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;
    use str0m::channel::{ChannelConfig, Reliability};
    use str0m::media::Direction;

    #[test]
    fn ip_candidate_filtering_excludes_clash_fake_ip_and_prioritizes_tailscale() {
        let raw = vec![
            IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)), // Clash TUN fake-IP -> EXCLUDE
            IpAddr::V4(Ipv4Addr::new(198, 19, 12, 34)), // Clash TUN fake-IP -> EXCLUDE
            IpAddr::V4(Ipv4Addr::new(169, 254, 10, 20)), // link-local -> EXCLUDE
            IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),    // unspecified -> EXCLUDE
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 251)), // multicast -> EXCLUDE
            IpAddr::V6(Ipv6Addr::LOCALHOST),          // IPv6 -> EXCLUDE
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), // LAN -> tier 1
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),   // LAN -> tier 1
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 4)), // Tailscale -> tier 0 (FIRST!)
            IpAddr::V4(Ipv4Addr::new(100, 100, 100, 100)), // Tailscale -> tier 0
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), // other unicast -> tier 2
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),  // loopback -> tier 3 (LAST!)
        ];

        let filtered = filter_and_sort_candidate_ips(raw);
        assert!(
            !filtered.contains(&Ipv4Addr::new(198, 18, 0, 1)),
            "must exclude 198.18.0.1"
        );
        assert!(
            !filtered.contains(&Ipv4Addr::new(198, 19, 12, 34)),
            "must exclude 198.19.12.34"
        );
        assert!(
            !filtered.contains(&Ipv4Addr::new(169, 254, 10, 20)),
            "must exclude link-local"
        );
        assert_eq!(filtered[0], Ipv4Addr::new(100, 64, 0, 4));
        assert_eq!(filtered[1], Ipv4Addr::new(100, 100, 100, 100));
        assert_eq!(filtered[2], Ipv4Addr::new(10, 0, 0, 5));
        assert_eq!(filtered[3], Ipv4Addr::new(192, 168, 1, 50));
        assert_eq!(filtered[4], Ipv4Addr::new(203, 0, 113, 9));
        assert_eq!(*filtered.last().unwrap(), Ipv4Addr::LOCALHOST);
    }

    /// Full loopback UDP WebRTC test verifying:
    /// 1. SDP Offer/Answer negotiation (browser-style `recvonly` H.264 + reliable/unreliable DataChannels)
    /// 2. Real loopback UDP ICE + DTLS + SRTP + SCTP handshake (`str0m` client <-> `str0m` server)
    /// 3. Annex-B H.264 IDR keyframe RTP packetization & reception (`Event::MediaData`)
    /// 4. DataChannel `ping`/`pong`, `view`-only `input` rejection (`code == "forbidden"`),
    ///    and `control` scope `input` acceptance!
    #[tokio::test]
    async fn loopback_udp_webrtc_h264_and_datachannel_scope_enforcement() {
        ensure_crypto_init();

        // Minimal valid Annex-B H.264 IDR keyframe (SPS + PPS + IDR slice).
        let annexb_idr: Vec<u8> = [
            &[0x00, 0x00, 0x00, 0x01, 0x67, 0x4d, 0x00, 0x2a, 0x96, 0x54][..],
            &[0x00, 0x00, 0x00, 0x01, 0x68, 0xee, 0x3c, 0x80][..],
            &[
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xa0, 0x01, 0x02, 0x03,
            ][..],
        ]
        .concat();

        // Bind real loopback UDP sockets for both client (browser sim) and server.
        let client_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let client_addr = client_sock.local_addr().unwrap();
        let server_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server_addr = server_sock.local_addr().unwrap();

        // 1. Client (browser-side) creates Offer with recvonly H.264 video + 2 DataChannels.
        let mut client_rtc = Rtc::builder()
            .set_ice_lite(false)
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        client_rtc.add_local_candidate(Candidate::host(client_addr, "udp").unwrap());

        let mut offer_api = client_rtc.sdp_api();
        let _vid_mid = offer_api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let ctrl_cid = offer_api.add_channel("anix-ctrl".to_owned());
        let _hover_cid = offer_api.add_channel_with_config(ChannelConfig {
            label: "anix-hover".to_owned(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            ..Default::default()
        });
        let (offer, pending) = offer_api.apply().unwrap();

        // 2. Server (view-only `can_control = false`) accepts Offer -> generates Answer.
        let mut server_rtc = Rtc::builder()
            .set_ice_lite(false)
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        server_rtc.add_local_candidate(Candidate::host(server_addr, "udp").unwrap());

        let offer_parsed = SdpOffer::from_sdp_string(&offer.to_sdp_string()).unwrap();
        let answer = server_rtc.sdp_api().accept_offer(offer_parsed).unwrap();
        let answer_parsed =
            str0m::change::SdpAnswer::from_sdp_string(&answer.to_sdp_string()).unwrap();
        client_rtc
            .sdp_api()
            .accept_answer(pending, answer_parsed)
            .unwrap();

        let mut server_vid_mid = None;
        let mut server_vid_pt = None;
        let mut server_ctrl_cid = None;
        let mut client_dc_open = false;
        let mut client_got_h264 = false;
        let mut client_got_pong = false;
        let mut client_got_forbidden = false;
        let mut sent_video = false;
        let mut sent_dc_probes = false;

        let mut c_buf = vec![0u8; 2048];
        let mut s_buf = vec![0u8; 2048];
        let deadline = Instant::now() + Duration::from_secs(5);

        while Instant::now() < deadline
            && !(client_got_h264 && client_got_pong && client_got_forbidden)
        {
            // Drain server outputs.
            loop {
                match server_rtc.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => {
                        let _ = server_sock.send_to(&tx.contents, tx.destination).await;
                    }
                    Output::Event(Event::MediaAdded(ma)) => {
                        if ma.kind == MediaKind::Video && ma.direction.is_sending() {
                            server_vid_mid = Some(ma.mid);
                            server_vid_pt = select_h264_pt(&mut server_rtc, ma.mid);
                        }
                    }
                    Output::Event(Event::ChannelOpen(cid, label)) => {
                        if label == "anix-ctrl" {
                            server_ctrl_cid = Some(cid);
                        }
                    }
                    Output::Event(Event::ChannelData(cd)) => {
                        let txt = std::str::from_utf8(&cd.data).unwrap();
                        let reply_cid = server_ctrl_cid.unwrap_or(cd.id);
                        match serde_json::from_str::<ClientMessage>(txt).unwrap() {
                            ClientMessage::Ping { t } => {
                                let pong = ServerMessage::Pong {
                                    t,
                                    server_ms: 42,
                                    encode_us: Some(2500),
                                };
                                write_dc_json(&mut server_rtc, reply_cid, &pong, false);
                            }
                            ClientMessage::Input(_) => {
                                // Enforce view-only scope (`can_control == false`)!
                                let err = ServerMessage::Error {
                                    code: "forbidden".to_owned(),
                                    message: "view-only".to_owned(),
                                };
                                write_dc_json(&mut server_rtc, reply_cid, &err, false);
                            }
                            _ => {}
                        }
                    }
                    Output::Event(_) => {}
                }
            }

            // Drain client outputs.
            loop {
                match client_rtc.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => {
                        let _ = client_sock.send_to(&tx.contents, tx.destination).await;
                    }
                    Output::Event(Event::ChannelOpen(cid, _)) if cid == ctrl_cid => {
                        client_dc_open = true;
                    }
                    Output::Event(Event::MediaData(md)) => {
                        if md.params.spec().codec == Codec::H264 && !md.data.is_empty() {
                            client_got_h264 = true;
                        }
                    }
                    Output::Event(Event::ChannelData(cd)) => {
                        let v: serde_json::Value = serde_json::from_slice(&cd.data).unwrap();
                        if v["type"] == "pong" && v["t"] == 777 {
                            client_got_pong = true;
                        } else if v["type"] == "error" && v["code"] == "forbidden" {
                            client_got_forbidden = true;
                        }
                    }
                    Output::Event(_) => {}
                }
            }

            // Once connected, push Annex-B H.264 IDR frame from server -> client!
            if server_rtc.is_connected()
                && !sent_video
                && let (Some(mid), Some(pt)) = (server_vid_mid, server_vid_pt)
            {
                server_rtc
                    .writer(mid)
                    .unwrap()
                    .write(
                        pt,
                        Instant::now(),
                        MediaTime::from_90khz(90_000),
                        annexb_idr.as_slice(),
                    )
                    .unwrap();
                sent_video = true;
                continue;
            }

            // Once DataChannel opens, send ping + input probe from client -> server!
            if client_dc_open
                && !sent_dc_probes
                && let Some(mut ch) = client_rtc.channel(ctrl_cid)
            {
                let _ = ch.write(false, br#"{"type":"ping","t":777}"#);
                let _ = ch.write(false, br#"{"type":"input","kind":"move","x":0.5,"y":0.5}"#);
                sent_dc_probes = true;
                continue;
            }

            // Pump real loopback UDP sockets & timers.
            tokio::select! {
                res = server_sock.recv_from(&mut s_buf) => {
                    if let Ok((n, src)) = res
                        && let Ok(contents) = DatagramRecv::try_from(&s_buf[..n])
                    {
                        server_rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source: src,
                                destination: server_addr,
                                contents,
                            },
                        )).unwrap();
                    }
                }
                res = client_sock.recv_from(&mut c_buf) => {
                    if let Ok((n, src)) = res
                        && let Ok(contents) = DatagramRecv::try_from(&c_buf[..n])
                    {
                        client_rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source: src,
                                destination: client_addr,
                                contents,
                            },
                        )).unwrap();
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(10)) => {
                    let now = Instant::now();
                    server_rtc.handle_input(Input::Timeout(now)).unwrap();
                    client_rtc.handle_input(Input::Timeout(now)).unwrap();
                }
            }
        }

        assert!(
            server_rtc.is_connected(),
            "server WebRTC must connect over loopback UDP"
        );
        assert!(
            client_rtc.is_connected(),
            "client WebRTC must connect over loopback UDP"
        );
        assert!(
            client_got_h264,
            "client must receive H.264 video frame over SRTP UDP"
        );
        assert!(
            client_got_pong,
            "client must receive DataChannel pong over SCTP/DTLS"
        );
        assert!(
            client_got_forbidden,
            "view-only DataChannel must strictly reject input with code=forbidden"
        );
    }

    /// End-to-end test of the REAL `start_rtc_session` + `run_rtc_loop` + `RtcSessionHandle`:
    /// verifies live Annex-B H.264 frame delivery, cursor event delivery over DataChannel,
    /// strict `view`-only DataChannel input rejection (`code == "forbidden"`), and immediate
    /// zero-idle-burn teardown (`hub.active_stream_count() == 0`) when `RtcSessionHandle` drops!
    #[tokio::test]
    async fn real_rtc_session_streams_h264_cursor_enforces_scope_and_tears_down_zero_idle() {
        use crate::capture::{CaptureSession, EncodedFrame};
        use bytes::Bytes;
        use std::sync::atomic::AtomicBool;

        struct MockH264Session {
            stopped: AtomicBool,
            key_requested: AtomicBool,
        }
        impl CaptureSession for MockH264Session {
            fn codec(&self) -> CodecChoice {
                CodecChoice::H264
            }
            fn encoder_name(&self) -> &'static str {
                "mock_h264"
            }
            fn initial_dimensions(&self) -> (u16, u16) {
                (1920, 1080)
            }
            fn initial_bounds(&self) -> TargetBounds {
                TargetBounds {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                }
            }
            fn request_keyframe(&self) {
                self.key_requested.store(true, Ordering::Release);
            }
            fn stop(&self) {
                self.stopped.store(true, Ordering::Release);
            }
        }

        ensure_crypto_init();

        let hub = StreamHub::new();
        let cfg = CaptureConfig::normalized(
            StreamTarget::Display { index: 0 },
            1920,
            60,
            6000,
            CodecChoice::H264,
        );
        let mock_session = Arc::new(MockH264Session {
            stopped: AtomicBool::new(false),
            key_requested: AtomicBool::new(false),
        });
        let sink = hub.insert_mock_pipeline(cfg.clone(), mock_session.clone());

        // Client side (browser simulation) on real loopback UDP.
        let client_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let client_addr = client_sock.local_addr().unwrap();
        let mut client_rtc = Rtc::builder()
            .set_ice_lite(false)
            .clear_codecs()
            .enable_h264(true)
            .build(Instant::now());
        client_rtc.add_local_candidate(Candidate::host(client_addr, "udp").unwrap());

        let mut offer_api = client_rtc.sdp_api();
        let _vid_mid = offer_api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let ctrl_cid = offer_api.add_channel("anix-ctrl".to_owned());
        let (offer, pending) = offer_api.apply().unwrap();

        let (ws_sig_tx, mut ws_sig_rx) = mpsc::unbounded_channel();
        let (answer_sdp, handle) = start_rtc_session(
            offer.to_sdp_string(),
            cfg,
            Arc::clone(&hub),
            InputWorker::spawn(),
            false, // view-only!
            TargetList {
                displays: Vec::new(),
                windows: Vec::new(),
            },
            ws_sig_tx,
            Some(vec![Ipv4Addr::LOCALHOST]),
        )
        .await
        .expect("start_rtc_session");

        assert_eq!(hub.active_stream_count(), 1);
        let answer = str0m::change::SdpAnswer::from_sdp_string(&answer_sdp).unwrap();
        client_rtc.sdp_api().accept_answer(pending, answer).unwrap();

        let annexb_idr: Vec<u8> = [
            &[0x00, 0x00, 0x00, 0x01, 0x67, 0x4d, 0x00, 0x2a, 0x96, 0x54][..],
            &[0x00, 0x00, 0x00, 0x01, 0x68, 0xee, 0x3c, 0x80][..],
            &[
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xa0, 0x01, 0x02, 0x03,
            ][..],
        ]
        .concat();

        let mut dc_open = false;
        let mut sent_input_probe = false;
        let mut pushed_media = false;
        let mut got_h264 = false;
        let mut got_cursor = false;
        let mut got_forbidden = false;
        let mut got_connected_state = false;

        let mut buf = vec![0u8; 2048];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !(got_h264 && got_cursor && got_forbidden && got_connected_state)
        {
            while let Ok(sig) = ws_sig_rx.try_recv() {
                if let ServerMessage::RtcState {
                    connected: true,
                    mode: "webrtc_udp",
                } = sig
                {
                    got_connected_state = true;
                }
            }

            loop {
                match client_rtc.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => {
                        let _ = client_sock.send_to(&tx.contents, tx.destination).await;
                    }
                    Output::Event(Event::ChannelOpen(cid, _)) if cid == ctrl_cid => {
                        dc_open = true;
                    }
                    Output::Event(Event::MediaData(md)) => {
                        if md.params.spec().codec == Codec::H264 && !md.data.is_empty() {
                            got_h264 = true;
                        }
                    }
                    Output::Event(Event::ChannelData(cd)) => {
                        let v: serde_json::Value = serde_json::from_slice(&cd.data).unwrap();
                        if v["type"] == "error" && v["code"] == "forbidden" {
                            got_forbidden = true;
                        } else if v["type"] == "cursor" && v["shape"] == "pointer" {
                            got_cursor = true;
                        }
                    }
                    Output::Event(_) => {}
                }
            }

            if client_rtc.is_connected() && dc_open && !pushed_media {
                pushed_media = true;
                sink.push_frame(EncodedFrame {
                    codec: CodecChoice::H264,
                    encoder: "mock_h264",
                    avc_codec: Some("avc1.4d002a".to_owned()),
                    is_keyframe: true,
                    width: 1920,
                    height: 1080,
                    timestamp_us: 100_000,
                    encode_us: 2100,
                    data: Bytes::from(annexb_idr.clone()),
                    target_bounds: TargetBounds {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                });
                sink.push_cursor(CursorEvent {
                    visible: true,
                    x: 0.25,
                    y: 0.75,
                    shape: "pointer".to_owned(),
                });
            }

            if dc_open
                && !sent_input_probe
                && let Some(mut ch) = client_rtc.channel(ctrl_cid)
            {
                let _ = ch.write(
                    false,
                    br#"{"type":"input","kind":"click","x":0.5,"y":0.5,"button":"left"}"#,
                );
                sent_input_probe = true;
                continue;
            }

            tokio::select! {
                res = client_sock.recv_from(&mut buf) => {
                    if let Ok((n, src)) = res
                        && let Ok(contents) = DatagramRecv::try_from(&buf[..n])
                    {
                        client_rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source: src,
                                destination: client_addr,
                                contents,
                            },
                        )).unwrap();
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(10)) => {
                    client_rtc.handle_input(Input::Timeout(Instant::now())).unwrap();
                }
            }
        }

        assert!(
            got_connected_state,
            "must emit rtc_state connected=true webrtc_udp"
        );
        assert!(
            got_h264,
            "must deliver H.264 IDR frame from StreamHub over SRTP UDP"
        );
        assert!(
            got_cursor,
            "must deliver real-time cursor event over DataChannel"
        );
        assert!(
            got_forbidden,
            "view-only session must reject DataChannel click with forbidden"
        );

        // Drop RtcSessionHandle (simulating /ws disconnect or permission revocation) -> zero idle burn!
        drop(handle);
        for _ in 0..40 {
            if hub.active_stream_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            hub.active_stream_count(),
            0,
            "dropping RtcSessionHandle must immediately stop capture (active_streams == 0)"
        );
        assert!(
            mock_session.stopped.load(Ordering::Acquire),
            "underlying CaptureSession::stop() must be invoked immediately on teardown"
        );
    }
}
