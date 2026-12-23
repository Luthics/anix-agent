//! macOS capture backend: zero-copy ScreenCaptureKit + VideoToolbox hardware H.264
//! (plus BGRA->JPEG fallback when the client explicitly requests `jpeg`).

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;
use serde::Deserialize;

use crate::capture::{CaptureConfig, CaptureSession, EncodedFrame, FrameSink, TargetList};
use crate::protocol::{
    CodecChoice, DisplayDto, StreamTarget, TargetBounds, WindowDto, parse_avc_codec_string,
};

#[repr(C)]
struct AnixCaptureParams {
    target_kind: i32,
    target_id: u32,
    max_w: u32,
    fps: u32,
    bitrate_kbps: u32,
    codec_mode: i32,
}

#[repr(C)]
struct AnixEncodedFrameC {
    data: *const u8,
    len: usize,
    width: u32,
    height: u32,
    stride: u32,
    timestamp_us: u64,
    encode_us: u64,
    is_keyframe: i32,
    is_h264: i32,
    bounds_x: i32,
    bounds_y: i32,
    bounds_w: u32,
    bounds_h: u32,
}

#[repr(C)]
struct AnixMacStream {
    _private: [u8; 0],
}

type AnixFrameCallback = extern "C" fn(ctx: *mut c_void, frame: *const AnixEncodedFrameC);
type AnixErrorCallback = extern "C" fn(ctx: *mut c_void, error_msg: *const c_char);

unsafe extern "C" {
    fn anix_macos_list_targets_json(out_json: *mut *mut c_char, out_error: *mut *mut c_char)
    -> i32;
    fn anix_macos_free(ptr: *mut c_void);

    fn anix_macos_stream_start(
        params: *const AnixCaptureParams,
        frame_cb: AnixFrameCallback,
        error_cb: AnixErrorCallback,
        ctx: *mut c_void,
        out_init_width: *mut u32,
        out_init_height: *mut u32,
        out_bounds_x: *mut i32,
        out_bounds_y: *mut i32,
        out_bounds_w: *mut u32,
        out_bounds_h: *mut u32,
        out_error: *mut *mut c_char,
    ) -> *mut AnixMacStream;

    fn anix_macos_stream_request_keyframe(stream: *mut AnixMacStream);
    fn anix_macos_stream_stop(stream: *mut AnixMacStream);

    #[cfg(test)]
    fn anix_macos_selftest_vt_h264(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        frame_count: u32,
        frame_cb: AnixFrameCallback,
        ctx: *mut c_void,
        out_error: *mut *mut c_char,
    ) -> i32;
}

fn take_c_string(ptr: *mut c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { anix_macos_free(ptr as *mut c_void) };
    s
}

#[derive(Deserialize)]
struct RawTargetList {
    displays: Vec<DisplayDto>,
    windows: Vec<WindowDto>,
}

pub fn default_capabilities() -> (&'static str, &'static str) {
    ("h264", "videotoolbox")
}

pub fn enumerate_targets() -> Result<TargetList, String> {
    let mut json_ptr: *mut c_char = std::ptr::null_mut();
    let mut err_ptr: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { anix_macos_list_targets_json(&mut json_ptr, &mut err_ptr) };
    if rc != 0 {
        let err = take_c_string(err_ptr);
        if !json_ptr.is_null() {
            unsafe { anix_macos_free(json_ptr as *mut c_void) };
        }
        return Err(if err.is_empty() {
            "ScreenCaptureKit enumeration failed".to_owned()
        } else {
            err
        });
    }
    let json_str = take_c_string(json_ptr);
    let parsed: RawTargetList = serde_json::from_str(&json_str)
        .map_err(|e| format!("parse macOS target list JSON: {e}"))?;
    Ok(TargetList {
        displays: parsed.displays,
        windows: parsed.windows,
    })
}

struct CallbackState {
    sink: FrameSink,
    stopped: AtomicBool,
    last_avc_codec: Mutex<Option<String>>,
}

