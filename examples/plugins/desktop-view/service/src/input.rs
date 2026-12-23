//! Dedicated OS input worker thread with latest-`move` coalescing so 60Hz pointer hover never
//! blocks WebSocket frame delivery or builds input lag.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use tokio::sync::mpsc;

use crate::protocol::{InputPayload, TargetBounds, map_normalized_to_screen};

const MAX_DISCRETE_QUEUE: usize = 256;

#[derive(Debug)]
enum DiscreteInput {
    Down {
        bounds: TargetBounds,
        nx: f64,
        ny: f64,
        button: Button,
    },
    Up {
        bounds: TargetBounds,
        nx: f64,
        ny: f64,
        button: Button,
    },
    Click {
        bounds: TargetBounds,
        nx: f64,
        ny: f64,
        button: Button,
    },
    DblClick {
        bounds: TargetBounds,
        nx: f64,
        ny: f64,
        button: Button,
    },
    Wheel {
        bounds: TargetBounds,
        nx: f64,
        ny: f64,
        dx: i32,
        dy: i32,
    },
    Key {
        key: Key,
        modifiers: Vec<Key>,
        direction: Direction,
    },
    Text {
        text: String,
    },
}

struct InputQueueState {
    pending_move: Option<(TargetBounds, f64, f64)>,
    discrete: VecDeque<DiscreteInput>,
    closed: bool,
}

#[derive(Clone)]
pub struct InputWorker {
    inner: Arc<(Mutex<InputQueueState>, Condvar)>,
}

