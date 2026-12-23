//! Windows capture backend: Persistent DXGI Desktop Duplication + Windows Media Foundation
//! Hardware H.264 MFT (with automatic software MFT -> JPEG fallback) and single-window targeting.

use std::ffi::c_void;
use std::mem::{ManuallyDrop, size_of};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFShutdown, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR,
    eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, PWSTR};

use crate::capture::{CaptureConfig, CaptureSession, EncodedFrame, FrameSink, TargetList};
use crate::protocol::{
    CodecChoice, DisplayDto, StreamTarget, TargetBounds, WindowDto, annexb_contains_idr,
    compute_even_dimensions, ensure_annexb_keyframe_param_sets, extract_sps_pps_from_annexb,
    parse_avc_codec_string,
};

pub fn default_capabilities() -> (&'static str, &'static str) {
    ("h264", "mf_h264")
}

struct ComMfGuard {
    com_ok: bool,
    mf_ok: bool,
}

impl ComMfGuard {
    fn init() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK (0) or S_FALSE (1) or RPC_E_CHANGED_MODE (0x80010106)
        let com_ok = hr.is_ok();
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| format!("MFStartup failed: {e}"))?;
        Ok(Self {
            com_ok,
            mf_ok: true,
        })
    }
}

impl Drop for ComMfGuard {
    fn drop(&mut self) {
        if self.mf_ok {
            let _ = unsafe { MFShutdown() };
        }
        if self.com_ok {
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Clone)]
struct WinDisplayEntry {
    dto: DisplayDto,
    adapter_idx: u32,
    output_idx: u32,
}

fn enumerate_displays_internal() -> Result<Vec<WinDisplayEntry>, String> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
    let mut entries = Vec::new();
    let mut adapter_idx = 0u32;

    loop {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
            Ok(a) => a,
            Err(_) => break,
        };
        let mut output_idx = 0u32;
        loop {
            let output = match unsafe { adapter.EnumOutputs(output_idx) } {
                Ok(o) => o,
                Err(_) => break,
            };
            if let Ok(desc) = unsafe { output.GetDesc() }
                && desc.AttachedToDesktop.as_bool()
            {
                let r = desc.DesktopCoordinates;
                let width = (r.right - r.left).max(0) as u32;
                let height = (r.bottom - r.top).max(0) as u32;
                if width > 0 && height > 0 {
                    let raw_name: Vec<u16> = desc
                        .DeviceName
                        .iter()
                        .copied()
                        .take_while(|&c| c != 0)
                        .collect();
                    let dev_name = String::from_utf16_lossy(&raw_name);
                    let idx = entries.len();
                    let name = if dev_name.is_empty() {
                        format!("Display {}", idx + 1)
                    } else {
                        format!("Display {} ({dev_name})", idx + 1)
                    };
                    entries.push(WinDisplayEntry {
                        dto: DisplayDto {
                            index: idx,
                            id: (adapter_idx << 16) | output_idx,
                            name,
                            x: r.left,
                            y: r.top,
                            width,
                            height,
                            scale_factor: 1.0,
                            is_primary: r.left == 0 && r.top == 0,
                        },
                        adapter_idx,
                        output_idx,
                    });
                }
            }
            output_idx += 1;
        }
        adapter_idx += 1;
    }

    if entries.is_empty() {
        return Err("no attached DXGI displays found".to_owned());
    }
    Ok(entries)
}

fn query_window_bounds(hwnd: HWND) -> Option<TargetBounds> {
    let mut rect = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if !dwm_ok && unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return None;
    }
    let w = (rect.right - rect.left).max(0) as u32;
    let h = (rect.bottom - rect.top).max(0) as u32;
    if w < 16 || h < 16 {
        return None;
    }
    Some(TargetBounds {
        x: rect.left,
        y: rect.top,
        width: w,
        height: h,
    })
}

fn process_name_for_hwnd(hwnd: HWND) -> String {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return String::new();
    }
    let Ok(proc_handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return String::new();
    };
    let mut buf = vec![0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            proc_handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok();
    let _ = unsafe { CloseHandle(proc_handle) };
    if !ok || len == 0 {
        return String::new();
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    std::path::Path::new(&full)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned()
}

fn best_display_index(displays: &[DisplayDto], bounds: TargetBounds) -> Option<usize> {
    let wx1 = bounds.x;
    let wy1 = bounds.y;
    let wx2 = bounds.x.saturating_add(bounds.width as i32);
    let wy2 = bounds.y.saturating_add(bounds.height as i32);

    let mut best: Option<(usize, i64)> = None;
    for d in displays {
        let dx1 = d.x;
        let dy1 = d.y;
        let dx2 = d.x.saturating_add(d.width as i32);
        let dy2 = d.y.saturating_add(d.height as i32);
        let ix = (wx2.min(dx2) - wx1.max(dx1)).max(0) as i64;
        let iy = (wy2.min(dy2) - wy1.max(dy1)).max(0) as i64;
        let area = ix * iy;
        if area > 0 && best.is_none_or(|(_, a)| area > a) {
            best = Some((d.index, area));
        }
    }
    best.map(|(i, _)| i)
}

struct EnumWindowsCtx<'a> {
    displays: &'a [DisplayDto],
    out: Vec<WindowDto>,
}

unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumWindowsCtx<'_>) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return BOOL(1);
    }
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return BOOL(1);
    }
    let mut cloaked: u32 = 0;
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked != 0
    {
        return BOOL(1);
    }

    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    if title_len <= 0 {
        return BOOL(1);
    }
    let mut title_buf = vec![0u16; (title_len as usize) + 2];
    let copied = unsafe { GetWindowTextW(hwnd, &mut title_buf) };
    if copied <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&title_buf[..copied as usize])
        .trim()
        .to_owned();
    if title.is_empty() {
        return BOOL(1);
    }

    let Some(bounds) = query_window_bounds(hwnd) else {
        return BOOL(1);
    };
    if bounds.width < 64 || bounds.height < 64 {
        return BOOL(1);
    }

    let app_name = process_name_for_hwnd(hwnd);
    let display_index = best_display_index(ctx.displays, bounds);
    ctx.out.push(WindowDto {
        id: hwnd.0 as usize as u32,
        title,
        app_name,
        x: bounds.x,
        y: bounds.y,
        width: bounds.width,
        height: bounds.height,
        display_index,
    });
    BOOL(1)
}

pub fn enumerate_targets() -> Result<TargetList, String> {
    let entries = enumerate_displays_internal()?;
    let displays: Vec<DisplayDto> = entries.into_iter().map(|e| e.dto).collect();
    let mut ctx = EnumWindowsCtx {
        displays: &displays,
        out: Vec::new(),
    };
    let _ = unsafe { EnumWindows(Some(enum_window_proc), LPARAM(&mut ctx as *mut _ as isize)) };
    let windows = ctx.out;
    Ok(TargetList { displays, windows })
}

// ---------------------------------------------------------------------------
// Media Foundation Hardware H.264 MFT Encoder (supports both Async HW & Sync MFT)
// ---------------------------------------------------------------------------

struct MfH264Encoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    need_input_credits: usize,
    provides_samples: bool,
    out_buf_size: u32,
    width: u32,
    height: u32,
    fps: u32,
    encoder_name: &'static str,
    cached_sps: Option<Vec<u8>>,
    cached_pps: Option<Vec<u8>>,
}

fn pack_u64_ratio(hi: u32, lo: u32) -> u64 {
    ((u64::from(hi)) << 32) | u64::from(lo)
}

impl MfH264Encoder {
    fn try_create(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self, String> {
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        // Pass 1: prefer hardware GPU encoder MFTs (NVENC / Intel QSV / AMD AMF).
        let hw_flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        if let Ok(enc) = Self::try_create_with_flags(
            hw_flags,
            &out_info,
            width,
            height,
            fps,
            bitrate_kbps,
            "mf_h264",
        ) {
            return Ok(enc);
        }

        // Pass 2: fallback to software Media Foundation H.264 MFT.
        let sw_flags = MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        );
        Self::try_create_with_flags(
            sw_flags,
            &out_info,
            width,
            height,
            fps,
            bitrate_kbps,
            "mf_h264_sw",
        )
    }

