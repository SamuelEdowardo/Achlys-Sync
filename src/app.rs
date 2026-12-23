mod devices;
mod header;
mod settings;
mod theme;
mod viewer;

use self::theme::{apply_theme_visuals, Palette};
use crate::adb::{
    read_windows_clipboard_utf8, validate_pairing_code, zeroize_string, DiscoverySnapshot,
    HybridProvisionReport, MdnsAdbService,
};
use crate::audio::list_output_devices;
use crate::input::InputController;
use crate::ios::{
    scan_usb_ios_devices, verify_and_import_ddi_dir, DdiConsentDecision, DdiConsentReason,
    DdiConsentRequest, DdiImportResult, IosDeviceSummary,
};
use crate::mirror::decoder::verify_ffmpeg_runtime;
use crate::mirror::gl_renderer::GlYuvVideoView;
use crate::state::backend::{
    DeviceBackend, SessionPhase, SessionSnapshot, SessionStartRequest, TransportKind,
};
use crate::state::metrics::{export_benchmark_snapshot, BenchmarkSnapshot};
use crate::state::{BitrateMode, ConnectionPreference, MirrorSettings, ThemeMode};
use eframe::egui;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::runtime::Handle;
use tracing::info;

const AUTO_DISCOVERY_INTERVAL: Duration = Duration::from_millis(3000);
const IOS_DISCOVERY_INTERVAL: Duration = Duration::from_millis(1500);
const IOS_AUTO_RECONNECT_MAX_ATTEMPTS: u32 = 5;
const BRAND_LOGO_RGBA_64: &[u8] = include_bytes!("../assets/achlys-sync-64.rgba");

extern "C" {
    fn rm_send_window_to_back() -> std::ffi::c_int;
    fn rm_pick_folder_dialog(
        out_utf8: *mut std::ffi::c_char,
        cap: std::ffi::c_int,
    ) -> std::ffi::c_int;
}

fn pick_folder_win32() -> Option<std::path::PathBuf> {
    let mut buf = vec![0u8; 4096];
    let rc = unsafe {
        rm_pick_folder_dialog(
            buf.as_mut_ptr() as *mut std::ffi::c_char,
            buf.len() as std::ffi::c_int,
        )
    };
    if rc == 0 {
        return None;
    }
    let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let s = std::str::from_utf8(&buf[..nul]).ok()?;
    if s.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(s))
    }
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
    Discovery(Box<Result<DiscoverySnapshot, String>>),
    IosDiscovery(Vec<IosDeviceSummary>),
    DdiImported {
        from_consent: bool,
        result: Result<DdiImportResult, String>,
    },
    LinksProvisioned(Result<HybridProvisionReport, String>),
    WifiPaired(Result<String, String>),
    WifiConnected(Result<String, String>),
    WifiDisconnected(Result<(), String>),
}

pub struct AchlysSyncApp {
    runtime: Handle,
    startup_warnings: Vec<String>,
    settings: MirrorSettings,
    draft_bitrate_mbps: u32,
    session: DeviceBackend,
    standby_android: Option<DeviceBackend>,
    active_view: ActiveView,
    brand_logo: Option<egui::TextureHandle>,

    bg_tx: std_mpsc::Sender<BgEvent>,
    bg_rx: std_mpsc::Receiver<BgEvent>,

    discovery: DiscoverySnapshot,
    ios_devices: Vec<IosDeviceSummary>,
    selected_ios_udid: Option<String>,
    ios_scanning: bool,
    last_ios_scan_at: Instant,
    ios_auto_reconnect: bool,
    ios_manual_stop: bool,
    ios_reconnect_attempts: u32,
    ios_reconnect_after: Option<Instant>,
    ddi_import_busy: bool,
    ddi_import_feedback: Option<(bool, String)>,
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
    show_perf_metrics: bool,
    benchmark_feedback: Option<(bool, String)>,
}

