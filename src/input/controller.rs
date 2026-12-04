use crate::mirror::protocol::{
    key_action, motion_action, motion_buttons, ControlMessage, POINTER_ID_GENERIC_FINGER,
    POINTER_ID_MOUSE,
};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

/// Active display rectangle inside the Mirror Viewer after aspect-ratio preservation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContentRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl ContentRect {
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.left
            && x <= self.left + self.width
            && y >= self.top
            && y <= self.top + self.height
    }

    pub fn to_egui_rect(self) -> egui::Rect {
        egui::Rect::from_min_size(
            egui::pos2(self.left, self.top),
            egui::vec2(self.width, self.height),
        )
    }
}

/// Computes the largest centered rectangle inside `avail` that preserves `android_w / android_h`.
pub fn compute_content_rect(
    avail: egui::Rect,
    android_w: u32,
    android_h: u32,
) -> ContentRect {
    let aw = avail.width().max(1.0);
    let ah = avail.height().max(1.0);
    if android_w == 0 || android_h == 0 {
        return ContentRect {
            left: avail.left(),
            top: avail.top(),
            width: aw,
            height: ah,
        };
    }

    let video_aspect = android_w as f32 / android_h as f32;
    let avail_aspect = aw / ah;

    let (w, h) = if avail_aspect > video_aspect {
        let h = ah;
        let w = h * video_aspect;
        (w, h)
    } else {
        let w = aw;
        let h = w / video_aspect;
        (w, h)
    };

    let left = avail.left() + (aw - w) * 0.5;
    let top = avail.top() + (ah - h) * 0.5;

    ContentRect {
        left,
        top,
        width: w.max(1.0),
        height: h.max(1.0),
    }
}

