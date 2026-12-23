use crate::adb::{AdbClient, DiscoverySnapshot, HybridProvisionReport, MdnsAdbService};
use crate::ios::{DdiConsentDecision, DdiConsentRequest, IosBackend};
use crate::mirror::decoder::LatestFrameSlot;
use crate::mirror::server::locate_scrcpy_server;
use crate::state::metrics::PipelineCounters;
use crate::state::session::SessionManager;
use crate::state::{AppError, ConnectionPreference, MirrorSettings};
use std::sync::Arc;
use thiserror::Error;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tracing::{error, warn};

/// Active transport link kind exposed to the UI without leaking ADB-specific types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Usb,
    Wifi,
    BluetoothPan,
}

impl TransportKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Usb => "USB",
            Self::Wifi => "Wi-Fi",
            Self::BluetoothPan => "Bluetooth PAN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavAction {
    Home,
    Back,
    RecentApps,
    Rotate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Hover,
}

/// Backend-neutral viewer input event translated to wire protocol inside each backend.
#[derive(Debug, Clone)]
pub enum InputEvent {
    Touch {
        phase: TouchPhase,
        x: i32,
        y: i32,
        screen_width: u16,
        screen_height: u16,
        touch_simulation: bool,
    },
    Scroll {
        x: i32,
        y: i32,
        screen_width: u16,
        screen_height: u16,
        hscroll: f32,
        vscroll: f32,
    },
    Key {
        key: egui::Key,
        pressed: bool,
        repeat: bool,
        modifiers: egui::Modifiers,
    },
    Text(String),
    Nav(NavAction),
    SetClipboard {
        text: String,
        paste: bool,
    },
    SetDisplayPower(bool),
    ResetVideo,
}

impl InputEvent {
    pub fn is_droppable_motion(&self) -> bool {
        matches!(
            self,
            Self::Touch {
                phase: TouchPhase::Move | TouchPhase::Hover,
                ..
            } | Self::Scroll { .. }
        )
    }
}

/// Common session-level error separated from ADB/scrcpy-specific `AppError` variants.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SessionError {
    #[error("Stream connection error: {0}")]
    Stream(String),

    #[error("Video decoder error: {0}")]
    Decoder(String),

    #[error("Audio unavailable: {0}")]
    Audio(String),

    #[error("{0}")]
    Backend(String),
}