impl AchlysSyncApp {
    pub fn new(cc: &eframe::CreationContext<'_>, runtime: Handle) -> Self {
        let settings = MirrorSettings::load();
        let draft_bitrate_mbps = match settings.bitrate {
            BitrateMode::Automatic => 8,
            BitrateMode::ManualMbps(m) => m,
        };

        let (session, mut startup_warnings) =
            DeviceBackend::new_android(runtime.clone(), &settings);
        if let Err(err) = verify_ffmpeg_runtime() {
            startup_warnings.push(err.to_string());
        }
        let counters = session.counters();

        let logo_img = egui::ColorImage::from_rgba_unmultiplied([64, 64], BRAND_LOGO_RGBA_64);
        let brand_logo = Some(cc.egui_ctx.load_texture(
            "achlys_sync_brand_logo",
            logo_img,
            egui::TextureOptions::LINEAR,
        ));

        let (bg_tx, bg_rx) = std_mpsc::channel();

        let mut app = Self {
            runtime,
            startup_warnings,
            settings,
            draft_bitrate_mbps,
            session,
            standby_android: None,
            active_view: ActiveView::Dashboard,
            brand_logo,
            bg_tx,
            bg_rx,
            discovery: DiscoverySnapshot::default(),
            ios_devices: Vec::new(),
            selected_ios_udid: None,
            ios_scanning: false,
            last_ios_scan_at: Instant::now() - AUTO_DISCOVERY_INTERVAL,
            ios_auto_reconnect: true,
            ios_manual_stop: false,
            ios_reconnect_attempts: 0,
            ios_reconnect_after: None,
            ddi_import_busy: false,
            ddi_import_feedback: None,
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
            yuv_video_view: GlYuvVideoView::with_counters(counters),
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
            show_perf_metrics: false,
            benchmark_feedback: None,
        };

        app.apply_theme(&cc.egui_ctx);
        app.apply_always_on_top(&cc.egui_ctx);
        app.spawn_device_scan(cc.egui_ctx.clone(), true, true, false);
        app.spawn_ios_scan(cc.egui_ctx.clone());
        app
    }

    pub(super) fn active_ios_device(&self) -> Option<&IosDeviceSummary> {
        let udid = self.selected_ios_udid.as_deref()?;
        self.ios_devices.iter().find(|d| d.udid == udid)
    }

    pub(super) fn can_start_active_device(&self) -> bool {
        if self.session.is_ios() {
            self.active_ios_device().is_some()
        } else {
            self.discovery.active_device.is_some() && self.startup_warnings.is_empty()
        }
    }

    pub(super) fn select_ios_device(&mut self, udid: String) {
        if !self.session.is_ios() {
            self.stop_mirroring();
            let counters = self.session.counters();
            let slot = self.session.latest_frame_slot();
            let ios = DeviceBackend::new_ios(self.runtime.clone(), counters, slot);
            let prev = std::mem::replace(&mut self.session, ios);
            self.standby_android = Some(prev);
        }
        self.selected_ios_udid = Some(udid);
        self.ios_manual_stop = false;
        self.ios_reconnect_attempts = 0;
        self.ios_reconnect_after = None;
        self.session.clear_error_to_idle();
    }

    pub(super) fn switch_back_to_android(&mut self) {
        if self.session.is_ios() {
            self.stop_mirroring();
            if let Some(android) = self.standby_android.take() {
                self.session = android;
            }
        }
        self.selected_ios_udid = None;
        self.ios_manual_stop = true;
        self.ios_reconnect_attempts = 0;
        self.ios_reconnect_after = None;
        self.ddi_import_feedback = None;
    }

