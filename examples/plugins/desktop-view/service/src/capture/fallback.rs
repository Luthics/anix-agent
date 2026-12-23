//! Cross-platform `xcap` + JPEG fallback backend for Linux / other Unix platforms.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, RgbaImage};
use xcap::{Monitor, Window};

use crate::capture::{CaptureConfig, CaptureSession, EncodedFrame, FrameSink, TargetList};
use crate::protocol::{
    CodecChoice, DisplayDto, StreamTarget, TargetBounds, WindowDto, compute_even_dimensions,
};

pub fn default_capabilities() -> (&'static str, &'static str) {
    ("jpeg", "xcap_jpeg")
}

pub fn enumerate_targets() -> Result<TargetList, String> {
    let monitors = Monitor::all().map_err(|e| format!("failed listing displays: {e}"))?;
    let mut displays = Vec::with_capacity(monitors.len());
    for (index, m) in monitors.into_iter().enumerate() {
        displays.push(DisplayDto {
            index,
            id: m.id().unwrap_or(index as u32),
            name: m
                .name()
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Display {}", index + 1)),
            x: m.x().unwrap_or(0),
            y: m.y().unwrap_or(0),
            width: m.width().unwrap_or(0),
            height: m.height().unwrap_or(0),
            scale_factor: m.scale_factor().unwrap_or(1.0),
            is_primary: m.is_primary().unwrap_or(index == 0),
        });
    }

    let mut windows = Vec::new();
    if let Ok(win_list) = Window::all() {
        for w in win_list {
            if w.is_minimized().unwrap_or(false) {
                continue;
            }
            let width = w.width().unwrap_or(0);
            let height = w.height().unwrap_or(0);
            if width < 64 || height < 64 {
                continue;
            }
            let title = w.title().unwrap_or_default();
            let app_name = w.app_name().unwrap_or_default();
            if title.trim().is_empty() && app_name.trim().is_empty() {
                continue;
            }
            windows.push(WindowDto {
                id: w.id().unwrap_or(0),
                title: if title.is_empty() {
                    app_name.clone()
                } else {
                    title
                },
                app_name,
                x: w.x().unwrap_or(0),
                y: w.y().unwrap_or(0),
                width,
                height,
                display_index: None,
            });
        }
    }

    Ok(TargetList { displays, windows })
}

pub struct FallbackCaptureSession {
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    init_dims: (u16, u16),
    init_bounds: TargetBounds,
}

impl FallbackCaptureSession {
    pub fn start(
        config: &CaptureConfig,
        sink: FrameSink,
    ) -> Result<Arc<dyn CaptureSession>, String> {
        let targets = enumerate_targets()?;
        let init_bounds = match config.target {
            StreamTarget::Display { index } => targets
                .displays
                .get(index)
                .or_else(|| targets.displays.first())
                .map(DisplayDto::bounds)
                .ok_or_else(|| "no displays detected".to_owned())?,
            StreamTarget::Window { id } => targets
                .windows
                .iter()
                .find(|w| w.id == id)
                .map(WindowDto::bounds)
                .ok_or_else(|| format!("window id {id} not found"))?,
        };
        let (init_w, init_h) =
            compute_even_dimensions(init_bounds.width, init_bounds.height, config.max_w);

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop_flag);
        let cfg = config.clone();

