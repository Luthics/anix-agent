//! Wire protocol DTOs, compact 20-byte binary frame framing, Annex-B H.264 utilities,
//! and normalized coordinate mapping shared across all platforms.

use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

pub const FRAME_MAGIC: [u8; 2] = *b"AX";
pub const FRAME_VERSION: u8 = 1;
pub const FRAME_HEADER_LEN: usize = 20;

pub const FLAG_KEYFRAME: u8 = 0x01;
pub const FLAG_H264_ANNEXB: u8 = 0x02;

#[allow(dead_code)]
pub const ANNEXB_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub flags: u8,
    pub seq: u32,
    pub timestamp_us: u64,
    pub width: u16,
    pub height: u16,
}

impl FrameHeader {
    pub fn new(
        is_keyframe: bool,
        is_h264: bool,
        seq: u32,
        timestamp_us: u64,
        width: u16,
        height: u16,
    ) -> Self {
        let mut flags = 0u8;
        if is_keyframe {
            flags |= FLAG_KEYFRAME;
        }
        if is_h264 {
            flags |= FLAG_H264_ANNEXB;
        }
        Self {
            flags,
            seq,
            timestamp_us,
            width,
            height,
        }
    }

    #[allow(dead_code)]
    pub fn is_keyframe(&self) -> bool {
        (self.flags & FLAG_KEYFRAME) != 0
    }

    #[allow(dead_code)]
    pub fn is_h264(&self) -> bool {
        (self.flags & FLAG_H264_ANNEXB) != 0
    }
}

/// Encode a 20-byte big-endian `AX` v1 frame packet:
/// `[0..2]="AX"`, `[2]=1`, `[3]=flags`, `[4..8]=seq`, `[8..16]=timestamp_us`,
/// `[16..18]=width`, `[18..20]=height`, `[20..]=payload`.
pub fn encode_frame_packet(header: &FrameHeader, payload: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(FRAME_HEADER_LEN + payload.len());
    buf.put_slice(&FRAME_MAGIC);
    buf.put_u8(FRAME_VERSION);
    buf.put_u8(header.flags);
    buf.put_u32(header.seq);
    buf.put_u64(header.timestamp_us);
    buf.put_u16(header.width);
    buf.put_u16(header.height);
    buf.put_slice(payload);
    buf.freeze()
}

/// Decode a 20-byte big-endian `AX` v1 binary frame packet.
#[allow(dead_code)]
pub fn decode_frame_packet(packet: &[u8]) -> Result<(FrameHeader, &[u8]), String> {
    if packet.len() < FRAME_HEADER_LEN {
        return Err(format!(
            "frame packet too short: {} bytes (expected >= {FRAME_HEADER_LEN})",
            packet.len()
        ));
    }
    if packet[0..2] != FRAME_MAGIC {
        return Err(format!(
            "invalid frame magic: {:02x} {:02x}",
            packet[0], packet[1]
        ));
    }
    if packet[2] != FRAME_VERSION {
        return Err(format!("unsupported frame version: {}", packet[2]));
    }
    let flags = packet[3];
    let seq = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let timestamp_us = u64::from_be_bytes([
        packet[8], packet[9], packet[10], packet[11], packet[12], packet[13], packet[14],
        packet[15],
    ]);
    let width = u16::from_be_bytes([packet[16], packet[17]]);
    let height = u16::from_be_bytes([packet[18], packet[19]]);
    Ok((
        FrameHeader {
            flags,
            seq,
            timestamp_us,
            width,
            height,
        },
        &packet[FRAME_HEADER_LEN..],
    ))
}

/// Iterate over NAL unit slices (excluding start codes) inside an Annex-B H.264 buffer.
pub fn iter_annexb_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
        }
        i += 1;
    }

    let mut nalus = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (_, payload_start) = starts[idx];
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if payload_start < payload_end {
            nalus.push(&data[payload_start..payload_end]);
        }
    }
    nalus
}

