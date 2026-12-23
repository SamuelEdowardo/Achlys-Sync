use crate::input::controller::map_screen_to_hid_u16;
use crate::state::backend::{InputEvent, NavAction, TouchPhase};
use idevice::core_device::hid::{
    ButtonState, HidSurface, IndigoHidClient, KeyboardUsage, MainKeyboardService,
    UniversalHidServiceClient, TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE,
};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use idevice::RsdService;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Notify};
use tracing::{debug, info, warn};

const HID_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const HID_OP_TIMEOUT: Duration = Duration::from_millis(800);
const HID_KEY_TAP_HOLD: Duration = Duration::from_millis(8);
const HID_KEY_INTER_CHAR_GAP: Duration = Duration::from_millis(4);
const HID_HOME_BUTTON_HOLD: Duration = Duration::from_millis(40);

/// HID Keyboard/Keypad usage page (0x07) Left Shift modifier.
const HID_USAGE_LEFT_SHIFT: u8 = 0xE1;
/// HID Consumer Page (0x0C) Menu/Home button usage used by Apple CoreDevice Indigo.
const CONSUMER_USAGE_PAGE: u64 = 0x0C;
const CONSUMER_USAGE_MENU_HOME: u64 = 0x40;

/// Maps an ASCII printable character to `(hid_usage_code, needs_shift)` on HID page `0x07`.
/// Returns `None` for non-ASCII or control characters not directly representable on a US HID keyboard.
pub fn map_ascii_to_hid_usage(ch: char) -> Option<(u8, bool)> {
    match ch {
        'a'..='z' => Some((0x04 + (ch as u8 - b'a'), false)),
        'A'..='Z' => Some((0x04 + (ch as u8 - b'A'), true)),
        '1'..='9' => Some((0x1E + (ch as u8 - b'1'), false)),
        '0' => Some((0x27, false)),
        '!' => Some((0x1E, true)),
        '@' => Some((0x1F, true)),
        '#' => Some((0x20, true)),
        '$' => Some((0x21, true)),
        '%' => Some((0x22, true)),
        '^' => Some((0x23, true)),
        '&' => Some((0x24, true)),
        '*' => Some((0x25, true)),
        '(' => Some((0x26, true)),
        ')' => Some((0x27, true)),
        '\n' | '\r' => Some((0x28, false)),
        '\t' => Some((0x2B, false)),
        ' ' => Some((0x2C, false)),
        '-' => Some((0x2D, false)),
        '_' => Some((0x2D, true)),
        '=' => Some((0x2E, false)),
        '+' => Some((0x2E, true)),
        '[' => Some((0x2F, false)),
        '{' => Some((0x2F, true)),
        ']' => Some((0x30, false)),
        '}' => Some((0x30, true)),
        '\\' => Some((0x31, false)),
        '|' => Some((0x31, true)),
        ';' => Some((0x33, false)),
        ':' => Some((0x33, true)),
        '\'' => Some((0x34, false)),
        '"' => Some((0x34, true)),
        '`' => Some((0x35, false)),
        '~' => Some((0x35, true)),
        ',' => Some((0x36, false)),
        '<' => Some((0x36, true)),
        '.' => Some((0x37, false)),
        '>' => Some((0x37, true)),
        '/' => Some((0x38, false)),
        '?' => Some((0x38, true)),
        _ => None,
    }
}

/// Maps non-printable egui navigation/editing keys to HID Keyboard/Keypad page (`0x07`) usage codes.
/// Returns `None` for app-shortcut function keys or unsupported keys.
pub fn map_egui_key_to_hid_usage(key: egui::Key) -> Option<u8> {
    use egui::Key;
    match key {
        Key::Enter => Some(0x28),
        Key::Escape => Some(0x29),
        Key::Backspace => Some(0x2A),
        Key::Tab => Some(0x2B),
        Key::Space => Some(0x2C),
        Key::Insert => Some(0x49),
        Key::Home => Some(0x4A),
        Key::PageUp => Some(0x4B),
        Key::Delete => Some(0x4C),
        Key::End => Some(0x4D),
        Key::PageDown => Some(0x4E),
        Key::ArrowRight => Some(0x4F),
        Key::ArrowLeft => Some(0x50),
        Key::ArrowDown => Some(0x51),
        Key::ArrowUp => Some(0x52),
        Key::A => Some(0x04),
        Key::C => Some(0x06),
        Key::V => Some(0x19),
        Key::X => Some(0x1B),
        Key::Z => Some(0x1D),
        _ => None,
    }
}