extern "C" fn on_macos_frame(ctx: *mut c_void, frame_ptr: *const AnixEncodedFrameC) {
    if ctx.is_null() || frame_ptr.is_null() {
        return;
    }
    let state = unsafe { &*(ctx as *const CallbackState) };
    if state.stopped.load(Ordering::Relaxed) {
        return;
    }
    let f = unsafe { &*frame_ptr };
    if f.data.is_null() || f.len == 0 || f.width == 0 || f.height == 0 {
        return;
    }
    let raw_slice = unsafe { std::slice::from_raw_parts(f.data, f.len) };
    let bounds = TargetBounds {
        x: f.bounds_x,
        y: f.bounds_y,
        width: f.bounds_w,
        height: f.bounds_h,
    };

    if f.is_h264 != 0 {
        let is_keyframe = f.is_keyframe != 0;
        let avc_codec = if is_keyframe {
            let parsed = parse_avc_codec_string(raw_slice);
            if let Some(ref c) = parsed
                && let Ok(mut guard) = state.last_avc_codec.lock()
            {
                *guard = Some(c.clone());
            }
            parsed
        } else {
            state.last_avc_codec.lock().ok().and_then(|g| g.clone())
        };
        let encoded = EncodedFrame {
            codec: CodecChoice::H264,
            encoder: "videotoolbox",
            avc_codec,
            is_keyframe,
            width: f.width.min(u32::from(u16::MAX)) as u16,
            height: f.height.min(u32::from(u16::MAX)) as u16,
            timestamp_us: f.timestamp_us,
            encode_us: f.encode_us,
            data: Bytes::copy_from_slice(raw_slice),
            target_bounds: bounds,
        };
        state.sink.push_frame(encoded);
    } else {
        // Explicit JPEG fallback mode: convert BGRA bytes from SCStream directly into JPEG.
        let t0 = std::time::Instant::now();
        let w = f.width as usize;
        let h = f.height as usize;
        let stride = (f.stride as usize).max(w * 4);
        if raw_slice.len() < stride * h {
            return;
        }
        let mut rgb = Vec::with_capacity(w * h * 3);
        for row in 0..h {
            let row_slice = &raw_slice[row * stride..row * stride + w * 4];
            for px in row_slice.as_chunks::<4>().0 {
                rgb.push(px[2]); // R
                rgb.push(px[1]); // G
                rgb.push(px[0]); // B
            }
        }
        let Some(img) = RgbImage::from_raw(f.width, f.height, rgb) else {
            return;
        };
        let mut jpeg = Vec::with_capacity(64 * 1024);
        let mut enc = JpegEncoder::new_with_quality(&mut jpeg, 74);
        if enc.encode_image(&img).is_err() {
            return;
        }
        let encoded = EncodedFrame {
            codec: CodecChoice::Jpeg,
            encoder: "sck_jpeg",
            avc_codec: None,
            is_keyframe: true,
            width: f.width.min(u32::from(u16::MAX)) as u16,
            height: f.height.min(u32::from(u16::MAX)) as u16,
            timestamp_us: f.timestamp_us,
            encode_us: t0.elapsed().as_micros() as u64,
            data: Bytes::from(jpeg),
            target_bounds: bounds,
        };
        state.sink.push_frame(encoded);
    }
}

extern "C" fn on_macos_error(ctx: *mut c_void, error_msg: *const c_char) {
    if ctx.is_null() {
        return;
    }
    let state = unsafe { &*(ctx as *const CallbackState) };
    if state.stopped.load(Ordering::Relaxed) {
        return;
    }
    let msg = if error_msg.is_null() {
        "macOS screen capture interrupted".to_owned()
    } else {
        unsafe { CStr::from_ptr(error_msg) }
            .to_string_lossy()
            .into_owned()
    };
    state.sink.push_error(msg);
}

struct MacCaptureHandle {
    raw: *mut AnixMacStream,
    cb_state: *mut CallbackState,
}

unsafe impl Send for MacCaptureHandle {}

pub struct MacCaptureSession {
    handle: Mutex<Option<MacCaptureHandle>>,
    init_width: u16,
    init_height: u16,
    init_bounds: TargetBounds,
    codec: CodecChoice,
    encoder: &'static str,
}

