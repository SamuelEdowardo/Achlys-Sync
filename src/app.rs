use crate::adb::{
    validate_pairing_code, AdbClient, AndroidDeviceInfo, ConnectionType, DiscoverySnapshot,
    MdnsAdbService, MdnsServiceKind, PreferredTransport,
};
use crate::input::{compute_content_rect, InputController, NavAction};
use crate::mirror::decoder::verify_ffmpeg_runtime;
use crate::mirror::server::locate_scrcpy_server;
use crate::state::session::{SessionManager, SessionPhase, SessionSnapshot};
use crate::state::{
    BitrateMode, ConnectionPreference, HwDecodeMode, MirrorSettings, ResolutionPreset, ThemeMode,
};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tracing::{error, info, warn};

const AUTO_REFRESH_INTERVAL: Duration = Duration::from_millis(2500);
const BRAND_LOGO_RGBA_64: &[u8] = include_bytes!("../assets/achlys-sync-64.rgba");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveView {
    Dashboard,
    Settings,
}

enum BgEvent {
    DiscoveryDone(Result<DiscoverySnapshot, String>),
    EnableWifiDone(Result<String, String>),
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
    transport_priority: PreferredTransport,
    scanning_devices: bool,
    last_refresh_at: Instant,
    adb_error: Option<String>,
    auto_started_serial: Option<String>,

    // Zero-IP wireless pairing and in-memory reconnect target (never persisted to disk).
    selected_pairing_service: Option<String>,
    pair_code: String,
    remembered_wifi_endpoint: Option<(String, u16)>,
    wifi_busy: Option<String>,
    wifi_feedback: Option<(bool, String)>,