/// Returns true for app-level hotkeys that must never leak to the iPhone keyboard.
pub fn is_blocked_ios_shortcut(key: egui::Key, modifiers: egui::Modifiers) -> bool {
    use egui::Key;
    if modifiers.ctrl && modifiers.shift {
        return true;
    }
    matches!(key, Key::F10 | Key::F11) || (modifiers.ctrl && key == Key::M)
}

/// Active CoreDevice HID bridge attached to a running `DisplayService` session.
/// On iOS 27+, `dtuhidd` discards synthetic events unless the display stream is alive.
pub struct IosHidBridge {
    universal: UniversalHidServiceClient<Box<dyn idevice::ReadWrite>>,
    indigo: Option<IndigoHidClient<Box<dyn idevice::ReadWrite>>>,
    keyboard: Option<MainKeyboardService>,
    active_touch: Option<(u16, u16)>,
    surfaces: Vec<HidSurface>,
}

impl IosHidBridge {
    /// Connects to CoreDevice UniversalHID (and optional Indigo button channel) after
    /// the DisplayService media stream is live.
    pub async fn connect(
        adapter: &mut AdapterHandle,
        handshake: &mut RsdHandshake,
    ) -> Option<Self> {
        let mut universal = match tokio::time::timeout(
            HID_CONNECT_TIMEOUT,
            Box::pin(UniversalHidServiceClient::connect_rsd(adapter, handshake)),
        )
        .await
        {
            Ok(Ok(client)) => client,
            Ok(Err(e)) => {
                warn!("iOS HID UniversalHidService connect failed: {e:?}");
                return None;
            }
            Err(_) => {
                warn!("iOS HID UniversalHidService connect timed out");
                return None;
            }
        };

        let surfaces =
            match tokio::time::timeout(HID_OP_TIMEOUT, universal.list_connected_services()).await {
                Ok(Ok(list)) => {
                    for s in &list {
                        info!(
                            "iOS HID surface: id={} product={:?} page={:?} usage={:?}",
                            s.service_id, s.product, s.primary_usage_page, s.primary_usage
                        );
                    }
                    list
                }
                Ok(Err(e)) => {
                    debug!("iOS HID list_connected_services warning: {e:?}");
                    Vec::new()
                }
                Err(_) => {
                    debug!("iOS HID list_connected_services timed out");
                    Vec::new()
                }
            };

        let keyboard =
            match tokio::time::timeout(HID_CONNECT_TIMEOUT, universal.create_main_keyboard()).await
            {
                Ok(Ok(kb)) => {
                    info!("iOS HID mainKeyboard created and confirmed");
                    Some(kb)
                }
                Ok(Err(e)) => {
                    warn!("iOS HID create_main_keyboard unavailable: {e:?}");
                    None
                }
                Err(_) => {
                    warn!("iOS HID create_main_keyboard timed out");
                    None
                }
            };

        let indigo = match tokio::time::timeout(
            HID_CONNECT_TIMEOUT,
            Box::pin(IndigoHidClient::connect_rsd(adapter, handshake)),
        )
        .await
        {
            Ok(Ok(client)) => {
                info!("iOS HID Indigo button service connected");
                Some(client)
            }
            Ok(Err(e)) => {
                info!("iOS HID Indigo service unavailable (Home/hardware buttons limited): {e:?}");
                None
            }
            Err(_) => {
                info!("iOS HID Indigo service connect timed out");
                None
            }
        };

        Some(Self {
            universal,
            indigo,
            keyboard,
            active_touch: None,
            surfaces,
        })
    }