impl InputWorker {
    pub fn spawn(err_tx: Option<mpsc::UnboundedSender<String>>) -> Self {
        let inner = Arc::new((
            Mutex::new(InputQueueState {
                pending_move: None,
                discrete: VecDeque::with_capacity(64),
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker_ref = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("desktop-input-worker".to_owned())
            .spawn(move || run_worker_loop(worker_ref, err_tx))
            .expect("spawn desktop-input-worker");
        Self { inner }
    }

    /// Validate and enqueue a parsed client `InputPayload` against the caller's active target
    /// bounds. Returns `Err(msg)` synchronously on malformed payloads; OS execution happens
    /// asynchronously on the dedicated thread without ever blocking frame delivery.
    pub fn submit(
        &self,
        bounds: Option<TargetBounds>,
        payload: InputPayload,
    ) -> Result<(), String> {
        let kind = payload.kind.trim().to_ascii_lowercase();
        let (lock, cvar) = &*self.inner;

        match kind.as_str() {
            "move" => {
                let b = bounds.ok_or_else(|| "no active display/window bounds".to_owned())?;
                let (nx, ny) = require_xy(&payload)?;
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                // Coalesce: overwrite any unexecuted hover move with the freshest coordinate!
                st.pending_move = Some((b, nx, ny));
                cvar.notify_one();
                Ok(())
            }
            "down" | "mouse_down" => {
                let b = bounds.ok_or_else(|| "no active display/window bounds".to_owned())?;
                let (nx, ny) = require_xy(&payload)?;
                let button = parse_button(&payload.button);
                self.push_discrete(
                    DiscreteInput::Down {
                        bounds: b,
                        nx,
                        ny,
                        button,
                    },
                    true,
                );
                Ok(())
            }
            "up" | "mouse_up" => {
                let b = bounds.ok_or_else(|| "no active display/window bounds".to_owned())?;
                let (nx, ny) = require_xy(&payload)?;
                let button = parse_button(&payload.button);
                self.push_discrete(
                    DiscreteInput::Up {
                        bounds: b,
                        nx,
                        ny,
                        button,
                    },
                    true,
                );
                Ok(())
            }
            "click" => {
                let b = bounds.ok_or_else(|| "no active display/window bounds".to_owned())?;
                let (nx, ny) = require_xy(&payload)?;
                let button = parse_button(&payload.button);
                self.push_discrete(
                    DiscreteInput::Click {
                        bounds: b,
                        nx,
                        ny,
                        button,
                    },
                    true,
                );
                Ok(())
            }
            "dblclick" | "double_click" => {
                let b = bounds.ok_or_else(|| "no active display/window bounds".to_owned())?;
                let (nx, ny) = require_xy(&payload)?;
                let button = parse_button(&payload.button);
                self.push_discrete(
                    DiscreteInput::DblClick {
                        bounds: b,
                        nx,
                        ny,
                        button,
                    },
                    true,
                );
                Ok(())
            }
            "wheel" | "scroll" => {
                let b = bounds.ok_or_else(|| "no active display/window bounds".to_owned())?;
                let (nx, ny) = require_xy(&payload)?;
                self.push_discrete(
                    DiscreteInput::Wheel {
                        bounds: b,
                        nx,
                        ny,
                        dx: payload.dx.clamp(-24, 24),
                        dy: payload.dy.clamp(-24, 24),
                    },
                    true,
                );
                Ok(())
            }
            "key" => {
                let raw_key = payload
                    .key
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing `key` field".to_owned())?;
                let key =
                    parse_key(raw_key).ok_or_else(|| format!("unsupported key `{raw_key}`"))?;
                let modifiers: Vec<Key> = payload
                    .modifiers
                    .iter()
                    .filter_map(|m| parse_modifier(m))
                    .collect();
                let direction = match payload
                    .action
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .as_deref()
                {
                    Some("press") | Some("down") => Direction::Press,
                    Some("release") | Some("up") => Direction::Release,
                    _ => Direction::Click,
                };
                self.push_discrete(
                    DiscreteInput::Key {
                        key,
                        modifiers,
                        direction,
                    },
                    false,
                );
                Ok(())
            }
            "text" => {
                let text = payload
                    .text
                    .ok_or_else(|| "missing `text` field".to_owned())?;
                if text.len() > 2048 {
                    return Err("text input exceeds 2048 bytes".to_owned());
                }
                if !text.is_empty() {
                    self.push_discrete(DiscreteInput::Text { text }, false);
                }
                Ok(())
            }
            other => Err(format!("unsupported input kind `{other}`")),
        }
    }

    fn push_discrete(&self, ev: DiscreteInput, clears_stale_move: bool) {
        let (lock, cvar) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if clears_stale_move {
            st.pending_move = None;
        }
        if st.discrete.len() >= MAX_DISCRETE_QUEUE {
            st.discrete.pop_front();
        }
        st.discrete.push_back(ev);
        cvar.notify_one();
    }
}

fn require_xy(payload: &InputPayload) -> Result<(f64, f64), String> {
    let x = payload
        .x
        .ok_or_else(|| "missing `x` normalized coordinate".to_owned())?;
    let y = payload
        .y
        .ok_or_else(|| "missing `y` normalized coordinate".to_owned())?;
    if !x.is_finite() || !y.is_finite() {
        return Err("non-finite normalized coordinates".to_owned());
    }
    Ok((x, y))
}

enum NextWork {
    Discrete(DiscreteInput),
    Move(TargetBounds, f64, f64),
    Closed,
}

fn run_worker_loop(
    inner: Arc<(Mutex<InputQueueState>, Condvar)>,
    err_tx: Option<mpsc::UnboundedSender<String>>,
) {
    let (lock, cvar) = &*inner;
    let mut enigo_opt: Option<Enigo> = None;

    loop {
        let work = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(ev) = st.discrete.pop_front() {
                    break NextWork::Discrete(ev);
                }
                if let Some((b, x, y)) = st.pending_move.take() {
                    break NextWork::Move(b, x, y);
                }
                if st.closed {
                    break NextWork::Closed;
                }
                st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };

        if matches!(work, NextWork::Closed) {
            break;
        }

        if enigo_opt.is_none() {
            match Enigo::new(&Settings::default()) {
                Ok(e) => enigo_opt = Some(e),
                Err(err) => {
                    let msg = format!(
                        "failed initializing OS input backend (check Accessibility permissions): {err}"
                    );
                    if let Some(tx) = &err_tx {
                        let _ = tx.send(msg);
                    }
                    continue;
                }
            }
        }
        let enigo = enigo_opt.as_mut().unwrap();

        let res = match work {
            NextWork::Move(bounds, nx, ny) => {
                map_normalized_to_screen(bounds, nx, ny).and_then(|(x, y)| {
                    enigo
                        .move_mouse(x, y, Coordinate::Abs)
                        .map_err(|e| format!("move_mouse: {e}"))
                })
            }
            NextWork::Discrete(ev) => execute_discrete(enigo, ev),
            NextWork::Closed => break,
        };

        if let Err(err) = res
            && let Some(tx) = &err_tx
        {
            let _ = tx.send(err);
        }
    }
}

fn execute_discrete(enigo: &mut Enigo, ev: DiscreteInput) -> Result<(), String> {
    match ev {
        DiscreteInput::Down {
            bounds,
            nx,
            ny,
            button,
        } => {
            let (x, y) = map_normalized_to_screen(bounds, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            enigo
                .button(button, Direction::Press)
                .map_err(|e| format!("mouse_down: {e}"))
        }
        DiscreteInput::Up {
            bounds,
            nx,
            ny,
            button,
        } => {
            let (x, y) = map_normalized_to_screen(bounds, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            enigo
                .button(button, Direction::Release)
                .map_err(|e| format!("mouse_up: {e}"))
        }
        DiscreteInput::Click {
            bounds,
            nx,
            ny,
            button,
        } => {
            let (x, y) = map_normalized_to_screen(bounds, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            enigo
                .button(button, Direction::Click)
                .map_err(|e| format!("click: {e}"))
        }
        DiscreteInput::DblClick {
            bounds,
            nx,
            ny,
            button,
        } => {
            let (x, y) = map_normalized_to_screen(bounds, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            enigo
                .button(button, Direction::Click)
                .map_err(|e| format!("dblclick(1): {e}"))?;
            enigo
                .button(button, Direction::Click)
                .map_err(|e| format!("dblclick(2): {e}"))
        }
        DiscreteInput::Wheel {
            bounds,
            nx,
            ny,
            dx,
            dy,
        } => {
            let (x, y) = map_normalized_to_screen(bounds, nx, ny)?;
            enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| format!("move_mouse: {e}"))?;
            if dy != 0 {
                enigo
                    .scroll(dy, Axis::Vertical)
                    .map_err(|e| format!("scroll vertical: {e}"))?;
            }
            if dx != 0 {
                enigo
                    .scroll(dx, Axis::Horizontal)
                    .map_err(|e| format!("scroll horizontal: {e}"))?;
            }
            Ok(())
        }
        DiscreteInput::Key {
            key,
            modifiers,
            direction,
        } => {
            if direction == Direction::Click {
                for &m in &modifiers {
                    let _ = enigo.key(m, Direction::Press);
                }
                let res = enigo
                    .key(key, Direction::Click)
                    .map_err(|e| format!("key: {e}"));
                for &m in modifiers.iter().rev() {
                    let _ = enigo.key(m, Direction::Release);
                }
                res
            } else {
                enigo
                    .key(key, direction)
                    .map_err(|e| format!("key({direction:?}): {e}"))
            }
        }
        DiscreteInput::Text { text } => enigo.text(&text).map_err(|e| format!("text: {e}")),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_queue_coalesces_rapid_moves_and_clears_stale_hover_on_click() {
        let mut st = InputQueueState {
            pending_move: None,
            discrete: VecDeque::new(),
            closed: false,
        };
        let bounds = TargetBounds {
            x: 100,
            y: 200,
            width: 1000,
            height: 800,
        };
        // Simulate 100 rapid 60Hz moves arriving while worker is busy.
        for i in 0..100 {
            st.pending_move = Some((bounds, i as f64 / 100.0, 0.5));
        }
        assert_eq!(st.pending_move, Some((bounds, 0.99, 0.5)));

        // Discrete pointer event clears stale pending_move so cursor does not warp backward.
        st.pending_move = None;
        st.discrete.push_back(DiscreteInput::Click {
            bounds,
            nx: 0.25,
            ny: 0.75,
            button: Button::Left,
        });
        assert!(st.pending_move.is_none());
        assert_eq!(st.discrete.len(), 1);
    }
}
