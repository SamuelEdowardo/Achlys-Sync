use crate::mirror::protocol::{
    key_action, motion_action, motion_buttons, ControlMessage, POINTER_ID_GENERIC_FINGER,
    POINTER_ID_MOUSE,
};
use crate::state::backend::{InputEvent, TouchPhase};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

pub use crate::state::backend::NavAction;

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
pub fn compute_content_rect(avail: egui::Rect, android_w: u32, android_h: u32) -> ContentRect {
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

/// Maps a screen-space pixel coordinate `(x, y)` inside `(screen_w, screen_h)` to normalized
/// 16-bit HID touchscreen space `(0..=65535, 0..=65535)`, applying inverse quarter-turn rotation.
pub fn map_screen_to_hid_u16(
    x: i32,
    y: i32,
    screen_w: u16,
    screen_h: u16,
    rotation_deg: u16,
) -> (u16, u16) {
    let max_x = screen_w.saturating_sub(1).max(1) as f32;
    let max_y = screen_h.saturating_sub(1).max(1) as f32;
    let nx = (x as f32 / max_x).clamp(0.0, 1.0);
    let ny = (y as f32 / max_y).clamp(0.0, 1.0);
    normalized_display_to_hid_u16(nx, ny, rotation_deg)
}

/// Maps a viewer-space pointer coordinate inside `content_rect` directly to normalized
/// 16-bit HID touchscreen coordinates, accounting for letterbox offset and quarter-turn rotation.
pub fn map_viewer_to_hid(
    view_x: f32,
    view_y: f32,
    content_rect: ContentRect,
    rotation_deg: u16,
) -> Option<(u16, u16)> {
    if content_rect.width <= 0.0
        || content_rect.height <= 0.0
        || !content_rect.contains(view_x, view_y)
    {
        return None;
    }
    let nx = ((view_x - content_rect.left) / content_rect.width).clamp(0.0, 1.0);
    let ny = ((view_y - content_rect.top) / content_rect.height).clamp(0.0, 1.0);
    Some(normalized_display_to_hid_u16(nx, ny, rotation_deg))
}

pub fn normalized_display_to_hid_u16(nx: f32, ny: f32, rotation_deg: u16) -> (u16, u16) {
    let (px, py) = match rotation_deg % 360 {
        90 => (ny, 1.0 - nx),
        180 => (1.0 - nx, 1.0 - ny),
        270 => (1.0 - ny, nx),
        _ => (nx, ny),
    };
    let hx = (px.clamp(0.0, 1.0) * u16::MAX as f32).round() as u16;
    let hy = (py.clamp(0.0, 1.0) * u16::MAX as f32).round() as u16;
    (hx, hy)
}

fn map_viewer_to_android_clamped(
    view_x: f32,
    view_y: f32,
    content_rect: ContentRect,
    screen_w: u32,
    screen_h: u32,
) -> (i32, i32) {
    let nx = ((view_x - content_rect.left) / content_rect.width.max(1.0)).clamp(0.0, 1.0);
    let ny = ((view_y - content_rect.top) / content_rect.height.max(1.0)).clamp(0.0, 1.0);
    let x = ((nx * screen_w as f32).floor() as i32).clamp(0, screen_w.saturating_sub(1) as i32);
    let y = ((ny * screen_h as f32).floor() as i32).clamp(0, screen_h.saturating_sub(1) as i32);
    (x, y)
}

/// Non-blocking input dispatcher and viewer state tracker.
pub struct InputController {
    tx: mpsc::Sender<InputEvent>,
    primary_down: bool,
    secondary_down: bool,
    touch_simulation: bool,
    input_locked: bool,
    ios_mode: bool,
    last_android_pos: Option<(i32, i32)>,
    last_screen_size: (u16, u16),
    drag_move_count: u32,
    drag_start_pos: Option<(i32, i32)>,
}

impl InputController {
    pub fn new(tx: mpsc::Sender<InputEvent>) -> Self {
        Self {
            tx,
            primary_down: false,
            secondary_down: false,
            touch_simulation: true,
            input_locked: false,
            ios_mode: false,
            last_android_pos: None,
            last_screen_size: (1, 1),
            drag_move_count: 0,
            drag_start_pos: None,
        }
    }

    pub fn set_ios_mode(&mut self, enabled: bool) {
        self.ios_mode = enabled;
    }

    pub fn set_touch_simulation(&mut self, enabled: bool) {
        self.touch_simulation = enabled;
    }

    pub fn set_input_locked(&mut self, locked: bool) {
        if locked && !self.input_locked {
            self.release_pointer_if_down();
        }
        self.input_locked = locked;
    }

    /// Releases any held touch contact cleanly and clears drag bookkeeping so state never sticks
    /// across lock, rotation/resize, overlay hover, privacy shield, or view changes.
    pub fn release_pointer_if_down(&mut self) {
        if self.primary_down {
            let pos = self.last_android_pos.unwrap_or((0, 0));
            if self.ios_mode {
                let start = self.drag_start_pos.take().unwrap_or(pos);
                info!(
                    "iOS input pointer FORCED UP ({},{}) -> ({},{}) moves={}",
                    start.0, start.1, pos.0, pos.1, self.drag_move_count
                );
            }
            self.send_touch(TouchPhase::Up, pos);
            self.primary_down = false;
        }
        self.drag_start_pos = None;
        self.drag_move_count = 0;
    }

    pub fn is_input_locked(&self) -> bool {
        self.input_locked
    }

    pub fn trigger_display_power(&self, on: bool) {
        self.send(InputEvent::SetDisplayPower(on));
    }

    pub fn trigger_reset_video(&self) {
        self.send(InputEvent::ResetVideo);
    }

    pub fn trigger_set_clipboard(&self, text: String, paste: bool) {
        self.send(InputEvent::SetClipboard { text, paste });
    }

    fn send(&self, ev: InputEvent) {
        match self.tx.try_send(ev) {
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
        self.send(InputEvent::Nav(action));
    }

    fn send_touch(&self, phase: TouchPhase, pos: (i32, i32)) {
        let (screen_width, screen_height) = self.last_screen_size;
        self.send(InputEvent::Touch {
            phase,
            x: pos.0,
            y: pos.1,
            screen_width,
            screen_height,
            touch_simulation: self.touch_simulation,
        });
    }

    /// Processes egui viewer pointer and keyboard events and enqueues backend input events.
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
        if self.primary_down && self.last_screen_size != (sw, sh) {
            self.release_pointer_if_down();
        }
        self.last_screen_size = (sw, sh);

        if self.input_locked {
            return;
        }

        let latest_pos = ui.input(|i| i.pointer.latest_pos());
        let mapped = latest_pos
            .and_then(|p| map_viewer_to_android(p.x, p.y, content_rect, android_w, android_h));
        let clamped_during_drag = if self.primary_down {
            latest_pos.map(|p| {
                map_viewer_to_android_clamped(p.x, p.y, content_rect, android_w, android_h)
            })
        } else {
            None
        };

        self.handle_pointer_input(ui, response, mapped, clamped_during_drag);
        if !self.ios_mode {
            self.handle_scroll_input(ui, response, mapped);
        }
        if response.has_focus() {
            self.handle_keyboard_input(ui);
        }
    }

    fn handle_pointer_input(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        mapped: Option<(i32, i32)>,
        clamped_during_drag: Option<(i32, i32)>,
    ) {
        // Handle right click as Back action on Android only.
        if !self.ios_mode && response.secondary_clicked() {
            self.trigger_nav(NavAction::Back);
        }

        let primary_is_down = ui.input(|i| i.pointer.primary_down());
        let primary_pressed =
            response.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_pressed());

        if primary_pressed {
            response.request_focus();
            if self.primary_down {
                self.release_pointer_if_down();
            }
            if let Some(pos) = mapped {
                self.primary_down = true;
                self.last_android_pos = Some(pos);
                self.drag_start_pos = Some(pos);
                self.drag_move_count = 0;
                if self.ios_mode {
                    info!(
                        "iOS input pointer DOWN at ({}, {}) screen={}x{}",
                        pos.0, pos.1, self.last_screen_size.0, self.last_screen_size.1
                    );
                }
                self.send_touch(TouchPhase::Down, pos);
            } else if self.ios_mode {
                warn!("iOS input pointer DOWN ignored: cursor outside mapped content rect");
            }
        } else if self.primary_down && primary_is_down {
            if let Some(pos) = mapped.or(clamped_during_drag) {
                if self.last_android_pos != Some(pos) {
                    self.last_android_pos = Some(pos);
                    self.drag_move_count = self.drag_move_count.saturating_add(1);
                    self.send_touch(TouchPhase::Move, pos);
                }
            }
        } else if self.primary_down && !primary_is_down {
            self.primary_down = false;
            let pos = mapped.or(self.last_android_pos).unwrap_or((0, 0));
            if self.ios_mode {
                let start = self.drag_start_pos.take().unwrap_or(pos);
                info!(
                    "iOS input pointer UP ({},{}) -> ({},{}) moves={}",
                    start.0, start.1, pos.0, pos.1, self.drag_move_count
                );
            }
            self.drag_start_pos = None;
            self.drag_move_count = 0;
            self.send_touch(TouchPhase::Up, pos);
        } else if !self.ios_mode && !self.touch_simulation && response.hovered() {
            if let Some(pos) = mapped {
                if self.last_android_pos != Some(pos) {
                    self.last_android_pos = Some(pos);
                    self.send_touch(TouchPhase::Hover, pos);
                }
            }
        }

        self.secondary_down = ui.input(|i| i.pointer.secondary_down());
    }

    fn handle_scroll_input(
        &self,
        ui: &egui::Ui,
        response: &egui::Response,
        mapped: Option<(i32, i32)>,
    ) {
        if !response.hovered() {
            return;
        }
        let scroll = ui.input(|i| i.smooth_scroll_delta);
        if scroll.x.abs() <= 0.01 && scroll.y.abs() <= 0.01 {
            return;
        }
        if let Some((ax, ay)) = mapped {
            let (sw, sh) = self.last_screen_size;
            self.send(InputEvent::Scroll {
                x: ax,
                y: ay,
                screen_width: sw,
                screen_height: sh,
                hscroll: (scroll.x / 40.0).clamp(-16.0, 16.0),
                vscroll: (scroll.y / 40.0).clamp(-16.0, 16.0),
            });
        }
    }

    fn handle_keyboard_input(&self, ui: &egui::Ui) {
        let events = ui.input(|i| i.events.clone());
        for ev in events {
            match ev {
                egui::Event::Text(text) => {
                    if !text.is_empty() && !text.chars().all(|c| c.is_control()) {
                        self.send(InputEvent::Text(text));
                    }
                }
                egui::Event::Key {
                    key,
                    pressed,
                    repeat,
                    modifiers,
                    ..
                } if is_forwarded_key_for_mode(key, modifiers, self.ios_mode) => {
                    self.send(InputEvent::Key {
                        key,
                        pressed,
                        repeat,
                        modifiers,
                    });
                }
                _ => {}
            }
        }
    }
}