    pub fn has_indigo_buttons(&self) -> bool {
        self.indigo.is_some()
    }

    pub fn has_button_surface(&self) -> bool {
        self.surfaces.iter().any(|s| {
            s.product
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().contains("button"))
        })
    }

    pub async fn handle_event(&mut self, ev: InputEvent, rotation_deg: u16) {
        let (_tx, mut rx) = watch::channel(false);
        let _ = self
            .handle_event_cancellable(ev, rotation_deg, &mut rx)
            .await;
    }

    /// Executes one input event asynchronously while honoring session cancellation.
    /// Returns `true` if a multi-step nav gesture ran (caller may request a fresh keyframe).
    pub async fn handle_event_cancellable(
        &mut self,
        ev: InputEvent,
        rotation_deg: u16,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> bool {
        match ev {
            InputEvent::Touch {
                phase,
                x,
                y,
                screen_width,
                screen_height,
                ..
            } => {
                let (hx, hy) =
                    map_screen_to_hid_u16(x, y, screen_width, screen_height, rotation_deg);
                self.send_touch(phase, hx, hy).await;
                false
            }
            InputEvent::Text(text) => {
                self.send_text(&text).await;
                false
            }
            InputEvent::Key {
                key,
                pressed,
                modifiers,
                ..
            } => {
                if !is_blocked_ios_shortcut(key, modifiers) {
                    self.send_key(key, pressed, modifiers).await;
                }
                false
            }
            InputEvent::Nav(NavAction::Home) => {
                let _ = self.send_home_button(cancel_rx).await;
                true
            }
            // Ignored on iOS (Back/Recent/Rotate are Android-only; ResetVideo handled on stream loop).
            InputEvent::Scroll { .. }
            | InputEvent::Nav(_)
            | InputEvent::SetClipboard { .. }
            | InputEvent::SetDisplayPower(_)
            | InputEvent::ResetVideo => false,
        }
    }

    async fn send_touch(&mut self, phase: TouchPhase, x: u16, y: u16) {
        match phase {
            TouchPhase::Down => {
                self.active_touch = Some((x, y));
                let _ = tokio::time::timeout(
                    HID_OP_TIMEOUT,
                    self.universal
                        .send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, y, None),
                )
                .await;
            }
            TouchPhase::Move => {
                if self.active_touch.is_some() {
                    self.active_touch = Some((x, y));
                    let _ = tokio::time::timeout(
                        HID_OP_TIMEOUT,
                        self.universal
                            .send_touchscreen(TOUCHSCREEN_STATE_CONTACT, x, y, None),
                    )
                    .await;
                }
            }
            TouchPhase::Up => {
                let (rx, ry) = self.active_touch.take().unwrap_or((x, y));
                let _ = tokio::time::timeout(
                    HID_OP_TIMEOUT,
                    self.universal
                        .send_touchscreen(TOUCHSCREEN_STATE_RELEASE, rx, ry, None),
                )
                .await;
            }
            TouchPhase::Hover => {}
        }
    }

    async fn send_text(&mut self, text: &str) {
        let Some(ref mut kb) = self.keyboard else {
            return;
        };
        for ch in text.chars() {
            let Some((raw_usage, shift)) = map_ascii_to_hid_usage(ch) else {
                debug!("Skipping non-ASCII/unmapped char for iOS HID keyboard");
                continue;
            };
            let Ok(usage) = KeyboardUsage::new(u16::from(raw_usage)) else {
                continue;
            };
            let mut down = Vec::with_capacity(2);
            if shift {
                if let Ok(sh) = KeyboardUsage::new(u16::from(HID_USAGE_LEFT_SHIFT)) {
                    down.push(sh);
                }
            }
            down.push(usage);
            let _ = tokio::time::timeout(
                HID_OP_TIMEOUT,
                self.universal.set_main_keyboard_usages(kb, down),
            )
            .await;
            tokio::time::sleep(HID_KEY_TAP_HOLD).await;
            let _ = tokio::time::timeout(
                HID_OP_TIMEOUT,
                self.universal.set_main_keyboard_usages(kb, []),
            )
            .await;
            tokio::time::sleep(HID_KEY_INTER_CHAR_GAP).await;
        }
    }

    async fn send_key(&mut self, key: egui::Key, pressed: bool, modifiers: egui::Modifiers) {
        // When Ctrl/Alt isn't held, printable keys come through InputEvent::Text.
        if !modifiers.ctrl
            && !modifiers.alt
            && matches!(
                key,
                egui::Key::A | egui::Key::C | egui::Key::V | egui::Key::X | egui::Key::Z
            )
        {
            return;
        }
        let Some(ref mut kb) = self.keyboard else {
            return;
        };
        let Some(raw_usage) = map_egui_key_to_hid_usage(key) else {
            return;
        };
        let Ok(usage) = KeyboardUsage::new(u16::from(raw_usage)) else {
            return;
        };

        let mut usages = Vec::with_capacity(4);
        if pressed {
            if modifiers.ctrl {
                if let Ok(ctrl) = KeyboardUsage::new(0xE0) {
                    usages.push(ctrl);
                }
            }
            if modifiers.shift {
                if let Ok(sh) = KeyboardUsage::new(u16::from(HID_USAGE_LEFT_SHIFT)) {
                    usages.push(sh);
                }
            }
            if modifiers.alt {
                if let Ok(alt) = KeyboardUsage::new(0xE2) {
                    usages.push(alt);
                }
            }
            if modifiers.command {
                if let Ok(gui) = KeyboardUsage::new(0xE3) {
                    usages.push(gui);
                }
            }
            usages.push(usage);
        }
        let _ = tokio::time::timeout(
            HID_OP_TIMEOUT,
            self.universal.set_main_keyboard_usages(kb, usages),
        )
        .await;
    }

    async fn send_home_button(&mut self, cancel_rx: &mut watch::Receiver<bool>) -> bool {
        let Some(ref mut indigo) = self.indigo else {
            debug!("iOS Home button requested, but Indigo HID service is unavailable");
            return false;
        };
        let started = Instant::now();
        info!("iOS HID gesture start: Home");
        if let Err(e) = tokio::time::timeout(
            HID_OP_TIMEOUT,
            indigo.send_button(
                CONSUMER_USAGE_PAGE,
                CONSUMER_USAGE_MENU_HOME,
                ButtonState::Down,
            ),
        )
        .await
        .map_err(|_| "timeout".to_string())
        .and_then(|r| r.map_err(|e| format!("{e:?}")))
        {
            warn!("iOS HID Home down failed (stream unaffected): {e}");
            return false;
        }
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {}
            _ = tokio::time::sleep(HID_HOME_BUTTON_HOLD) => {}
        }
        let ok = match tokio::time::timeout(
            HID_OP_TIMEOUT,
            indigo.send_button(
                CONSUMER_USAGE_PAGE,
                CONSUMER_USAGE_MENU_HOME,
                ButtonState::Up,
            ),
        )
        .await
        .map_err(|_| "timeout".to_string())
        .and_then(|r| r.map_err(|e| format!("{e:?}")))
        {
            Ok(()) => true,
            Err(e) => {
                warn!("iOS HID Home up failed (stream unaffected): {e}");
                false
            }
        };
        info!(
            "iOS HID gesture end: Home (ok={ok}, elapsed_ms={:.1})",
            started.elapsed().as_secs_f64() * 1000.0
        );
        ok
    }

    /// Ensures no touch remains held down if input stops, locks, or disconnects mid-drag.
    pub async fn release_stuck_touch(&mut self) {
        if let Some((x, y)) = self.active_touch.take() {
            let _ = tokio::time::timeout(
                HID_OP_TIMEOUT,
                self.universal
                    .send_touchscreen(TOUCHSCREEN_STATE_RELEASE, x, y, None),
            )
            .await;
        }
    }

    /// Releases active touch and removes the virtual `mainKeyboard` service on teardown.
    pub async fn shutdown(&mut self) {
        self.release_stuck_touch().await;
        if let Some(mut kb) = self.keyboard.take() {
            let _ =
                tokio::time::timeout(HID_OP_TIMEOUT, self.universal.reset_main_keyboard(&mut kb))
                    .await;
            let _ =
                tokio::time::timeout(HID_OP_TIMEOUT, self.universal.remove_main_keyboard(&mut kb))
                    .await;
        }
    }
}