        let worker = std::thread::Builder::new()
            .name("desktop-xcap-capture".to_owned())
            .spawn(move || {
                let start = Instant::now();
                let period = Duration::from_micros(1_000_000 / u64::from(cfg.fps.clamp(1, 30)));
                while !stop_ref.load(Ordering::Acquire) {
                    let t0 = Instant::now();
                    let captured = match cfg.target {
                        StreamTarget::Display { index } => capture_monitor(index),
                        StreamTarget::Window { id } => capture_window(id),
                    };
                    match captured {
                        Ok((bounds, rgba)) => {
                            let dyn_img = DynamicImage::ImageRgba8(rgba);
                            let (ow, oh) = compute_even_dimensions(
                                dyn_img.width(),
                                dyn_img.height(),
                                cfg.max_w,
                            );
                            let resized = if dyn_img.width() != ow || dyn_img.height() != oh {
                                dyn_img.resize_exact(ow, oh, FilterType::Triangle)
                            } else {
                                dyn_img
                            };
                            let rgb = resized.to_rgb8();
                            let mut jpeg = Vec::with_capacity(64 * 1024);
                            let mut enc = JpegEncoder::new_with_quality(&mut jpeg, 72);
                            if enc.encode_image(&rgb).is_ok() {
                                sink.push_frame(EncodedFrame {
                                    codec: CodecChoice::Jpeg,
                                    encoder: "xcap_jpeg",
                                    avc_codec: None,
                                    is_keyframe: true,
                                    width: ow as u16,
                                    height: oh as u16,
                                    timestamp_us: start.elapsed().as_micros() as u64,
                                    encode_us: t0.elapsed().as_micros() as u64,
                                    data: Bytes::from(jpeg),
                                    target_bounds: bounds,
                                });
                            }
                        }
                        Err(err) => {
                            sink.push_error(err);
                            break;
                        }
                    }
                    let elapsed = t0.elapsed();
                    if elapsed < period {
                        std::thread::sleep(period - elapsed);
                    }
                }
            })
            .map_err(|e| format!("spawn xcap capture thread: {e}"))?;

        Ok(Arc::new(Self {
            stop_flag,
            worker: Mutex::new(Some(worker)),
            init_dims: (init_w as u16, init_h as u16),
            init_bounds,
        }))
    }
}

fn capture_monitor(index: usize) -> Result<(TargetBounds, RgbaImage), String> {
    let monitors = Monitor::all().map_err(|e| format!("list displays: {e}"))?;
    if monitors.is_empty() {
        return Err("no displays detected".to_owned());
    }
    let m = &monitors[index.min(monitors.len() - 1)];
    let bounds = TargetBounds {
        x: m.x().unwrap_or(0),
        y: m.y().unwrap_or(0),
        width: m.width().unwrap_or(0),
        height: m.height().unwrap_or(0),
    };
    let raw = m
        .capture_image()
        .map_err(|e| format!("capture display #{index}: {e}"))?;
    let rgba = RgbaImage::from_raw(raw.width(), raw.height(), raw.into_raw())
        .ok_or_else(|| "invalid RGBA buffer".to_owned())?;
    Ok((bounds, rgba))
}

fn capture_window(id: u32) -> Result<(TargetBounds, RgbaImage), String> {
    let windows = Window::all().map_err(|e| format!("list windows: {e}"))?;
    let w = windows
        .into_iter()
        .find(|w| w.id().unwrap_or(0) == id)
        .ok_or_else(|| format!("window id {id} closed"))?;
    let bounds = TargetBounds {
        x: w.x().unwrap_or(0),
        y: w.y().unwrap_or(0),
        width: w.width().unwrap_or(0),
        height: w.height().unwrap_or(0),
    };
    let raw = w
        .capture_image()
        .map_err(|e| format!("capture window #{id}: {e}"))?;
    let rgba = RgbaImage::from_raw(raw.width(), raw.height(), raw.into_raw())
        .ok_or_else(|| "invalid RGBA buffer".to_owned())?;
    Ok((bounds, rgba))
}

impl CaptureSession for FallbackCaptureSession {
    fn codec(&self) -> CodecChoice {
        CodecChoice::Jpeg
    }

    fn encoder_name(&self) -> &'static str {
        "xcap_jpeg"
    }

    fn initial_dimensions(&self) -> (u16, u16) {
        self.init_dims
    }

    fn initial_bounds(&self) -> TargetBounds {
        self.init_bounds
    }

    fn request_keyframe(&self) {}

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.worker.lock()
            && let Some(h) = g.take()
        {
            let _ = h.join();
        }
    }
}

impl Drop for FallbackCaptureSession {
    fn drop(&mut self) {
        self.stop();
    }
}