impl Drop for InputController {
    fn drop(&mut self) {
        if self.primary_down {
            let pos = self.last_android_pos.unwrap_or((0, 0));
            self.send_touch(TouchPhase::Up, pos);
            self.primary_down = false;
        }
    }
}

fn is_forwarded_key_for_mode(key: egui::Key, modifiers: egui::Modifiers, ios_mode: bool) -> bool {
    if ios_mode
        && ((modifiers.ctrl && modifiers.shift)
            || matches!(key, egui::Key::F10 | egui::Key::F11)
            || (modifiers.ctrl && key == egui::Key::M))
    {
        return false;
    }
    is_forwarded_key(key, modifiers)
}

fn is_forwarded_key(key: egui::Key, modifiers: egui::Modifiers) -> bool {
    use egui::Key;
    modifiers.ctrl
        || modifiers.alt
        || matches!(
            key,
            Key::Enter
                | Key::Backspace
                | Key::Delete
                | Key::Tab
                | Key::Escape
                | Key::ArrowUp
                | Key::ArrowDown
                | Key::ArrowLeft
                | Key::ArrowRight
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown
                | Key::Insert
                | Key::F1
                | Key::F2
                | Key::F3
                | Key::F4
                | Key::F5
                | Key::F6
                | Key::F7
                | Key::F8
                | Key::F9
                | Key::F10
                | Key::F11
                | Key::F12
        )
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

/// Android `AKEYCODE_SLEEP` — transitions `PowerManager` to asleep so OEM HWC drivers
/// that keep `mWakefulness == Awake` during `POWER_MODE_OFF` actually re-power on wakeup.
const AKEYCODE_SLEEP: u32 = 223;
/// Android `AKEYCODE_WAKEUP` — wakes sleeping screen without toggling an already-on screen off.
const AKEYCODE_WAKEUP: u32 = 224;
const WAKE_PULSE_SETTLE_DELAY: Duration = Duration::from_millis(60);
const WAKE_PULSE_ASLEEP_DELAY: Duration = Duration::from_millis(220);

fn push_keycode_tap(out: &mut Vec<ControlMessage>, keycode: u32) {
    out.push(ControlMessage::InjectKeycode {
        action: key_action::DOWN,
        keycode,
        repeat: 0,
        metastate: 0,
    });
    out.push(ControlMessage::InjectKeycode {
        action: key_action::UP,
        keycode,
        repeat: 0,
        metastate: 0,
    });
}

fn translate_input_to_scrcpy(ev: InputEvent, out: &mut Vec<ControlMessage>) {
    match ev {
        InputEvent::Touch {
            phase,
            x,
            y,
            screen_width,
            screen_height,
            touch_simulation,
        } => {
            let pointer_id = if touch_simulation {
                POINTER_ID_GENERIC_FINGER
            } else {
                POINTER_ID_MOUSE
            };
            let btn_mask = if touch_simulation {
                0
            } else {
                motion_buttons::PRIMARY
            };
            let (action, effective_pid, pressure, action_button, buttons) = match phase {
                TouchPhase::Down => (motion_action::DOWN, pointer_id, 1.0, btn_mask, btn_mask),
                TouchPhase::Move => (motion_action::MOVE, pointer_id, 1.0, 0, btn_mask),
                TouchPhase::Up => (motion_action::UP, pointer_id, 0.0, btn_mask, 0),
                TouchPhase::Hover => (motion_action::HOVER_MOVE, POINTER_ID_MOUSE, 0.0, 0, 0),
            };
            out.push(ControlMessage::InjectTouch {
                action,
                pointer_id: effective_pid,
                x,
                y,
                screen_width,
                screen_height,
                pressure,
                action_button,
                buttons,
            });
        }
        InputEvent::Scroll {
            x,
            y,
            screen_width,
            screen_height,
            hscroll,
            vscroll,
        } => out.push(ControlMessage::InjectScroll {
            x,
            y,
            screen_width,
            screen_height,
            hscroll,
            vscroll,
            buttons: 0,
        }),
        InputEvent::Key {
            key,
            pressed,
            repeat,
            modifiers,
        } => {
            if let Some(keycode) = map_egui_key_to_android(key, modifiers) {
                let metastate = map_egui_modifiers_to_android(modifiers);
                out.push(ControlMessage::InjectKeycode {
                    action: if pressed {
                        key_action::DOWN
                    } else {
                        key_action::UP
                    },
                    keycode,
                    repeat: u32::from(repeat),
                    metastate,
                });
            }
        }
        InputEvent::Text(text) => out.push(ControlMessage::InjectText { text }),
        InputEvent::Nav(action) => match action {
            NavAction::Home => push_keycode_tap(out, 3), // AKEYCODE_HOME
            NavAction::Back => {
                out.push(ControlMessage::BackOrScreenOn {
                    action: key_action::DOWN,
                });
                out.push(ControlMessage::BackOrScreenOn {
                    action: key_action::UP,
                });
            }
            NavAction::RecentApps => push_keycode_tap(out, 187), // AKEYCODE_APP_SWITCH
            NavAction::Rotate => out.push(ControlMessage::RotateDevice),
        },
        InputEvent::SetClipboard { text, paste } => {
            let sequence = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros() as u64;
            out.push(ControlMessage::SetClipboard {
                sequence,
                paste,
                text,
            });
        }
        InputEvent::SetDisplayPower(on) => {
            out.push(ControlMessage::SetDisplayPower { on });
            if on {
                push_keycode_tap(out, AKEYCODE_WAKEUP);
            }
        }
        InputEvent::ResetVideo => out.push(ControlMessage::ResetVideo),
    }
}

async fn write_control_messages(
    stream: &mut TcpStream,
    msgs: &[ControlMessage],
    buf: &mut Vec<u8>,
) -> bool {
    for msg in msgs {
        msg.serialize(buf);
        if let Err(err) = tokio::time::timeout(Duration::from_secs(2), stream.write_all(buf)).await
        {
            warn!("Control socket write error: {:?}", err);
            let _ = stream.shutdown().await;
            return false;
        }
    }
    true
}

async fn sleep_or_cancel(delay: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        biased;
        _ = cancel_rx.changed() => false,
        _ = tokio::time::sleep(delay) => true,
    }
}