/// Coalesces bursty queued input events so rapid `Move` updates or repeated `Home`/`Recent`/`Back`
/// clicks never pile up stale delayed actions while keeping discrete touch/key order intact.
pub fn coalesce_input_event(
    first: InputEvent,
    rx: &mut mpsc::Receiver<InputEvent>,
) -> (InputEvent, Option<InputEvent>) {
    let mut current = first;
    let mut deferred = None;
    if matches!(
        current,
        InputEvent::Touch {
            phase: TouchPhase::Move,
            ..
        }
    ) {
        while let Ok(next) = rx.try_recv() {
            if matches!(
                next,
                InputEvent::Touch {
                    phase: TouchPhase::Move,
                    ..
                }
            ) {
                current = next;
            } else {
                deferred = Some(next);
                break;
            }
        }
    } else if matches!(current, InputEvent::Nav(_)) {
        let mut dropped = 0u32;
        while let Ok(next) = rx.try_recv() {
            if matches!(next, InputEvent::Nav(_)) {
                current = next;
                dropped += 1;
            } else {
                deferred = Some(next);
                break;
            }
        }
        if dropped > 0 {
            debug!("Dropped {dropped} stale queued iOS nav gesture(s); running newest only");
        }
    }
    (current, deferred)
}

/// Isolated async worker task executing all HID touch, keyboard, and multi-step nav gestures
/// completely off the RTP/RTCP display stream loop.
pub async fn run_ios_hid_worker(
    mut hid: IosHidBridge,
    mut input_rx: mpsc::Receiver<InputEvent>,
    mut cancel_rx: watch::Receiver<bool>,
    active_rotation_deg: Arc<AtomicU16>,
    gesture_active: Arc<AtomicBool>,
    keyframe_notify: Arc<Notify>,
) {
    let mut deferred: Option<InputEvent> = None;
    loop {
        if *cancel_rx.borrow() {
            break;
        }
        let next_ev = if let Some(ev) = deferred.take() {
            ev
        } else {
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => break,
                maybe_ev = input_rx.recv() => match maybe_ev {
                    Some(ev) => ev,
                    None => {
                        hid.release_stuck_touch().await;
                        break;
                    }
                },
            }
        };

        let (ev, next_deferred) = coalesce_input_event(next_ev, &mut input_rx);
        deferred = next_deferred;

        match ev {
            InputEvent::ResetVideo => {
                keyframe_notify.notify_one();
            }
            other => {
                let is_nav = matches!(other, InputEvent::Nav(_));
                if is_nav {
                    gesture_active.store(true, Ordering::Release);
                }
                let ran_nav = hid
                    .handle_event_cancellable(
                        other,
                        active_rotation_deg.load(Ordering::Acquire),
                        &mut cancel_rx,
                    )
                    .await;
                if is_nav {
                    gesture_active.store(false, Ordering::Release);
                }
                if ran_nav {
                    keyframe_notify.notify_one();
                }
            }
        }
    }
    gesture_active.store(false, Ordering::Release);
    hid.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_maps_letters_digits_and_symbols() {
        assert_eq!(map_ascii_to_hid_usage('a'), Some((0x04, false)));
        assert_eq!(map_ascii_to_hid_usage('z'), Some((0x1D, false)));
        assert_eq!(map_ascii_to_hid_usage('A'), Some((0x04, true)));
        assert_eq!(map_ascii_to_hid_usage('Z'), Some((0x1D, true)));
        assert_eq!(map_ascii_to_hid_usage('1'), Some((0x1E, false)));
        assert_eq!(map_ascii_to_hid_usage('0'), Some((0x27, false)));
        assert_eq!(map_ascii_to_hid_usage('!'), Some((0x1E, true)));
        assert_eq!(map_ascii_to_hid_usage(' '), Some((0x2C, false)));
        assert_eq!(map_ascii_to_hid_usage('\n'), Some((0x28, false)));
        assert_eq!(map_ascii_to_hid_usage('/'), Some((0x38, false)));
        assert_eq!(map_ascii_to_hid_usage('?'), Some((0x38, true)));
        assert_eq!(map_ascii_to_hid_usage('é'), None);
    }

    #[test]
    fn egui_special_keys_map_to_hid_usages() {
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::Enter), Some(0x28));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::Backspace), Some(0x2A));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::Delete), Some(0x4C));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::Tab), Some(0x2B));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::Escape), Some(0x29));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::ArrowRight), Some(0x4F));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::ArrowLeft), Some(0x50));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::ArrowDown), Some(0x51));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::ArrowUp), Some(0x52));
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::F10), None);
        assert_eq!(map_egui_key_to_hid_usage(egui::Key::F11), None);
    }

    #[test]
    fn app_shortcuts_are_blocked_from_ios_keyboard() {
        let ctrl_shift = egui::Modifiers::CTRL.plus(egui::Modifiers::SHIFT);
        assert!(is_blocked_ios_shortcut(egui::Key::L, ctrl_shift));
        assert!(is_blocked_ios_shortcut(egui::Key::S, ctrl_shift));
        assert!(is_blocked_ios_shortcut(egui::Key::V, ctrl_shift));
        assert!(is_blocked_ios_shortcut(
            egui::Key::F10,
            egui::Modifiers::NONE
        ));
        assert!(is_blocked_ios_shortcut(
            egui::Key::F11,
            egui::Modifiers::NONE
        ));
        assert!(is_blocked_ios_shortcut(egui::Key::M, egui::Modifiers::CTRL));
        assert!(!is_blocked_ios_shortcut(
            egui::Key::Enter,
            egui::Modifiers::NONE
        ));
        assert!(!is_blocked_ios_shortcut(
            egui::Key::A,
            egui::Modifiers::CTRL
        ));
    }

    #[test]
    fn coalesce_nav_replaces_stale_gestures_and_move_keeps_latest() {
        let (tx, mut rx) = mpsc::channel(8);
        tx.try_send(InputEvent::Nav(NavAction::Home)).unwrap();
        tx.try_send(InputEvent::Nav(NavAction::Home)).unwrap();
        tx.try_send(InputEvent::Nav(NavAction::Home)).unwrap();
        let first = rx.try_recv().unwrap();
        let (chosen, deferred) = coalesce_input_event(first, &mut rx);
        assert!(matches!(chosen, InputEvent::Nav(NavAction::Home)));
        assert!(deferred.is_none());

        tx.try_send(InputEvent::Touch {
            phase: TouchPhase::Move,
            x: 10,
            y: 10,
            screen_width: 100,
            screen_height: 200,
            touch_simulation: true,
        })
        .unwrap();
        tx.try_send(InputEvent::Touch {
            phase: TouchPhase::Move,
            x: 50,
            y: 60,
            screen_width: 100,
            screen_height: 200,
            touch_simulation: true,
        })
        .unwrap();
        tx.try_send(InputEvent::Touch {
            phase: TouchPhase::Up,
            x: 50,
            y: 60,
            screen_width: 100,
            screen_height: 200,
            touch_simulation: true,
        })
        .unwrap();
        let first = rx.try_recv().unwrap();
        let (chosen, deferred) = coalesce_input_event(first, &mut rx);
        assert!(matches!(
            chosen,
            InputEvent::Touch {
                phase: TouchPhase::Move,
                x: 50,
                y: 60,
                ..
            }
        ));
        assert!(matches!(
            deferred,
            Some(InputEvent::Touch {
                phase: TouchPhase::Up,
                ..
            })
        ));
    }
}