/// Convert length-prefixed AVCC H.264 NAL units into standard Annex-B (`00 00 00 01`),
/// optionally prepending SPS/PPS parameter sets (e.g. on every IDR keyframe).
#[allow(dead_code)]
pub fn avcc_to_annexb(
    avcc: &[u8],
    nal_length_size: usize,
    param_sets: &[&[u8]],
    prepend_param_sets: bool,
) -> Result<Vec<u8>, String> {
    if !matches!(nal_length_size, 1 | 2 | 4) {
        return Err(format!(
            "unsupported AVCC NALU length size: {nal_length_size}"
        ));
    }

    let extra: usize = if prepend_param_sets {
        param_sets.iter().map(|p| 4 + p.len()).sum()
    } else {
        0
    };
    let mut out = Vec::with_capacity(avcc.len() + extra + 32);

    let mut has_sps = false;
    let mut has_pps = false;
    let mut parsed_nalus: Vec<&[u8]> = Vec::new();
    let mut offset = 0usize;
    while offset < avcc.len() {
        if offset + nal_length_size > avcc.len() {
            return Err("truncated AVCC NALU length prefix".to_owned());
        }
        let nalu_len = match nal_length_size {
            1 => avcc[offset] as usize,
            2 => u16::from_be_bytes([avcc[offset], avcc[offset + 1]]) as usize,
            4 => u32::from_be_bytes([
                avcc[offset],
                avcc[offset + 1],
                avcc[offset + 2],
                avcc[offset + 3],
            ]) as usize,
            _ => unreachable!(),
        };
        offset += nal_length_size;
        if nalu_len == 0 {
            continue;
        }
        if offset + nalu_len > avcc.len() {
            return Err(format!(
                "truncated AVCC NALU body: need {nalu_len} bytes, {} remaining",
                avcc.len() - offset
            ));
        }
        let nalu = &avcc[offset..offset + nalu_len];
        let nalu_type = nalu[0] & 0x1F;
        if nalu_type == 7 {
            has_sps = true;
        } else if nalu_type == 8 {
            has_pps = true;
        }
        parsed_nalus.push(nalu);
        offset += nalu_len;
    }

    if prepend_param_sets {
        for ps in param_sets {
            if ps.is_empty() {
                continue;
            }
            let ps_type = ps[0] & 0x1F;
            if (ps_type == 7 && has_sps) || (ps_type == 8 && has_pps) {
                continue;
            }
            out.extend_from_slice(&ANNEXB_START_CODE);
            out.extend_from_slice(ps);
        }
    }

    for nalu in parsed_nalus {
        out.extend_from_slice(&ANNEXB_START_CODE);
        out.extend_from_slice(nalu);
    }

    Ok(out)
}

/// Extract the first SPS (type 7) and PPS (type 8) NAL unit payloads from an Annex-B buffer.
#[allow(dead_code)]
pub fn extract_sps_pps_from_annexb(annexb: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut sps = None;
    let mut pps = None;
    for nalu in iter_annexb_nalus(annexb) {
        if nalu.is_empty() {
            continue;
        }
        match nalu[0] & 0x1F {
            7 if sps.is_none() => sps = Some(nalu.to_vec()),
            8 if pps.is_none() => pps = Some(nalu.to_vec()),
            _ => {}
        }
        if sps.is_some() && pps.is_some() {
            break;
        }
    }
    (sps, pps)
}

/// Returns `true` if the Annex-B buffer contains an H.264 IDR slice (NAL type 5).
#[allow(dead_code)]
pub fn annexb_contains_idr(annexb: &[u8]) -> bool {
    iter_annexb_nalus(annexb)
        .into_iter()
        .any(|nalu| !nalu.is_empty() && (nalu[0] & 0x1F) == 5)
}

/// Ensure an Annex-B IDR keyframe begins with SPS + PPS parameter sets (4-byte start codes).
/// If SPS/PPS are already present in `au`, returns `au` normalized/unchanged; otherwise prepends
/// any cached SPS/PPS before `au`.
#[allow(dead_code)]
pub fn ensure_annexb_keyframe_param_sets(
    au: &[u8],
    cached_sps: Option<&[u8]>,
    cached_pps: Option<&[u8]>,
) -> Vec<u8> {
    let (au_sps, au_pps) = extract_sps_pps_from_annexb(au);
    let need_sps = au_sps.is_none() && cached_sps.is_some_and(|s| !s.is_empty());
    let need_pps = au_pps.is_none() && cached_pps.is_some_and(|p| !p.is_empty());

    if !need_sps && !need_pps {
        return au.to_vec();
    }

    let mut out = Vec::with_capacity(
        au.len() + cached_sps.map_or(0, |s| s.len() + 4) + cached_pps.map_or(0, |p| p.len() + 4),
    );
    if need_sps && let Some(sps) = cached_sps {
        out.extend_from_slice(&ANNEXB_START_CODE);
        out.extend_from_slice(sps);
    }
    if need_pps && let Some(pps) = cached_pps {
        out.extend_from_slice(&ANNEXB_START_CODE);
        out.extend_from_slice(pps);
    }
    out.extend_from_slice(au);
    out
}