impl MacCaptureSession {
    pub fn start(
        config: &CaptureConfig,
        sink: FrameSink,
    ) -> Result<Arc<dyn CaptureSession>, String> {
        let (target_kind, target_id) = match config.target {
            StreamTarget::Display { index } => (0, index as u32),
            StreamTarget::Window { id } => (1, id),
        };
        let codec_mode = match config.codec {
            CodecChoice::H264 => 0,
            CodecChoice::Jpeg => 1,
        };
        let params = AnixCaptureParams {
            target_kind,
            target_id,
            max_w: config.max_w,
            fps: config.fps,
            bitrate_kbps: config.bitrate_kbps,
            codec_mode,
        };

        let cb_state = Box::into_raw(Box::new(CallbackState {
            sink,
            stopped: AtomicBool::new(false),
            last_avc_codec: Mutex::new(None),
        }));

        let mut init_w = 0u32;
        let mut init_h = 0u32;
        let mut bx = 0i32;
        let mut by = 0i32;
        let mut bw = 0u32;
        let mut bh = 0u32;
        let mut err_ptr: *mut c_char = std::ptr::null_mut();

        let raw = unsafe {
            anix_macos_stream_start(
                &params,
                on_macos_frame,
                on_macos_error,
                cb_state as *mut c_void,
                &mut init_w,
                &mut init_h,
                &mut bx,
                &mut by,
                &mut bw,
                &mut bh,
                &mut err_ptr,
            )
        };

        if raw.is_null() {
            // Safe to reclaim cb_state since start failed and no stream was created.
            unsafe {
                drop(Box::from_raw(cb_state));
            }
            let err = take_c_string(err_ptr);
            return Err(if err.is_empty() {
                "failed starting macOS ScreenCaptureKit stream".to_owned()
            } else {
                err
            });
        }

        let (codec, encoder) = match config.codec {
            CodecChoice::H264 => (CodecChoice::H264, "videotoolbox"),
            CodecChoice::Jpeg => (CodecChoice::Jpeg, "sck_jpeg"),
        };

        Ok(Arc::new(Self {
            handle: Mutex::new(Some(MacCaptureHandle { raw, cb_state })),
            init_width: init_w.min(u32::from(u16::MAX)) as u16,
            init_height: init_h.min(u32::from(u16::MAX)) as u16,
            init_bounds: TargetBounds {
                x: bx,
                y: by,
                width: bw,
                height: bh,
            },
            codec,
            encoder,
        }))
    }
}

impl CaptureSession for MacCaptureSession {
    fn codec(&self) -> CodecChoice {
        self.codec
    }

    fn encoder_name(&self) -> &'static str {
        self.encoder
    }

    fn initial_dimensions(&self) -> (u16, u16) {
        (self.init_width, self.init_height)
    }

    fn initial_bounds(&self) -> TargetBounds {
        self.init_bounds
    }

    fn request_keyframe(&self) {
        if let Ok(guard) = self.handle.lock()
            && let Some(ref h) = *guard
        {
            unsafe { anix_macos_stream_request_keyframe(h.raw) };
        }
    }

    fn stop(&self) {
        let taken = self.handle.lock().ok().and_then(|mut g| g.take());
        if let Some(h) = taken {
            unsafe {
                (*h.cb_state).stopped.store(true, Ordering::SeqCst);
                // Synchronously stops SCStream, drains serial capture queue, and invalidates
                // VTCompressionSession before returning — guarantees no callbacks can touch cb_state.
                anix_macos_stream_stop(h.raw);
                drop(Box::from_raw(h.cb_state));
            }
        }
    }
}

