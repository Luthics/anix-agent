//! Standalone POSIX Plugin Service for `desktop-view`.
//!
//! Spawned lazily on demand by `anix-web` (binds `127.0.0.1:0`, prints `{"port": N}` to stdout,
//! authenticates every loopback request with `X-Anix-Plugin-Token`, and double-checks
//! `X-Anix-Plugin-Scopes` on every endpoint).
//!
//! Zero core coupling: `anix-agent` never compiles `xcap` or `enigo`.

use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::sync::mpsc;
use std::time::Instant;

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, RgbaImage};
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use xcap::Monitor;

#[derive(Debug, Clone, Serialize)]
struct DisplayDto {
    index: usize,
    id: u32,
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale_factor: f32,
    is_primary: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum InputCommand {
    Move {
        display: usize,
        nx: f64,
        ny: f64,
    },
    Click {
        display: usize,
        nx: f64,
        ny: f64,
        #[serde(default = "default_left_button")]
        button: String,
    },
    DoubleClick {
        display: usize,
        nx: f64,
        ny: f64,
        #[serde(default = "default_left_button")]
        button: String,
    },
    MouseDown {
        display: usize,
        nx: f64,
        ny: f64,
        #[serde(default = "default_left_button")]
        button: String,
    },
    MouseUp {
        display: usize,
        nx: f64,
        ny: f64,
        #[serde(default = "default_left_button")]
        button: String,
    },
    Scroll {
        display: usize,
        nx: f64,
        ny: f64,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    Text {
        text: String,
    },
    Key {
        key: String,
        #[serde(default)]
        modifiers: Vec<String>,
    },
}

fn default_left_button() -> String {
    "left".to_owned()
}

struct InputJob {
    cmd: InputCommand,
    displays: Vec<DisplayDto>,
    reply: mpsc::SyncSender<Result<(), String>>,
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn list_displays() -> Result<Vec<DisplayDto>, String> {
    let monitors = Monitor::all().map_err(|e| format!("failed listing displays: {e}"))?;
    let mut out = Vec::with_capacity(monitors.len());
    for (index, m) in monitors.into_iter().enumerate() {
        let id = m.id().unwrap_or(index as u32);
        let name = m
            .name()
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Display {}", index + 1));
        let x = m.x().unwrap_or(0);
        let y = m.y().unwrap_or(0);
        let width = m.width().unwrap_or(0);
        let height = m.height().unwrap_or(0);
        let scale_factor = m.scale_factor().unwrap_or(1.0);
        let is_primary = m.is_primary().unwrap_or(index == 0);
        out.push(DisplayDto {
            index,
            id,
            name,
            x,
            y,
            width,
            height,
            scale_factor,
            is_primary,
        });
    }
    Ok(out)
}

fn capture_display_image(display_idx: usize) -> Result<(DisplayDto, RgbaImage), String> {
    let monitors = Monitor::all().map_err(|e| format!("failed listing displays: {e}"))?;
    if monitors.is_empty() {
        return Err("no displays detected on this host".to_owned());
    }
    let idx = display_idx.min(monitors.len() - 1);
    let m = &monitors[idx];
    let info = DisplayDto {
        index: idx,
        id: m.id().unwrap_or(idx as u32),
        name: m
            .name()
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Display {}", idx + 1)),
        x: m.x().unwrap_or(0),
        y: m.y().unwrap_or(0),
        width: m.width().unwrap_or(0),
        height: m.height().unwrap_or(0),
        scale_factor: m.scale_factor().unwrap_or(1.0),
        is_primary: m.is_primary().unwrap_or(idx == 0),
    };
    let raw = m
        .capture_image()
        .map_err(|e| format!("capture display #{idx} failed: {e}"))?;
    let rgba = RgbaImage::from_raw(raw.width(), raw.height(), raw.into_raw())
        .ok_or_else(|| "invalid RGBA buffer from screen capture".to_owned())?;
    Ok((info, rgba))
}

/// Fast strided 64-bit FNV-1a perceptual content hash for `304 Not Modified` idle deduplication.
fn fast_frame_hash(img: &DynamicImage) -> String {
    let (w, h) = img.dimensions();
    let rgb = img.to_rgb8();
    let bytes = rgb.as_raw();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ ((u64::from(w) << 32) | u64::from(h));
    // Sample every 19 bytes (~6 pixels) so hashing a 1280x720 frame takes <0.5ms.
    let step = (bytes.len() / 65_536).max(19);
    let mut i = 0usize;
    while i < bytes.len() {
        hash ^= u64::from(bytes[i]);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += step;
    }
    format!("{hash:016x}")
}

fn parse_query_params(url: &str) -> (&str, Vec<(String, String)>) {
    let Some((path, q)) = url.split_once('?') else {
        return (url, Vec::new());
    };
    let mut params = Vec::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        params.push((k.to_owned(), v.to_owned()));
    }
    (path, params)
}

fn query_usize(params: &[(String, String)], key: &str, default: usize) -> usize {
    params
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(default)
}

fn query_str<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|s| !s.is_empty())
}