/// Parse an RFC 6381 WebCodecs AVC codec string (`avc1.PPCCLL`) from either an Annex-B Access
/// Unit or a raw SPS NAL unit (`[0x67, profile_idc, constraint_flags, level_idc, ...]`).
pub fn parse_avc_codec_string(data: &[u8]) -> Option<String> {
    // 1. Check Annex-B NAL units first.
    let nalus = iter_annexb_nalus(data);
    for nalu in nalus {
        if nalu.len() >= 4 && (nalu[0] & 0x1F) == 7 {
            return Some(format!(
                "avc1.{:02x}{:02x}{:02x}",
                nalu[1], nalu[2], nalu[3]
            ));
        }
    }
    // 2. Fallback: raw SPS NAL unit without start code.
    if data.len() >= 4 && (data[0] & 0x1F) == 7 {
        return Some(format!(
            "avc1.{:02x}{:02x}{:02x}",
            data[1], data[2], data[3]
        ));
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorEvent {
    pub visible: bool,
    pub x: f64,
    pub y: f64,
    pub shape: String,
}

/// Normalize an absolute desktop pixel coordinate `(abs_x, abs_y)` into `[0.0, 1.0]` relative to
/// `bounds` (either a Display or single Window). Coordinates outside `bounds` automatically clamp
/// and mark `visible = false` so single-window cursor overlays hide cleanly when the pointer
/// leaves the window.
#[allow(dead_code)]
pub fn normalize_cursor_position(
    bounds: TargetBounds,
    abs_x: i32,
    abs_y: i32,
    visible: bool,
    shape: impl Into<String>,
) -> Option<CursorEvent> {
    if bounds.width == 0 || bounds.height == 0 {
        return None;
    }
    let max_x = bounds.x.saturating_add(bounds.width as i32);
    let max_y = bounds.y.saturating_add(bounds.height as i32);
    let in_bounds = abs_x >= bounds.x && abs_x < max_x && abs_y >= bounds.y && abs_y < max_y;
    let denom_x = bounds.width.saturating_sub(1).max(1) as f64;
    let denom_y = bounds.height.saturating_sub(1).max(1) as f64;
    let nx = ((abs_x - bounds.x) as f64 / denom_x).clamp(0.0, 1.0);
    let ny = ((abs_y - bounds.y) as f64 / denom_y).clamp(0.0, 1.0);
    Some(CursorEvent {
        visible: visible && in_bounds,
        x: nx,
        y: ny,
        shape: shape.into(),
    })
}

/// Map normalized `[0.0, 1.0]` coordinates onto absolute screen coordinates for either a Display
/// or an individual Window (supporting negative multi-monitor coordinates).
pub fn map_normalized_to_screen(
    bounds: TargetBounds,
    nx: f64,
    ny: f64,
) -> Result<(i32, i32), String> {
    if bounds.width == 0 || bounds.height == 0 {
        return Err("active target bounds are empty".to_owned());
    }
    if !nx.is_finite() || !ny.is_finite() {
        return Err("non-finite normalized coordinates".to_owned());
    }
    let cx = nx.clamp(0.0, 1.0);
    let cy = ny.clamp(0.0, 1.0);
    let max_x = bounds.width.saturating_sub(1) as f64;
    let max_y = bounds.height.saturating_sub(1) as f64;
    let abs_x = bounds.x.saturating_add((cx * max_x).round() as i32);
    let abs_y = bounds.y.saturating_add((cy * max_y).round() as i32);
    Ok((abs_x, abs_y))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayDto {
    pub index: usize,
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

impl DisplayDto {
    pub fn bounds(&self) -> TargetBounds {
        TargetBounds {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowDto {
    pub id: u32,
    pub title: String,
    pub app_name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_index: Option<usize>,
}

impl WindowDto {
    pub fn bounds(&self) -> TargetBounds {
        TargetBounds {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamTarget {
    Display { index: usize },
    Window { id: u32 },
}

impl Default for StreamTarget {
    fn default() -> Self {
        Self::Display { index: 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CodecChoice {
    #[default]
    H264,
    Jpeg,
}

impl CodecChoice {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Jpeg => "jpeg",
        }
    }
}

fn default_max_w() -> u32 {
    1920
}
fn default_fps() -> u32 {
    60
}
fn default_bitrate_kbps() -> u32 {
    4000
}
fn default_button() -> String {
    "left".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Subscribe {
        #[serde(default)]
        target: StreamTarget,
        #[serde(default = "default_max_w")]
        max_w: u32,
        #[serde(default = "default_fps")]
        fps: u32,
        #[serde(default = "default_bitrate_kbps")]
        bitrate_kbps: u32,
        #[serde(default)]
        codec: CodecChoice,
    },
    Unsubscribe,
    RefreshTargets,
    Keyframe,
    Ping {
        t: u64,
    },
    Input(InputPayload),
    RtcOffer {
        sdp: String,
        #[serde(default)]
        target: StreamTarget,
        #[serde(default = "default_max_w")]
        max_w: u32,
        #[serde(default = "default_fps")]
        fps: u32,
        #[serde(default = "default_bitrate_kbps")]
        bitrate_kbps: u32,
    },
    RtcCandidate {
        candidate: String,
        #[serde(default)]
        #[allow(dead_code)]
        sdp_mid: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct InputPayload {
    pub kind: String,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default = "default_button")]
    pub button: String,
    #[serde(default)]
    pub dx: i32,
    #[serde(default)]
    pub dy: i32,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub modifiers: Vec<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Hello {
        version: &'static str,
        os: &'static str,
        arch: &'static str,
        can_control: bool,
        granted_scopes: Vec<String>,
        codec: &'static str,
        encoder: &'static str,
        displays: Vec<DisplayDto>,
        windows: Vec<WindowDto>,
    },
    Stream {
        codec: &'static str,
        encoder: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        avc_codec: Option<String>,
        width: u16,
        height: u16,
        target: StreamTarget,
        target_bounds: TargetBounds,
        can_control: bool,
        displays: Vec<DisplayDto>,
        windows: Vec<WindowDto>,
    },
    Targets {
        displays: Vec<DisplayDto>,
        windows: Vec<WindowDto>,
    },
    Pong {
        t: u64,
        server_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        encode_us: Option<u64>,
    },
    RtcAnswer {
        sdp: String,
    },
    RtcState {
        connected: bool,
        mode: &'static str,
    },
    Cursor {
        visible: bool,
        x: f64,
        y: f64,
        shape: String,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Compute an even scaled `(width, height)` preserving aspect ratio, clamped to `max_w` and
/// rounded down to multiples of 2 (minimum 16x16) for hardware H.264 compatibility.
#[allow(dead_code)]
pub fn compute_even_dimensions(src_w: u32, src_h: u32, max_w: u32) -> (u32, u32) {
    let sw = src_w.max(16);
    let sh = src_h.max(16);
    let max_w = max_w.clamp(320, 3840);
    let (w, h) = if sw > max_w {
        let scaled_h = ((u64::from(sh) * u64::from(max_w)) / u64::from(sw)).max(16) as u32;
        (max_w, scaled_h)
    } else {
        (sw, sh)
    };
    let even_w = (w & !1).max(16);
    let even_h = (h & !1).max(16);
    (even_w, even_h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_frame_roundtrip_big_endian_header() {
        let hdr = FrameHeader::new(true, true, 42, 1_234_567_890, 1920, 1080);
        let payload = [0x00, 0x00, 0x00, 0x01, 0x67, 0x4d, 0x00, 0x2a];
        let pkt = encode_frame_packet(&hdr, &payload);

        assert_eq!(pkt.len(), FRAME_HEADER_LEN + payload.len());
        assert_eq!(&pkt[0..2], b"AX");
        assert_eq!(pkt[2], 1);
        assert_eq!(pkt[3], FLAG_KEYFRAME | FLAG_H264_ANNEXB);
        assert_eq!(&pkt[4..8], &42u32.to_be_bytes());
        assert_eq!(&pkt[8..16], &1_234_567_890u64.to_be_bytes());
        assert_eq!(&pkt[16..18], &1920u16.to_be_bytes());
        assert_eq!(&pkt[18..20], &1080u16.to_be_bytes());

        let (dec_hdr, dec_payload) = decode_frame_packet(&pkt).expect("decode valid frame");
        assert_eq!(dec_hdr, hdr);
        assert!(dec_hdr.is_keyframe());
        assert!(dec_hdr.is_h264());
        assert_eq!(dec_payload, &payload);

        // JPEG delta packet
        let jpeg_hdr = FrameHeader::new(false, false, 7, 999, 1280, 720);
        let jpeg_pkt = encode_frame_packet(&jpeg_hdr, b"\xff\xd8\xff\xd9");
        let (dec2, p2) = decode_frame_packet(&jpeg_pkt).expect("decode jpeg");
        assert!(!dec2.is_keyframe());
        assert!(!dec2.is_h264());
        assert_eq!(dec2.width, 1280);
        assert_eq!(dec2.height, 720);
        assert_eq!(p2, b"\xff\xd8\xff\xd9");

        // Error cases
        assert!(decode_frame_packet(&pkt[..10]).is_err());
        let mut bad_magic = pkt.to_vec();
        bad_magic[0] = b'Z';
        assert!(decode_frame_packet(&bad_magic).is_err());
        let mut bad_ver = pkt.to_vec();
        bad_ver[2] = 9;
        assert!(decode_frame_packet(&bad_ver).is_err());
    }

    #[test]
    fn avcc_to_annexb_prepends_sps_pps_and_parses_avc_codec_string() {
        let sps: &[u8] = &[0x67, 0x4d, 0x40, 0x2a, 0x96, 0x54];
        let pps: &[u8] = &[0x68, 0xee, 0x3c, 0x80];
        let idr: &[u8] = &[0x65, 0x88, 0x84, 0x01, 0x02];

        // Build AVCC payload with 4-byte length prefix containing only the IDR NALU.
        let mut avcc = Vec::new();
        avcc.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        avcc.extend_from_slice(idr);

        let annexb = avcc_to_annexb(&avcc, 4, &[sps, pps], true).expect("avcc->annexb");
        assert!(annexb.starts_with(&ANNEXB_START_CODE));
        let nalus = iter_annexb_nalus(&annexb);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0], sps);
        assert_eq!(nalus[1], pps);
        assert_eq!(nalus[2], idr);
        assert!(annexb_contains_idr(&annexb));

        // Verify RFC 6381 codec string extraction from both Annex-B and raw SPS.
        assert_eq!(
            parse_avc_codec_string(&annexb).as_deref(),
            Some("avc1.4d402a")
        );
        assert_eq!(parse_avc_codec_string(sps).as_deref(), Some("avc1.4d402a"));

        // Delta frame should NOT prepend SPS/PPS.
        let p_slice: &[u8] = &[0x41, 0x9a, 0x22, 0x11];
        let mut avcc_delta = Vec::new();
        avcc_delta.extend_from_slice(&(p_slice.len() as u32).to_be_bytes());
        avcc_delta.extend_from_slice(p_slice);
        let annexb_delta =
            avcc_to_annexb(&avcc_delta, 4, &[sps, pps], false).expect("delta annexb");
        let delta_nalus = iter_annexb_nalus(&annexb_delta);
        assert_eq!(delta_nalus.len(), 1);
        assert_eq!(delta_nalus[0], p_slice);
        assert!(!annexb_contains_idr(&annexb_delta));

        // Ensure helper prepends cached SPS/PPS onto IDR-only Annex-B AU.
        let mut idr_only = Vec::new();
        idr_only.extend_from_slice(&ANNEXB_START_CODE);
        idr_only.extend_from_slice(idr);
        let packed = ensure_annexb_keyframe_param_sets(&idr_only, Some(sps), Some(pps));
        let packed_nalus = iter_annexb_nalus(&packed);
        assert_eq!(packed_nalus.len(), 3);
        assert_eq!(packed_nalus[0], sps);
        assert_eq!(packed_nalus[1], pps);
        assert_eq!(packed_nalus[2], idr);
        // Idempotent when already present.
        let packed_again = ensure_annexb_keyframe_param_sets(&packed, Some(sps), Some(pps));
        assert_eq!(packed_again, packed);
    }

    #[test]
    fn normalized_coordinate_mapping_display_and_window_bounds() {
        // Primary display (0,0, 1920x1080)
        let primary = TargetBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(map_normalized_to_screen(primary, 0.0, 0.0).unwrap(), (0, 0));
        assert_eq!(
            map_normalized_to_screen(primary, 1.0, 1.0).unwrap(),
            (1919, 1079)
        );
        assert_eq!(
            map_normalized_to_screen(primary, 0.5, 0.5).unwrap(),
            (960, 540)
        );

        // Secondary monitor positioned left of primary (negative origin)
        let left_display = TargetBounds {
            x: -2560,
            y: 120,
            width: 2560,
            height: 1440,
        };
        assert_eq!(
            map_normalized_to_screen(left_display, 0.0, 0.0).unwrap(),
            (-2560, 120)
        );
        assert_eq!(
            map_normalized_to_screen(left_display, 1.0, 1.0).unwrap(),
            (-1, 1559)
        );

        // Single window positioned at offset (300, 180) with size 800x600
        let window = TargetBounds {
            x: 300,
            y: 180,
            width: 800,
            height: 600,
        };
        assert_eq!(
            map_normalized_to_screen(window, 0.0, 0.0).unwrap(),
            (300, 180)
        );
        assert_eq!(
            map_normalized_to_screen(window, 0.5, 0.25).unwrap(),
            (700, 330)
        );
        assert_eq!(
            map_normalized_to_screen(window, 1.0, 1.0).unwrap(),
            (1099, 779)
        );
        // Out-of-range coordinates clamp safely
        assert_eq!(
            map_normalized_to_screen(window, -0.5, 2.0).unwrap(),
            (300, 779)
        );
        // Invalid inputs rejected
        assert!(map_normalized_to_screen(window, f64::NAN, 0.5).is_err());
        assert!(
            map_normalized_to_screen(
                TargetBounds {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 600
                },
                0.5,
                0.5
            )
            .is_err()
        );

        assert_eq!(compute_even_dimensions(3024, 1964, 1920), (1920, 1246));
        assert_eq!(compute_even_dimensions(801, 601, 1920), (800, 600));
    }

    #[test]
    fn cursor_normalization_display_negative_monitor_and_window_bounds() {
        let primary = TargetBounds {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        };
        let c = normalize_cursor_position(primary, 0, 0, true, "default").unwrap();
        assert!(c.visible);
        assert_eq!(c.x, 0.0);
        assert_eq!(c.y, 0.0);
        assert_eq!(c.shape, "default");

        let c_end = normalize_cursor_position(primary, 2559, 1439, true, "pointer").unwrap();
        assert!(c_end.visible);
        assert!((c_end.x - 1.0).abs() < 1e-9);
        assert!((c_end.y - 1.0).abs() < 1e-9);
        assert_eq!(c_end.shape, "pointer");

        // Secondary display on the left (negative origin).
        let left = TargetBounds {
            x: -1920,
            y: 100,
            width: 1920,
            height: 1080,
        };
        let c_left = normalize_cursor_position(left, -960, 640, true, "text").unwrap();
        assert!(c_left.visible);
        assert!((c_left.x - (960.0 / 1919.0)).abs() < 1e-9);
        assert!((c_left.y - (540.0 / 1079.0)).abs() < 1e-9);

        // Single window: pointer inside vs outside bounds.
        let win = TargetBounds {
            x: 400,
            y: 200,
            width: 800,
            height: 600,
        };
        let inside = normalize_cursor_position(win, 800, 500, true, "default").unwrap();
        assert!(inside.visible);
        assert!((inside.x - (400.0 / 799.0)).abs() < 1e-9);
        assert!((inside.y - (300.0 / 599.0)).abs() < 1e-9);

        let outside = normalize_cursor_position(win, 200, 500, true, "default").unwrap();
        assert!(!outside.visible);
        assert_eq!(outside.x, 0.0);

        let hidden = normalize_cursor_position(win, 800, 500, false, "default").unwrap();
        assert!(!hidden.visible);

        // Empty bounds rejected cleanly.
        assert!(
            normalize_cursor_position(
                TargetBounds {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 600
                },
                10,
                10,
                true,
                "default"
            )
            .is_none()
        );
    }
}
