use crate::adb::{
    read_windows_clipboard_utf8, validate_pairing_code, AdbClient, AndroidDeviceInfo,
    ConnectionType, DiscoverySnapshot, HybridProvisionReport, MdnsAdbService, MdnsServiceKind,
    PreferredTransport,
};
use crate::audio::list_output_devices;
use crate::input::{compute_content_rect, InputController, NavAction};
use crate::mirror::decoder::verify_ffmpeg_runtime;
use crate::mirror::gl_renderer::GlYuvVideoView;
use crate::mirror::server::locate_scrcpy_server;
use crate::state::session::{SessionManager, SessionPhase, SessionSnapshot};
use crate::state::{
    AudioBufferMode, BitrateMode, CaptureOrientationMode, ConnectionPreference, HwDecodeMode,
    MirrorSettings, QualityPreset, ResolutionPreset, ThemeMode, VideoCodecMode,
};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tracing::{error, info, warn};

const AUTO_DISCOVERY_INTERVAL: Duration = Duration::from_millis(3000);
const BRAND_LOGO_RGBA_64: &[u8] = include_bytes!("../assets/achlys-sync-64.rgba");

extern "C" {
    fn rm_send_window_to_back() -> std::ffi::c_int;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveView {
    Dashboard,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageMode {
    Normal,
    StreamWindow,
    Fullscreen,
}

enum BgEvent {
    DiscoveryDone(Result<DiscoverySnapshot, String>),
    EnableWifiDone(Result<HybridProvisionReport, String>),
    WifiPairDone(Result<String, String>),
    WifiConnectDone(Result<String, String>),
    WifiDisconnectDone(Result<(), String>),
}

struct Palette {
    canvas: egui::Color32,
    panel: egui::Color32,
    card: egui::Color32,
    border: egui::Color32,
    text_primary: egui::Color32,
    text_secondary: egui::Color32,
    accent: egui::Color32,
    accent_text: egui::Color32,
    accent_focus: egui::Color32,
    danger: egui::Color32,
    danger_text: egui::Color32,
    status_ok: egui::Color32,
    status_warn: egui::Color32,
    status_err: egui::Color32,
    stage: egui::Color32,
}

impl Palette {
    fn for_theme(theme: ThemeMode) -> Self {
        match theme {
            ThemeMode::Dark => Self {
                canvas: egui::Color32::from_rgb(0x11, 0x13, 0x17),
                panel: egui::Color32::from_rgb(0x18, 0x1B, 0x21),
                card: egui::Color32::from_rgb(0x20, 0x24, 0x2C),
                border: egui::Color32::from_rgb(0x2D, 0x33, 0x3E),
                text_primary: egui::Color32::from_rgb(0xF1, 0xF5, 0xF9),
                text_secondary: egui::Color32::from_rgb(0xB8, 0xC0, 0xCC),
                accent: egui::Color32::from_rgb(0x0F, 0x76, 0x6E),
                accent_text: egui::Color32::WHITE,
                accent_focus: egui::Color32::from_rgb(0x2D, 0xD4, 0xBF),
                danger: egui::Color32::from_rgb(0xB9, 0x1C, 0x1C),
                danger_text: egui::Color32::WHITE,
                status_ok: egui::Color32::from_rgb(0x4A, 0xDE, 0x80),
                status_warn: egui::Color32::from_rgb(0xFB, 0xBF, 0x24),
                status_err: egui::Color32::from_rgb(0xF8, 0x71, 0x71),
                stage: egui::Color32::from_rgb(0x0B, 0x0D, 0x11),
            },
            ThemeMode::Light => Self {
                canvas: egui::Color32::from_rgb(0xF8, 0xFA, 0xFC),
                panel: egui::Color32::WHITE,
                card: egui::Color32::from_rgb(0xF1, 0xF5, 0xF9),
                border: egui::Color32::from_rgb(0xCB, 0xD5, 0xE1),
                text_primary: egui::Color32::from_rgb(0x0F, 0x17, 0x2A),
                text_secondary: egui::Color32::from_rgb(0x47, 0x55, 0x69),
                accent: egui::Color32::from_rgb(0x0F, 0x76, 0x6E),
                accent_text: egui::Color32::WHITE,
                accent_focus: egui::Color32::from_rgb(0x0F, 0x76, 0x6E),
                danger: egui::Color32::from_rgb(0xB9, 0x1C, 0x1C),
                danger_text: egui::Color32::WHITE,
                status_ok: egui::Color32::from_rgb(0x15, 0x80, 0x3D),
                status_warn: egui::Color32::from_rgb(0xB4, 0x53, 0x09),
                status_err: egui::Color32::from_rgb(0xB9, 0x1C, 0x1C),
                stage: egui::Color32::from_rgb(0x11, 0x13, 0x17),
            },
        }
    }
}

pub struct AchlysSyncApp {
    runtime: Handle,
    adb: Option<AdbClient>,
    startup_warnings: Vec<String>,
    settings: MirrorSettings,
    draft_bitrate_mbps: u32,
    session: SessionManager,
    active_view: ActiveView,
    brand_logo: Option<egui::TextureHandle>,

    bg_tx: std_mpsc::Sender<BgEvent>,
    bg_rx: std_mpsc::Receiver<BgEvent>,

    discovery: DiscoverySnapshot,
    selected_hw_serial: Option<String>,
    scanning_devices: bool,
    manual_scanning: bool,
    pending_manual_refresh: bool,
    last_refresh_at: Instant,
    was_session_error: bool,
    adb_error: Option<String>,
    auto_started_serial: Option<String>,

    // Zero-IP wireless pairing and in-memory reconnect target (never persisted to disk).
    selected_pairing_service: Option<String>,
    pair_code: String,
    remembered_wifi_endpoint: Option<(String, u16)>,
    wifi_busy: Option<String>,
    wifi_feedback: Option<(bool, String)>,

    // Mirror viewer GPU YUV/NV12 renderer, zero-alloc frame recycling, and streamer/input state.
    yuv_video_view: GlYuvVideoView,
    last_frame_seq: u64,
    audio_output_devices: Vec<String>,
    input_controller: Option<InputController>,
    touch_simulation: bool,
    stage_mode: StageMode,
    stage_mode_entered_at: Instant,
    saved_normal_inner_size: Option<egui::Vec2>,
    privacy_shield: bool,
    input_locked: bool,
    phone_screen_off: bool,
    applied_theme: Option<ThemeMode>,
    applied_always_on_top: Option<bool>,
    applied_fullscreen: bool,
    pending_send_to_back_ticks: u8,
}

impl AchlysSyncApp {
    pub fn new(cc: &eframe::CreationContext<'_>, runtime: Handle) -> Self {
        let settings = MirrorSettings::load();
        let draft_bitrate_mbps = match settings.bitrate {
            BitrateMode::Automatic => 8,
            BitrateMode::ManualMbps(m) => m,
        };

        let mut startup_warnings = Vec::new();
        let adb = match AdbClient::locate() {
            Ok(client) => {
                let c = client.clone();
                runtime.spawn(async move {
                    if let Err(err) = c.start_server().await {
                        warn!("Initial ADB server start warning: {}", err);
                    }
                });
                Some(client)
            }
            Err(err) => {
                error!("ADB missing: {}", err);
                startup_warnings.push(err.to_string());
                None
            }
        };

        if let Err(err) = locate_scrcpy_server() {
            startup_warnings.push(err.to_string());
        }
        if let Err(err) = verify_ffmpeg_runtime() {
            startup_warnings.push(err.to_string());
        }

        let session_adb = adb
            .clone()
            .unwrap_or_else(|| AdbClient::with_path("adb".into()));
        let session = SessionManager::new(runtime.clone(), session_adb, &settings);

        let logo_img = egui::ColorImage::from_rgba_unmultiplied([64, 64], BRAND_LOGO_RGBA_64);
        let brand_logo = Some(cc.egui_ctx.load_texture(
            "achlys_sync_brand_logo",
            logo_img,
            egui::TextureOptions::LINEAR,
        ));

        let (bg_tx, bg_rx) = std_mpsc::channel();

        let mut app = Self {
            runtime,
            adb,
            startup_warnings,
            settings,
            draft_bitrate_mbps,
            session,
            active_view: ActiveView::Dashboard,
            brand_logo,
            bg_tx,
            bg_rx,
            discovery: DiscoverySnapshot::default(),
            selected_hw_serial: None,
            scanning_devices: false,
            manual_scanning: false,
            pending_manual_refresh: false,
            last_refresh_at: Instant::now() - AUTO_DISCOVERY_INTERVAL,
            was_session_error: false,
            adb_error: None,
            auto_started_serial: None,
            selected_pairing_service: None,
            pair_code: String::new(),
            remembered_wifi_endpoint: None,
            wifi_busy: None,
            wifi_feedback: None,
            yuv_video_view: GlYuvVideoView::new(),
            last_frame_seq: 0,
            audio_output_devices: list_output_devices(),
            input_controller: None,
            touch_simulation: true,
            stage_mode: StageMode::Normal,
            stage_mode_entered_at: Instant::now(),
            saved_normal_inner_size: None,
            privacy_shield: false,
            input_locked: false,
            phone_screen_off: false,
            applied_theme: None,
            applied_always_on_top: None,
            applied_fullscreen: false,
            pending_send_to_back_ticks: 0,
        };

        app.apply_theme(&cc.egui_ctx);
        app.apply_always_on_top(&cc.egui_ctx);
        app.spawn_device_scan(cc.egui_ctx.clone(), true, true, false);
        app
    }

    fn apply_always_on_top(&mut self, ctx: &egui::Context) {
        if self.applied_always_on_top == Some(self.settings.always_on_top) {
            return;
        }
        let level = if self.settings.always_on_top {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
        self.applied_always_on_top = Some(self.settings.always_on_top);
    }

    fn sync_stream_mode_fullscreen(&mut self, ctx: &egui::Context, active: bool) {
        if self.applied_fullscreen == active {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(active));
        self.applied_fullscreen = active;
    }

    fn set_stage_mode(&mut self, ctx: &egui::Context, next: StageMode, aw: u32, ah: u32) {
        if self.stage_mode == next {
            return;
        }
        let prev = self.stage_mode;
        if prev == StageMode::Normal && next == StageMode::StreamWindow {
            self.saved_normal_inner_size = Some(ctx.content_rect().size());
        }
        self.stage_mode = next;
        if next != StageMode::Normal {
            self.stage_mode_entered_at = Instant::now();
        }
        self.sync_stream_mode_fullscreen(ctx, next == StageMode::Fullscreen);

        match next {
            StageMode::StreamWindow => {
                if aw > 0 && ah > 0 {
                    self.fit_window_to_aspect_for_mode(ctx, aw, ah, StageMode::StreamWindow);
                }
            }
            StageMode::Normal => {
                self.pending_send_to_back_ticks = 0;
                if let Some(sz) = self.saved_normal_inner_size.take() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(sz));
                }
            }
            StageMode::Fullscreen => {}
        }
    }

    fn trigger_background_obs_mode(&mut self, ctx: &egui::Context, aw: u32, ah: u32) {
        let was_top = self.settings.always_on_top;
        if was_top {
            self.settings.always_on_top = false;
            if self.settings.validate().is_ok() {
                self.settings.save();
            }
            self.apply_always_on_top(ctx);
        }
        let was_stream_window = self.stage_mode == StageMode::StreamWindow;
        self.set_stage_mode(ctx, StageMode::StreamWindow, aw, ah);
        // Let viewport size/fullscreen/level transitions flush before reordering HWND_BOTTOM.
        self.pending_send_to_back_ticks = if was_stream_window && !was_top { 1 } else { 2 };
        ctx.request_repaint();
    }

    fn fit_window_to_aspect(&self, ctx: &egui::Context, aw: u32, ah: u32) {
        self.fit_window_to_aspect_for_mode(ctx, aw, ah, self.stage_mode);
    }

    fn fit_window_to_aspect_for_mode(
        &self,
        ctx: &egui::Context,
        aw: u32,
        ah: u32,
        mode: StageMode,
    ) {
        if aw == 0 || ah == 0 || mode == StageMode::Fullscreen {
            return;
        }
        let aspect = aw as f32 / ah as f32;
        let monitor = ctx
            .input(|i| i.viewport().monitor_size)
            .unwrap_or(egui::vec2(1920.0, 1080.0));
        let max_w = (monitor.x * 0.92).max(640.0);
        let max_h = (monitor.y * 0.90).max(480.0);

        let is_stream_window = mode == StageMode::StreamWindow;
        let side_chrome = if is_stream_window { 0.0 } else { 340.0 };
        let vert_chrome = if is_stream_window { 0.0 } else { 96.0 };
        let stage_pad = if is_stream_window { 0.0 } else { 16.0 };
        let min_w = if is_stream_window { 280.0 } else { 480.0 };

        let cur_h = ctx.content_rect().height().clamp(520.0, max_h);
        let mut stage_h = (cur_h - vert_chrome - stage_pad).max(360.0);
        let mut stage_w = stage_h * aspect;

        if stage_w + side_chrome + stage_pad > max_w {
            stage_w = (max_w - side_chrome - stage_pad).max(min_w);
            stage_h = stage_w / aspect;
        }
        if stage_h + vert_chrome + stage_pad > max_h {
            stage_h = (max_h - vert_chrome - stage_pad).max(320.0);
            stage_w = stage_h * aspect;
        }

        let target_w = (stage_w + side_chrome + stage_pad).clamp(min_w, max_w);
        let target_h = (stage_h + vert_chrome + stage_pad).clamp(420.0, max_h);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
            target_w.round(),
            target_h.round(),
        )));
    }

    fn handle_global_hotkeys(&mut self, ctx: &egui::Context, session_snap: &SessionSnapshot) {
        let is_active = matches!(session_snap.phase, SessionPhase::Active);
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let ctrl_only = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };

        let mut toggle_stream_window = false;
        let mut send_to_back = false;
        let mut toggle_fullscreen = false;
        let mut exit_stage_to_normal = false;
        let mut exit_settings = false;
        let mut toggle_input_lock = false;
        let mut toggle_privacy = false;
        let mut paste_clip = false;
        let mut toggle_top = false;
        let mut toggle_mute = false;

        ctx.input_mut(|i| {
            if is_active
                && (i.consume_key(egui::Modifiers::NONE, egui::Key::F10)
                    || i.consume_key(ctrl_shift, egui::Key::S))
            {
                toggle_stream_window = true;
            }
            if is_active && i.consume_key(ctrl_shift, egui::Key::H) {
                send_to_back = true;
            }
            if is_active
                && (i.consume_key(egui::Modifiers::NONE, egui::Key::F11)
                    || i.consume_key(ctrl_shift, egui::Key::F))
            {
                toggle_fullscreen = true;
            }
            if self.active_view == ActiveView::Settings
                && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
            {
                exit_settings = true;
            } else if is_active
                && self.stage_mode != StageMode::Normal
                && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
            {
                exit_stage_to_normal = true;
            }
            if is_active && i.consume_key(ctrl_shift, egui::Key::L) {
                toggle_input_lock = true;
            }
            if is_active && i.consume_key(ctrl_shift, egui::Key::B) {
                toggle_privacy = true;
            }
            if is_active && i.consume_key(ctrl_shift, egui::Key::V) {
                paste_clip = true;
            }
            if i.consume_key(ctrl_shift, egui::Key::T) {
                toggle_top = true;
            }
            if is_active && self.settings.audio_enabled && i.consume_key(ctrl_only, egui::Key::M) {
                toggle_mute = true;
            }
        });

        let vw = session_snap.metrics.video_width;
        let vh = session_snap.metrics.video_height;

        if exit_settings {
            self.active_view = ActiveView::Dashboard;
        }
        if send_to_back {
            self.trigger_background_obs_mode(ctx, vw, vh);
        } else if exit_stage_to_normal {
            self.set_stage_mode(ctx, StageMode::Normal, vw, vh);
        } else if toggle_fullscreen {
            let next = if self.stage_mode == StageMode::Fullscreen {
                StageMode::Normal
            } else {
                StageMode::Fullscreen
            };
            self.set_stage_mode(ctx, next, vw, vh);
        } else if toggle_stream_window {
            let next = if self.stage_mode == StageMode::StreamWindow {
                StageMode::Normal
            } else {
                StageMode::StreamWindow
            };
            self.set_stage_mode(ctx, next, vw, vh);
        }
        if toggle_input_lock {
            self.input_locked = !self.input_locked;
            if let Some(ref mut ctrl) = self.input_controller {
                ctrl.set_input_locked(self.input_locked);
            }
        }
        if toggle_privacy {
            self.privacy_shield = !self.privacy_shield;
        }
        if paste_clip {
            if let Some(text) = read_windows_clipboard_utf8() {
                if let Some(ref ctrl) = self.input_controller {
                    ctrl.trigger_set_clipboard(text, true);
                }
            }
        }
        if toggle_top {
            self.settings.always_on_top = !self.settings.always_on_top;
            self.settings.save();
            self.apply_always_on_top(ctx);
        }
        if toggle_mute {
            self.settings.audio_muted = !self.settings.audio_muted;
            self.session.set_audio_muted(self.settings.audio_muted);
            self.settings.save();
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        if self.applied_theme == Some(self.settings.theme) {
            return;
        }
        let pal = Palette::for_theme(self.settings.theme);
        let mut visuals = match self.settings.theme {
            ThemeMode::Dark => egui::Visuals::dark(),
            ThemeMode::Light => egui::Visuals::light(),
        };

        visuals.window_fill = pal.panel;
        visuals.panel_fill = pal.canvas;
        visuals.faint_bg_color = pal.card;
        visuals.extreme_bg_color = pal.stage;
        visuals.override_text_color = Some(pal.text_primary);
        visuals.weak_text_color = Some(pal.text_secondary);
        visuals.selection.bg_fill = pal.accent;
        visuals.selection.stroke = egui::Stroke::new(2.0, pal.accent_focus);

        visuals.widgets.noninteractive.bg_fill = pal.panel;
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, pal.border);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, pal.text_primary);

        visuals.widgets.inactive.bg_fill = pal.card;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, pal.border);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, pal.text_primary);

        visuals.widgets.hovered.bg_fill = pal.card;
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5, pal.accent_focus);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, pal.text_primary);

        visuals.widgets.active.bg_fill = pal.accent;
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.5, pal.accent_focus);
        visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, pal.accent_text);

        ctx.set_visuals(visuals);
        self.applied_theme = Some(self.settings.theme);
    }

    fn trigger_device_refresh(
        &mut self,
        ctx: egui::Context,
        include_mdns_and_bt: bool,
        measure_rtt: bool,
    ) {
        if self.scanning_devices {
            if !self.manual_scanning {
                self.pending_manual_refresh = true;
            }
            return;
        }
        self.spawn_device_scan(ctx, include_mdns_and_bt, measure_rtt, true);
    }

    fn trigger_background_auto_scan(&mut self, ctx: egui::Context) {
        if self.scanning_devices {
            return;
        }
        self.spawn_device_scan(ctx, true, false, false);
    }

    fn spawn_device_scan(
        &mut self,
        ctx: egui::Context,
        include_mdns_and_bt: bool,
        measure_rtt: bool,
        manual: bool,
    ) {
        if self.scanning_devices {
            return;
        }
        let Some(adb) = self.adb.clone() else {
            return;
        };
        self.scanning_devices = true;
        self.manual_scanning = manual;
        self.last_refresh_at = Instant::now();
        let pref = self.settings.connection_preference;
        let priority = self.settings.transport_priority;
        let preferred_hw = self.selected_hw_serial.clone();
        let tx = self.bg_tx.clone();

        self.runtime.spawn(async move {
            let res = adb
                .refresh_snapshot(
                    pref,
                    priority,
                    preferred_hw.as_deref(),
                    include_mdns_and_bt,
                    measure_rtt,
                )
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::DiscoveryDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_enable_all_links_from_usb(&mut self, usb_serial: String, ctx: egui::Context) {
        let Some(adb) = self.adb.clone() else {
            self.wifi_feedback = Some((false, "ADB binary is missing".into()));
            return;
        };
        self.wifi_busy =
            Some("Configuring Wi-Fi + scanning Bluetooth PAN links via USB...".into());
        self.wifi_feedback = None;
        let tx = self.bg_tx.clone();

        self.runtime.spawn(async move {
            let res = adb
                .enable_all_links_from_usb(&usb_serial)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::EnableWifiDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_connect_mdns(&mut self, service: MdnsAdbService, ctx: egui::Context) {
        let Some(adb) = self.adb.clone() else {
            self.wifi_feedback = Some((false, "ADB binary is missing".into()));
            return;
        };
        self.wifi_busy = Some(format!("Connecting to {} wirelessly...", service.friendly_name()));
        self.wifi_feedback = None;
        let tx = self.bg_tx.clone();

        self.runtime.spawn(async move {
            let res = adb
                .connect_mdns_service(&service)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::WifiConnectDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_pair_mdns(&mut self, service: MdnsAdbService, ctx: egui::Context) {
        let Some(adb) = self.adb.clone() else {
            self.wifi_feedback = Some((false, "ADB binary is missing".into()));
            return;
        };
        let code = match validate_pairing_code(&self.pair_code) {
            Ok(c) => c,
            Err(e) => {
                self.wifi_feedback = Some((false, e.to_string()));
                return;
            }
        };

        // Clear sensitive pairing code from memory immediately.
        self.pair_code.clear();
        self.wifi_busy = Some(format!("Pairing wirelessly with {}...", service.friendly_name()));
        self.wifi_feedback = None;
        let tx = self.bg_tx.clone();

        self.runtime.spawn(async move {
            let res = adb
                .pair_mdns_service(&service, &code)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::WifiPairDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_reconnect_remembered_wifi(&mut self, host: String, port: u16, ctx: egui::Context) {
        let Some(adb) = self.adb.clone() else {
            return;
        };
        self.wifi_busy = Some("Reconnecting wireless device...".into());
        self.wifi_feedback = None;
        let tx = self.bg_tx.clone();

        self.runtime.spawn(async move {
            let res = adb.connect(&host, port).await.map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::WifiConnectDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_wifi_disconnect(&mut self, serial: String, ctx: egui::Context) {
        if self.session.is_busy() {
            self.session.stop_session_sync();
            self.sync_input_controller();
        }
        let Some(adb) = self.adb.clone() else {
            return;
        };
        self.wifi_busy = Some("Disconnecting Wi-Fi link...".into());
        self.wifi_feedback = None;
        let tx = self.bg_tx.clone();

        self.runtime.spawn(async move {
            let res = adb.disconnect(&serial).await.map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::WifiDisconnectDone(res));
            ctx.request_repaint();
        });
    }

    fn start_mirroring_active_device(&mut self, ctx: &egui::Context) {
        let Some(device) = self.discovery.active_device.clone() else {
            return;
        };
        if !self.startup_warnings.is_empty() {
            return;
        }
        self.last_frame_seq = 0;
        self.yuv_video_view.clear();
        self.phone_screen_off = false;

        let offload_serial = if self.settings.multi_link_offload
            && self.settings.connection_preference == ConnectionPreference::Any
            && self.settings.audio_enabled
            && device.connection_type == ConnectionType::Usb
        {
            device.wifi_serial.clone()
        } else {
            None
        };

        self.session.start_session(
            device.serial.clone(),
            device.name.clone(),
            device.alternate_serial().map(str::to_string),
            offload_serial,
            self.settings.clone(),
            ctx.clone(),
        );
        self.sync_input_controller();
        self.active_view = ActiveView::Dashboard;
    }

    fn stop_mirroring(&mut self) {
        self.session.stop_session_sync();
        self.input_controller = None;
        self.last_frame_seq = 0;
        self.yuv_video_view.clear();
        self.stage_mode = StageMode::Normal;
        self.saved_normal_inner_size = None;
        self.pending_send_to_back_ticks = 0;
        self.privacy_shield = false;
        self.input_locked = false;
        self.phone_screen_off = false;
    }

    fn sync_input_controller(&mut self) {
        if let Some(tx) = self.session.control_sender() {
            let mut ctrl = InputController::new(tx);
            ctrl.set_touch_simulation(self.touch_simulation);
            ctrl.set_input_locked(self.input_locked);
            self.input_controller = Some(ctrl);
        } else {
            self.input_controller = None;
        }
    }

    fn sync_session_failover_target(&self, snapshot: &DiscoverySnapshot) {
        if !self.session.is_busy() {
            return;
        }
        let current_serial = self.session.snapshot().metrics.serial;
        let matching_group = snapshot
            .logical_devices
            .iter()
            .find(|g| g.contains_serial(&current_serial))
            .or_else(|| {
                snapshot.active_device.as_ref().and_then(|d| {
                    snapshot
                        .logical_devices
                        .iter()
                        .find(|g| g.hardware_serial == d.hardware_serial)
                })
            });

        let alt = matching_group.and_then(|g| {
            let cur_type = ConnectionType::from_serial(&current_serial);
            match cur_type {
                ConnectionType::Usb => g.wifi_serial.clone().or_else(|| g.bt_pan_serial.clone()),
                ConnectionType::Wifi => g.usb_serial.clone().or_else(|| g.bt_pan_serial.clone()),
                ConnectionType::BluetoothPan => g.usb_serial.clone().or_else(|| g.wifi_serial.clone()),
            }
        });
        let offload = matching_group.and_then(|g| {
            if g.usb_serial.is_some() {
                g.wifi_serial.clone()
            } else {
                None
            }
        });
        self.session.update_fallback_serial(alt);
        self.session.update_offload_serial(offload);
    }

    fn poll_background_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                BgEvent::DiscoveryDone(res) => {
                    self.scanning_devices = false;
                    self.manual_scanning = false;
                    match res {
                        Ok(snapshot) => {
                            self.adb_error = None;
                            if let Some(ref dev) = snapshot.active_device {
                                self.selected_hw_serial = Some(dev.hardware_serial.clone());
                                if let Some(ref wifi) = dev.wifi_serial {
                                    if let Some((h, p_str)) = wifi.rsplit_once(':') {
                                        if let Ok(port) = p_str.parse::<u16>() {
                                            self.remembered_wifi_endpoint = Some((h.to_string(), port));
                                        }
                                    }
                                }
                                if self.settings.start_on_connect
                                    && !self.session.is_busy()
                                    && self.auto_started_serial.as_deref()
                                        != Some(dev.hardware_serial.as_str())
                                    && self.startup_warnings.is_empty()
                                {
                                    self.auto_started_serial = Some(dev.hardware_serial.clone());
                                    self.discovery = snapshot;
                                    self.start_mirroring_active_device(ctx);
                                    continue;
                                }
                            } else {
                                self.auto_started_serial = None;
                            }
                            self.sync_session_failover_target(&snapshot);
                            self.discovery = snapshot;
                        }
                        Err(err) => {
                            self.adb_error = Some(err);
                        }
                    }
                    if self.pending_manual_refresh {
                        self.pending_manual_refresh = false;
                        self.trigger_device_refresh(ctx.clone(), true, true);
                    }
                }
                BgEvent::EnableWifiDone(res) => {
                    self.wifi_busy = None;
                    match res {
                        Ok(report) => {
                            if let Some(ref target) = report.wifi_target {
                                if let Some((h, p_str)) = target.rsplit_once(':') {
                                    if let Ok(port) = p_str.parse::<u16>() {
                                        self.remembered_wifi_endpoint = Some((h.to_string(), port));
                                    }
                                }
                            }
                            if self.session.is_busy() {
                                self.session.update_offload_serial(report.wifi_target.clone());
                            }
                            let msg = report.summary_message();
                            info!("Link provisioning result: {}", msg);
                            self.wifi_feedback = Some((true, msg));
                            self.trigger_device_refresh(ctx.clone(), true, true);
                        }
                        Err(err) => {
                            self.wifi_feedback = Some((false, err));
                        }
                    }
                }
                BgEvent::WifiPairDone(res) => {
                    self.wifi_busy = None;
                    match res {
                        Ok(msg) => {
                            info!("Wireless pairing outcome: {}", msg);
                            self.wifi_feedback = Some((true, msg));
                            self.selected_pairing_service = None;
                            self.trigger_device_refresh(ctx.clone(), true, true);
                        }
                        Err(err) => {
                            self.wifi_feedback = Some((false, err));
                        }
                    }
                }
                BgEvent::WifiConnectDone(res) => {
                    self.wifi_busy = None;
                    match res {
                        Ok(_) => {
                            self.wifi_feedback = Some((true, "Wireless device connected".into()));
                            self.trigger_device_refresh(ctx.clone(), true, true);
                        }
                        Err(err) => {
                            self.wifi_feedback = Some((false, err));
                        }
                    }
                }
                BgEvent::WifiDisconnectDone(res) => {
                    self.wifi_busy = None;
                    match res {
                        Ok(()) => {
                            self.wifi_feedback = Some((true, "Wireless link disconnected".into()));
                            self.trigger_device_refresh(ctx.clone(), true, false);
                        }
                        Err(err) => {
                            self.wifi_feedback = Some((false, err));
                        }
                    }
                }
            }
        }
    }

    fn pull_latest_video_frame(&mut self) {
        let slot = self.session.latest_frame_slot();
        self.yuv_video_view.reclaim_retired(&slot);
        if let Some(frame) = slot.take_if_newer(self.last_frame_seq, None) {
            self.last_frame_seq = frame.seq;
            self.yuv_video_view.submit_frame(frame.frame, &slot);
        }
    }
}

impl eframe::App for AchlysSyncApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_theme(ctx);
        self.apply_always_on_top(ctx);
        self.poll_background_events(ctx);

        if self.pending_send_to_back_ticks > 0 {
            self.pending_send_to_back_ticks -= 1;
            if self.pending_send_to_back_ticks == 0 {
                unsafe {
                    let _ = rm_send_window_to_back();
                }
            }
        }

        let session_snap = self.session.snapshot();
        self.handle_global_hotkeys(ctx, &session_snap);

        let is_streaming = matches!(session_snap.phase, SessionPhase::Active);
        if is_streaming {
            // Never pause frame pulls when unfocused/minimized so OBS Window Capture & audio stay live.
            self.pull_latest_video_frame();
            if self.input_controller.is_none() {
                self.sync_input_controller();
            }
        } else if matches!(session_snap.phase, SessionPhase::Idle | SessionPhase::Error(_)) {
            if self.input_controller.is_some() {
                self.input_controller = None;
            }
            self.stage_mode = StageMode::Normal;
            self.saved_normal_inner_size = None;
            self.pending_send_to_back_ticks = 0;
            self.privacy_shield = false;
            self.phone_screen_off = false;
        }

        let should_fullscreen = self.stage_mode == StageMode::Fullscreen
            && self.active_view == ActiveView::Dashboard
            && is_streaming;
        self.sync_stream_mode_fullscreen(ctx, should_fullscreen);

        let is_error_now = matches!(session_snap.phase, SessionPhase::Error(_));
        let entered_error = !self.was_session_error && is_error_now;
        self.was_session_error = is_error_now;

        if entered_error {
            self.spawn_device_scan(ctx.clone(), true, false, false);
        } else {
            // Stop periodic background scanning once a device is connected or while streaming.
            let waiting_for_device =
                self.discovery.active_device.is_none() && !self.session.is_busy();
            if waiting_for_device
                && !self.scanning_devices
                && self.last_refresh_at.elapsed() >= AUTO_DISCOVERY_INTERVAL
            {
                self.trigger_background_auto_scan(ctx.clone());
            }
        }

        let repaint_delay = if self.pending_send_to_back_ticks > 0 {
            Duration::from_millis(16)
        } else if self.discovery.active_device.is_none() && !is_streaming {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        ctx.request_repaint_after(repaint_delay);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let pal = Palette::for_theme(self.settings.theme);
        let session_snap = self.session.snapshot();
        let show_clean_stage = self.stage_mode != StageMode::Normal
            && self.active_view == ActiveView::Dashboard
            && matches!(session_snap.phase, SessionPhase::Active);

        if !show_clean_stage {
            self.render_header(ui, &ctx, &pal, &session_snap);

            if !self.startup_warnings.is_empty() {
                egui::Panel::top("startup_warnings")
                    .frame(
                        egui::Frame::new()
                            .fill(pal.card)
                            .inner_margin(egui::Margin::symmetric(14, 8))
                            .stroke(egui::Stroke::new(1.0, pal.status_err)),
                    )
                    .show(ui, |ui| {
                        for w in &self.startup_warnings {
                            ui.colored_label(
                                pal.status_err,
                                format!("Runtime dependency issue: {w}"),
                            );
                        }
                    });
            }
        }

        match self.active_view {
            ActiveView::Settings => {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(pal.canvas)
                            .inner_margin(egui::Margin::same(20)),
                    )
                    .show(ui, |ui| {
                        self.render_settings_panel(ui, &ctx, &pal, &session_snap);
                    });
            }
            ActiveView::Dashboard => {
                if !show_clean_stage {
                    egui::Panel::left("device_panel")
                        .resizable(true)
                        .default_size(340.0)
                        .min_size(290.0)
                        .max_size(430.0)
                        .frame(
                            egui::Frame::new()
                                .fill(pal.panel)
                                .inner_margin(egui::Margin::same(14))
                                .stroke(egui::Stroke::new(1.0, pal.border)),
                        )
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                self.render_device_panel(ui, &ctx, &pal, &session_snap);
                            });
                        });
                }

                let stage_margin = if show_clean_stage { 0 } else { 0 };
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(pal.stage)
                            .inner_margin(egui::Margin::same(stage_margin)),
                    )
                    .show(ui, |ui| {
                        self.render_mirror_viewer(
                            ui,
                            &ctx,
                            &pal,
                            &session_snap,
                            show_clean_stage,
                        );
                    });
            }
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        info!("Achlys Sync closing; stopping active session and cleaning up resources");
        self.stop_mirroring();
        self.yuv_video_view.destroy_gl(gl);
        if self.settings.stop_adb_on_exit {
            if let Some(ref adb) = self.adb {
                adb.kill_server_blocking();
            }
        }
    }
}

impl AchlysSyncApp {
    fn render_header(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        egui::Panel::top("header_bar")
            .frame(
                egui::Frame::new()
                    .fill(pal.panel)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .stroke(egui::Stroke::new(1.0, pal.border)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some(ref logo) = self.brand_logo {
                        ui.add(egui::Image::new((logo.id(), egui::vec2(26.0, 26.0))));
                        ui.add_space(6.0);
                    }
                    ui.label(
                        egui::RichText::new("Achlys Sync")
                            .size(18.0)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.add_space(12.0);

                    let (dot_color, status_text) = match &session_snap.phase {
                        SessionPhase::Active => {
                            if session_snap.metrics.multi_link_active {
                                (
                                    pal.status_ok,
                                    "Mirroring live (Dual-Link: USB Video + Wi-Fi Audio)".into(),
                                )
                            } else {
                                (
                                    pal.status_ok,
                                    format!(
                                        "Mirroring live ({})",
                                        session_snap.metrics.transport_type.label()
                                    ),
                                )
                            }
                        }
                        SessionPhase::Starting(_) => (pal.status_warn, "Connecting stream".into()),
                        SessionPhase::Stopping => (pal.status_warn, "Stopping stream".into()),
                        SessionPhase::Error(_) => (pal.status_err, "Session error".into()),
                        SessionPhase::Idle => {
                            if let Some(ref dev) = self.discovery.active_device {
                                if dev.usb_serial.is_some()
                                    && dev.wifi_serial.is_some()
                                    && dev.bt_pan_serial.is_some()
                                {
                                    (pal.status_ok, "Tri-Link ready (USB + Wi-Fi + BT PAN)".into())
                                } else if dev.has_concurrent_offload_pair() {
                                    (
                                        pal.status_ok,
                                        "Dual-Link Offload ready (USB + Wi-Fi)".into(),
                                    )
                                } else if dev.has_dual_transport() {
                                    (pal.status_ok, dev.transport_label())
                                } else {
                                    (pal.status_ok, format!("{} connected", dev.connection_type.label()))
                                }
                            } else if self.discovery.unauthorized_serial.is_some() {
                                (pal.status_warn, "RSA authorization pending".into())
                            } else {
                                (pal.text_secondary, "No device detected".into())
                            }
                        }
                    };

                    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.5, dot_color);
                    ui.label(
                        egui::RichText::new(status_text)
                            .size(13.0)
                            .color(pal.text_secondary),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let settings_label = if self.active_view == ActiveView::Settings {
                            "Back to Mirror"
                        } else {
                            "Settings"
                        };
                        if ui
                            .button(settings_label)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.active_view = match self.active_view {
                                ActiveView::Dashboard => ActiveView::Settings,
                                ActiveView::Settings => ActiveView::Dashboard,
                            };
                        }

                        ui.add_space(6.0);

                        let is_streaming = matches!(
                            session_snap.phase,
                            SessionPhase::Active | SessionPhase::Starting(_)
                        );
                        if is_streaming {
                            let stop_btn = egui::Button::new(
                                egui::RichText::new("Stop Mirroring").color(pal.danger_text),
                            )
                            .fill(pal.danger);
                            if ui
                                .add(stop_btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.stop_mirroring();
                            }
                        } else {
                            let can_start = self.discovery.active_device.is_some()
                                && self.startup_warnings.is_empty()
                                && !matches!(session_snap.phase, SessionPhase::Stopping);
                            let start_btn = egui::Button::new(
                                egui::RichText::new("Start Mirroring").color(pal.accent_text),
                            )
                            .fill(pal.accent);
                            if ui
                                .add_enabled(can_start, start_btn)
                                .on_hover_cursor(if can_start {
                                    egui::CursorIcon::PointingHand
                                } else {
                                    egui::CursorIcon::NotAllowed
                                })
                                .clicked()
                            {
                                self.start_mirroring_active_device(ctx);
                            }
                        }

                        ui.add_space(6.0);

                        let refresh_label = if self.manual_scanning {
                            "Scanning..."
                        } else {
                            "Refresh"
                        };
                        if ui
                            .add_enabled(!self.manual_scanning, egui::Button::new(refresh_label))
                            .on_hover_text("Re-scan USB, Wi-Fi, Bluetooth links and measure latency")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.trigger_device_refresh(ctx.clone(), true, true);
                        }
                    });
                });
            });
    }

    fn render_device_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        ui.label(
            egui::RichText::new("Device Connection")
                .size(15.0)
                .strong()
                .color(pal.text_primary),
        );
        ui.add_space(8.0);

        if let Some(err) = self.adb_error.clone() {
            egui::Frame::new()
                .fill(pal.card)
                .stroke(egui::Stroke::new(1.0, pal.status_err))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.colored_label(pal.status_err, format!("ADB error: {err}"));
                    ui.add_space(4.0);
                    if ui
                        .button("Retry Scan")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.trigger_device_refresh(ctx.clone(), true, true);
                    }
                });
            ui.add_space(10.0);
        }

        let unauthorized_serial = self.discovery.unauthorized_serial.clone();
        let offline_serial = self.discovery.offline_serial.clone();

        if let Some(dev) = self.discovery.active_device.clone() {
            self.render_active_device_card(ui, ctx, pal, &dev, session_snap);
        } else if let Some(unauth_serial) = unauthorized_serial {
            egui::Frame::new()
                .fill(pal.card)
                .stroke(egui::Stroke::new(1.0, pal.status_warn))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.colored_label(
                        pal.status_warn,
                        "Authorization required on Android device",
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "Device {unauth_serial} is waiting for RSA approval. Tap \"Allow USB debugging\" on your Android screen, then press Check Authorization."
                        ))
                        .size(12.5)
                        .color(pal.text_secondary),
                    );
                    ui.add_space(8.0);
                    if ui
                        .button("Check Authorization")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.trigger_device_refresh(ctx.clone(), true, true);
                    }
                });
        } else if let Some(offline_serial) = offline_serial {
            egui::Frame::new()
                .fill(pal.card)
                .stroke(egui::Stroke::new(1.0, pal.status_err))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.colored_label(pal.status_err, format!("Device {offline_serial} is offline"));
                    ui.label(
                        egui::RichText::new("Reconnect the USB cable or re-scan nearby Wi-Fi devices.")
                            .size(12.5)
                            .color(pal.text_secondary),
                    );
                    ui.add_space(6.0);
                    if ui
                        .button("Reconnect Scan")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.trigger_device_refresh(ctx.clone(), true, true);
                    }
                });
        } else {
            egui::Frame::new()
                .fill(pal.card)
                .stroke(egui::Stroke::new(1.0, pal.border))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("No Android device detected")
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "1. Plug in via USB (with USB Debugging enabled) to mirror or unlock 1-click Wi-Fi.\n2. Or enable Wireless Debugging on Android 11+ to appear in Wireless Sync below without entering any IP.",
                        )
                        .size(12.5)
                        .color(pal.text_secondary),
                    );
                    if self.scanning_devices {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new("Scanning USB and Wi-Fi devices...")
                                .size(12.0)
                                .color(pal.accent_focus),
                        );
                    }
                });
        }

        ui.add_space(16.0);
        ui.separator();
        ui.add_space(12.0);

        self.render_wireless_section(ui, ctx, pal);
    }

    fn render_active_device_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        dev: &AndroidDeviceInfo,
        session_snap: &SessionSnapshot,
    ) {
        if self.discovery.extra_device_count > 0 {
            ui.colored_label(
                pal.status_warn,
                "Multiple phones attached. Achlys Sync mirrors 1 active device per session.",
            );
            let groups = self.discovery.logical_devices.clone();
            egui::ComboBox::from_label("Active phone")
                .selected_text(&dev.name)
                .show_ui(ui, |ui| {
                    for grp in groups {
                        let hw = grp.hardware_serial.clone();
                        let label = grp.display_label();
                        if ui
                            .selectable_value(&mut self.selected_hw_serial, Some(hw), label)
                            .changed()
                        {
                            self.trigger_device_refresh(ctx.clone(), true, true);
                        }
                    }
                });
            ui.add_space(6.0);
        }

        egui::Frame::new()
            .fill(pal.card)
            .stroke(egui::Stroke::new(1.0, pal.border))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                egui::Grid::new("device_info_grid")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        let (status_display, status_color) = match &session_snap.phase {
                            SessionPhase::Active => ("Mirroring active", pal.status_ok),
                            SessionPhase::Starting(_) => ("Connecting stream", pal.status_warn),
                            SessionPhase::Stopping => ("Stopping", pal.status_warn),
                            SessionPhase::Error(_) => ("Disconnected / Error", pal.status_err),
                            SessionPhase::Idle => (dev.auth_state.status_label(), pal.status_ok),
                        };

                        let transport_display: String =
                            if matches!(session_snap.phase, SessionPhase::Active) {
                                if session_snap.metrics.multi_link_active {
                                    "Dual-Link (USB Video + Wi-Fi Audio)".into()
                                } else if dev.has_dual_transport() {
                                    format!(
                                        "{} ({} active)",
                                        dev.transport_label(),
                                        session_snap.metrics.transport_type.label()
                                    )
                                } else {
                                    session_snap.metrics.transport_type.label().into()
                                }
                            } else {
                                dev.transport_label()
                            };

                        let rows = [
                            ("Device Name", dev.name.as_str()),
                            ("Device Model", dev.model.as_str()),
                            ("Android Version", dev.android_version.as_str()),
                            ("Transport", transport_display.as_str()),
                        ];
                        for (label, value) in rows {
                            ui.label(egui::RichText::new(label).size(12.5).color(pal.text_secondary));
                            ui.label(egui::RichText::new(value).size(12.5).strong().color(pal.text_primary));
                            ui.end_row();
                        }

                        ui.label(egui::RichText::new("Resolution").size(12.5).color(pal.text_secondary));
                        ui.label(
                            egui::RichText::new(dev.resolution_label())
                                .size(12.5)
                                .strong()
                                .color(pal.text_primary),
                        );
                        ui.end_row();

                        ui.label(egui::RichText::new("Status").size(12.5).color(pal.text_secondary));
                        ui.label(
                            egui::RichText::new(status_display)
                                .size(12.5)
                                .strong()
                                .color(status_color),
                        );
                        ui.end_row();
                    });

                ui.add_space(10.0);
                let busy = self.wifi_busy.is_some();
                let is_streaming = matches!(session_snap.phase, SessionPhase::Active);

                if dev.has_dual_transport() {
                    let link_header = if dev.has_concurrent_offload_pair() {
                        if self.settings.multi_link_offload {
                            "Tri-Link / Dual-Link Offload (USB Video + Wi-Fi Audio)"
                        } else {
                            "Multi-Link Ready (Switch Live or Enable Offload in Settings)"
                        }
                    } else {
                        "Multi-Link Standby (Switch Live)"
                    };
                    ui.label(
                        egui::RichText::new(link_header)
                            .size(12.0)
                            .strong()
                            .color(pal.accent_focus),
                    );
                    ui.add_space(4.0);
                    let active_type = if is_streaming {
                        session_snap.metrics.transport_type
                    } else {
                        dev.connection_type
                    };
                    ui.horizontal_wrapped(|ui| {
                        if let Some(ref usb) = dev.usb_serial {
                            let label = fmt_link_rtt("Use USB", dev.usb_rtt_ms);
                            if ui
                                .selectable_label(active_type == ConnectionType::Usb, label)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.settings.transport_priority = PreferredTransport::AutoFastestFirst;
                                self.settings.save();
                                if is_streaming {
                                    self.session.switch_transport(usb.clone());
                                } else {
                                    self.trigger_device_refresh(ctx.clone(), true, true);
                                }
                            }
                        }
                        if let Some(ref wifi) = dev.wifi_serial {
                            let label = fmt_link_rtt("Use Wi-Fi", dev.wifi_rtt_ms);
                            if ui
                                .selectable_label(active_type == ConnectionType::Wifi, label)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.settings.transport_priority = PreferredTransport::WifiFirst;
                                self.settings.save();
                                if is_streaming {
                                    self.session.switch_transport(wifi.clone());
                                } else {
                                    self.trigger_device_refresh(ctx.clone(), true, true);
                                }
                            }
                        }
                        if let Some(ref bt) = dev.bt_pan_serial {
                            let label = fmt_link_rtt("Use BT PAN", dev.bt_pan_rtt_ms);
                            if ui
                                .selectable_label(active_type == ConnectionType::BluetoothPan, label)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.settings.transport_priority =
                                    PreferredTransport::BluetoothPanFirst;
                                self.settings.save();
                                if is_streaming {
                                    self.session.switch_transport(bt.clone());
                                } else {
                                    self.trigger_device_refresh(ctx.clone(), true, true);
                                }
                            }
                        }
                        if let Some(ref usb) = dev.usb_serial {
                            if dev.wifi_serial.is_none() || dev.bt_pan_serial.is_none() {
                                if ui
                                    .add_enabled(!busy, egui::Button::new("Scan Wi-Fi + BT"))
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.trigger_enable_all_links_from_usb(
                                        usb.clone(),
                                        ctx.clone(),
                                    );
                                }
                            }
                        }
                        if let Some(ref wifi) = dev.wifi_serial {
                            if ui
                                .add_enabled(!busy, egui::Button::new("Drop Wi-Fi"))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.trigger_wifi_disconnect(wifi.clone(), ctx.clone());
                            }
                        }
                        if let Some(ref bt) = dev.bt_pan_serial {
                            if ui
                                .add_enabled(!busy, egui::Button::new("Drop BT"))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.trigger_wifi_disconnect(bt.clone(), ctx.clone());
                            }
                        }
                    });
                } else if let Some(ref usb) = dev.usb_serial {
                    let bridge_btn = egui::Button::new(
                        egui::RichText::new("Combine USB + Wi-Fi (+BT)").color(pal.accent_text),
                    )
                    .fill(pal.accent);
                    if ui
                        .add_enabled(!busy, bridge_btn)
                        .on_hover_text("Enables wireless ADB and probes Bluetooth PAN over this USB cable so Video+Control run on USB while Audio offloads to Wi-Fi.")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.trigger_enable_all_links_from_usb(usb.clone(), ctx.clone());
                    }
                } else if let Some(wireless) = dev.wifi_serial.as_ref().or(dev.bt_pan_serial.as_ref()) {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!busy, egui::Button::new("Disconnect Wireless"))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.trigger_wifi_disconnect(wireless.clone(), ctx.clone());
                        }
                    });
                }
            });
    }

    fn render_wireless_section(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
    ) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Wireless & Bluetooth Links")
                    .size(14.0)
                    .strong()
                    .color(pal.text_primary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let scan_label = if self.manual_scanning {
                    "Scanning..."
                } else {
                    "Scan Links"
                };
                if ui
                    .add_enabled(!self.manual_scanning, egui::Button::new(scan_label))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.trigger_device_refresh(ctx.clone(), true, true);
                }
            });
        });
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(
                "Nearby Android devices with Wireless Debugging or USB-activated Wi-Fi appear automatically below.",
            )
            .size(12.0)
            .color(pal.text_secondary),
        );
        ui.add_space(8.0);

        let busy = self.wifi_busy.is_some();
        let services = self.discovery.mdns_services.clone();

        if !services.is_empty() {
            for svc in &services {
                egui::Frame::new()
                    .fill(pal.card)
                    .stroke(egui::Stroke::new(1.0, pal.border))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(svc.friendly_name())
                                        .size(13.0)
                                        .strong()
                                        .color(pal.text_primary),
                                );
                                ui.label(
                                    egui::RichText::new(svc.kind.label())
                                        .size(11.5)
                                        .color(pal.text_secondary),
                                );
                            });

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                match svc.kind {
                                    MdnsServiceKind::TlsConnect | MdnsServiceKind::TcpLegacy => {
                                        let btn = egui::Button::new(
                                            egui::RichText::new("Connect").color(pal.accent_text),
                                        )
                                        .fill(pal.accent);
                                        if ui
                                            .add_enabled(!busy, btn)
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            self.trigger_connect_mdns(svc.clone(), ctx.clone());
                                        }
                                    }
                                    MdnsServiceKind::TlsPairing => {
                                        let is_selected = self
                                            .selected_pairing_service
                                            .as_deref()
                                            == Some(svc.service_name.as_str());
                                        let label = if is_selected { "Cancel" } else { "Pair" };
                                        if ui
                                            .add_enabled(!busy, egui::Button::new(label))
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            self.selected_pairing_service = if is_selected {
                                                None
                                            } else {
                                                self.pair_code.clear();
                                                Some(svc.service_name.clone())
                                            };
                                        }
                                    }
                                }
                            });
                        });

                        if svc.kind == MdnsServiceKind::TlsPairing
                            && self.selected_pairing_service.as_deref()
                                == Some(svc.service_name.as_str())
                        {
                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new("Enter 6-Digit Pairing Code shown on your phone (no IP needed)")
                                    .size(12.0)
                                    .color(pal.text_secondary),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let edit = egui::TextEdit::singleline(&mut self.pair_code)
                                    .password(true)
                                    .hint_text("6 digits")
                                    .desired_width(130.0);
                                let resp = ui.add(edit);
                                let submitted_enter = resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));

                                let pair_btn = egui::Button::new(
                                    egui::RichText::new("Pair & Connect").color(pal.accent_text),
                                )
                                .fill(pal.accent);
                                if (ui
                                    .add_enabled(!busy, pair_btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                    || submitted_enter)
                                    && !busy
                                {
                                    self.trigger_pair_mdns(svc.clone(), ctx.clone());
                                }
                            });
                        }
                    });
                ui.add_space(6.0);
            }
        } else {
            egui::Frame::new()
                .fill(pal.card)
                .stroke(egui::Stroke::new(1.0, pal.border))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    let msg = if self.discovery.mdns_available {
                        "No unpaired/idle Wireless Debugging phones broadcasting right now.\nPlug in via USB and click \"Enable Wi-Fi via USB\", or open Developer options > Wireless debugging on your phone."
                    } else {
                        "Wireless auto-discovery is starting up.\nPlug in via USB once to click \"Enable Wi-Fi via USB\", or click Scan Wi-Fi after enabling Wireless debugging."
                    };
                    ui.label(
                        egui::RichText::new(msg)
                            .size(12.0)
                            .color(pal.text_secondary),
                    );
                });
        }

        let no_wifi_currently = self
            .discovery
            .active_device
            .as_ref()
            .is_none_or(|d| d.wifi_serial.is_none());
        if no_wifi_currently {
            if let Some((ref host, port)) = self.remembered_wifi_endpoint.clone() {
                ui.add_space(6.0);
                if ui
                    .add_enabled(!busy, egui::Button::new("Reconnect Last Wi-Fi Link"))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.trigger_reconnect_remembered_wifi(host.clone(), port, ctx.clone());
                }
            }
        }

        ui.add_space(10.0);
        egui::Frame::new()
            .fill(pal.card)
            .stroke(egui::Stroke::new(1.0, pal.border))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                let radio_status = if self.discovery.bluetooth_has_radio {
                    "Bluetooth Radio Active"
                } else {
                    "No Bluetooth Radio Detected"
                };
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Bluetooth (Paired Phone & PAN)")
                            .size(12.5)
                            .strong()
                            .color(pal.text_primary),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let col = if self.discovery.bluetooth_has_radio {
                            pal.status_ok
                        } else {
                            pal.text_secondary
                        };
                        ui.label(egui::RichText::new(radio_status).size(11.0).color(col));
                    });
                });
                ui.add_space(4.0);
                if self.discovery.bluetooth_devices.is_empty() {
                    ui.label(
                        egui::RichText::new(
                            "No paired Bluetooth devices found on Windows. Pair your phone and enable Bluetooth Tethering on Android for routerless BT PAN ADB backup.",
                        )
                        .size(11.5)
                        .color(pal.text_secondary),
                    );
                } else {
                    for bt in self.discovery.bluetooth_devices.iter().take(4) {
                        ui.horizontal(|ui| {
                            let badge = if bt.connected {
                                ("Connected", pal.status_ok)
                            } else if bt.authenticated {
                                ("Paired", pal.text_secondary)
                            } else {
                                ("Unpaired", pal.status_warn)
                            };
                            let kind = if bt.is_phone { " [Phone]" } else { "" };
                            ui.label(
                                egui::RichText::new(format!("{}{}", bt.name, kind))
                                    .size(12.0)
                                    .color(pal.text_primary),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(egui::RichText::new(badge.0).size(11.0).color(badge.1));
                            });
                        });
                    }
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(
                            "Enable Bluetooth Tethering on phone to add BT PAN alongside USB + Wi-Fi offload.",
                        )
                        .size(11.0)
                        .color(pal.text_secondary),
                    );
                }
            });

        if let Some(ref msg) = self.wifi_busy {
            ui.add_space(8.0);
            ui.colored_label(pal.accent_focus, msg);
        }
        if let Some((ok, ref msg)) = self.wifi_feedback {
            ui.add_space(8.0);
            let col = if ok { pal.status_ok } else { pal.status_err };
            ui.colored_label(col, msg);
        }
    }

    fn render_mirror_viewer(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
        show_clean_stage: bool,
    ) {
        match &session_snap.phase {
            SessionPhase::Active => {
                if !show_clean_stage {
                    egui::Panel::bottom("viewer_controls")
                        .frame(
                            egui::Frame::new()
                                .fill(pal.panel)
                                .inner_margin(egui::Margin::symmetric(12, 8))
                                .stroke(egui::Stroke::new(1.0, pal.border)),
                        )
                        .show(ui, |ui| {
                            self.render_viewer_controls(ui, ctx, pal, session_snap);
                        });
                }

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(pal.stage)
                            .inner_margin(egui::Margin::same(if show_clean_stage { 0 } else { 8 })),
                    )
                    .show(ui, |ui| {
                        let avail = ui.available_rect_before_wrap();
                        let aw = session_snap.metrics.video_width;
                        let ah = session_snap.metrics.video_height;

                        let mut exit_bar_hovered = false;
                        if show_clean_stage {
                            let top_right_zone = egui::Rect::from_min_max(
                                egui::pos2((avail.max.x - 440.0).max(avail.min.x), avail.min.y),
                                egui::pos2(avail.max.x, avail.min.y + 58.0),
                            );
                            let hover_top_right = ctx.input(|i| {
                                i.pointer
                                    .hover_pos()
                                    .is_some_and(|p| top_right_zone.contains(p))
                            });
                            let intro_visible =
                                self.stage_mode_entered_at.elapsed() < Duration::from_secs(3);
                            if intro_visible {
                                ctx.request_repaint_after(Duration::from_millis(250));
                            }
                            if hover_top_right || intro_visible {
                                let area_resp =
                                    egui::Area::new(egui::Id::unique("stream_mode_exit_overlay"))
                                        .order(egui::Order::Foreground)
                                        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, 10.0))
                                        .show(ctx, |ui| {
                                            egui::Frame::new()
                                                .fill(pal.panel)
                                                .stroke(egui::Stroke::new(1.5, pal.accent_focus))
                                                .corner_radius(egui::CornerRadius::same(8))
                                                .inner_margin(egui::Margin::symmetric(10, 6))
                                                .show(ui, |ui| {
                                                    ui.horizontal(|ui| {
                                                        if self.input_locked {
                                                            ui.label(
                                                                egui::RichText::new("Input Locked")
                                                                    .size(11.5)
                                                                    .color(pal.status_warn),
                                                            );
                                                        }
                                                        if self.privacy_shield {
                                                            ui.label(
                                                                egui::RichText::new("Privacy On")
                                                                    .size(11.5)
                                                                    .color(pal.status_warn),
                                                            );
                                                        }
                                                        if self.stage_mode == StageMode::StreamWindow {
                                                            if ui
                                                                .button("To Back")
                                                                .on_hover_text("Move mirror window behind other apps (not taskbar-minimized) so OBS Window Capture keeps running live (Ctrl+Shift+H)")
                                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                                .clicked()
                                                            {
                                                                self.trigger_background_obs_mode(ctx, aw, ah);
                                                            }
                                                            if ui
                                                                .button("Minimize")
                                                                .on_hover_text("Taskbar-minimize window (audio keeps running; use To Back instead if you need OBS video capture while hidden)")
                                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                                .clicked()
                                                            {
                                                                ctx.send_viewport_cmd(
                                                                    egui::ViewportCommand::Minimized(true),
                                                                );
                                                            }
                                                            if ui
                                                                .button("Full (F11)")
                                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                                .clicked()
                                                            {
                                                                self.set_stage_mode(
                                                                    ctx,
                                                                    StageMode::Fullscreen,
                                                                    aw,
                                                                    ah,
                                                                );
                                                            }
                                                        } else if self.stage_mode == StageMode::Fullscreen {
                                                            if ui
                                                                .button("Window (F10)")
                                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                                .clicked()
                                                            {
                                                                self.set_stage_mode(
                                                                    ctx,
                                                                    StageMode::StreamWindow,
                                                                    aw,
                                                                    ah,
                                                                );
                                                            }
                                                        }
                                                        let exit_label = match self.stage_mode {
                                                            StageMode::StreamWindow => {
                                                                "Exit (F10 / Esc)"
                                                            }
                                                            StageMode::Fullscreen => {
                                                                "Exit (F11 / Esc)"
                                                            }
                                                            StageMode::Normal => "Back",
                                                        };
                                                        let exit_btn = egui::Button::new(
                                                            egui::RichText::new(exit_label)
                                                                .size(12.0)
                                                                .color(pal.accent_text),
                                                        )
                                                        .fill(pal.accent);
                                                        if ui
                                                            .add(exit_btn)
                                                            .on_hover_cursor(
                                                                egui::CursorIcon::PointingHand,
                                                            )
                                                            .clicked()
                                                        {
                                                            self.set_stage_mode(
                                                                ctx,
                                                                StageMode::Normal,
                                                                aw,
                                                                ah,
                                                            );
                                                        }
                                                    });
                                                });
                                        });
                                exit_bar_hovered = area_resp.response.contains_pointer();
                            }
                        }

                        if self.privacy_shield {
                            ui.centered_and_justified(|ui| {
                                egui::Frame::new()
                                    .fill(pal.panel)
                                    .stroke(egui::Stroke::new(1.5, pal.accent_focus))
                                    .inner_margin(egui::Margin::same(24))
                                    .show(ui, |ui| {
                                        ui.vertical_centered(|ui| {
                                            ui.label(
                                                egui::RichText::new("STREAM PRIVACY SHIELD ACTIVE")
                                                    .size(16.0)
                                                    .strong()
                                                    .color(pal.text_primary),
                                            );
                                            ui.add_space(6.0);
                                            ui.label(
                                                egui::RichText::new(
                                                    "Phone screen is hidden in viewer while audio & connection remain live.\nPress Ctrl+Shift+B to resume video.",
                                                )
                                                .size(12.5)
                                                .color(pal.text_secondary),
                                            );
                                            ui.add_space(10.0);
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .button("Resume Video")
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .clicked()
                                                {
                                                    self.privacy_shield = false;
                                                }
                                                if show_clean_stage
                                                    && ui
                                                        .button("Back to Dashboard (Esc)")
                                                        .on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                        .clicked()
                                                {
                                                    self.set_stage_mode(
                                                        ctx,
                                                        StageMode::Normal,
                                                        aw,
                                                        ah,
                                                    );
                                                }
                                            });
                                        });
                                    });
                            });
                        } else if self.yuv_video_view.has_frame() && aw > 0 && ah > 0 {
                            let content = compute_content_rect(avail, aw, ah);
                            let content_egui = content.to_egui_rect();
                            let slot = self.session.latest_frame_slot();
                            ui.painter()
                                .add(self.yuv_video_view.paint_callback(content_egui, slot));

                            let response = ui.interact(
                                content_egui,
                                ui.scope_id().with("mirror_surface"),
                                egui::Sense::click_and_drag(),
                            );
                            if response.hovered() && !exit_bar_hovered {
                                ctx.set_cursor_icon(if self.input_locked {
                                    egui::CursorIcon::Default
                                } else {
                                    egui::CursorIcon::PointingHand
                                });
                            }
                            if !exit_bar_hovered {
                                if let Some(ref mut ctrl) = self.input_controller {
                                    ctrl.handle_viewer_input(ui, &response, content, aw, ah);
                                }
                            }
                        } else {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    egui::RichText::new("Waiting for first video keyframe...")
                                        .size(14.0)
                                        .color(pal.text_secondary),
                                );
                            });
                        }
                    });
            }
            SessionPhase::Starting(stage) => {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.spinner();
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(stage)
                                .size(14.0)
                                .color(pal.text_primary),
                        );
                    });
                });
            }
            SessionPhase::Stopping => {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        egui::RichText::new("Closing mirroring session and cleaning up server...")
                            .size(14.0)
                            .color(pal.text_secondary),
                    );
                });
            }
            SessionPhase::Error(err_msg) => {
                ui.centered_and_justified(|ui| {
                    egui::Frame::new()
                        .fill(pal.panel)
                        .stroke(egui::Stroke::new(1.0, pal.status_err))
                        .inner_margin(egui::Margin::same(20))
                        .show(ui, |ui| {
                            ui.set_max_width(440.0);
                            ui.colored_label(
                                pal.status_err,
                                egui::RichText::new("Mirroring session stopped with an error")
                                    .size(16.0)
                                    .strong(),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                egui::RichText::new(err_msg)
                                    .size(13.0)
                                    .color(pal.text_primary),
                            );
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                if self.discovery.active_device.is_some()
                                    && ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("Reconnect")
                                                    .color(pal.accent_text),
                                            )
                                            .fill(pal.accent),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                {
                                    self.session.clear_error_to_idle();
                                    self.start_mirroring_active_device(ctx);
                                }
                                if ui
                                    .button("Dismiss")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.session.clear_error_to_idle();
                                }
                            });
                        });
                });
            }
            SessionPhase::Idle => {
                ui.centered_and_justified(|ui| {
                    egui::Frame::new()
                        .fill(pal.panel)
                        .stroke(egui::Stroke::new(1.0, pal.border))
                        .inner_margin(egui::Margin::same(22))
                        .show(ui, |ui| {
                            ui.set_max_width(440.0);
                            if let Some(ref dev) = self.discovery.active_device {
                                ui.label(
                                    egui::RichText::new(format!("Ready to sync {}", dev.name))
                                        .size(17.0)
                                        .strong()
                                        .color(pal.text_primary),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} ({}) | {} | Target {} FPS",
                                        dev.model,
                                        dev.transport_label(),
                                        self.settings.resolution.label(),
                                        self.settings.fps,
                                    ))
                                    .size(13.0)
                                    .color(pal.text_secondary),
                                );
                                ui.add_space(14.0);
                                let can_start = self.startup_warnings.is_empty();
                                let btn = egui::Button::new(
                                    egui::RichText::new("Start Mirroring").color(pal.accent_text),
                                )
                                .fill(pal.accent);
                                if ui
                                    .add_enabled(can_start, btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.start_mirroring_active_device(ctx);
                                }
                            } else {
                                ui.label(
                                    egui::RichText::new("Connect an Android device to start")
                                        .size(16.0)
                                        .strong()
                                        .color(pal.text_primary),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(
                                        "Plug in via USB with USB Debugging enabled, or turn on Wireless Debugging to connect without typing any IP.",
                                    )
                                    .size(13.0)
                                    .color(pal.text_secondary),
                                );
                            }
                        });
                });
            }
        }
    }

    fn render_viewer_controls(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        ui.vertical(|ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("Back")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                if let Some(ref ctrl) = self.input_controller {
                    ctrl.trigger_nav(NavAction::Back);
                }
            }
            if ui
                .button("Home")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                if let Some(ref ctrl) = self.input_controller {
                    ctrl.trigger_nav(NavAction::Home);
                }
            }
            if ui
                .button("Recent")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                if let Some(ref ctrl) = self.input_controller {
                    ctrl.trigger_nav(NavAction::RecentApps);
                }
            }
            if ui
                .button("Rotate")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                if let Some(ref ctrl) = self.input_controller {
                    ctrl.trigger_nav(NavAction::Rotate);
                }
            }

            ui.separator();

            if ui
                .checkbox(&mut self.touch_simulation, "Touch drag")
                .changed()
            {
                if let Some(ref mut ctrl) = self.input_controller {
                    ctrl.set_touch_simulation(self.touch_simulation);
                }
            }

            if ui
                .selectable_label(self.input_locked, "Lock Input")
                .on_hover_text("View-only mode so clicks never hit Android (Ctrl+Shift+L)")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.input_locked = !self.input_locked;
                if let Some(ref mut ctrl) = self.input_controller {
                    ctrl.set_input_locked(self.input_locked);
                }
            }

            if ui
                .selectable_label(self.privacy_shield, "Privacy")
                .on_hover_text("Hide viewer screen instantly during OTP/password entry (Ctrl+Shift+B)")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.privacy_shield = !self.privacy_shield;
            }

            let screen_btn_label = if self.phone_screen_off {
                "Phone: Off"
            } else {
                "Phone: On"
            };
            if ui
                .selectable_label(self.phone_screen_off, screen_btn_label)
                .on_hover_text("Turn off physical Android panel to save battery & reduce heat while streaming")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                let next_power_on = self.phone_screen_off;
                if let Some(ref ctrl) = self.input_controller {
                    ctrl.trigger_display_power(next_power_on);
                }
                self.phone_screen_off = !self.phone_screen_off;
            }

            if ui
                .button("Reset Video")
                .on_hover_text("Request an immediate fresh IDR keyframe if video glitches")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                if let Some(ref ctrl) = self.input_controller {
                    ctrl.trigger_reset_video();
                }
            }

            if ui
                .button("Paste Clip")
                .on_hover_text("Paste current Windows clipboard text into Android (Ctrl+Shift+V)")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                if let Some(text) = read_windows_clipboard_utf8() {
                    if let Some(ref ctrl) = self.input_controller {
                        ctrl.trigger_set_clipboard(text, true);
                    }
                }
            }

            if ui
                .button("Stream Mode (F10)")
                .on_hover_text(
                    "Clean windowed mirror without sidebar/controls for OBS (Exit: F10, Esc, Ctrl+Shift+S)",
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.set_stage_mode(
                    ctx,
                    StageMode::StreamWindow,
                    session_snap.metrics.video_width,
                    session_snap.metrics.video_height,
                );
            }

            if ui
                .button("To Back (Ctrl+Shift+H)")
                .on_hover_text(
                    "OBS Background Mode: place clean mirror window behind other apps (not taskbar-minimized) so OBS Window Capture stays 100% live; click taskbar icon to bring back",
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.trigger_background_obs_mode(
                    ctx,
                    session_snap.metrics.video_width,
                    session_snap.metrics.video_height,
                );
            }

            if ui
                .button("Fullscreen (F11)")
                .on_hover_text(
                    "Borderless fullscreen mirror without title bar or close buttons (Exit: F11, Esc, Ctrl+Shift+F, or hover top-right)",
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.set_stage_mode(
                    ctx,
                    StageMode::Fullscreen,
                    session_snap.metrics.video_width,
                    session_snap.metrics.video_height,
                );
            }

            if session_snap.metrics.video_width > 0
                && session_snap.metrics.video_height > 0
                && ui
                    .button("Fit Window")
                    .on_hover_text("Resize window cleanly to phone aspect ratio")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
            {
                self.fit_window_to_aspect(
                    ctx,
                    session_snap.metrics.video_width,
                    session_snap.metrics.video_height,
                );
            }

            if let Some(ref dev) = self.discovery.active_device {
                if dev.has_dual_transport() {
                    ui.separator();
                    let cur_type = session_snap.metrics.transport_type;
                    let target_opt = match cur_type {
                        ConnectionType::Usb => dev
                            .wifi_serial
                            .clone()
                            .map(|s| ("Use Wi-Fi", s, PreferredTransport::WifiFirst))
                            .or_else(|| {
                                dev.bt_pan_serial
                                    .clone()
                                    .map(|s| ("Use BT PAN", s, PreferredTransport::BluetoothPanFirst))
                            }),
                        ConnectionType::Wifi => dev
                            .usb_serial
                            .clone()
                            .map(|s| ("Use USB", s, PreferredTransport::AutoFastestFirst))
                            .or_else(|| {
                                dev.bt_pan_serial
                                    .clone()
                                    .map(|s| ("Use BT PAN", s, PreferredTransport::BluetoothPanFirst))
                            }),
                        ConnectionType::BluetoothPan => dev
                            .usb_serial
                            .clone()
                            .map(|s| ("Use USB", s, PreferredTransport::AutoFastestFirst))
                            .or_else(|| {
                                dev.wifi_serial
                                    .clone()
                                    .map(|s| ("Use Wi-Fi", s, PreferredTransport::WifiFirst))
                            }),
                    };
                    if let Some((btn_label, t, next_prio)) = target_opt {
                        if ui
                            .button(btn_label)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.settings.transport_priority = next_prio;
                            self.settings.save();
                            self.session.switch_transport(t);
                        }
                    }
                }
            }

            ui.separator();

            let audio_toggle_label = if self.settings.audio_enabled {
                "Audio: On"
            } else {
                "Audio: Off"
            };
            if ui
                .selectable_label(self.settings.audio_enabled, audio_toggle_label)
                .on_hover_text("Toggle live Android audio forwarding (Android 11+)")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.settings.audio_enabled = !self.settings.audio_enabled;
                if self.settings.audio_enabled {
                    self.settings.audio_muted = false;
                }
                self.settings.save();
                self.session.reload_settings(self.settings.clone());
            }

            if self.settings.audio_enabled {
                let mute_label = if self.settings.audio_muted {
                    "Unmute"
                } else {
                    "Mute"
                };
                if ui
                    .button(mute_label)
                    .on_hover_text("Mute/unmute stream audio (Ctrl+M)")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.settings.audio_muted = !self.settings.audio_muted;
                    self.session.set_audio_muted(self.settings.audio_muted);
                    self.settings.save();
                }

                let vol_resp = ui.add(
                    egui::Slider::new(&mut self.settings.audio_volume, 0.0..=1.0)
                        .text("Vol")
                        .show_value(true),
                );
                if vol_resp.changed() {
                    self.session.set_audio_volume(self.settings.audio_volume);
                }
                if vol_resp.drag_stopped() {
                    self.settings.save();
                }
            }
        });

        ui.add_space(4.0);
        ui.separator();
        ui.add_space(2.0);

        let audio_status = if !self.settings.audio_enabled {
            Some((pal.text_secondary, "Audio off".to_string()))
        } else if let Some(ref note) = session_snap.metrics.audio_note {
            Some((pal.status_warn, note.clone()))
        } else if session_snap.metrics.audio_active {
            let audio_tag = if session_snap.metrics.multi_link_active {
                "Audio live (Wi-Fi)".to_string()
            } else {
                "Audio live".to_string()
            };
            Some((pal.status_ok, audio_tag))
        } else {
            None
        };

        let telemetry = if session_snap.metrics.video_width > 0 {
            let codec_short = if session_snap.metrics.video_codec_label.contains("265") {
                "H.265"
            } else {
                "H.264"
            };
            let link_label = if session_snap.metrics.multi_link_active {
                "USB Video + Wi-Fi Audio"
            } else {
                session_snap.metrics.transport_type.label()
            };
            format!(
                "{}x{} | {:.1} FPS | {:.1} ms | {} | {} | {}",
                session_snap.metrics.video_width,
                session_snap.metrics.video_height,
                session_snap.metrics.fps,
                session_snap.metrics.decode_latency_ms,
                codec_short,
                session_snap.metrics.decoder_backend,
                link_label,
            )
        } else {
            "Waiting for stream telemetry".into()
        };

        // Keep telemetry on its own dedicated bottom row so FPS/codec never overlap buttons.
        let avail_w = ui.available_width();
        let short_audio = audio_status.as_ref().is_none_or(|(_, s)| s.len() <= 32);
        if avail_w >= 620.0 && short_audio {
            ui.horizontal(|ui| {
                if let Some((col, msg)) = &audio_status {
                    ui.label(egui::RichText::new(msg).size(11.5).color(*col));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(&telemetry)
                            .size(12.0)
                            .color(pal.text_secondary),
                    );
                });
            });
        } else {
            ui.vertical(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&telemetry)
                            .size(12.0)
                            .color(pal.text_secondary),
                    )
                    .wrap(),
                );
                if let Some((col, msg)) = &audio_status {
                    ui.add(
                        egui::Label::new(egui::RichText::new(msg).size(11.5).color(*col)).wrap(),
                    );
                }
            });
        }
        });
    }

    fn render_settings_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        ui.set_max_width(640.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Achlys Sync Settings")
                    .size(18.0)
                    .strong()
                    .color(pal.text_primary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Close (Esc)")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.active_view = ActiveView::Dashboard;
                }
            });
        });
        ui.add_space(6.0);

        let is_streaming = matches!(
            session_snap.phase,
            SessionPhase::Active | SessionPhase::Starting(_)
        );
        if is_streaming {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    pal.status_warn,
                    "Video/codec/offload changes take effect on stream restart.",
                );
                if ui
                    .button("Apply & Restart Stream")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    if self.settings.validate().is_ok() {
                        self.settings.save();
                    }
                    self.session.reload_settings(self.settings.clone());
                }
            });
            ui.add_space(6.0);
        }

        let mut dirty = false;
        let mut live_audio_changed = false;

        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Frame::new()
                .fill(pal.panel)
                .stroke(egui::Stroke::new(1.0, pal.border))
                .inner_margin(egui::Margin::same(16))
                .show(ui, |ui| {
                    egui::Grid::new("settings_grid")
                        .num_columns(2)
                        .spacing([20.0, 12.0])
                        .show(ui, |ui| {
                            ui.label("Performance Profile");
                            ui.vertical(|ui| {
                                egui::ComboBox::from_id_salt("quality_preset_combo")
                                    .selected_text(self.settings.quality_preset.label())
                                    .show_ui(ui, |ui| {
                                        for preset in [
                                            QualityPreset::Eco30,
                                            QualityPreset::Balanced60,
                                            QualityPreset::Sharp60,
                                            QualityPreset::Pro120,
                                            QualityPreset::Custom,
                                        ] {
                                            if ui
                                                .selectable_label(
                                                    self.settings.quality_preset == preset,
                                                    format!("{} - {}", preset.label(), preset.summary()),
                                                )
                                                .clicked()
                                            {
                                                self.settings.apply_preset(preset);
                                                self.draft_bitrate_mbps = match self.settings.bitrate {
                                                    BitrateMode::Automatic => 8,
                                                    BitrateMode::ManualMbps(m) => m,
                                                };
                                                dirty = true;
                                            }
                                        }
                                    });
                                if self.settings.fps > 60 {
                                    ui.label(
                                        egui::RichText::new(
                                            "Note: 120 FPS requires a 120Hz+ phone panel and 120Hz+ PC monitor; some phones lock to 60Hz while the physical screen is turned off.",
                                        )
                                        .size(11.5)
                                        .color(pal.text_secondary),
                                    );
                                }
                            });
                            ui.end_row();

                            ui.label("Resolution");
                            egui::ComboBox::from_id_salt("res_combo")
                                .selected_text(self.settings.resolution.label())
                                .show_ui(ui, |ui| {
                                    for preset in [
                                        ResolutionPreset::Native,
                                        ResolutionPreset::Max1080p,
                                        ResolutionPreset::Max720p,
                                    ] {
                                        if ui
                                            .selectable_value(
                                                &mut self.settings.resolution,
                                                preset,
                                                preset.label(),
                                            )
                                            .changed()
                                        {
                                            self.settings.quality_preset = QualityPreset::Custom;
                                            dirty = true;
                                        }
                                    }
                                });
                            ui.end_row();

                            ui.label("Target FPS");
                            if ui
                                .add(
                                    egui::DragValue::new(&mut self.settings.fps)
                                        .range(1..=240)
                                        .suffix(" FPS"),
                                )
                                .changed()
                            {
                                self.settings.quality_preset = QualityPreset::Custom;
                                dirty = true;
                            }
                            ui.end_row();

                            ui.label("Bitrate");
                            ui.horizontal(|ui| {
                                let mut is_auto =
                                    matches!(self.settings.bitrate, BitrateMode::Automatic);
                                if ui.checkbox(&mut is_auto, "Automatic (8 Mbps)").changed() {
                                    self.settings.bitrate = if is_auto {
                                        BitrateMode::Automatic
                                    } else {
                                        BitrateMode::ManualMbps(
                                            self.draft_bitrate_mbps.clamp(2, 50),
                                        )
                                    };
                                    self.settings.quality_preset = QualityPreset::Custom;
                                    dirty = true;
                                }
                                if !is_auto {
                                    if ui
                                        .add(
                                            egui::DragValue::new(&mut self.draft_bitrate_mbps)
                                                .range(2..=50)
                                                .suffix(" Mbps"),
                                        )
                                        .changed()
                                    {
                                        self.settings.bitrate =
                                            BitrateMode::ManualMbps(self.draft_bitrate_mbps);
                                        self.settings.quality_preset = QualityPreset::Custom;
                                        dirty = true;
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("Video Codec");
                            egui::ComboBox::from_id_salt("video_codec_combo")
                                .selected_text(self.settings.video_codec.label())
                                .show_ui(ui, |ui| {
                                    for codec in [VideoCodecMode::H264, VideoCodecMode::H265] {
                                        dirty |= ui
                                            .selectable_value(
                                                &mut self.settings.video_codec,
                                                codec,
                                                codec.label(),
                                            )
                                            .changed();
                                    }
                                });
                            ui.end_row();

                            ui.label("Capture Orientation");
                            egui::ComboBox::from_id_salt("capture_orient_combo")
                                .selected_text(self.settings.capture_orientation.label())
                                .show_ui(ui, |ui| {
                                    for mode in [
                                        CaptureOrientationMode::Unlocked,
                                        CaptureOrientationMode::LockCurrent,
                                        CaptureOrientationMode::LockLandscape,
                                        CaptureOrientationMode::LockPortrait,
                                    ] {
                                        dirty |= ui
                                            .selectable_value(
                                                &mut self.settings.capture_orientation,
                                                mode,
                                                mode.label(),
                                            )
                                            .changed();
                                    }
                                });
                            ui.end_row();

                            ui.label("Audio Forwarding");
                            ui.vertical(|ui| {
                                if ui
                                    .checkbox(
                                        &mut self.settings.audio_enabled,
                                        "Enable Android audio stream (Android 11+)",
                                    )
                                    .changed()
                                {
                                    dirty = true;
                                    live_audio_changed = true;
                                }
                                if ui
                                    .add_enabled(
                                        self.settings.audio_enabled,
                                        egui::Checkbox::new(
                                            &mut self.settings.audio_dup,
                                            "Also keep audio on phone speaker (Android 13+)",
                                        ),
                                    )
                                    .changed()
                                {
                                    dirty = true;
                                    live_audio_changed = true;
                                }
                                ui.add_enabled_ui(self.settings.audio_enabled, |ui| {
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        let selected_label = self
                                            .settings
                                            .audio_output_device
                                            .as_deref()
                                            .unwrap_or("System Default (Windows)");
                                        egui::ComboBox::from_id_salt("audio_output_dev_combo")
                                            .selected_text(selected_label)
                                            .width(260.0)
                                            .show_ui(ui, |ui| {
                                                if ui
                                                    .selectable_value(
                                                        &mut self.settings.audio_output_device,
                                                        None,
                                                        "System Default (Windows)",
                                                    )
                                                    .changed()
                                                {
                                                    dirty = true;
                                                    live_audio_changed = true;
                                                }
                                                for name in self.audio_output_devices.clone() {
                                                    if ui
                                                        .selectable_value(
                                                            &mut self.settings.audio_output_device,
                                                            Some(name.clone()),
                                                            name,
                                                        )
                                                        .changed()
                                                    {
                                                        dirty = true;
                                                        live_audio_changed = true;
                                                    }
                                                }
                                            });
                                        if ui
                                            .button("Refresh")
                                            .on_hover_text("Scan Windows audio output devices")
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            self.audio_output_devices = list_output_devices();
                                        }
                                    });
                                    ui.add_space(4.0);
                                    egui::ComboBox::from_id_salt("audio_buf_combo")
                                        .selected_text(self.settings.audio_buffer_mode.label())
                                        .show_ui(ui, |ui| {
                                            for mode in [
                                                AudioBufferMode::Auto,
                                                AudioBufferMode::LowLatency,
                                                AudioBufferMode::Stable,
                                            ] {
                                                if ui
                                                    .selectable_value(
                                                        &mut self.settings.audio_buffer_mode,
                                                        mode,
                                                        mode.label(),
                                                    )
                                                    .changed()
                                                {
                                                    dirty = true;
                                                    live_audio_changed = true;
                                                }
                                            }
                                        });
                                });
                            });
                            ui.end_row();

                            ui.label("Connection Preference");
                            egui::ComboBox::from_id_salt("conn_pref_combo")
                                .selected_text(self.settings.connection_preference.label())
                                .show_ui(ui, |ui| {
                                    for pref in [
                                        ConnectionPreference::Any,
                                        ConnectionPreference::UsbOnly,
                                        ConnectionPreference::WifiOnly,
                                    ] {
                                        if ui
                                            .selectable_value(
                                                &mut self.settings.connection_preference,
                                                pref,
                                                pref.label(),
                                            )
                                            .changed()
                                        {
                                            dirty = true;
                                            self.trigger_device_refresh(ctx.clone(), true, true);
                                        }
                                    }
                                });
                            ui.end_row();

                            ui.label("Multi-Link Offload");
                            dirty |= ui
                                .checkbox(
                                    &mut self.settings.multi_link_offload,
                                    "Send Audio over Wi-Fi concurrently while Video+Control run on USB",
                                )
                                .changed();
                            ui.end_row();

                            ui.label("Transport Priority");
                            egui::ComboBox::from_id_salt("transport_priority_combo")
                                .selected_text(self.settings.transport_priority.label())
                                .show_ui(ui, |ui| {
                                    for prio in [
                                        PreferredTransport::AutoFastestFirst,
                                        PreferredTransport::WifiFirst,
                                        PreferredTransport::BluetoothPanFirst,
                                    ] {
                                        if ui
                                            .selectable_value(
                                                &mut self.settings.transport_priority,
                                                prio,
                                                prio.label(),
                                            )
                                            .changed()
                                        {
                                            dirty = true;
                                            self.trigger_device_refresh(ctx.clone(), true, true);
                                        }
                                    }
                                });
                            ui.end_row();

                            ui.label("Link Failover");
                            dirty |= ui
                                .checkbox(
                                    &mut self.settings.hybrid_failover,
                                    "Auto-switch to Wi-Fi / BT PAN if primary link disconnects mid-session",
                                )
                                .changed();
                            ui.end_row();

                            ui.label("Show Touches");
                            dirty |= ui
                                .checkbox(
                                    &mut self.settings.show_touches,
                                    "Show tap dots on Android screen while interacting (tutorial mode)",
                                )
                                .changed();
                            ui.end_row();

                            ui.label("Hardware Decoding");
                            egui::ComboBox::from_id_salt("hwdec_combo")
                                .selected_text(self.settings.hw_decode.label())
                                .show_ui(ui, |ui| {
                                    for mode in
                                        [HwDecodeMode::Automatic, HwDecodeMode::SoftwareOnly]
                                    {
                                        dirty |= ui
                                            .selectable_value(
                                                &mut self.settings.hw_decode,
                                                mode,
                                                mode.label(),
                                            )
                                            .changed();
                                    }
                                });
                            ui.end_row();

                            ui.label("Behavior & Window");
                            ui.vertical(|ui| {
                                dirty |= ui
                                    .checkbox(
                                        &mut self.settings.start_on_connect,
                                        "Automatically start mirroring when an authorized device connects",
                                    )
                                    .changed();
                                dirty |= ui
                                    .checkbox(
                                        &mut self.settings.always_on_top,
                                        "Keep Achlys Sync window Always on Top (Ctrl+Shift+T)",
                                    )
                                    .changed();
                                dirty |= ui
                                    .checkbox(
                                        &mut self.settings.stop_adb_on_exit,
                                        "Stop background adb.exe process when exiting Achlys Sync",
                                    )
                                    .changed();
                            });
                            ui.end_row();

                            ui.label("Appearance");
                            ui.horizontal(|ui| {
                                if ui
                                    .selectable_value(
                                        &mut self.settings.theme,
                                        ThemeMode::Dark,
                                        "Dark",
                                    )
                                    .changed()
                                {
                                    dirty = true;
                                }
                                if ui
                                    .selectable_value(
                                        &mut self.settings.theme,
                                        ThemeMode::Light,
                                        "Light",
                                    )
                                    .changed()
                                {
                                    dirty = true;
                                }
                            });
                            ui.end_row();
                        });
                });

            if dirty {
                if self.settings.validate().is_ok() {
                    self.settings.save();
                }
                if live_audio_changed && is_streaming {
                    self.session.reload_settings(self.settings.clone());
                }
                self.apply_theme(ctx);
                self.apply_always_on_top(ctx);
            }

            ui.add_space(16.0);
            ui.label(
                egui::RichText::new(
                    "Achlys Sync runs 100% offline. No telemetry, cloud sync, or pairing credentials are stored or sent externally.",
                )
                .size(12.0)
                .color(pal.text_secondary),
            );
        });
    }
}

fn fmt_link_rtt(label: &str, rtt_ms: Option<f32>) -> String {
    match rtt_ms {
        Some(ms) => format!("{label} ({ms:.1} ms)"),
        None => label.to_string(),
    }
}