impl Drop for MacCaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        ANNEXB_START_CODE, FrameHeader, decode_frame_packet, encode_frame_packet, iter_annexb_nalus,
    };

    struct CollectedVtFrame {
        is_key: bool,
        ts_us: u64,
        enc_us: u64,
        data: Vec<u8>,
    }

    struct VtSelftestCollector {
        frames: Mutex<Vec<CollectedVtFrame>>,
    }

    extern "C" fn collect_vt_frame(ctx: *mut c_void, frame_ptr: *const AnixEncodedFrameC) {
        let col = unsafe { &*(ctx as *const VtSelftestCollector) };
        let f = unsafe { &*frame_ptr };
        let data = unsafe { std::slice::from_raw_parts(f.data, f.len) }.to_vec();
        col.frames.lock().unwrap().push(CollectedVtFrame {
            is_key: f.is_keyframe != 0,
            ts_us: f.timestamp_us,
            enc_us: f.encode_us,
            data,
        });
    }

    #[test]
    fn videotoolbox_hardware_h264_emits_annexb_sps_pps_idr_and_deltas() {
        let collector = VtSelftestCollector {
            frames: Mutex::new(Vec::new()),
        };
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let t0 = std::time::Instant::now();
        let rc = unsafe {
            anix_macos_selftest_vt_h264(
                1920,
                1080,
                60,
                4000,
                30,
                collect_vt_frame,
                &collector as *const VtSelftestCollector as *mut c_void,
                &mut err_ptr,
            )
        };
        let elapsed = t0.elapsed();
        assert_eq!(
            rc,
            0,
            "VideoToolbox selftest failed: {}",
            take_c_string(err_ptr)
        );

        let frames = collector.frames.lock().unwrap();
        assert!(
            frames.len() >= 25,
            "expected >= 25 encoded H.264 frames from 30 inputs, got {}",
            frames.len()
        );

        let mut key_sizes = Vec::new();
        let mut delta_sizes = Vec::new();
        let mut enc_us_list = Vec::new();
        let mut avc_codec = None;

        for (idx, frame) in frames.iter().enumerate() {
            let is_key = frame.is_key;
            let ts_us = frame.ts_us;
            let enc_us = frame.enc_us;
            let data = &frame.data;
            assert!(
                data.starts_with(&ANNEXB_START_CODE),
                "frame {idx} must start with Annex-B 00 00 00 01"
            );
            enc_us_list.push(enc_us);
            let nalus = iter_annexb_nalus(data);
            let types: Vec<u8> = nalus.iter().map(|n| n[0] & 0x1F).collect();

            if is_key {
                key_sizes.push(data.len());
                assert!(
                    types.contains(&7) && types.contains(&8) && types.contains(&5),
                    "keyframe {idx} missing SPS(7)/PPS(8)/IDR(5), got {types:?}"
                );
                let parsed =
                    parse_avc_codec_string(data).expect("parse avc1 from VideoToolbox SPS");
                assert!(
                    parsed.starts_with("avc1.4d"),
                    "expected H.264 Main profile, got {parsed}"
                );
                avc_codec = Some(parsed);
            } else {
                delta_sizes.push(data.len());
                assert!(
                    types.contains(&1),
                    "delta frame {idx} missing non-IDR slice(1), got {types:?}"
                );
            }

            // Round-trip through 20-byte AX binary wire packet.
            let hdr = FrameHeader::new(is_key, true, idx as u32 + 1, ts_us, 1920, 1080);
            let pkt = encode_frame_packet(&hdr, data);
            let (dec_hdr, dec_body) = decode_frame_packet(&pkt).expect("decode AX packet");
            assert_eq!(dec_hdr, hdr);
            assert_eq!(dec_body, data.as_slice());
        }

        // Frame 0 and frame 15 were forced IDR keyframes.
        assert!(
            key_sizes.len() >= 2,
            "expected >= 2 keyframes, got {}",
            key_sizes.len()
        );
        assert!(
            delta_sizes.len() >= 20,
            "expected >= 20 delta P-frames, got {}",
            delta_sizes.len()
        );

        let avg_key_kb = key_sizes.iter().sum::<usize>() as f64 / key_sizes.len() as f64 / 1024.0;
        let avg_delta_kb =
            delta_sizes.iter().sum::<usize>() as f64 / delta_sizes.len() as f64 / 1024.0;
        let avg_enc_ms = enc_us_list.iter().sum::<u64>() as f64 / enc_us_list.len() as f64 / 1000.0;
        let fps = frames.len() as f64 / elapsed.as_secs_f64();
        eprintln!(
            "[VT-HW-1080p] frames={} ({:.1} fps wall) codec={} avg_encode={:.2}ms key_avg={:.1}KB (n={}) delta_avg={:.1}KB (n={})",
            frames.len(),
            fps,
            avc_codec.unwrap_or_default(),
            avg_enc_ms,
            avg_key_kb,
            key_sizes.len(),
            avg_delta_kb,
            delta_sizes.len(),
        );
    }
}