/// Maps a viewer-space coordinate inside `content_rect` to native Android screen pixels.
/// Returns `None` if the pointer is outside `content_rect` or screen dimensions are zero.
pub fn map_viewer_to_android(
    view_x: f32,
    view_y: f32,
    content_rect: ContentRect,
    android_w: u32,
    android_h: u32,
) -> Option<(i32, i32)> {
    if android_w == 0
        || android_h == 0
        || content_rect.width <= 0.0
        || content_rect.height <= 0.0
        || !content_rect.contains(view_x, view_y)
    {
        return None;
    }

    let nx = ((view_x - content_rect.left) / content_rect.width).clamp(0.0, 1.0);
    let ny = ((view_y - content_rect.top) / content_rect.height).clamp(0.0, 1.0);

    let x = ((nx * android_w as f32).floor() as i32).clamp(0, (android_w - 1) as i32);
    let y = ((ny * android_h as f32).floor() as i32).clamp(0, (android_h - 1) as i32);
    Some((x, y))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavAction {
    Home,
    Back,
    RecentApps,
    Rotate,
}

/// Non-blocking input dispatcher and viewer state tracker.
pub struct InputController {
    tx: mpsc::Sender<ControlMessage>,
    primary_down: bool,
    secondary_down: bool,
    touch_simulation: bool,
    input_locked: bool,
    last_android_pos: Option<(i32, i32)>,
    last_screen_size: (u16, u16),
}

impl InputController {
    pub fn new(tx: mpsc::Sender<ControlMessage>) -> Self {
        Self {
            tx,
            primary_down: false,
            secondary_down: false,
            touch_simulation: true,
            input_locked: false,
            last_android_pos: None,
            last_screen_size: (1, 1),
        }
    }

    pub fn set_touch_simulation(&mut self, enabled: bool) {
        self.touch_simulation = enabled;
    }

    pub fn set_input_locked(&mut self, locked: bool) {
        if locked && !self.input_locked && self.primary_down {
            let (ax, ay) = self.last_android_pos.unwrap_or((0, 0));
            let (sw, sh) = self.last_screen_size;
            let pointer_id = if self.touch_simulation {
                POINTER_ID_GENERIC_FINGER
            } else {
                POINTER_ID_MOUSE
            };
            self.send(ControlMessage::InjectTouch {
                action: motion_action::UP,
                pointer_id,
                x: ax,
                y: ay,
                screen_width: sw,
                screen_height: sh,
                pressure: 0.0,
                action_button: 0,
                buttons: 0,
            });
            self.primary_down = false;
        }
        self.input_locked = locked;
    }

    pub fn is_input_locked(&self) -> bool {
        self.input_locked
    }

    pub fn trigger_display_power(&self, on: bool) {
        self.send(ControlMessage::SetDisplayPower { on });
    }

    pub fn trigger_reset_video(&self) {
        self.send(ControlMessage::ResetVideo);
    }

    pub fn trigger_set_clipboard(&self, text: String, paste: bool) {
        let seq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        self.send(ControlMessage::SetClipboard {
            sequence: seq,
            paste,
            text,
        });
    }

    fn send(&self, msg: ControlMessage) {
        match self.tx.try_send(msg) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(dropped)) => {
                if !dropped.is_droppable_motion() {
                    warn!("Control queue full; critical input event delayed/dropped");
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    pub fn trigger_nav(&self, action: NavAction) {
        match action {
            NavAction::Home => {
                self.send_keycode_tap(3); // AKEYCODE_HOME
            }
            NavAction::Back => {
                self.send(ControlMessage::BackOrScreenOn {
                    action: key_action::DOWN,
                });
                self.send(ControlMessage::BackOrScreenOn {
                    action: key_action::UP,
                });
            }
            NavAction::RecentApps => {
                self.send_keycode_tap(187); // AKEYCODE_APP_SWITCH
            }
            NavAction::Rotate => {
                self.send(ControlMessage::RotateDevice);
            }
        }
    }

    fn send_keycode_tap(&self, keycode: u32) {
        self.send(ControlMessage::InjectKeycode {
            action: key_action::DOWN,
            keycode,
            repeat: 0,
            metastate: 0,
        });
        self.send(ControlMessage::InjectKeycode {
            action: key_action::UP,
            keycode,
            repeat: 0,
            metastate: 0,
        });
    }

    /// Processes egui viewer pointer and keyboard events and enqueues Android control messages.
    pub fn handle_viewer_input(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        content_rect: ContentRect,
        android_w: u32,
        android_h: u32,
    ) {
        if android_w == 0 || android_h == 0 {
            return;
        }
        let sw = android_w.min(u16::MAX as u32) as u16;
        let sh = android_h.min(u16::MAX as u32) as u16;
        self.last_screen_size = (sw, sh);

        if self.input_locked {
            return;
        }

        let pointer_id = if self.touch_simulation {
            POINTER_ID_GENERIC_FINGER
        } else {
            POINTER_ID_MOUSE
        };

        let pointer_pos = ui.input(|i| i.pointer.latest_pos());
        let mapped = pointer_pos.and_then(|p| {
            map_viewer_to_android(p.x, p.y, content_rect, android_w, android_h)
        });

        // Handle right click as Back action when hovering the viewer.
        let right_clicked = response.secondary_clicked();
        if right_clicked {
            self.trigger_nav(NavAction::Back);
        }

        let primary_is_down = ui.input(|i| i.pointer.primary_down());
        let primary_pressed = response.is_pointer_button_down_on()
            && ui.input(|i| i.pointer.primary_pressed());

        if primary_pressed {
            response.request_focus();
            if let Some((ax, ay)) = mapped {
                self.primary_down = true;
                self.last_android_pos = Some((ax, ay));
                self.send(ControlMessage::InjectTouch {
                    action: motion_action::DOWN,
                    pointer_id,
                    x: ax,
                    y: ay,
                    screen_width: sw,
                    screen_height: sh,
                    pressure: 1.0,
                    action_button: if self.touch_simulation {
                        0
                    } else {
                        motion_buttons::PRIMARY
                    },
                    buttons: if self.touch_simulation {
                        0
                    } else {
                        motion_buttons::PRIMARY
                    },
                });
            }
        } else if self.primary_down && primary_is_down {
            if let Some((ax, ay)) = mapped {
                if self.last_android_pos != Some((ax, ay)) {
                    self.last_android_pos = Some((ax, ay));
                    self.send(ControlMessage::InjectTouch {
                        action: motion_action::MOVE,
                        pointer_id,
                        x: ax,
                        y: ay,
                        screen_width: sw,
                        screen_height: sh,
                        pressure: 1.0,
                        action_button: 0,
                        buttons: if self.touch_simulation {
                            0
                        } else {
                            motion_buttons::PRIMARY
                        },
                    });
                }
            }
        } else if self.primary_down && !primary_is_down {
            self.primary_down = false;
            let (ax, ay) = mapped.or(self.last_android_pos).unwrap_or((0, 0));
            self.send(ControlMessage::InjectTouch {
                action: motion_action::UP,
                pointer_id,
                x: ax,
                y: ay,
                screen_width: sw,
                screen_height: sh,
                pressure: 0.0,
                action_button: if self.touch_simulation {
                    0
                } else {
                    motion_buttons::PRIMARY
                },
                buttons: 0,
            });
        } else if !self.touch_simulation && response.hovered() {
            if let Some((ax, ay)) = mapped {
                if self.last_android_pos != Some((ax, ay)) {
                    self.last_android_pos = Some((ax, ay));
                    self.send(ControlMessage::InjectTouch {
                        action: motion_action::HOVER_MOVE,
                        pointer_id: POINTER_ID_MOUSE,
                        x: ax,
                        y: ay,
                        screen_width: sw,
                        screen_height: sh,
                        pressure: 0.0,
                        action_button: 0,
                        buttons: 0,
                    });
                }
            }
        }

        self.secondary_down = ui.input(|i| i.pointer.secondary_down());

        if response.hovered() {
            let scroll = ui.input(|i| i.smooth_scroll_delta);
            if scroll.x.abs() > 0.01 || scroll.y.abs() > 0.01 {
                if let Some((ax, ay)) = mapped {
                    let h = (scroll.x / 40.0).clamp(-16.0, 16.0);
                    let v = (scroll.y / 40.0).clamp(-16.0, 16.0);
                    self.send(ControlMessage::InjectScroll {
                        x: ax,
                        y: ay,
                        screen_width: sw,
                        screen_height: sh,
                        hscroll: h,
                        vscroll: v,
                        buttons: 0,
                    });
                }
            }
        }

        if response.has_focus() {
            let events = ui.input(|i| i.events.clone());
            for ev in events {
                match ev {
                    egui::Event::Text(text) => {
                        if !text.is_empty() && !text.chars().all(|c| c.is_control()) {
                            self.send(ControlMessage::InjectText { text });
                        }
                    }
                    egui::Event::Key {
                        key,
                        pressed,
                        repeat,
                        modifiers,
                        ..
                    } => {
                        // Send keycode for non-character/control keys or when modifiers (Ctrl/Alt) are held.
                        if let Some(android_key) = map_egui_key_to_android(key, modifiers) {
                            let metastate = map_egui_modifiers_to_android(modifiers);
                            self.send(ControlMessage::InjectKeycode {
                                action: if pressed {
                                    key_action::DOWN
                                } else {
                                    key_action::UP
                                },
                                keycode: android_key,
                                repeat: u32::from(repeat),
                                metastate,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

pub fn map_egui_modifiers_to_android(m: egui::Modifiers) -> u32 {
    let mut meta = 0u32;
    if m.shift {
        meta |= 0x01 | 0x40; // AMETA_SHIFT_ON | AMETA_SHIFT_LEFT_ON
    }
    if m.alt {
        meta |= 0x02 | 0x10; // AMETA_ALT_ON | AMETA_ALT_LEFT_ON
    }
    if m.ctrl || m.command {
        meta |= 0x1000 | 0x2000; // AMETA_CTRL_ON | AMETA_CTRL_LEFT_ON
    }
    meta
}

/// Maps egui keys to Android `AKEYCODE_*` constants.
/// Plain printable characters without Ctrl/Alt are handled via `InjectText` for full Unicode support.
pub fn map_egui_key_to_android(key: egui::Key, modifiers: egui::Modifiers) -> Option<u32> {
    use egui::Key;
    match key {
        Key::Enter => Some(66),
        Key::Backspace => Some(67),
        Key::Delete => Some(112),
        Key::Tab => Some(61),
        Key::Escape => Some(111),
        Key::Space if modifiers.ctrl || modifiers.alt => Some(62),
        Key::ArrowUp => Some(19),
        Key::ArrowDown => Some(20),
        Key::ArrowLeft => Some(21),
        Key::ArrowRight => Some(22),
        Key::Home => Some(122),
        Key::End => Some(123),
        Key::PageUp => Some(92),
        Key::PageDown => Some(93),
        Key::Insert => Some(124),
        Key::F1 => Some(131),
        Key::F2 => Some(132),
        Key::F3 => Some(133),
        Key::F4 => Some(134),
        Key::F5 => Some(135),
        Key::F6 => Some(136),
        Key::F7 => Some(137),
        Key::F8 => Some(138),
        Key::F9 => Some(139),
        Key::F10 => Some(140),
        Key::F11 => Some(141),
        Key::F12 => Some(142),
        Key::A if modifiers.ctrl || modifiers.alt => Some(29),
        Key::C if modifiers.ctrl || modifiers.alt => Some(31),
        Key::V if modifiers.ctrl || modifiers.alt => Some(50),
        Key::X if modifiers.ctrl || modifiers.alt => Some(52),
        Key::Z if modifiers.ctrl || modifiers.alt => Some(54),
        _ => None,
    }
}

/// Dedicated async writer task forwarding queued control messages to the active transport socket.
pub async fn run_input_router(
    mut socket_rx: mpsc::Receiver<Option<TcpStream>>,
    mut rx: mpsc::Receiver<ControlMessage>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let mut buf = Vec::with_capacity(512);
    let mut current_stream: Option<TcpStream> = None;
    loop {
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                debug!("Input router stopping due to session cancellation");
                break;
            }
            maybe_sock = socket_rx.recv() => {
                let Some(next_stream) = maybe_sock else {
                    break;
                };
                if let Some(mut old) = current_stream.take() {
                    let _ = old.shutdown().await;
                }
                current_stream = next_stream;
            }
            maybe_msg = rx.recv() => {
                let Some(msg) = maybe_msg else {
                    break;
                };
                if let Some(ref mut stream) = current_stream {
                    msg.serialize(&mut buf);
                    if let Err(err) = tokio::time::timeout(Duration::from_secs(2), stream.write_all(&buf)).await {
                        warn!("Control socket write error: {:?}", err);
                        let _ = stream.shutdown().await;
                        current_stream = None;
                    }
                }
            }
        }
    }
    if let Some(mut stream) = current_stream {
        let _ = stream.shutdown().await;
    }
}