    fn try_create_with_flags(
        flags: MFT_ENUM_FLAG,
        out_info: &MFT_REGISTER_TYPE_INFO,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        encoder_name: &'static str,
    ) -> Result<Self, String> {
        let mut raw_activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(out_info as *const MFT_REGISTER_TYPE_INFO),
                &mut raw_activates,
                &mut count,
            )
        }
        .map_err(|e| format!("MFTEnumEx({encoder_name}): {e}"))?;

        if raw_activates.is_null() || count == 0 {
            if !raw_activates.is_null() {
                unsafe { CoTaskMemFree(Some(raw_activates as *const c_void)) };
            }
            return Err(format!(
                "no Media Foundation H.264 MFT found for {encoder_name}"
            ));
        }

        let slice = unsafe { std::slice::from_raw_parts_mut(raw_activates, count as usize) };
        let mut last_err = format!("failed activating {encoder_name} MFT");
        let mut created = None;

        for slot in slice.iter_mut() {
            let Some(act) = slot.take() else {
                continue;
            };
            match Self::init_from_activate(&act, width, height, fps, bitrate_kbps, encoder_name) {
                Ok(enc) => {
                    created = Some(enc);
                    break;
                }
                Err(err) => {
                    last_err = err;
                }
            }
        }

        // Release any remaining activates & free COM array memory.
        for slot in slice.iter_mut() {
            let _ = slot.take();
        }
        unsafe { CoTaskMemFree(Some(raw_activates as *const c_void)) };

        created.ok_or(last_err)
    }

    fn init_from_activate(
        activate: &IMFActivate,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        encoder_name: &'static str,
    ) -> Result<Self, String> {
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.map_err(|e| format!("ActivateObject: {e}"))?;

        let mut is_async = false;
        if let Ok(attrs) = unsafe { transform.GetAttributes() }
            && unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0
        {
            unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                .map_err(|e| format!("unlock async MFT: {e}"))?;
            is_async = true;
        }

        let event_gen = if is_async {
            Some(
                transform
                    .cast::<IMFMediaEventGenerator>()
                    .map_err(|e| format!("cast IMFMediaEventGenerator: {e}"))?,
            )
        } else {
            None
        };

        let bitrate_bps = bitrate_kbps.clamp(250, 50_000) * 1000;
        let codec_api = transform.cast::<ICodecAPI>().ok();
        if let Some(ref api) = codec_api {
            let low_lat = VARIANT::from(true);
            let _ = unsafe { api.SetValue(&CODECAPI_AVLowLatencyMode, &low_lat) };
            let b_frames = VARIANT::from(0u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &b_frames) };
            let rc_mode = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_mode) };
            let br = VARIANT::from(bitrate_bps);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &br) };
            let gop = VARIANT::from(fps.clamp(1, 120) * 4);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop) };
        }

        // Output type: H.264 Main Profile, progressive, Annex-B.
        let out_type =
            unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType(out): {e}"))?;
        (|| -> windows::core::Result<()> {
            unsafe {
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
                out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_ratio(width, height))?;
                out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64_ratio(fps, 1))?;
                out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64_ratio(1, 1))?;
                let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
                transform.SetOutputType(0, &out_type, 0)?;
            }
            Ok(())
        })()
        .map_err(|e| format!("SetOutputType(H264): {e}"))?;

        // Input type: NV12 progressive matching output dimensions.
        let in_type =
            unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType(in): {e}"))?;
        (|| -> windows::core::Result<()> {
            unsafe {
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64_ratio(width, height))?;
                in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64_ratio(fps, 1))?;
                in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64_ratio(1, 1))?;
                transform.SetInputType(0, &in_type, 0)?;
            }
            Ok(())
        })()
        .map_err(|e| format!("SetInputType(NV12): {e}"))?;

        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
        let provides_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let out_buf_size = stream_info.cbSize.max(width * height);

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        Ok(Self {
            transform,
            codec_api,
            event_gen,
            is_async,
            need_input_credits: 0,
            provides_samples,
            out_buf_size,
            width,
            height,
            fps,
            encoder_name,
            cached_sps: None,
            cached_pps: None,
        })
    }

    fn encode_nv12(
        &mut self,
        nv12: &[u8],
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Vec<(Vec<u8>, bool)>, String> {
        if force_keyframe && let Some(ref api) = self.codec_api {
            let one = VARIANT::from(1u32);
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &one) };
        }

        let sample = unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample: {e}"))?;
        let mem_buf = unsafe { MFCreateMemoryBuffer(nv12.len() as u32) }
            .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
        unsafe {
            let mut ptr: *mut u8 = std::ptr::null_mut();
            mem_buf
                .Lock(&mut ptr, None, None)
                .map_err(|e| format!("IMFMediaBuffer::Lock: {e}"))?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
            let _ = mem_buf.Unlock();
            mem_buf
                .SetCurrentLength(nv12.len() as u32)
                .map_err(|e| format!("SetCurrentLength: {e}"))?;
            sample
                .AddBuffer(&mem_buf)
                .map_err(|e| format!("AddBuffer: {e}"))?;
            let _ = sample.SetSampleTime((timestamp_us * 10) as i64);
            let _ = sample.SetSampleDuration((10_000_000u64 / u64::from(self.fps.max(1))) as i64);
        }

        let mut packets = Vec::new();
        if self.is_async {
            let eg = self
                .event_gen
                .clone()
                .ok_or_else(|| "missing async MFT event generator".to_owned())?;
            // Wait until we hold an METransformNeedInput credit, draining any outputs along the way.
            let mut input_sent = false;
            if self.need_input_credits > 0 {
                self.need_input_credits -= 1;
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .map_err(|e| format!("ProcessInput(async-cached): {e}"))?;
                input_sent = true;
            } else {
                for _ in 0..16 {
                    let ev = unsafe {
                        eg.GetEvent(
                            windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0),
                        )
                    }
                    .map_err(|e| format!("GetEvent(in): {e}"))?;
                    let ev_type = unsafe { ev.GetType() }.unwrap_or(0);
                    if ev_type == METransformNeedInput.0 as u32 {
                        unsafe { self.transform.ProcessInput(0, &sample, 0) }
                            .map_err(|e| format!("ProcessInput(async): {e}"))?;
                        input_sent = true;
                        break;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(pkt) = self.pull_one_output()? {
                            packets.push(pkt);
                        }
                    }
                }
            }
            if !input_sent {
                return Err("async MFT never signaled METransformNeedInput".to_owned());
            }
            // Drain any immediately ready outputs while NEVER discarding METransformNeedInput credits!
            for _ in 0..8 {
                match unsafe { eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(ev) => {
                        let ev_type = unsafe { ev.GetType() }.unwrap_or(0);
                        if ev_type == METransformHaveOutput.0 as u32 {
                            if let Some(pkt) = self.pull_one_output()? {
                                packets.push(pkt);
                            }
                        } else if ev_type == METransformNeedInput.0 as u32 {
                            self.need_input_credits += 1;
                        }
                    }
                    Err(_) => break,
                }
            }
            // If encoder hasn't emitted yet, wait for either output OR a request for another input
            // (so 1-2 frame warmup HW MFTs never deadlock waiting for output #0).
            if packets.is_empty() {
                for _ in 0..4 {
                    match unsafe {
                        eg.GetEvent(
                            windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0),
                        )
                    } {
                        Ok(ev) => {
                            let ev_type = unsafe { ev.GetType() }.unwrap_or(0);
                            if ev_type == METransformHaveOutput.0 as u32 {
                                if let Some(pkt) = self.pull_one_output()? {
                                    packets.push(pkt);
                                }
                                break;
                            } else if ev_type == METransformNeedInput.0 as u32 {
                                self.need_input_credits += 1;
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        } else {
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .map_err(|e| format!("ProcessInput(sync): {e}"))?;
            for _ in 0..4 {
                match self.pull_one_output_raw() {
                    Ok(Some(pkt)) => packets.push(pkt),
                    Ok(None) => break,
                    Err(e) => return Err(e),
                }
            }
        }

        Ok(packets)
    }

    fn pull_one_output(&mut self) -> Result<Option<(Vec<u8>, bool)>, String> {
        self.pull_one_output_raw()
    }

    fn pull_one_output_raw(&mut self) -> Result<Option<(Vec<u8>, bool)>, String> {
        let mut out_sample = if self.provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample(out): {e}"))?;
            let b = unsafe { MFCreateMemoryBuffer(self.out_buf_size) }
                .map_err(|e| format!("MFCreateMemoryBuffer(out): {e}"))?;
            unsafe { s.AddBuffer(&b) }.map_err(|e| format!("AddBuffer(out): {e}"))?;
            Some(s)
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(out_sample.take()),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let res = unsafe { self.transform.ProcessOutput(0, &mut out_buf, &mut status) };

        let returned_sample = unsafe { ManuallyDrop::take(&mut out_buf[0].pSample) };
        let _returned_events = unsafe { ManuallyDrop::take(&mut out_buf[0].pEvents) };

        match res {
            Ok(()) => {}
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if let Ok(new_type) = unsafe { self.transform.GetOutputAvailableType(0, 0) } {
                    let _ = unsafe { self.transform.SetOutputType(0, &new_type, 0) };
                }
                if let Ok(info) = unsafe { self.transform.GetOutputStreamInfo(0) } {
                    self.provides_samples =
                        (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    self.out_buf_size = info.cbSize.max(self.width * self.height);
                }
                return self.pull_one_output_raw();
            }
            Err(err) => return Err(format!("ProcessOutput: {err}")),
        }

        let Some(sample) = returned_sample else {
            return Ok(None);
        };
        let clean_point =
            unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
        let contig = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;

        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len = 0u32;
        unsafe { contig.Lock(&mut data_ptr, None, Some(&mut cur_len)) }
            .map_err(|e| format!("Lock(out): {e}"))?;
        let raw = if !data_ptr.is_null() && cur_len > 0 {
            unsafe { std::slice::from_raw_parts(data_ptr, cur_len as usize) }.to_vec()
        } else {
            Vec::new()
        };
        let _ = unsafe { contig.Unlock() };

        if raw.is_empty() {
            return Ok(None);
        }

        let (sps, pps) = extract_sps_pps_from_annexb(&raw);
        if let Some(s) = sps {
            self.cached_sps = Some(s);
        }
        if let Some(p) = pps {
            self.cached_pps = Some(p);
        }
        let is_keyframe = clean_point || annexb_contains_idr(&raw);
        let final_au = if is_keyframe {
            ensure_annexb_keyframe_param_sets(
                &raw,
                self.cached_sps.as_deref(),
                self.cached_pps.as_deref(),
            )
        } else {
            raw
        };
        Ok(Some((final_au, is_keyframe)))
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// Fast BGRA -> NV12 (BT.709 limited) & BGRA -> JPEG helpers
// ---------------------------------------------------------------------------

fn bgra_to_nv12_scaled(
    src: &[u8],
    src_stride: usize,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    nv12: &mut Vec<u8>,
) {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let sw = src_w as usize;
    let sh = src_h as usize;
    let y_plane_len = dw * dh;
    let uv_plane_len = y_plane_len / 2;
    nv12.resize(y_plane_len + uv_plane_len, 0);

    let (y_plane, uv_plane) = nv12.split_at_mut(y_plane_len);

    // Precompute source x offsets (nearest-neighbor fast path; exact 1:1 when unscaled).
    let x_map: Vec<usize> = (0..dw).map(|x| (x * sw / dw).min(sw - 1) * 4).collect();

    for dy in 0..dh {
        let sy = (dy * sh / dh).min(sh - 1);
        let src_row = &src[sy * src_stride..sy * src_stride + sw * 4];
        let y_row = &mut y_plane[dy * dw..(dy + 1) * dw];
        let write_uv = (dy & 1) == 0;
        let uv_row = if write_uv {
            &mut uv_plane[(dy / 2) * dw..(dy / 2 + 1) * dw]
        } else {
            &mut []
        };

        for dx in 0..dw {
            let off = x_map[dx];
            let b = i32::from(src_row[off]);
            let g = i32::from(src_row[off + 1]);
            let r = i32::from(src_row[off + 2]);
            // BT.709 video-range Y = ((47*R + 157*G + 16*B + 128) >> 8) + 16
            let y_val = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
            y_row[dx] = y_val;

            if write_uv && (dx & 1) == 0 {
                let u_val = (((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
                let v_val = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
                uv_row[dx] = u_val;
                uv_row[dx + 1] = v_val;
            }
        }
    }
}

fn bgra_to_jpeg_scaled(
    src: &[u8],
    src_stride: usize,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, String> {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let sw = src_w as usize;
    let sh = src_h as usize;
    let x_map: Vec<usize> = (0..dw).map(|x| (x * sw / dw).min(sw - 1) * 4).collect();
    let mut rgb = Vec::with_capacity(dw * dh * 3);
    for dy in 0..dh {
        let sy = (dy * sh / dh).min(sh - 1);
        let src_row = &src[sy * src_stride..sy * src_stride + sw * 4];
        for &off in &x_map {
            rgb.push(src_row[off + 2]); // R
            rgb.push(src_row[off + 1]); // G
            rgb.push(src_row[off]); // B
        }
    }
    let img = RgbImage::from_raw(dst_w, dst_h, rgb)
        .ok_or_else(|| "invalid RGB buffer for JPEG".to_owned())?;
    let mut out = Vec::with_capacity(64 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut out, 74);
    enc.encode_image(&img)
        .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Persistent DXGI Desktop Duplication Capture Session
// ---------------------------------------------------------------------------

struct DxgiDuplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
    output_bounds: TargetBounds,
}

impl DxgiDuplicator {
    fn open(adapter_idx: u32, output_idx: u32) -> Result<Self, String> {
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
        let adapter = unsafe { factory.EnumAdapters1(adapter_idx) }
            .map_err(|e| format!("EnumAdapters1({adapter_idx}): {e}"))?;
        let output = unsafe { adapter.EnumOutputs(output_idx) }
            .map_err(|e| format!("EnumOutputs({output_idx}): {e}"))?;
        let desc = unsafe { output.GetDesc() }.map_err(|e| format!("GetDesc: {e}"))?;
        let r = desc.DesktopCoordinates;
        let output_bounds = TargetBounds {
            x: r.left,
            y: r.top,
            width: (r.right - r.left).max(1) as u32,
            height: (r.bottom - r.top).max(1) as u32,
        };

        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let levels = [D3D_FEATURE_LEVEL_11_0];
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("D3D11CreateDevice: {e}"))?;

        let device = device.ok_or_else(|| "D3D11CreateDevice returned null device".to_owned())?;
        let context =
            context.ok_or_else(|| "D3D11CreateDevice returned null context".to_owned())?;
        let output1: IDXGIOutput1 = output
            .cast()
            .map_err(|e| format!("cast IDXGIOutput1: {e}"))?;
        let dupl = unsafe { output1.DuplicateOutput(&device) }
            .map_err(|e| format!("IDXGIOutput1::DuplicateOutput: {e}"))?;

        Ok(Self {
            device,
            context,
            dupl,
            staging: None,
            staging_w: 0,
            staging_h: 0,
            output_bounds,
        })
    }

    fn ensure_staging(&mut self, w: u32, h: u32) -> Result<&ID3D11Texture2D, String> {
        if self.staging.is_none() || self.staging_w != w || self.staging_h != h {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .map_err(|e| format!("CreateTexture2D(staging): {e}"))?;
            self.staging = tex;
            self.staging_w = w;
            self.staging_h = h;
        }
        self.staging
            .as_ref()
            .ok_or_else(|| "staging texture missing".to_owned())
    }
}

struct FrameReleaseGuard(IDXGIOutputDuplication);
impl Drop for FrameReleaseGuard {
    fn drop(&mut self) {
        let _ = unsafe { self.0.ReleaseFrame() };
    }
}

pub struct WinCaptureSession {
    stop_flag: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    codec: CodecChoice,
    encoder_name: &'static str,
    init_dims: (u16, u16),
    init_bounds: TargetBounds,
}

impl WinCaptureSession {
    pub fn start(
        config: &CaptureConfig,
        sink: FrameSink,
    ) -> Result<Arc<dyn CaptureSession>, String> {
        let entries = enumerate_displays_internal()?;
        let displays: Vec<DisplayDto> = entries.iter().map(|e| e.dto.clone()).collect();

        let (entry, init_bounds) = match config.target {
            StreamTarget::Display { index } => {
                let e = &entries[index.min(entries.len() - 1)];
                (e.clone(), e.dto.bounds())
            }
            StreamTarget::Window { id } => {
                let hwnd = HWND(id as usize as *mut c_void);
                let bounds = query_window_bounds(hwnd)
                    .ok_or_else(|| format!("window id {id} not found or minimized"))?;
                let d_idx = best_display_index(&displays, bounds).unwrap_or(0);
                (entries[d_idx.min(entries.len() - 1)].clone(), bounds)
            }
        };

        let (init_w, init_h) =
            compute_even_dimensions(init_bounds.width, init_bounds.height, config.max_w);

        // Probe whether MF H.264 MFT is available so `hello`/`stream` reports the real encoder
        // immediately before the capture loop starts.
        let (actual_codec, encoder_name) = if config.codec == CodecChoice::H264 {
            match ComMfGuard::init().and_then(|_g| {
                let enc =
                    MfH264Encoder::try_create(init_w, init_h, config.fps, config.bitrate_kbps)?;
                let name = enc.encoder_name;
                // Drop MFT cleanly BEFORE ComMfGuard calls MFShutdown/CoUninitialize.
                drop(enc);
                Ok(name)
            }) {
                Ok(name) => (CodecChoice::H264, name),
                Err(_) => (CodecChoice::Jpeg, "dxgi_jpeg"),
            }
        } else {
            (CodecChoice::Jpeg, "dxgi_jpeg")
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_keyframe = Arc::new(AtomicBool::new(true));

        let stop_ref = Arc::clone(&stop_flag);
        let key_ref = Arc::clone(&force_keyframe);
        let cfg = config.clone();

        let worker = std::thread::Builder::new()
            .name("desktop-win-capture".to_owned())
            .spawn(move || {
                run_win_capture_loop(
                    cfg,
                    entry,
                    init_bounds,
                    actual_codec,
                    stop_ref,
                    key_ref,
                    sink,
                );
            })
            .map_err(|e| format!("spawn windows capture thread: {e}"))?;

        Ok(Arc::new(Self {
            stop_flag,
            force_keyframe,
            worker: Mutex::new(Some(worker)),
            codec: actual_codec,
            encoder_name,
            init_dims: (
                init_w.min(u32::from(u16::MAX)) as u16,
                init_h.min(u32::from(u16::MAX)) as u16,
            ),
            init_bounds,
        }))
    }
}

impl CaptureSession for WinCaptureSession {
    fn codec(&self) -> CodecChoice {
        self.codec
    }

    fn encoder_name(&self) -> &'static str {
        self.encoder_name
    }

    fn initial_dimensions(&self) -> (u16, u16) {
        self.init_dims
    }

    fn initial_bounds(&self) -> TargetBounds {
        self.init_bounds
    }

    fn request_keyframe(&self) {
        self.force_keyframe.store(true, Ordering::Release);
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for WinCaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn compute_crop_box(
    output: TargetBounds,
    target: TargetBounds,
) -> Result<(D3D11_BOX, TargetBounds), String> {
    let ox2 = output.x.saturating_add(output.width as i32);
    let oy2 = output.y.saturating_add(output.height as i32);
    let tx2 = target.x.saturating_add(target.width as i32);
    let ty2 = target.y.saturating_add(target.height as i32);

    let cx1 = target.x.max(output.x).min(ox2 - 1);
    let cy1 = target.y.max(output.y).min(oy2 - 1);
    let cx2 = tx2.max(cx1 + 1).min(ox2);
    let cy2 = ty2.max(cy1 + 1).min(oy2);

    let cw = (cx2 - cx1).max(1) as u32;
    let ch = (cy2 - cy1).max(1) as u32;
    let src_box = D3D11_BOX {
        left: (cx1 - output.x) as u32,
        top: (cy1 - output.y) as u32,
        front: 0,
        right: (cx2 - output.x) as u32,
        bottom: (cy2 - output.y) as u32,
        back: 1,
    };
    Ok((
        src_box,
        TargetBounds {
            x: cx1,
            y: cy1,
            width: cw,
            height: ch,
        },
    ))
}

/// Capture an immediate top-down BGRA snapshot via GDI BitBlt so a brand-new viewer gets real
/// pixels in <10ms even when the Windows desktop is completely static (before DXGI observes its
/// first DWM present).
fn capture_gdi_bgra(bounds: TargetBounds) -> Result<(Vec<u8>, usize), String> {
    let w = bounds.width.max(1);
    let h = bounds.height.max(1);
    let stride = (w as usize) * 4;
    let total_bytes = stride * (h as usize);

    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err("GetDC(NULL) failed".to_owned());
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return Err("CreateCompatibleDC failed".to_owned());
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let Ok(hbmp) = dib else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return Err("CreateDIBSection failed".to_owned());
        };
        if hbmp.is_invalid() || bits.is_null() {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return Err("CreateDIBSection returned null bits".to_owned());
        }

        let old = SelectObject(mem_dc, hbmp.into());
        let blit_res = BitBlt(
            mem_dc,
            0,
            0,
            w as i32,
            h as i32,
            Some(screen_dc),
            bounds.x,
            bounds.y,
            SRCCOPY,
        );
        let out = if blit_res.is_ok() {
            let slice = std::slice::from_raw_parts(bits as *const u8, total_bytes);
            Ok((slice.to_vec(), stride))
        } else {
            Err("BitBlt failed".to_owned())
        };

        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        out
    }
}

struct WinEncodeState {
    codec: CodecChoice,
    h264_enc: Option<MfH264Encoder>,
    nv12_buf: Vec<u8>,
    last_nv12: Option<(Vec<u8>, u32, u32, TargetBounds)>,
    emitted_any: bool,
    start_ts: Instant,
}

impl WinEncodeState {
    fn emit_cached_keyframe(&mut self, sink: &FrameSink) {
        if self.codec != CodecChoice::H264 {
            return;
        }
        let (Some(enc), Some((cached_nv12, cw, ch, cbounds))) =
            (self.h264_enc.as_mut(), self.last_nv12.as_ref())
        else {
            return;
        };
        let enc_t0 = Instant::now();
        let ts_us = self.start_ts.elapsed().as_micros() as u64;
        if let Ok(pkts) = enc.encode_nv12(cached_nv12, ts_us, true) {
            let enc_us = enc_t0.elapsed().as_micros() as u64;
            for (au, is_key) in pkts {
                let avc_codec = if is_key {
                    parse_avc_codec_string(&au)
                } else {
                    None
                };
                sink.push_frame(EncodedFrame {
                    codec: CodecChoice::H264,
                    encoder: enc.encoder_name,
                    avc_codec,
                    is_keyframe: is_key,
                    width: *cw as u16,
                    height: *ch as u16,
                    timestamp_us: ts_us,
                    encode_us: enc_us,
                    data: Bytes::from(au),
                    target_bounds: *cbounds,
                });
            }
        }
    }

    fn push_bgra(
        &mut self,
        src_slice: &[u8],
        src_stride: usize,
        cropped_bounds: TargetBounds,
        config: &CaptureConfig,
        want_key: bool,
        sink: &FrameSink,
    ) {
        let enc_t0 = Instant::now();
        let crop_w = cropped_bounds.width;
        let crop_h = cropped_bounds.height;
        let (out_w, out_h) = compute_even_dimensions(crop_w, crop_h, config.max_w);

        if self.codec == CodecChoice::H264 {
            let need_init = self
                .h264_enc
                .as_ref()
                .is_none_or(|e| e.width != out_w || e.height != out_h);
            if need_init {
                match MfH264Encoder::try_create(out_w, out_h, config.fps, config.bitrate_kbps) {
                    Ok(enc) => {
                        self.h264_enc = Some(enc);
                    }
                    Err(_) => {
                        self.codec = CodecChoice::Jpeg;
                        self.h264_enc = None;
                    }
                }
            }
        }

        if self.codec == CodecChoice::H264
            && let Some(enc) = self.h264_enc.as_mut()
        {
            bgra_to_nv12_scaled(
                src_slice,
                src_stride,
                crop_w,
                crop_h,
                out_w,
                out_h,
                &mut self.nv12_buf,
            );
            self.last_nv12 = Some((self.nv12_buf.clone(), out_w, out_h, cropped_bounds));

            // Hardware MFTs can buffer 1-2 warmup frames on startup before emitting IDR #0; pump
            // up to 4 frames on initial emit so the viewer gets a real keyframe immediately.
            let max_attempts = if !self.emitted_any { 4 } else { 1 };
            for attempt in 0..max_attempts {
                let ts_us = self.start_ts.elapsed().as_micros() as u64 + (attempt as u64 * 16_666);
                match enc.encode_nv12(&self.nv12_buf, ts_us, want_key || !self.emitted_any) {
                    Ok(pkts) => {
                        if !pkts.is_empty() {
                            let enc_us = enc_t0.elapsed().as_micros() as u64;
                            for (au, is_key) in pkts {
                                self.emitted_any = true;
                                let avc_codec = if is_key {
                                    parse_avc_codec_string(&au)
                                } else {
                                    None
                                };
                                sink.push_frame(EncodedFrame {
                                    codec: CodecChoice::H264,
                                    encoder: enc.encoder_name,
                                    avc_codec,
                                    is_keyframe: is_key,
                                    width: out_w as u16,
                                    height: out_h as u16,
                                    timestamp_us: ts_us,
                                    encode_us: enc_us,
                                    data: Bytes::from(au),
                                    target_bounds: cropped_bounds,
                                });
                            }
                            break;
                        }
                    }
                    Err(_) => {
                        self.codec = CodecChoice::Jpeg;
                        self.h264_enc = None;
                        break;
                    }
                }
            }
            if self.codec == CodecChoice::H264 {
                return;
            }
        }

        if let Ok(jpeg) = bgra_to_jpeg_scaled(src_slice, src_stride, crop_w, crop_h, out_w, out_h) {
            let ts_us = self.start_ts.elapsed().as_micros() as u64;
            self.emitted_any = true;
            sink.push_frame(EncodedFrame {
                codec: CodecChoice::Jpeg,
                encoder: "dxgi_jpeg",
                avc_codec: None,
                is_keyframe: true,
                width: out_w as u16,
                height: out_h as u16,
                timestamp_us: ts_us,
                encode_us: enc_t0.elapsed().as_micros() as u64,
                data: Bytes::from(jpeg),
                target_bounds: cropped_bounds,
            });
        }
    }
}

fn run_win_capture_loop(
    config: CaptureConfig,
    entry: WinDisplayEntry,
    mut target_bounds: TargetBounds,
    codec: CodecChoice,
    stop: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    sink: FrameSink,
) {
    let _guard = match ComMfGuard::init() {
        Ok(g) => g,
        Err(err) => {
            sink.push_error(err);
            return;
        }
    };

    let mut dupl = match DxgiDuplicator::open(entry.adapter_idx, entry.output_idx) {
        Ok(d) => d,
        Err(err) => {
            sink.push_error(err);
            return;
        }
    };

    let mut enc_state = WinEncodeState {
        codec,
        h264_enc: None,
        nv12_buf: Vec::new(),
        last_nv12: None,
        emitted_any: false,
        start_ts: Instant::now(),
    };
    let frame_period = Duration::from_micros(1_000_000 / u64::from(config.fps.max(1)));
    let acquire_timeout_ms = (frame_period.as_millis() as u32).clamp(8, 50);

    // Emit an immediate real initial frame via GDI BitBlt so viewers never stall on a static
    // Windows desktop before DXGI observes its first DWM present.
    if let Ok((_, init_bounds)) = compute_crop_box(dupl.output_bounds, target_bounds)
        && let Ok((bgra, stride)) = capture_gdi_bgra(init_bounds)
    {
        enc_state.push_bgra(&bgra, stride, init_bounds, &config, true, &sink);
        force_keyframe.store(false, Ordering::Release);
    }

    while !stop.load(Ordering::Acquire) {
        let loop_t0 = Instant::now();

        // Refresh live window bounds on every tick for single-window targeting.
        if let StreamTarget::Window { id } = config.target {
            let hwnd = HWND(id as usize as *mut c_void);
            if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            if let Some(wb) = query_window_bounds(hwnd) {
                target_bounds = wb;
            } else {
                sink.push_error("target window closed".to_owned());
                return;
            }
        }

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res: Option<IDXGIResource> = None;
        let acq = unsafe {
            dupl.dupl
                .AcquireNextFrame(acquire_timeout_ms, &mut frame_info, &mut desktop_res)
        };

        match acq {
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                // Near-zero idle CPU/GPU: only re-encode cached frame if a keyframe was forced.
                if force_keyframe.swap(false, Ordering::AcqRel) {
                    enc_state.emit_cached_keyframe(&sink);
                }
                continue;
            }
            Err(err) if err.code() == DXGI_ERROR_ACCESS_LOST => {
                std::thread::sleep(Duration::from_millis(150));
                match DxgiDuplicator::open(entry.adapter_idx, entry.output_idx) {
                    Ok(new_dupl) => {
                        dupl = new_dupl;
                        force_keyframe.store(true, Ordering::Release);
                        continue;
                    }
                    Err(reopen_err) => {
                        sink.push_error(format!("DXGI re-acquire failed: {reopen_err}"));
                        return;
                    }
                }
            }
            Err(err) => {
                sink.push_error(format!("DXGI AcquireNextFrame: {err}"));
                return;
            }
            Ok(()) => {}
        }

        let _release = FrameReleaseGuard(dupl.dupl.clone());
        let want_key = force_keyframe.swap(false, Ordering::AcqRel);

        // Skip pointer-only / unpresented DXGI frames (LastPresentTime == 0 carries an
        // uninitialized black desktop surface on initial acquire!).
        if frame_info.LastPresentTime == 0 {
            if want_key {
                enc_state.emit_cached_keyframe(&sink);
            }
            continue;
        }
        if enc_state.emitted_any
            && !want_key
            && frame_info.AccumulatedFrames == 0
            && frame_info.TotalMetadataBufferSize == 0
        {
            continue;
        }

        let Some(res) = desktop_res else {
            continue;
        };
        let Ok(desktop_tex) = res.cast::<ID3D11Texture2D>() else {
            continue;
        };

        let (src_box, cropped_bounds) = match compute_crop_box(dupl.output_bounds, target_bounds) {
            Ok(pair) => pair,
            Err(_) => continue,
        };
        let crop_w = cropped_bounds.width;
        let crop_h = cropped_bounds.height;
        let Ok(staging) = dupl.ensure_staging(crop_w, crop_h) else {
            continue;
        };
        let staging_res: ID3D11Resource = match staging.cast() {
            Ok(r) => r,
            Err(_) => continue,
        };
        let desktop_res_tex: ID3D11Resource = match desktop_tex.cast() {
            Ok(r) => r,
            Err(_) => continue,
        };

        unsafe {
            dupl.context.CopySubresourceRegion(
                &staging_res,
                0,
                0,
                0,
                0,
                &desktop_res_tex,
                0,
                Some(&src_box),
            );
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if unsafe {
            dupl.context
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .is_err()
        {
            continue;
        }

        let src_stride = mapped.RowPitch as usize;
        let src_slice = unsafe {
            std::slice::from_raw_parts(mapped.pData as *const u8, src_stride * crop_h as usize)
        };
        let frame_copy = src_slice.to_vec();
        unsafe { dupl.context.Unmap(&staging_res, 0) };

        enc_state.push_bgra(
            &frame_copy,
            src_stride,
            cropped_bounds,
            &config,
            want_key,
            &sink,
        );

        let elapsed = loop_t0.elapsed();
        if elapsed < frame_period {
            std::thread::sleep(frame_period - elapsed);
        }
    }
}
