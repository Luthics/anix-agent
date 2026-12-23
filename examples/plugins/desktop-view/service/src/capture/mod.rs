//! Platform-agnostic capture abstraction & zero-idle-burn `StreamHub`.
//!
//! Hardware capture + encoding ONLY runs while at least one WebSocket viewer holds a
//! `StreamSubscription`; dropping the last subscription stops the capture session immediately.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use tokio::sync::broadcast;

use crate::protocol::{
    CodecChoice, CursorEvent, DisplayDto, StreamTarget, TargetBounds, WindowDto,
};

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "windows")]
mod windows;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod fallback;

#[derive(Debug, Clone)]
pub struct TargetList {
    pub displays: Vec<DisplayDto>,
    pub windows: Vec<WindowDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CaptureConfig {
    pub target: StreamTarget,
    pub max_w: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: CodecChoice,
}

impl CaptureConfig {
    pub fn normalized(
        target: StreamTarget,
        max_w: u32,
        fps: u32,
        bitrate_kbps: u32,
        codec: CodecChoice,
    ) -> Self {
        Self {
            target,
            max_w: max_w.clamp(320, 3840),
            fps: fps.clamp(1, 120),
            bitrate_kbps: bitrate_kbps.clamp(250, 50_000),
            codec,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub codec: CodecChoice,
    pub encoder: &'static str,
    pub avc_codec: Option<String>,
    pub is_keyframe: bool,
    pub width: u16,
    pub height: u16,
    pub timestamp_us: u64,
    pub encode_us: u64,
    pub data: Bytes,
    pub target_bounds: TargetBounds,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Frame(EncodedFrame),
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Cursor(CursorEvent),
    Error(String),
}

#[derive(Clone)]
pub struct FrameSink {
    tx: broadcast::Sender<StreamEvent>,
    live_bounds: Arc<Mutex<TargetBounds>>,
    last_encode_us: Arc<AtomicU64>,
    last_avc_codec: Arc<Mutex<Option<String>>>,
}

impl FrameSink {
    pub fn push_frame(&self, frame: EncodedFrame) {
        if frame.target_bounds.width > 0
            && frame.target_bounds.height > 0
            && let Ok(mut b) = self.live_bounds.lock()
        {
            *b = frame.target_bounds;
        }
        self.last_encode_us
            .store(frame.encode_us, Ordering::Relaxed);
        if let Some(ref c) = frame.avc_codec
            && let Ok(mut g) = self.last_avc_codec.lock()
        {
            *g = Some(c.clone());
        }
        let _ = self.tx.send(StreamEvent::Frame(frame));
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn push_cursor(&self, cursor: CursorEvent) {
        let _ = self.tx.send(StreamEvent::Cursor(cursor));
    }

    pub fn push_error(&self, message: String) {
        let _ = self.tx.send(StreamEvent::Error(message));
    }
}

pub trait CaptureSession: Send + Sync {
    fn codec(&self) -> CodecChoice;
    fn encoder_name(&self) -> &'static str;
    fn initial_dimensions(&self) -> (u16, u16);
    fn initial_bounds(&self) -> TargetBounds;
    fn request_keyframe(&self);
    fn stop(&self);
}

pub fn default_capabilities() -> (&'static str, &'static str) {
    #[cfg(target_os = "macos")]
    {
        macos::default_capabilities()
    }
    #[cfg(target_os = "windows")]
    {
        windows::default_capabilities()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        fallback::default_capabilities()
    }
}

pub fn enumerate_targets() -> Result<TargetList, String> {
    #[cfg(target_os = "macos")]
    {
        macos::enumerate_targets()
    }
    #[cfg(target_os = "windows")]
    {
        windows::enumerate_targets()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        fallback::enumerate_targets()
    }
}

fn start_platform_capture(
    config: &CaptureConfig,
    sink: FrameSink,
) -> Result<Arc<dyn CaptureSession>, String> {
    #[cfg(target_os = "macos")]
    {
        macos::MacCaptureSession::start(config, sink)
    }
    #[cfg(target_os = "windows")]
    {
        windows::WinCaptureSession::start(config, sink)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        fallback::FallbackCaptureSession::start(config, sink)
    }
}

struct ActivePipeline {
    session: Arc<dyn CaptureSession>,
    tx: broadcast::Sender<StreamEvent>,
    live_bounds: Arc<Mutex<TargetBounds>>,
    last_encode_us: Arc<AtomicU64>,
    last_avc_codec: Arc<Mutex<Option<String>>>,
    subscribers: usize,
}

/// Reference-counted shared capture hub ensuring ZERO idle CPU/GPU usage when no viewers are
/// subscribed, while allowing concurrent viewers of the same target to share one hardware encode.
pub struct StreamHub {
    active: Mutex<HashMap<CaptureConfig, ActivePipeline>>,
}

impl StreamHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(HashMap::new()),
        })
    }