impl From<AppError> for SessionError {
    fn from(err: AppError) -> Self {
        match err {
            AppError::StreamError(msg) => Self::Stream(msg),
            AppError::DecoderError(msg) => Self::Decoder(msg),
            AppError::AudioError(msg) => Self::Audio(msg),
            other => Self::Backend(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionPhase {
    Idle,
    Starting(String),
    Active,
    Stopping,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct SessionMetrics {
    pub device_name: String,
    pub serial: String,
    pub transport_type: TransportKind,
    pub video_transport: Option<TransportKind>,
    pub audio_transport: Option<TransportKind>,
    pub multi_link_active: bool,
    pub video_codec_label: String,
    pub video_width: u32,
    pub video_height: u32,
    pub video_rotation_deg: u16,
    pub video_bitrate_mbps: f32,
    pub fps: f32,
    pub decode_latency_ms: f32,
    pub decoder_backend: String,
    pub audio_active: bool,
    pub audio_note: Option<String>,
    pub totals: crate::state::metrics::CounterTotals,
    pub rates: crate::state::metrics::ComputedRates,
}

impl Default for SessionMetrics {
    fn default() -> Self {
        Self {
            device_name: String::new(),
            serial: String::new(),
            transport_type: TransportKind::Usb,
            video_transport: None,
            audio_transport: None,
            multi_link_active: false,
            video_codec_label: String::from("H.264 (AVC)"),
            video_width: 0,
            video_height: 0,
            video_rotation_deg: 0,
            video_bitrate_mbps: 0.0,
            fps: 0.0,
            decode_latency_ms: 0.0,
            decoder_backend: String::from("Automatic"),
            audio_active: false,
            audio_note: None,
            totals: crate::state::metrics::CounterTotals::default(),
            rates: crate::state::metrics::ComputedRates::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub phase: SessionPhase,
    pub metrics: SessionMetrics,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            phase: SessionPhase::Idle,
            metrics: SessionMetrics::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionStartRequest {
    pub device_id: String,
    pub device_name: String,
    pub fallback_device_id: Option<String>,
    pub audio_offload_device_id: Option<String>,
}

/// Android implementation backing `DeviceBackend::Android`.
pub struct AndroidBackend {
    adb: Option<AdbClient>,
    runtime: Handle,
    session: SessionManager,
}

/// Device backend seam isolating Android (ADB/scrcpy) and iOS (CoreDevice/idevice) runtimes.
pub enum DeviceBackend {
    Android(AndroidBackend),
    Ios(IosBackend),
}

impl DeviceBackend {
    pub fn new_android(runtime: Handle, settings: &MirrorSettings) -> (Self, Vec<String>) {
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

        let session_adb = adb
            .clone()
            .unwrap_or_else(|| AdbClient::with_path("adb".into()));
        let session = SessionManager::new(runtime.clone(), session_adb, settings);
        (
            Self::Android(AndroidBackend {
                adb,
                runtime,
                session,
            }),
            startup_warnings,
        )
    }

    pub fn new_ios(
        runtime: Handle,
        counters: Arc<PipelineCounters>,
        latest_frame: Arc<LatestFrameSlot>,
    ) -> Self {
        Self::Ios(IosBackend::new(runtime, counters, latest_frame))
    }

    pub fn is_ios(&self) -> bool {
        matches!(self, Self::Ios(_))
    }

    pub fn counters(&self) -> Arc<PipelineCounters> {
        match self {
            Self::Android(b) => b.session.counters(),
            Self::Ios(b) => b.counters(),
        }
    }

    pub fn latest_frame_slot(&self) -> Arc<LatestFrameSlot> {
        match self {
            Self::Android(b) => b.session.latest_frame_slot(),
            Self::Ios(b) => b.latest_frame_slot(),
        }
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        match self {
            Self::Android(b) => b.session.snapshot(),
            Self::Ios(b) => b.snapshot(),
        }
    }

    pub fn is_busy(&self) -> bool {
        match self {
            Self::Android(b) => b.session.is_busy(),
            Self::Ios(b) => b.is_busy(),
        }
    }

    pub fn input_sender(&self) -> Option<mpsc::Sender<InputEvent>> {
        match self {
            Self::Android(b) => b.session.input_sender(),
            Self::Ios(b) => b.input_sender(),
        }
    }

    pub fn pending_ddi_consent(&self) -> Option<DdiConsentRequest> {
        match self {
            Self::Android(_) => None,
            Self::Ios(b) => b.pending_ddi_consent(),
        }
    }

    pub fn respond_ddi_consent(&self, decision: DdiConsentDecision) {
        if let Self::Ios(b) = self {
            b.respond_ddi_consent(decision);
        }
    }

    pub fn set_audio_volume(&self, volume: f32) {
        match self {
            Self::Android(b) => b.session.set_audio_volume(volume),
            Self::Ios(b) => b.set_audio_volume(volume),
        }
    }

    pub fn set_audio_muted(&self, muted: bool) {
        match self {
            Self::Android(b) => b.session.set_audio_muted(muted),
            Self::Ios(b) => b.set_audio_muted(muted),
        }
    }

    pub fn reload_settings(&self, settings: MirrorSettings) {
        match self {
            Self::Android(b) => b.session.reload_settings(settings),
            Self::Ios(b) => b.reload_settings(&settings),
        }
    }

    pub fn switch_transport(&self, target_id: String) {
        if let Self::Android(b) = self {
            b.session.switch_transport(target_id);
        }
    }

    pub fn update_fallback_target(&self, fallback: Option<String>) {
        if let Self::Android(b) = self {
            b.session.update_fallback_serial(fallback);
        }
    }

    pub fn update_offload_target(&self, offload: Option<String>) {
        if let Self::Android(b) = self {
            b.session.update_offload_serial(offload);
        }
    }

    pub fn start_session(
        &mut self,
        req: SessionStartRequest,
        settings: MirrorSettings,
        egui_ctx: egui::Context,
    ) {
        match self {
            Self::Android(b) => b.session.start_session(
                req.device_id,
                req.device_name,
                req.fallback_device_id,
                req.audio_offload_device_id,
                settings,
                egui_ctx,
            ),
            Self::Ios(b) => b.start_session(req.device_id, req.device_name, settings, egui_ctx),
        }
    }

    pub fn stop_session_sync(&mut self) {
        match self {
            Self::Android(b) => b.session.stop_session_sync(),
            Self::Ios(b) => b.stop_session_sync(),
        }
    }

    pub fn clear_error_to_idle(&mut self) {
        match self {
            Self::Android(b) => b.session.clear_error_to_idle(),
            Self::Ios(b) => b.clear_error_to_idle(),
        }
    }

    pub fn shutdown_on_exit(&self, stop_daemon: bool) {
        if let Self::Android(b) = self {
            if stop_daemon {
                if let Some(ref adb) = b.adb {
                    adb.kill_server_blocking();
                }
            }
        }
    }

    pub fn has_discovery_client(&self) -> bool {
        match self {
            Self::Android(b) => b.adb.is_some(),
            Self::Ios(_) => false,
        }
    }

    pub fn spawn_discovery_scan(
        &self,
        pref: ConnectionPreference,
        priority: crate::adb::PreferredTransport,
        preferred_hw: Option<String>,
        include_mdns_and_bt: bool,
        measure_rtt: bool,
        on_done: impl FnOnce(Result<DiscoverySnapshot, String>) + Send + 'static,
    ) -> bool {
        let Self::Android(b) = self else {
            return false;
        };
        let Some(adb) = b.adb.clone() else {
            return false;
        };
        b.runtime.spawn(async move {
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
            on_done(res);
        });
        true
    }

    pub fn spawn_enable_all_links(
        &self,
        usb_serial: String,
        on_done: impl FnOnce(Result<HybridProvisionReport, String>) + Send + 'static,
    ) -> bool {
        let Self::Android(b) = self else {
            return false;
        };
        let Some(adb) = b.adb.clone() else {
            return false;
        };
        b.runtime.spawn(async move {
            let res = adb
                .enable_all_links_from_usb(&usb_serial)
                .await
                .map_err(|e| e.to_string());
            on_done(res);
        });
        true
    }

    pub fn spawn_connect_mdns(
        &self,
        service: MdnsAdbService,
        on_done: impl FnOnce(Result<String, String>) + Send + 'static,
    ) -> bool {
        let Self::Android(b) = self else {
            return false;
        };
        let Some(adb) = b.adb.clone() else {
            return false;
        };
        b.runtime.spawn(async move {
            let res = adb
                .connect_mdns_service(&service)
                .await
                .map_err(|e| e.to_string());
            on_done(res);
        });
        true
    }

    pub fn spawn_pair_mdns(
        &self,
        service: MdnsAdbService,
        mut code: String,
        on_done: impl FnOnce(Result<String, String>) + Send + 'static,
    ) -> bool {
        let Self::Android(b) = self else {
            crate::adb::zeroize_string(&mut code);
            return false;
        };
        let Some(adb) = b.adb.clone() else {
            crate::adb::zeroize_string(&mut code);
            return false;
        };
        b.runtime.spawn(async move {
            let res = adb.pair_mdns_service(&service, &code).await;
            crate::adb::zeroize_string(&mut code);
            on_done(res.map_err(|e| e.to_string()));
        });
        true
    }

    pub fn spawn_connect_wifi(
        &self,
        host: String,
        port: u16,
        on_done: impl FnOnce(Result<String, String>) + Send + 'static,
    ) -> bool {
        let Self::Android(b) = self else {
            return false;
        };
        let Some(adb) = b.adb.clone() else {
            return false;
        };
        b.runtime.spawn(async move {
            let res = adb.connect(&host, port).await.map_err(|e| e.to_string());
            on_done(res);
        });
        true
    }

    pub fn spawn_disconnect_link(
        &self,
        serial: String,
        on_done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) -> bool {
        let Self::Android(b) = self else {
            return false;
        };
        let Some(adb) = b.adb.clone() else {
            return false;
        };
        b.runtime.spawn(async move {
            let res = adb.disconnect(&serial).await.map_err(|e| e.to_string());
            on_done(res);
        });
        true
    }
}