fn header_value<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn parse_scopes(req: &Request) -> HashSet<String> {
    header_value(req, "X-Anix-Plugin-Scopes")
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn json_response(status: u16, value: serde_json::Value) -> Response<Cursor<Vec<u8>>> {
    let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    let len = bytes.len();
    let mut resp = Response::new(
        StatusCode(status),
        vec![
            Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap(),
            Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap(),
        ],
        Cursor::new(bytes),
        Some(len),
        None,
    );
    let _ = &mut resp;
    resp
}

fn parse_button(name: &str) -> Button {
    match name.trim().to_ascii_lowercase().as_str() {
        "right" | "secondary" => Button::Right,
        "middle" => Button::Middle,
        _ => Button::Left,
    }
}

fn parse_key(name: &str) -> Option<Key> {
    match name.trim().to_ascii_lowercase().as_str() {
        "enter" | "return" => Some(Key::Return),
        "tab" => Some(Key::Tab),
        "escape" | "esc" => Some(Key::Escape),
        "backspace" => Some(Key::Backspace),
        "delete" | "del" => Some(Key::Delete),
        "space" | " " => Some(Key::Space),
        "arrowup" | "up" => Some(Key::UpArrow),
        "arrowdown" | "down" => Some(Key::DownArrow),
        "arrowleft" | "left" => Some(Key::LeftArrow),
        "arrowright" | "right" => Some(Key::RightArrow),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" => Some(Key::PageUp),
        "pagedown" => Some(Key::PageDown),
        "f1" => Some(Key::F1),
        "f2" => Some(Key::F2),
        "f3" => Some(Key::F3),
        "f4" => Some(Key::F4),
        "f5" => Some(Key::F5),
        "f6" => Some(Key::F6),
        "f7" => Some(Key::F7),
        "f8" => Some(Key::F8),
        "f9" => Some(Key::F9),
        "f10" => Some(Key::F10),
        "f11" => Some(Key::F11),
        "f12" => Some(Key::F12),
        "meta" | "cmd" | "command" | "super" | "win" => Some(Key::Meta),
        "ctrl" | "control" => Some(Key::Control),
        "alt" | "option" => Some(Key::Alt),
        "shift" => Some(Key::Shift),
        single => {
            let mut chars = single.chars();
            let ch = chars.next()?;
            if chars.next().is_none() {
                Some(Key::Unicode(ch))
            } else {
                None
            }
        }
    }
}

fn parse_modifier(name: &str) -> Option<Key> {
    match name.trim().to_ascii_lowercase().as_str() {
        "meta" | "cmd" | "command" | "super" | "win" => Some(Key::Meta),
        "ctrl" | "control" => Some(Key::Control),
        "alt" | "option" => Some(Key::Alt),
        "shift" => Some(Key::Shift),
        _ => None,
    }
}

fn map_normalized_coords(displays: &[DisplayDto], display: usize, nx: f64, ny: f64) -> Result<(i32, i32), String> {
    if displays.is_empty() {
        return Err("no displays available for pointer mapping".to_owned());
    }
    let d = &displays[display.min(displays.len() - 1)];
    if d.width == 0 || d.height == 0 {
        return Err("display dimensions unavailable".to_owned());
    }
    let cx = nx.clamp(0.0, 1.0);
    let cy = ny.clamp(0.0, 1.0);
    let max_x = d.width.saturating_sub(1) as f64;
    let max_y = d.height.saturating_sub(1) as f64;
    let abs_x = d.x.saturating_add((cx * max_x).round() as i32);
    let abs_y = d.y.saturating_add((cy * max_y).round() as i32);
    Ok((abs_x, abs_y))
}

fn execute_input(enigo: &mut Enigo, displays: &[DisplayDto], cmd: InputCommand) -> Result<(), String> {
    match cmd {
        InputCommand::Move { display, nx, ny } => {
            let (x, y) = map_normalized_coords(displays, display, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))
        }
        InputCommand::Click {
            display,
            nx,
            ny,
            button,
        } => {
            let (x, y) = map_normalized_coords(displays, display, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            enigo
                .button(parse_button(&button), Direction::Click)
                .map_err(|e| format!("click: {e}"))
        }
        InputCommand::DoubleClick {
            display,
            nx,
            ny,
            button,
        } => {
            let (x, y) = map_normalized_coords(displays, display, nx, ny)?;
            let btn = parse_button(&button);
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            enigo
                .button(btn, Direction::Click)
                .map_err(|e| format!("double_click(1): {e}"))?;
            enigo
                .button(btn, Direction::Click)
                .map_err(|e| format!("double_click(2): {e}"))
        }
        InputCommand::MouseDown {
            display,
            nx,
            ny,
            button,
        } => {
            let (x, y) = map_normalized_coords(displays, display, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            enigo
                .button(parse_button(&button), Direction::Press)
                .map_err(|e| format!("mouse_down: {e}"))
        }
        InputCommand::MouseUp {
            display,
            nx,
            ny,
            button,
        } => {
            let (x, y) = map_normalized_coords(displays, display, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            enigo
                .button(parse_button(&button), Direction::Release)
                .map_err(|e| format!("mouse_up: {e}"))
        }
        InputCommand::Scroll {
            display,
            nx,
            ny,
            dx,
            dy,
        } => {
            let (x, y) = map_normalized_coords(displays, display, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            if dy != 0 {
                enigo
                    .scroll(dy.clamp(-24, 24), Axis::Vertical)
                    .map_err(|e| format!("scroll vertical: {e}"))?;
            }
            if dx != 0 {
                enigo
                    .scroll(dx.clamp(-24, 24), Axis::Horizontal)
                    .map_err(|e| format!("scroll horizontal: {e}"))?;
            }
            Ok(())
        }
        InputCommand::Text { text } => {
            if text.len() > 2048 {
                return Err("text input exceeds 2048 bytes".to_owned());
            }
            enigo.text(&text).map_err(|e| format!("text: {e}"))
        }
        InputCommand::Key { key, modifiers } => {
            let main_key =
                parse_key(&key).ok_or_else(|| format!("unsupported key `{key}`"))?;
            let mods: Vec<Key> = modifiers
                .iter()
                .filter_map(|m| parse_modifier(m))
                .collect();
            for &m in &mods {
                let _ = enigo.key(m, Direction::Press);
            }
            let res = enigo
                .key(main_key, Direction::Click)
                .map_err(|e| format!("key `{key}`: {e}"));
            for &m in mods.iter().rev() {
                let _ = enigo.key(m, Direction::Release);
            }
            res
        }
    }
}

fn spawn_input_worker() -> mpsc::Sender<InputJob> {
    let (tx, rx) = mpsc::channel::<InputJob>();
    std::thread::spawn(move || {
        let mut enigo_opt: Option<Enigo> = None;
        while let Ok(job) = rx.recv() {
            if enigo_opt.is_none() {
                match Enigo::new(&Settings::default()) {
                    Ok(e) => enigo_opt = Some(e),
                    Err(err) => {
                        let _ = job.reply.send(Err(format!(
                            "failed initializing OS input backend (check Accessibility permissions): {err}"
                        )));
                        continue;
                    }
                }
            }
            let res = execute_input(enigo_opt.as_mut().unwrap(), &job.displays, job.cmd);
            let _ = job.reply.send(res);
        }
    });
    tx
}

fn handle_request(
    mut req: Request,
    expected_token: &str,
    input_tx: &mpsc::Sender<InputJob>,
) {
    let provided_token = header_value(&req, "X-Anix-Plugin-Token").unwrap_or("");
    if !expected_token.is_empty() && !ct_eq(provided_token, expected_token) {
        let _ = req.respond(json_response(
            401,
            serde_json::json!({ "ok": false, "error": "unauthorized plugin token" }),
        ));
        return;
    }

    let scopes = parse_scopes(&req);
    let url = req.url().to_owned();
    let (path, params) = parse_query_params(&url);
    let method = req.method().clone();

    match (method, path) {
        (Method::Get, "/health") | (Method::Get, "/") => {
            let _ = req.respond(json_response(
                200,
                serde_json::json!({
                    "ok": true,
                    "service": "anix-desktop-view",
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                }),
            ));
        }
        (Method::Get, "/info") => {
            if !scopes.contains("view") {
                let _ = req.respond(json_response(
                    403,
                    serde_json::json!({
                        "ok": false,
                        "error": "missing `view` permission scope on host",
                    }),
                ));
                return;
            }
            match list_displays() {
                Ok(displays) => {
                    let mut granted: Vec<String> = scopes.into_iter().collect();
                    granted.sort();
                    let _ = req.respond(json_response(
                        200,
                        serde_json::json!({
                            "ok": true,
                            "os": std::env::consts::OS,
                            "arch": std::env::consts::ARCH,
                            "granted_scopes": granted,
                            "can_control": granted.iter().any(|s| s == "control"),
                            "displays": displays,
                        }),
                    ));
                }
                Err(err) => {
                    let _ = req.respond(json_response(
                        500,
                        serde_json::json!({
                            "ok": false,
                            "error": err,
                            "hint": if cfg!(target_os = "macos") {
                                "Grant Screen Recording permission to anix-agent / Terminal in System Settings → Privacy & Security → Screen Recording."
                            } else {
                                "Ensure an active graphical desktop session is available on this host."
                            }
                        }),
                    ));
                }
            }
        }
        (Method::Get, "/frame") => {
            if !scopes.contains("view") {
                let _ = req.respond(json_response(
                    403,
                    serde_json::json!({
                        "ok": false,
                        "error": "missing `view` permission scope on host",
                    }),
                ));
                return;
            }
            let t0 = Instant::now();
            let display_idx = query_usize(&params, "display", 0);
            let quality = query_usize(&params, "q", 68).clamp(25, 95) as u8;
            let max_w = query_usize(&params, "max_w", 1280).clamp(320, 3840) as u32;
            let prev_hash = query_str(&params, "if_none_hash");

            let (display_info, rgba) = match capture_display_image(display_idx) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = req.respond(json_response(
                        500,
                        serde_json::json!({
                            "ok": false,
                            "error": err,
                            "hint": if cfg!(target_os = "macos") {
                                "Grant Screen Recording permission in macOS System Settings → Privacy & Security → Screen Recording."
                            } else {
                                "Ensure a desktop display is active on this host."
                            }
                        }),
                    ));
                    return;
                }
            };

            let dyn_img = DynamicImage::ImageRgba8(rgba);
            let resized = if dyn_img.width() > max_w {
                let new_h = ((u64::from(dyn_img.height()) * u64::from(max_w))
                    / u64::from(dyn_img.width()).max(1))
                .max(1) as u32;
                dyn_img.resize_exact(max_w, new_h, FilterType::Triangle)
            } else {
                dyn_img
            };
            let frame_hash = fast_frame_hash(&resized);
            if prev_hash.is_some_and(|h| h == frame_hash) {
                let resp = Response::new(
                    StatusCode(304),
                    vec![
                        Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap(),
                        Header::from_bytes(&b"X-Frame-Hash"[..], frame_hash.as_bytes()).unwrap(),
                        Header::from_bytes(
                            &b"X-Capture-Ms"[..],
                            t0.elapsed().as_millis().to_string().as_bytes(),
                        )
                        .unwrap(),
                    ],
                    Cursor::new(Vec::new()),
                    Some(0),
                    None,
                );
                let _ = req.respond(resp);
                return;
            }

            let rgb = resized.to_rgb8();
            let fw = rgb.width();
            let fh = rgb.height();
            let mut jpeg_buf = Vec::with_capacity(64 * 1024);
            let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, quality);
            if let Err(err) = encoder.encode_image(&rgb) {
                let _ = req.respond(json_response(
                    500,
                    serde_json::json!({ "ok": false, "error": format!("jpeg encode failed: {err}") }),
                ));
                return;
            }

            let capture_ms = t0.elapsed().as_millis().to_string();
            let len = jpeg_buf.len();
            let resp = Response::new(
                StatusCode(200),
                vec![
                    Header::from_bytes(&b"Content-Type"[..], &b"image/jpeg"[..]).unwrap(),
                    Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap(),
                    Header::from_bytes(&b"X-Frame-Hash"[..], frame_hash.as_bytes()).unwrap(),
                    Header::from_bytes(&b"X-Frame-Width"[..], fw.to_string().as_bytes()).unwrap(),
                    Header::from_bytes(&b"X-Frame-Height"[..], fh.to_string().as_bytes()).unwrap(),
                    Header::from_bytes(
                        &b"X-Display-Width"[..],
                        display_info.width.to_string().as_bytes(),
                    )
                    .unwrap(),
                    Header::from_bytes(
                        &b"X-Display-Height"[..],
                        display_info.height.to_string().as_bytes(),
                    )
                    .unwrap(),
                    Header::from_bytes(&b"X-Capture-Ms"[..], capture_ms.as_bytes()).unwrap(),
                ],
                Cursor::new(jpeg_buf),
                Some(len),
                None,
            );
            let _ = req.respond(resp);
        }
        (Method::Post, "/input") => {
            if !scopes.contains("control") {
                let _ = req.respond(json_response(
                    403,
                    serde_json::json!({
                        "ok": false,
                        "error": "host has not granted `control` scope for desktop-view (currently view-only)",
                    }),
                ));
                return;
            }
            let mut raw = String::new();
            if let Err(err) = req.as_reader().take(16 * 1024).read_to_string(&mut raw) {
                let _ = req.respond(json_response(
                    400,
                    serde_json::json!({ "ok": false, "error": format!("read body: {err}") }),
                ));
                return;
            }
            let cmd: InputCommand = match serde_json::from_str(&raw) {
                Ok(c) => c,
                Err(err) => {
                    let _ = req.respond(json_response(
                        400,
                        serde_json::json!({ "ok": false, "error": format!("invalid input command: {err}") }),
                    ));
                    return;
                }
            };
            let displays = match list_displays() {
                Ok(d) => d,
                Err(err) => {
                    let _ = req.respond(json_response(
                        500,
                        serde_json::json!({ "ok": false, "error": err }),
                    ));
                    return;
                }
            };
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if input_tx
                .send(InputJob {
                    cmd,
                    displays,
                    reply: reply_tx,
                })
                .is_err()
            {
                let _ = req.respond(json_response(
                    500,
                    serde_json::json!({ "ok": false, "error": "input worker unavailable" }),
                ));
                return;
            }
            match reply_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(Ok(())) => {
                    let _ = req.respond(json_response(200, serde_json::json!({ "ok": true })));
                }
                Ok(Err(err)) => {
                    let _ = req.respond(json_response(
                        500,
                        serde_json::json!({ "ok": false, "error": err }),
                    ));
                }
                Err(_) => {
                    let _ = req.respond(json_response(
                        504,
                        serde_json::json!({ "ok": false, "error": "input execution timed out" }),
                    ));
                }
            }
        }
        _ => {
            let _ = req.respond(json_response(
                404,
                serde_json::json!({ "ok": false, "error": format!("unknown endpoint `{path}`") }),
            ));
        }
    }
}

fn main() {
    let host = std::env::var("ANIX_PLUGIN_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
    let port = std::env::var("ANIX_PLUGIN_PORT").unwrap_or_else(|_| "0".to_owned());
    let token = std::env::var("ANIX_PLUGIN_TOKEN").unwrap_or_default();

    let server = match Server::http(format!("{host}:{port}")) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("anix-desktop-view: bind failed: {err}");
            std::process::exit(1);
        }
    };
    let bound_port = match server.server_addr().to_ip() {
        Some(addr) => addr.port(),
        None => {
            eprintln!("anix-desktop-view: failed reading bound port");
            std::process::exit(1);
        }
    };

    // Emit readiness handshake on stdout (first line) for `anix-web` PluginServiceManager.
    println!("{}", serde_json::json!({ "port": bound_port }));

    let input_tx = spawn_input_worker();

    for req in server.incoming_requests() {
        let tok = token.clone();
        let tx = input_tx.clone();
        std::thread::spawn(move || {
            handle_request(req, &tok, &tx);
        });
    }
}