    pub fn active_stream_count(&self) -> usize {
        self.active.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub fn subscribe(
        self: &Arc<Self>,
        config: CaptureConfig,
    ) -> Result<StreamSubscription, String> {
        // Fast path: join an already-active identical capture stream.
        {
            let mut map = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pipe) = map.get_mut(&config) {
                pipe.subscribers += 1;
                let rx = pipe.tx.subscribe();
                let session = Arc::clone(&pipe.session);
                let live_bounds = Arc::clone(&pipe.live_bounds);
                let last_encode_us = Arc::clone(&pipe.last_encode_us);
                let last_avc_codec = Arc::clone(&pipe.last_avc_codec);
                drop(map);
                // Force an immediate IDR keyframe so the newly connected viewer decodes right away.
                session.request_keyframe();
                return Ok(StreamSubscription {
                    hub: Arc::clone(self),
                    key: config,
                    session,
                    rx,
                    live_bounds,
                    last_encode_us,
                    last_avc_codec,
                });
            }
        }

        // Cold start: launch platform hardware capture + encoder outside the hub mutex.
        let (tx, rx) = broadcast::channel::<StreamEvent>(64);
        let live_bounds = Arc::new(Mutex::new(TargetBounds {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }));
        let last_encode_us = Arc::new(AtomicU64::new(0));
        let last_avc_codec = Arc::new(Mutex::new(None));
        let sink = FrameSink {
            tx: tx.clone(),
            live_bounds: Arc::clone(&live_bounds),
            last_encode_us: Arc::clone(&last_encode_us),
            last_avc_codec: Arc::clone(&last_avc_codec),
        };

        let session = start_platform_capture(&config, sink)?;
        if let Ok(mut b) = live_bounds.lock()
            && b.width == 0
        {
            *b = session.initial_bounds();
        }

        // Insert (handle race where another viewer started the same config concurrently).
        let mut map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get_mut(&config) {
            existing.subscribers += 1;
            let existing_rx = existing.tx.subscribe();
            let existing_session = Arc::clone(&existing.session);
            let existing_bounds = Arc::clone(&existing.live_bounds);
            let existing_enc = Arc::clone(&existing.last_encode_us);
            let existing_avc = Arc::clone(&existing.last_avc_codec);
            drop(map);
            session.stop();
            existing_session.request_keyframe();
            return Ok(StreamSubscription {
                hub: Arc::clone(self),
                key: config,
                session: existing_session,
                rx: existing_rx,
                live_bounds: existing_bounds,
                last_encode_us: existing_enc,
                last_avc_codec: existing_avc,
            });
        }

        map.insert(
            config.clone(),
            ActivePipeline {
                session: Arc::clone(&session),
                tx,
                live_bounds: Arc::clone(&live_bounds),
                last_encode_us: Arc::clone(&last_encode_us),
                last_avc_codec: Arc::clone(&last_avc_codec),
                subscribers: 1,
            },
        );
        drop(map);

        Ok(StreamSubscription {
            hub: Arc::clone(self),
            key: config,
            session,
            rx,
            live_bounds,
            last_encode_us,
            last_avc_codec,
        })
    }

    #[cfg(test)]
    pub fn insert_mock_pipeline(
        self: &Arc<Self>,
        config: CaptureConfig,
        session: Arc<dyn CaptureSession>,
    ) -> FrameSink {
        let (tx, _rx) = broadcast::channel::<StreamEvent>(64);
        let live_bounds = Arc::new(Mutex::new(session.initial_bounds()));
        let last_encode_us = Arc::new(AtomicU64::new(0));
        let last_avc_codec = Arc::new(Mutex::new(None));
        let sink = FrameSink {
            tx: tx.clone(),
            live_bounds: Arc::clone(&live_bounds),
            last_encode_us: Arc::clone(&last_encode_us),
            last_avc_codec: Arc::clone(&last_avc_codec),
        };
        let mut map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            config,
            ActivePipeline {
                session,
                tx,
                live_bounds,
                last_encode_us,
                last_avc_codec,
                subscribers: 0,
            },
        );
        sink
    }
}

pub struct StreamSubscription {
    hub: Arc<StreamHub>,
    key: CaptureConfig,
    session: Arc<dyn CaptureSession>,
    pub rx: broadcast::Receiver<StreamEvent>,
    live_bounds: Arc<Mutex<TargetBounds>>,
    last_encode_us: Arc<AtomicU64>,
    last_avc_codec: Arc<Mutex<Option<String>>>,
}

impl StreamSubscription {
    pub fn codec(&self) -> CodecChoice {
        self.session.codec()
    }

    pub fn encoder_name(&self) -> &'static str {
        self.session.encoder_name()
    }

    pub fn initial_dimensions(&self) -> (u16, u16) {
        self.session.initial_dimensions()
    }

    pub fn current_bounds(&self) -> TargetBounds {
        self.live_bounds
            .lock()
            .map(|b| *b)
            .unwrap_or_else(|_| self.session.initial_bounds())
    }

    pub fn last_encode_us(&self) -> u64 {
        self.last_encode_us.load(Ordering::Relaxed)
    }

    pub fn last_avc_codec(&self) -> Option<String> {
        self.last_avc_codec.lock().ok().and_then(|g| g.clone())
    }

    pub fn request_keyframe(&self) {
        self.session.request_keyframe();
    }
}

impl Drop for StreamSubscription {
    fn drop(&mut self) {
        let to_stop: Option<Arc<dyn CaptureSession>> = {
            let mut map = self.hub.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pipe) = map.get_mut(&self.key) {
                pipe.subscribers = pipe.subscribers.saturating_sub(1);
                if pipe.subscribers == 0 {
                    map.remove(&self.key).map(|p| p.session)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(session) = to_stop {
            session.stop();
        }
    }
}