    pub(super) fn trigger_ddi_manual_import(
        &mut self,
        ctx: egui::Context,
        build_version: String,
        from_consent: bool,
    ) {
        if self.ddi_import_busy {
            return;
        }
        if build_version.trim().is_empty() {
            self.ddi_import_feedback = Some((
                false,
                "iOS build version is not available yet. Reconnect your iPhone and try again."
                    .into(),
            ));
            return;
        }
        self.ddi_import_busy = true;
        self.ddi_import_feedback = None;
        let tx = self.bg_tx.clone();
        self.runtime.spawn_blocking(move || {
            let Some(folder) = pick_folder_win32() else {
                let _ = tx.send(BgEvent::DdiImported {
                    from_consent,
                    result: Err("Folder selection cancelled.".into()),
                });
                ctx.request_repaint();
                return;
            };
            let result = verify_and_import_ddi_dir(&folder, &build_version);
            let _ = tx.send(BgEvent::DdiImported {
                from_consent,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn spawn_ios_scan(&mut self, ctx: egui::Context) {
        if self.ios_scanning {
            return;
        }
        self.ios_scanning = true;
        self.last_ios_scan_at = Instant::now();
        let tx = self.bg_tx.clone();
        self.runtime.spawn(async move {
            let devs = scan_usb_ios_devices().await;
            let _ = tx.send(BgEvent::IosDiscovery(devs));
            ctx.request_repaint();
        });
    }

    fn persist_settings(&mut self) {
        if self.settings.validate().is_ok() {
            self.settings.save();
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        if self.applied_theme == Some(self.settings.theme) {
            return;
        }
        apply_theme_visuals(ctx, self.settings.theme);
        self.applied_theme = Some(self.settings.theme);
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
            self.persist_settings();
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
        let is_active = matches!(session_snap.phase, SessionPhase::Active)
            && self.active_view == ActiveView::Dashboard;
        let is_ios = self.session.is_ios();
        let ctrl_shift = egui::Modifiers::CTRL.plus(egui::Modifiers::SHIFT);
        let ctrl_only = egui::Modifiers::CTRL;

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
            if is_active && !is_ios && i.consume_key(ctrl_shift, egui::Key::B) {
                toggle_privacy = true;
            }
            if is_active && !is_ios && i.consume_key(ctrl_shift, egui::Key::V) {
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
            if self.privacy_shield {
                if let Some(ref mut ctrl) = self.input_controller {
                    ctrl.release_pointer_if_down();
                }
            }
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
        self.spawn_device_scan(ctx.clone(), include_mdns_and_bt, measure_rtt, true);
        self.spawn_ios_scan(ctx);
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
        if self.scanning_devices || !self.session.has_discovery_client() {
            return;
        }
        self.scanning_devices = true;
        self.manual_scanning = manual;
        self.last_refresh_at = Instant::now();
        let pref = self.settings.connection_preference;
        let priority = self.settings.transport_priority;
        let preferred_hw = self.selected_hw_serial.clone();
        let tx = self.bg_tx.clone();

        self.session.spawn_discovery_scan(
            pref,
            priority,
            preferred_hw,
            include_mdns_and_bt,
            measure_rtt,
            move |res| {
                let _ = tx.send(BgEvent::Discovery(Box::new(res)));
                ctx.request_repaint();
            },
        );
    }

    fn ensure_discovery_ready(&mut self, busy_msg: String) -> bool {
        if !self.session.has_discovery_client() {
            self.wifi_feedback = Some((false, "ADB binary is missing".into()));
            return false;
        }
        self.wifi_busy = Some(busy_msg);
        self.wifi_feedback = None;
        true
    }

    fn trigger_enable_all_links_from_usb(&mut self, usb_serial: String, ctx: egui::Context) {
        if !self.ensure_discovery_ready(
            "Configuring Wi-Fi + scanning Bluetooth PAN links via USB...".into(),
        ) {
            return;
        }
        let tx = self.bg_tx.clone();
        self.session.spawn_enable_all_links(usb_serial, move |res| {
            let _ = tx.send(BgEvent::LinksProvisioned(res));
            ctx.request_repaint();
        });
    }

    fn trigger_connect_mdns(&mut self, service: MdnsAdbService, ctx: egui::Context) {
        let label = format!("Connecting to {} wirelessly...", service.friendly_name());
        if !self.ensure_discovery_ready(label) {
            return;
        }
        let tx = self.bg_tx.clone();
        self.session.spawn_connect_mdns(service, move |res| {
            let _ = tx.send(BgEvent::WifiConnected(res));
            ctx.request_repaint();
        });
    }

    fn trigger_pair_mdns(&mut self, service: MdnsAdbService, ctx: egui::Context) {
        let mut code = match validate_pairing_code(&self.pair_code) {
            Ok(c) => c,
            Err(e) => {
                self.wifi_feedback = Some((false, e.to_string()));
                return;
            }
        };

        // Overwrite and clear sensitive pairing code from memory immediately.
        zeroize_string(&mut self.pair_code);
        let label = format!("Pairing wirelessly with {}...", service.friendly_name());
        if !self.ensure_discovery_ready(label) {
            zeroize_string(&mut code);
            return;
        }
        let tx = self.bg_tx.clone();
        self.session.spawn_pair_mdns(service, code, move |res| {
            let _ = tx.send(BgEvent::WifiPaired(res));
            ctx.request_repaint();
        });
    }

    fn trigger_reconnect_remembered_wifi(&mut self, host: String, port: u16, ctx: egui::Context) {
        if !self.ensure_discovery_ready("Reconnecting wireless device...".into()) {
            return;
        }
        let tx = self.bg_tx.clone();
        self.session.spawn_connect_wifi(host, port, move |res| {
            let _ = tx.send(BgEvent::WifiConnected(res));
            ctx.request_repaint();
        });
    }

    fn trigger_wifi_disconnect(&mut self, serial: String, ctx: egui::Context) {
        if self.session.is_busy() {
            self.session.stop_session_sync();
            self.sync_input_controller();
        }
        if !self.ensure_discovery_ready("Disconnecting wireless link...".into()) {
            return;
        }
        let tx = self.bg_tx.clone();
        self.session.spawn_disconnect_link(serial, move |res| {
            let _ = tx.send(BgEvent::WifiDisconnected(res));
            ctx.request_repaint();
        });
    }

    fn start_mirroring_active_device(&mut self, ctx: &egui::Context) {
        if self.session.is_ios() {
            let Some(dev) = self.active_ios_device().cloned() else {
                return;
            };
            self.ios_manual_stop = false;
            self.ios_reconnect_after = None;
            self.ddi_import_feedback = None;
            self.last_frame_seq = 0;
            self.yuv_video_view.clear();
            self.phone_screen_off = false;
            self.session.start_session(
                SessionStartRequest {
                    device_id: dev.udid,
                    device_name: dev.name,
                    fallback_device_id: None,
                    audio_offload_device_id: None,
                },
                self.settings.clone(),
                ctx.clone(),
            );
            self.input_controller = None;
            self.active_view = ActiveView::Dashboard;
            return;
        }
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
            && TransportKind::from(device.connection_type) == TransportKind::Usb
        {
            device.wifi_serial.clone()
        } else {
            None
        };

        self.session.start_session(
            SessionStartRequest {
                device_id: device.serial.clone(),
                device_name: device.name.clone(),
                fallback_device_id: device.alternate_serial().map(str::to_string),
                audio_offload_device_id: offload_serial,
            },
            self.settings.clone(),
            ctx.clone(),
        );
        self.sync_input_controller();
        self.active_view = ActiveView::Dashboard;
    }

    pub(super) fn reconnect_active_device(&mut self, ctx: &egui::Context) {
        if self.session.is_ios() {
            // Mirror Stop + Start strictly in one click so old achlys-ios thread/decoder are fully joined.
            self.ios_reconnect_attempts = 0;
            self.ios_manual_stop = false;
            self.ios_reconnect_after = None;
            self.stop_mirroring_inner();
            self.start_mirroring_active_device(ctx);
        } else {
            self.session.clear_error_to_idle();
            self.start_mirroring_active_device(ctx);
        }
    }

    fn stop_mirroring(&mut self) {
        self.ios_manual_stop = true;
        self.ios_reconnect_attempts = 0;
        self.ios_reconnect_after = None;
        self.stop_mirroring_inner();
    }

    fn stop_mirroring_inner(&mut self) {
        self.session.stop_session_sync();
        zeroize_string(&mut self.pair_code);
        self.input_controller = None;
        self.last_frame_seq = 0;
        self.yuv_video_view.clear();
        self.stage_mode = StageMode::Normal;
        self.saved_normal_inner_size = None;
        self.pending_send_to_back_ticks = 0;
        self.privacy_shield = false;
        self.input_locked = false;
        self.phone_screen_off = false;
        self.benchmark_feedback = None;
    }

    pub(super) fn export_current_benchmark(&mut self, session_snap: &SessionSnapshot) {
        let captured_unix_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let resolution = if session_snap.metrics.video_width > 0 {
            format!(
                "{}x{}",
                session_snap.metrics.video_width, session_snap.metrics.video_height
            )
        } else {
            self.settings.resolution.label().to_string()
        };
        let snap = BenchmarkSnapshot {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            captured_unix_s,
            transport_mode: session_snap.metrics.transport_type.label().to_string(),
            multi_link_active: session_snap.metrics.multi_link_active,
            video_codec: session_snap.metrics.video_codec_label.clone(),
            decoder_backend: session_snap.metrics.decoder_backend.clone(),
            resolution,
            target_fps: self.settings.fps,
            totals: session_snap.metrics.totals.clone(),
            rates: session_snap.metrics.rates.clone(),
        };
        self.benchmark_feedback = Some(match export_benchmark_snapshot(&snap) {
            Ok(path) => (true, format!("Saved snapshot: {}", path.display())),
            Err(err) => (false, format!("Snapshot save failed: {err}")),
        });
    }

    fn sync_input_controller(&mut self) {
        if let Some(tx) = self.session.input_sender() {
            let mut ctrl = InputController::new(tx);
            ctrl.set_ios_mode(self.session.is_ios());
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
        let cur_snap = self.session.snapshot();
        let current_serial = cur_snap.metrics.serial;
        let cur_type = cur_snap.metrics.transport_type;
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

        let alt = matching_group.and_then(|g| match cur_type {
            TransportKind::Usb => g.wifi_serial.clone().or_else(|| g.bt_pan_serial.clone()),
            TransportKind::Wifi => g.usb_serial.clone().or_else(|| g.bt_pan_serial.clone()),
            TransportKind::BluetoothPan => g.usb_serial.clone().or_else(|| g.wifi_serial.clone()),
        });
        let offload = matching_group.and_then(|g| {
            if g.usb_serial.is_some() {
                g.wifi_serial.clone()
            } else {
                None
            }
        });
        self.session.update_fallback_target(alt);
        self.session.update_offload_target(offload);
    }

    fn poll_background_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                BgEvent::Discovery(boxed) => {
                    self.scanning_devices = false;
                    self.manual_scanning = false;
                    match *boxed {
                        Ok(snapshot) => {
                            self.adb_error = None;
                            if let Some(ref dev) = snapshot.active_device {
                                self.selected_hw_serial = Some(dev.hardware_serial.clone());
                                if let Some(ref wifi) = dev.wifi_serial {
                                    if let Some(ep) = parse_host_port_endpoint(wifi) {
                                        self.remembered_wifi_endpoint = Some(ep);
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
                BgEvent::IosDiscovery(devs) => {
                    self.ios_scanning = false;
                    self.ios_devices = devs;
                    // Keep selected_ios_udid remembered across unplug so replugging re-enables Reconnect.
                    if self.session.is_ios()
                        && self.selected_ios_udid.is_none()
                        && self.ios_devices.len() == 1
                    {
                        self.selected_ios_udid = Some(self.ios_devices[0].udid.clone());
                    }
                }
                BgEvent::DdiImported {
                    from_consent,
                    result,
                } => {
                    self.ddi_import_busy = false;
                    match result {
                        Ok(info) => {
                            let check_note = if info.verified_checksums {
                                "SHA-256 verified"
                            } else {
                                "checksum manifest unavailable for this build"
                            };
                            self.ddi_import_feedback = Some((
                                true,
                                format!(
                                    "Imported DDI into {} ({check_note}).",
                                    info.target_dir.display()
                                ),
                            ));
                            if from_consent {
                                self.session
                                    .respond_ddi_consent(DdiConsentDecision::RetryCache);
                            }
                        }
                        Err(msg) => {
                            if msg != "Folder selection cancelled." {
                                self.ddi_import_feedback = Some((false, msg));
                            }
                        }
                    }
                }
                BgEvent::LinksProvisioned(res) => {
                    self.wifi_busy = None;
                    match res {
                        Ok(report) => {
                            if let Some(ref target) = report.wifi_target {
                                if let Some(ep) = parse_host_port_endpoint(target) {
                                    self.remembered_wifi_endpoint = Some(ep);
                                }
                            }
                            if self.session.is_busy() {
                                self.session
                                    .update_offload_target(report.wifi_target.clone());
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
                BgEvent::WifiPaired(res) => {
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
                BgEvent::WifiConnected(res) => {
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
                BgEvent::WifiDisconnected(res) => {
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
            self.ios_reconnect_attempts = 0;
            self.ios_reconnect_after = None;
            // Never pause frame pulls when unfocused/minimized so OBS Window Capture & audio stay live.
            self.yuv_video_view
                .set_rotation_deg(session_snap.metrics.video_rotation_deg);
            self.pull_latest_video_frame();
            if self.input_controller.is_none() {
                self.sync_input_controller();
            }
        } else if matches!(
            session_snap.phase,
            SessionPhase::Idle | SessionPhase::Error(_)
        ) {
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
            self.spawn_ios_scan(ctx.clone());
            // Clear stale frame immediately so viewer never appears frozen on an old image.
            if self.session.is_ios() {
                self.last_frame_seq = 0;
                self.yuv_video_view.clear();
                let is_recoverable_ios = match &session_snap.phase {
                    SessionPhase::Error(msg) => {
                        !msg.starts_with("developer mode:")
                            && !msg.starts_with("DDI:")
                            && !msg.contains("screen is locked")
                            && !msg.contains("denied on iPhone")
                    }
                    _ => false,
                };
                if is_recoverable_ios
                    && self.ios_auto_reconnect
                    && !self.ios_manual_stop
                    && self.ios_reconnect_attempts < IOS_AUTO_RECONNECT_MAX_ATTEMPTS
                {
                    let delay_secs = (2 + self.ios_reconnect_attempts as u64).min(6);
                    self.ios_reconnect_after =
                        Some(Instant::now() + Duration::from_secs(delay_secs));
                }
            }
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
        // Bounded auto-reconnect when the same iPhone reappears after an unexpected unplug/drop.
        if self.session.is_ios()
            && self.ios_auto_reconnect
            && !self.ios_manual_stop
            && matches!(session_snap.phase, SessionPhase::Error(_))
            && self.active_ios_device().is_some()
            && self.ios_reconnect_attempts < IOS_AUTO_RECONNECT_MAX_ATTEMPTS
        {
            if let Some(when) = self.ios_reconnect_after {
                if Instant::now() >= when {
                    self.ios_reconnect_attempts += 1;
                    let delay_secs = (2 + self.ios_reconnect_attempts as u64).min(6);
                    self.ios_reconnect_after =
                        Some(Instant::now() + Duration::from_secs(delay_secs));
                    info!(
                        "Auto-reconnecting iPhone (attempt {}/{})",
                        self.ios_reconnect_attempts, IOS_AUTO_RECONNECT_MAX_ATTEMPTS
                    );
                    self.stop_mirroring_inner();
                    self.start_mirroring_active_device(ctx);
                }
            }
        }
        // Keep lightweight USB usbmuxd polling active for iOS so unplug/replug updates status in ~1.5s.
        if (!self.session.is_busy() || self.session.is_ios())
            && !self.ios_scanning
            && self.last_ios_scan_at.elapsed() >= IOS_DISCOVERY_INTERVAL
        {
            self.spawn_ios_scan(ctx.clone());
        }

        let header_state = self.header_visual_state(&session_snap);
        let ios_waiting_reconnect = self.session.is_ios() && self.ios_reconnect_after.is_some();
        let repaint_delay = if self.pending_send_to_back_ticks > 0 {
            Duration::from_millis(16)
        } else if ios_waiting_reconnect {
            Duration::from_millis(200)
        } else if matches!(
            header_state,
            header::HeaderVisualState::Disconnected | header::HeaderVisualState::Transitioning
        ) && !is_streaming
        {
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

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(pal.stage)
                            .inner_margin(egui::Margin::same(0)),
                    )
                    .show(ui, |ui| {
                        self.render_mirror_viewer(ui, &ctx, &pal, &session_snap, show_clean_stage);
                    });
            }
        }

        if let Some(req) = self.session.pending_ddi_consent() {
            self.render_ddi_consent_modal(&ctx, &pal, &req);
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        info!("Achlys Sync closing; stopping active session and cleaning up resources");
        zeroize_string(&mut self.pair_code);
        self.stop_mirroring();
        self.yuv_video_view.destroy_gl(gl);
        if let Some(ref android) = self.standby_android {
            android.shutdown_on_exit(self.settings.stop_adb_on_exit);
        }
        self.session
            .shutdown_on_exit(self.settings.stop_adb_on_exit);
    }
}

impl AchlysSyncApp {
    fn render_ddi_consent_modal(
        &mut self,
        ctx: &egui::Context,
        pal: &Palette,
        req: &DdiConsentRequest,
    ) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.ddi_import_feedback = None;
            self.session
                .respond_ddi_consent(DdiConsentDecision::Decline);
            return;
        }

        let screen = ctx.content_rect();
        egui::Area::new(egui::Id::unique("ddi_consent_scrim"))
            .order(egui::Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(155));
            });

        let is_corrupt = matches!(req.reason, DdiConsentReason::CorruptCache(_));
        let title = if is_corrupt {
            "Re-download Corrupted DDI?"
        } else {
            "Download Developer Disk Image (DDI)?"
        };
        let total_mib = req.total_bytes as f64 / (1024.0 * 1024.0);

        egui::Window::new(title)
            .id(egui::Id::unique("ddi_consent_window"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .fixed_size(egui::vec2(520.0, 0.0))
            .frame(
                egui::Frame::new()
                    .fill(pal.panel)
                    .stroke(egui::Stroke::new(1.0, pal.border))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::same(18)),
            )
            .show(ctx, |ui| {
                if let DdiConsentReason::CorruptCache(ref detail) = req.reason {
                    ui.colored_label(
                        pal.status_warn,
                        format!("Existing cached DDI failed verification and will not be mounted: {detail}"),
                    );
                    ui.add_space(8.0);
                }

                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "iOS {} ({}) needs a personalized Developer Disk Image to mirror over USB.",
                            req.ios_version, req.build_version
                        ))
                        .size(13.0)
                        .color(pal.text_primary),
                    )
                    .wrap(),
                );
                ui.add_space(10.0);

                egui::Frame::new()
                    .fill(pal.card)
                    .stroke(egui::Stroke::new(1.0, pal.border))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!("Source: {}", req.source_label))
                                .size(12.0)
                                .strong()
                                .color(pal.text_primary),
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&req.release_url)
                                    .size(11.0)
                                    .color(pal.text_secondary),
                            )
                            .wrap(),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "Total size: {total_mib:.1} MiB ({} bytes, 3 files verified with SHA-256)",
                                req.total_bytes
                            ))
                            .size(12.0)
                            .color(pal.text_primary),
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!(
                                    "Cache folder: {}",
                                    req.target_dir.display()
                                ))
                                .size(11.5)
                                .color(pal.text_secondary),
                            )
                            .wrap(),
                        );
                    });

                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "Note: First-time mounting also contacts Apple's TSS server over the internet to personalize this image for your iPhone. Subsequent sessions reuse the verified local cache offline.",
                        )
                        .size(11.5)
                        .color(pal.text_secondary),
                    )
                    .wrap(),
                );

                if let Some((ok, ref msg)) = self.ddi_import_feedback {
                    ui.add_space(8.0);
                    let color = if ok { pal.status_ok } else { pal.status_err };
                    ui.add(
                        egui::Label::new(egui::RichText::new(msg).size(11.5).color(color)).wrap(),
                    );
                }

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let dl_label = if is_corrupt {
                        "Re-download & Verify"
                    } else {
                        "Download & Verify"
                    };
                    if ui
                        .add_enabled(!self.ddi_import_busy, theme::primary_button(dl_label, pal))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.ddi_import_feedback = None;
                        self.session
                            .respond_ddi_consent(DdiConsentDecision::Download);
                    }
                    if ui
                        .add_enabled(
                            !self.ddi_import_busy,
                            egui::Button::new("Import Folder..."),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.trigger_ddi_manual_import(
                            ctx.clone(),
                            req.build_version.clone(),
                            true,
                        );
                    }
                    if ui
                        .add(egui::Button::new("Decline"))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.ddi_import_feedback = None;
                        self.session
                            .respond_ddi_consent(DdiConsentDecision::Decline);
                    }
                });
            });
    }
}

fn parse_host_port_endpoint(target: &str) -> Option<(String, u16)> {
    let (host, port_str) = target.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    Some((host.to_string(), port))
}