/// Dedicated async writer task forwarding queued input events to the active transport socket.
pub async fn run_input_router(
    mut socket_rx: mpsc::Receiver<Option<TcpStream>>,
    mut rx: mpsc::Receiver<InputEvent>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let mut buf = Vec::with_capacity(512);
    let mut msgs = Vec::with_capacity(4);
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
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else {
                    break;
                };
                let is_power_on = matches!(ev, InputEvent::SetDisplayPower(true));
                if let Some(ref mut stream) = current_stream {
                    msgs.clear();
                    translate_input_to_scrcpy(ev, &mut msgs);
                    if !write_control_messages(stream, &msgs, &mut buf).await {
                        current_stream = None;
                        continue;
                    }
                    // On Android 15 OEM ROMs (e.g. Transsion XOS / MediaTek), `POWER_MODE_OFF`
                    // leaves `mWakefulness == Awake` so neither `SetDisplayPower(true)` nor a bare
                    // `AKEYCODE_WAKEUP` restores the backlight; cycling SLEEP -> WAKEUP forces HWC on.
                    if is_power_on {
                        if !sleep_or_cancel(WAKE_PULSE_SETTLE_DELAY, &mut cancel_rx).await {
                            break;
                        }
                        msgs.clear();
                        push_keycode_tap(&mut msgs, AKEYCODE_SLEEP);
                        if !write_control_messages(stream, &msgs, &mut buf).await {
                            current_stream = None;
                            continue;
                        }
                        if !sleep_or_cancel(WAKE_PULSE_ASLEEP_DELAY, &mut cancel_rx).await {
                            break;
                        }
                        msgs.clear();
                        push_keycode_tap(&mut msgs, AKEYCODE_WAKEUP);
                        if !write_control_messages(stream, &msgs, &mut buf).await {
                            current_stream = None;
                        }
                    }
                }
            }
        }
    }
    if let Some(mut stream) = current_stream {
        let _ = stream.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_power_on_restores_mode_and_sends_wakeup() {
        let mut msgs = Vec::new();
        translate_input_to_scrcpy(InputEvent::SetDisplayPower(true), &mut msgs);
        assert_eq!(
            msgs,
            vec![
                ControlMessage::SetDisplayPower { on: true },
                ControlMessage::InjectKeycode {
                    action: key_action::DOWN,
                    keycode: AKEYCODE_WAKEUP,
                    repeat: 0,
                    metastate: 0,
                },
                ControlMessage::InjectKeycode {
                    action: key_action::UP,
                    keycode: AKEYCODE_WAKEUP,
                    repeat: 0,
                    metastate: 0,
                },
            ]
        );
    }

    #[test]
    fn display_power_off_only_sets_power_mode_off() {
        let mut msgs = Vec::new();
        translate_input_to_scrcpy(InputEvent::SetDisplayPower(false), &mut msgs);
        assert_eq!(msgs, vec![ControlMessage::SetDisplayPower { on: false }]);
    }

    #[test]
    fn map_viewer_to_hid_handles_letterbox_and_edges() {
        let rect = ContentRect {
            left: 100.0,
            top: 20.0,
            width: 200.0,
            height: 400.0,
        };
        assert_eq!(map_viewer_to_hid(99.0, 100.0, rect, 0), None);
        assert_eq!(map_viewer_to_hid(150.0, 19.0, rect, 0), None);
        assert_eq!(map_viewer_to_hid(100.0, 20.0, rect, 0), Some((0, 0)));
        assert_eq!(
            map_viewer_to_hid(300.0, 420.0, rect, 0),
            Some((u16::MAX, u16::MAX))
        );
        assert_eq!(
            map_viewer_to_hid(200.0, 220.0, rect, 0),
            Some((32768, 32768))
        );
        // Letterboxed landscape content rect (e.g. 640x300 centered vertically).
        let land_rect = ContentRect {
            left: 40.0,
            top: 120.0,
            width: 640.0,
            height: 300.0,
        };
        assert_eq!(map_viewer_to_hid(40.0, 119.0, land_rect, 90), None);
        assert_eq!(
            map_viewer_to_hid(40.0, 120.0, land_rect, 90),
            Some((0, u16::MAX))
        );
        assert_eq!(map_viewer_to_hid(680.0, 120.0, land_rect, 90), Some((0, 0)));
        assert_eq!(
            map_viewer_to_hid(40.0, 120.0, land_rect, 270),
            Some((u16::MAX, 0))
        );
        assert_eq!(map_viewer_to_hid(40.0, 420.0, land_rect, 270), Some((0, 0)));
        assert_eq!(
            map_viewer_to_hid(360.0, 270.0, land_rect, 180),
            Some((32768, 32768))
        );
    }

    #[test]
    fn map_screen_to_hid_handles_portrait_and_landscape_rotations() {
        // Upright portrait edges and center.
        assert_eq!(map_screen_to_hid_u16(0, 0, 1184, 2544, 0), (0, 0));
        assert_eq!(
            map_screen_to_hid_u16(1183, 2543, 1184, 2544, 0),
            (u16::MAX, u16::MAX)
        );
        // 90 deg CW: viewer top-left (0, 0) -> panel bottom-left (0, 65535);
        // viewer top-right (1, 0) -> panel top-left (0, 0).
        assert_eq!(map_screen_to_hid_u16(0, 0, 2544, 1184, 90), (0, u16::MAX));
        assert_eq!(map_screen_to_hid_u16(2543, 0, 2544, 1184, 90), (0, 0));
        // 180 deg.
        assert_eq!(
            map_screen_to_hid_u16(0, 0, 1184, 2544, 180),
            (u16::MAX, u16::MAX)
        );
        // 270 deg CW: viewer top-left (0, 0) -> panel top-right (65535, 0);
        // viewer bottom-left (0, 1) -> panel top-left (0, 0).
        assert_eq!(map_screen_to_hid_u16(0, 0, 2544, 1184, 270), (u16::MAX, 0));
        assert_eq!(map_screen_to_hid_u16(0, 1183, 2544, 1184, 270), (0, 0));
    }

    #[test]
    fn ios_viewer_drag_emits_down_moves_and_up_in_order() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut ctrl = InputController::new(tx);
        ctrl.set_ios_mode(true);
        let ctx = egui::Context::default();
        let rect = ContentRect {
            left: 100.0,
            top: 50.0,
            width: 300.0,
            height: 600.0,
        };
        let frames: Vec<Vec<egui::Event>> = vec![
            vec![
                egui::Event::PointerMoved(egui::pos2(250.0, 450.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(250.0, 450.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            vec![egui::Event::PointerMoved(egui::pos2(250.0, 380.0))],
            vec![egui::Event::PointerMoved(egui::pos2(250.0, 300.0))],
            vec![egui::Event::PointerMoved(egui::pos2(250.0, 220.0))],
            vec![egui::Event::PointerButton {
                pos: egui::pos2(250.0, 220.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ];
        let mut run_frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(800.0, 800.0),
                )),
                events,
                ..Default::default()
            };
            let mut diag = (false, false, false, false);
            let mut out = ctx.run_ui(input, |ui| {
                let response = ui.interact(
                    rect.to_egui_rect(),
                    ui.scope_id().with("mirror_surface"),
                    egui::Sense::click_and_drag(),
                );
                diag = (
                    response.is_pointer_button_down_on(),
                    response.hovered(),
                    ui.input(|i| i.pointer.primary_pressed()),
                    ui.input(|i| i.pointer.primary_down()),
                );
                ctrl.handle_viewer_input(ui, &response, rect, 1184, 2576);
            });
            out.textures_delta.clear();
            diag
        };
        // Warm-up layout frame so egui knows mirror_surface exists.
        let _ = run_frame(vec![]);
        let diags: Vec<_> = frames.into_iter().map(run_frame).collect();

        let mut phases = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let InputEvent::Touch { phase, x, y, .. } = ev {
                phases.push((phase, x, y));
            }
        }
        assert!(
            matches!(phases.first(), Some((TouchPhase::Down, _, _))),
            "expected Down first, got {phases:?} | diags={diags:?}"
        );
        assert!(
            matches!(phases.last(), Some((TouchPhase::Up, _, _))),
            "expected Up last, got {phases:?}"
        );
        let moves: Vec<_> = phases
            .iter()
            .filter(|(p, _, _)| *p == TouchPhase::Move)
            .collect();
        assert_eq!(moves.len(), 3, "expected 3 Move events, got {phases:?}");
        assert!(moves[0].2 > moves[1].2 && moves[1].2 > moves[2].2);
    }

    #[test]
    fn input_controller_clears_pointer_state_on_lock_and_resize() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut ctrl = InputController::new(tx);
        ctrl.set_ios_mode(true);
        ctrl.last_screen_size = (1184, 2576);
        ctrl.primary_down = true;
        ctrl.last_android_pos = Some((400, 900));

        ctrl.set_input_locked(true);
        assert!(!ctrl.primary_down);
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::Touch {
                phase: TouchPhase::Up,
                x: 400,
                y: 900,
                ..
            })
        ));
        ctrl.set_input_locked(false);

        ctrl.primary_down = true;
        ctrl.last_android_pos = Some((300, 700));
        let ctx = egui::Context::default();
        let rect = ContentRect {
            left: 0.0,
            top: 0.0,
            width: 400.0,
            height: 200.0,
        };
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let response = ui.interact(
                rect.to_egui_rect(),
                ui.scope_id().with("mirror_surface"),
                egui::Sense::click_and_drag(),
            );
            ctrl.handle_viewer_input(ui, &response, rect, 2576, 1184);
        });
        out.textures_delta.clear();
        assert!(!ctrl.primary_down);
        assert_eq!(ctrl.last_screen_size, (2576, 1184));
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::Touch {
                phase: TouchPhase::Up,
                x: 300,
                y: 700,
                screen_width: 1184,
                screen_height: 2576,
                ..
            })
        ));
    }

    #[test]
    fn ios_mode_blocks_app_shortcuts_from_forwarding() {
        let ctrl_shift = egui::Modifiers::CTRL.plus(egui::Modifiers::SHIFT);
        assert!(!is_forwarded_key_for_mode(egui::Key::L, ctrl_shift, true));
        assert!(!is_forwarded_key_for_mode(egui::Key::S, ctrl_shift, true));
        assert!(!is_forwarded_key_for_mode(
            egui::Key::F10,
            egui::Modifiers::NONE,
            true
        ));
        assert!(!is_forwarded_key_for_mode(
            egui::Key::M,
            egui::Modifiers::CTRL,
            true
        ));
        assert!(is_forwarded_key_for_mode(
            egui::Key::Enter,
            egui::Modifiers::NONE,
            true
        ));
        assert!(is_forwarded_key_for_mode(
            egui::Key::Backspace,
            egui::Modifiers::NONE,
            true
        ));
        assert!(is_forwarded_key_for_mode(
            egui::Key::F10,
            egui::Modifiers::NONE,
            false
        ));
    }
}