    // Mirror viewer texture and input controller.
    mirror_texture: Option<egui::TextureHandle>,
    last_frame_seq: u64,
    recycled_image: Option<egui::ColorImage>,
    input_controller: Option<InputController>,
    touch_simulation: bool,
    applied_theme: Option<ThemeMode>,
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
            transport_priority: PreferredTransport::AutoUsbFirst,
            scanning_devices: false,
            last_refresh_at: Instant::now() - AUTO_REFRESH_INTERVAL,
            adb_error: None,
            auto_started_serial: None,
            selected_pairing_service: None,
            pair_code: String::new(),
            remembered_wifi_endpoint: None,
            wifi_busy: None,
            wifi_feedback: None,
            mirror_texture: None,
            last_frame_seq: 0,
            recycled_image: None,
            input_controller: None,
            touch_simulation: true,
            applied_theme: None,
        };

        app.apply_theme(&cc.egui_ctx);
        app.trigger_device_refresh(cc.egui_ctx.clone());
        app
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

    fn trigger_device_refresh(&mut self, ctx: egui::Context) {
        if self.scanning_devices {
            return;
        }
        let Some(adb) = self.adb.clone() else {
            return;
        };
        self.scanning_devices = true;
        self.last_refresh_at = Instant::now();
        let pref = self.settings.connection_preference;
        let priority = self.transport_priority;
        let preferred_hw = self.selected_hw_serial.clone();
        let tx = self.bg_tx.clone();

        self.runtime.spawn(async move {
            let res = adb
                .refresh_snapshot(pref, priority, preferred_hw.as_deref())
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::DiscoveryDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_enable_wifi_from_usb(&mut self, usb_serial: String, ctx: egui::Context) {
        let Some(adb) = self.adb.clone() else {
            self.wifi_feedback = Some((false, "ADB binary is missing".into()));
            return;
        };
        self.wifi_busy = Some("Detecting phone Wi-Fi and enabling wireless ADB via USB...".into());
        self.wifi_feedback = None;
        let tx = self.bg_tx.clone();

        self.runtime.spawn(async move {
            let res = adb
                .enable_wifi_from_usb(&usb_serial)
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
        self.mirror_texture = None;
        self.session.start_session(
            device.serial.clone(),
            device.name.clone(),
            device.alternate_serial().map(str::to_string),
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
        self.mirror_texture = None;
    }

    fn sync_input_controller(&mut self) {
        if let Some(tx) = self.session.control_sender() {
            let mut ctrl = InputController::new(tx);
            ctrl.set_touch_simulation(self.touch_simulation);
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
                ConnectionType::Usb => g.wifi_serial.clone(),
                ConnectionType::Wifi => g.usb_serial.clone(),
            }
        });
        self.session.update_fallback_serial(alt);
    }

    fn poll_background_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                BgEvent::DiscoveryDone(res) => {
                    self.scanning_devices = false;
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
                }
                BgEvent::EnableWifiDone(res) => {
                    self.wifi_busy = None;
                    match res {
                        Ok(target) => {
                            if let Some((h, p_str)) = target.rsplit_once(':') {
                                if let Ok(port) = p_str.parse::<u16>() {
                                    self.remembered_wifi_endpoint = Some((h.to_string(), port));
                                }
                            }
                            info!("Hybrid USB + Wi-Fi enabled");
                            self.wifi_feedback = Some((
                                true,
                                "Wi-Fi link enabled via USB. Both USB and Wi-Fi are now active for this phone.".into(),
                            ));
                            self.trigger_device_refresh(ctx.clone());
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
                            self.trigger_device_refresh(ctx.clone());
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
                            self.trigger_device_refresh(ctx.clone());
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
                            self.wifi_feedback = Some((true, "Wireless device disconnected".into()));
                            self.trigger_device_refresh(ctx.clone());
                        }
                        Err(err) => {
                            self.wifi_feedback = Some((false, err));
                        }
                    }
                }
            }
        }
    }

    fn pull_latest_video_frame(&mut self, ctx: &egui::Context) {
        let slot = self.session.latest_frame_slot();
        let recycle = self.recycled_image.take();
        if let Some(frame) = slot.take_if_newer(self.last_frame_seq, recycle) {
            self.last_frame_seq = frame.seq;
            if let Some(tex) = self.mirror_texture.as_mut() {
                tex.set(frame.image, egui::TextureOptions::LINEAR);
            } else {
                self.mirror_texture = Some(ctx.load_texture(
                    "android_mirror_frame",
                    frame.image,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
    }
}

impl eframe::App for AchlysSyncApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_theme(ctx);
        self.poll_background_events(ctx);

        let session_snap = self.session.snapshot();
        if matches!(session_snap.phase, SessionPhase::Active) {
            self.pull_latest_video_frame(ctx);
            if self.input_controller.is_none() {
                self.sync_input_controller();
            }
        } else if matches!(session_snap.phase, SessionPhase::Idle | SessionPhase::Error(_)) {
            if self.input_controller.is_some() {
                self.input_controller = None;
            }
        }

        if self.active_view == ActiveView::Settings
            && ctx.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.active_view = ActiveView::Dashboard;
        }

        if !self.scanning_devices && self.last_refresh_at.elapsed() >= AUTO_REFRESH_INTERVAL {
            self.trigger_device_refresh(ctx.clone());
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let pal = Palette::for_theme(self.settings.theme);
        let session_snap = self.session.snapshot();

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
                        ui.colored_label(pal.status_err, format!("Runtime dependency issue: {w}"));
                    }
                });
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

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(pal.stage)
                            .inner_margin(egui::Margin::same(0)),
                    )
                    .show(ui, |ui| {
                        self.render_mirror_viewer(ui, &ctx, &pal, &session_snap);
                    });
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        info!("Achlys Sync closing; stopping active session and cleaning up resources");
        self.stop_mirroring();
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
                        SessionPhase::Active => (
                            pal.status_ok,
                            format!(
                                "Mirroring live ({})",
                                session_snap.metrics.transport_type.label()
                            ),
                        ),
                        SessionPhase::Starting(_) => (pal.status_warn, "Connecting stream".into()),
                        SessionPhase::Stopping => (pal.status_warn, "Stopping stream".into()),
                        SessionPhase::Error(_) => (pal.status_err, "Session error".into()),
                        SessionPhase::Idle => {
                            if let Some(ref dev) = self.discovery.active_device {
                                if dev.has_dual_transport() {
                                    (pal.status_ok, "Hybrid USB + Wi-Fi ready".into())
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

                        let refresh_label = if self.scanning_devices {
                            "Scanning..."
                        } else {
                            "Refresh"
                        };
                        if ui
                            .add_enabled(!self.scanning_devices, egui::Button::new(refresh_label))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.trigger_device_refresh(ctx.clone());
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
                        self.trigger_device_refresh(ctx.clone());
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
                        self.trigger_device_refresh(ctx.clone());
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
                        self.trigger_device_refresh(ctx.clone());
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
                            self.trigger_device_refresh(ctx.clone());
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

                        let transport_display = if matches!(session_snap.phase, SessionPhase::Active) {
                            if dev.has_dual_transport() {
                                match session_snap.metrics.transport_type {
                                    ConnectionType::Usb => "USB + Wi-Fi (USB active)",
                                    ConnectionType::Wifi => "USB + Wi-Fi (Wi-Fi active)",
                                }
                            } else {
                                session_snap.metrics.transport_type.label()
                            }
                        } else {
                            dev.transport_label()
                        };

                        let rows = [
                            ("Device Name", dev.name.as_str()),
                            ("Device Model", dev.model.as_str()),
                            ("Android Version", dev.android_version.as_str()),
                            ("Transport", transport_display),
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

                if let (Some(usb), Some(wifi)) = (&dev.usb_serial, &dev.wifi_serial) {
                    ui.label(
                        egui::RichText::new("Hybrid Link (USB + Wi-Fi active on same phone)")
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
                        if ui
                            .selectable_label(active_type == ConnectionType::Usb, "Use USB")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.transport_priority = PreferredTransport::AutoUsbFirst;
                            if is_streaming {
                                self.session.switch_transport(usb.clone());
                            } else {
                                self.trigger_device_refresh(ctx.clone());
                            }
                        }
                        if ui
                            .selectable_label(active_type == ConnectionType::Wifi, "Use Wi-Fi")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.transport_priority = PreferredTransport::WifiFirst;
                            if is_streaming {
                                self.session.switch_transport(wifi.clone());
                            } else {
                                self.trigger_device_refresh(ctx.clone());
                            }
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new("Drop Wi-Fi"))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.trigger_wifi_disconnect(wifi.clone(), ctx.clone());
                        }
                    });
                } else if let Some(ref usb) = dev.usb_serial {
                    let bridge_btn = egui::Button::new(
                        egui::RichText::new("Enable Wi-Fi via USB").color(pal.accent_text),
                    )
                    .fill(pal.accent);
                    if ui
                        .add_enabled(!busy, bridge_btn)
                        .on_hover_text("Automatically configures wireless ADB over this USB cable without needing any IP address, so you can combine or unplug USB anytime.")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.trigger_enable_wifi_from_usb(usb.clone(), ctx.clone());
                    }
                } else if let Some(ref wifi) = dev.wifi_serial {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!busy, egui::Button::new("Disconnect Wi-Fi"))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.trigger_wifi_disconnect(wifi.clone(), ctx.clone());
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
                egui::RichText::new("Wireless Sync (No IP Required)")
                    .size(14.0)
                    .strong()
                    .color(pal.text_primary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(!self.scanning_devices, egui::Button::new("Scan Wi-Fi"))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.trigger_device_refresh(ctx.clone());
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
    ) {
        match &session_snap.phase {
            SessionPhase::Active => {
                egui::Panel::bottom("viewer_controls")
                    .frame(
                        egui::Frame::new()
                            .fill(pal.panel)
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .stroke(egui::Stroke::new(1.0, pal.border)),
                    )
                    .show(ui, |ui| {
                        self.render_viewer_controls(ui, pal, session_snap);
                    });

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(pal.stage)
                            .inner_margin(egui::Margin::same(8)),
                    )
                    .show(ui, |ui| {
                        let avail = ui.available_rect_before_wrap();
                        let aw = session_snap.metrics.video_width;
                        let ah = session_snap.metrics.video_height;

                        if let Some(ref tex) = self.mirror_texture {
                            let content = compute_content_rect(avail, aw, ah);
                            let content_egui = content.to_egui_rect();
                            ui.painter().image(
                                tex.id(),
                                content_egui,
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                egui::Color32::WHITE,
                            );

                            let response = ui.interact(
                                content_egui,
                                ui.scope_id().with("mirror_surface"),
                                egui::Sense::click_and_drag(),
                            );
                            if response.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if let Some(ref mut ctrl) = self.input_controller {
                                ctrl.handle_viewer_input(ui, &response, content, aw, ah);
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
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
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
                .button("Recent Apps")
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

            if let Some(ref dev) = self.discovery.active_device {
                if dev.has_dual_transport() {
                    ui.separator();
                    let cur_type = session_snap.metrics.transport_type;
                    let (btn_label, target) = match cur_type {
                        ConnectionType::Usb => ("Switch to Wi-Fi", dev.wifi_serial.clone()),
                        ConnectionType::Wifi => ("Switch to USB", dev.usb_serial.clone()),
                    };
                    if let Some(t) = target {
                        if ui
                            .button(btn_label)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.transport_priority = match cur_type {
                                ConnectionType::Usb => PreferredTransport::WifiFirst,
                                ConnectionType::Wifi => PreferredTransport::AutoUsbFirst,
                            };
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

                if let Some(ref note) = session_snap.metrics.audio_note {
                    ui.colored_label(pal.status_warn, note);
                } else if session_snap.metrics.audio_active {
                    ui.label(
                        egui::RichText::new("Audio live")
                            .size(11.5)
                            .color(pal.status_ok),
                    );
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let res_text = if session_snap.metrics.video_width > 0 {
                    format!(
                        "{}x{} | {:.1} FPS | {:.1} ms | {} | {}",
                        session_snap.metrics.video_width,
                        session_snap.metrics.video_height,
                        session_snap.metrics.fps,
                        session_snap.metrics.decode_latency_ms,
                        session_snap.metrics.decoder_backend,
                        session_snap.metrics.transport_type.label(),
                    )
                } else {
                    "Waiting for stream telemetry".into()
                };
                ui.label(
                    egui::RichText::new(res_text)
                        .size(12.0)
                        .color(pal.text_secondary),
                );
            });
        });
    }

    fn render_settings_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        pal: &Palette,
        session_snap: &SessionSnapshot,
    ) {
        ui.set_max_width(580.0);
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

        if matches!(
            session_snap.phase,
            SessionPhase::Active | SessionPhase::Starting(_)
        ) {
            ui.colored_label(
                pal.status_warn,
                "Stream parameter changes apply the next time you start mirroring.",
            );
            ui.add_space(6.0);
        }

        let mut dirty = false;
        let mut live_audio_changed = false;

        egui::Frame::new()
            .fill(pal.panel)
            .stroke(egui::Stroke::new(1.0, pal.border))
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([20.0, 12.0])
                    .show(ui, |ui| {
                        ui.label("Resolution");
                        egui::ComboBox::from_id_salt("res_combo")
                            .selected_text(self.settings.resolution.label())
                            .show_ui(ui, |ui| {
                                for preset in [
                                    ResolutionPreset::Native,
                                    ResolutionPreset::Max1080p,
                                    ResolutionPreset::Max720p,
                                ] {
                                    dirty |= ui
                                        .selectable_value(
                                            &mut self.settings.resolution,
                                            preset,
                                            preset.label(),
                                        )
                                        .changed();
                                }
                            });
                        ui.end_row();

                        ui.label("Target FPS");
                        dirty |= ui
                            .add(
                                egui::DragValue::new(&mut self.settings.fps)
                                    .range(1..=240)
                                    .suffix(" FPS"),
                            )
                            .changed();
                        ui.end_row();

                        ui.label("Bitrate");
                        ui.horizontal(|ui| {
                            let mut is_auto = matches!(self.settings.bitrate, BitrateMode::Automatic);
                            if ui.checkbox(&mut is_auto, "Automatic (8 Mbps)").changed() {
                                self.settings.bitrate = if is_auto {
                                    BitrateMode::Automatic
                                } else {
                                    BitrateMode::ManualMbps(self.draft_bitrate_mbps.clamp(2, 50))
                                };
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
                                    dirty = true;
                                }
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
                                        self.trigger_device_refresh(ctx.clone());
                                    }
                                }
                            });
                        ui.end_row();

                        ui.label("USB + Wi-Fi Failover");
                        dirty |= ui
                            .checkbox(
                                &mut self.settings.hybrid_failover,
                                "Auto-switch to Wi-Fi if USB disconnects mid-session",
                            )
                            .changed();
                        ui.end_row();

                        ui.label("Hardware Decoding");
                        egui::ComboBox::from_id_salt("hwdec_combo")
                            .selected_text(self.settings.hw_decode.label())
                            .show_ui(ui, |ui| {
                                for mode in [HwDecodeMode::Automatic, HwDecodeMode::SoftwareOnly] {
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

                        ui.label("Start on Connect");
                        dirty |= ui
                            .checkbox(
                                &mut self.settings.start_on_connect,
                                "Automatically start mirroring when an authorized device connects",
                            )
                            .changed();
                        ui.end_row();

                        ui.label("Appearance");
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_value(&mut self.settings.theme, ThemeMode::Dark, "Dark")
                                .changed()
                            {
                                dirty = true;
                            }
                            if ui
                                .selectable_value(&mut self.settings.theme, ThemeMode::Light, "Light")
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
            if live_audio_changed
                && matches!(
                    session_snap.phase,
                    SessionPhase::Active | SessionPhase::Starting(_)
                )
            {
                self.session.reload_settings(self.settings.clone());
            }
            self.apply_theme(ctx);
        }

        ui.add_space(16.0);
        ui.label(
            egui::RichText::new(
                "Achlys Sync runs 100% offline. No telemetry, cloud sync, or pairing credentials are stored or sent externally.",
            )
            .size(12.0)
            .color(pal.text_secondary),
        );
    }
}
