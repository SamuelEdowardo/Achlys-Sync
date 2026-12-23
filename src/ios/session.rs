use crate::ios::audio::{
    parse_audio_server_status, run_ios_audio_worker, IosAudioConfig, IOS_AUDIO_CHANNELS,
    IOS_AUDIO_CHANNEL_CAP, IOS_AUDIO_SAMPLE_RATE,
};
use crate::ios::ddi::{
    appdata_ddi_target_dir, copy_ddi_to_dir, download_and_verify_ddi, locate_verified_local_ddi,
    lookup_ddi_manifest, DdiCacheValidation, DdiConsentDecision, DdiConsentReason,
    DdiConsentRequest, DdiDownloadError, DDI_REQUIRED_FILES,
};
use crate::ios::hid::{run_ios_hid_worker, HidWorkerState, IosHidBridge};
use crate::mirror::decoder::LatestFrameSlot;
use crate::mirror::protocol::CODEC_ID_H265;
use crate::mirror::video::{PacketPool, VideoEvent, VideoPacket};
use crate::mirror::VideoDecoderRunner;
use crate::state::backend::{
    InputEvent, SessionMetrics, SessionPhase, SessionSnapshot, TransportKind,
};
use crate::state::metrics::{PipelineCounters, ProcessTelemetrySampler, RateTracker};
use crate::state::MirrorSettings;
use idevice::amfi::AmfiClient;
use idevice::core_device::{
    build_frame_ack, build_keyframe_request, build_liveness, build_rctl, build_screen_audio_offer,
    build_screen_video_offer, build_start_audio_parameters, build_start_video_parameters, is_rtcp,
    CallInfoBlob, DisplayServiceClient, HevcDepacketizer, ReportBlock, RtpPacket, SenderReport,
};
use idevice::core_device_proxy::CoreDeviceProxy;
use idevice::lockdown::LockdownClient;
use idevice::mobile_image_mounter::ImageMounter;
use idevice::pairing_file::PairingFile;
use idevice::provider::IdeviceProvider;
use idevice::rsd::RsdHandshake;
use idevice::springboardservices::{InterfaceOrientation, SpringBoardServicesClient};
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection};
use idevice::{Idevice, IdeviceError, IdeviceService, RsdService};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch, Notify};
use tracing::{debug, info, warn};

/// Controller feature mask accepted by CoreDevice screen sharing negotiation.
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
// Bounded queue sized to absorb the initial burst while orientation/HID attach without dropping P-frames.
const VIDEO_PACKET_CHANNEL_CAP: usize = 64;
const INPUT_EVENT_CHANNEL_CAP: usize = 64;
const DISPLAY_CONNECT_RETRIES: u32 = 4;
const DISPLAY_CONNECT_RETRY_DELAY: Duration = Duration::from_millis(800);
const RTCP_LIVENESS_INTERVAL: Duration = Duration::from_secs(1);
const RTCP_RCTL_INTERVAL: Duration = Duration::from_millis(50);
const ORIENTATION_POLL_INTERVAL: Duration = Duration::from_millis(350);
const METRICS_TICK_INTERVAL: Duration = Duration::from_millis(500);
const RECOVERY_TICK_INTERVAL: Duration = Duration::from_millis(250);
const STARTUP_KF_MAX_ATTEMPTS: u32 = 8;
const RECOVERY_KF_COOLDOWN: Duration = Duration::from_millis(500);
const DEC_STALL_RECOVER_AFTER: Duration = Duration::from_millis(1000);
const DEC_STALL_MAX_ATTEMPTS: u32 = 5;
const USB_PRESENCE_CHECK_INTERVAL: Duration = Duration::from_millis(1200);
const STREAM_STALL_PROBE_AFTER: Duration = Duration::from_secs(3);
const CONTROL_RPC_TIMEOUT: Duration = Duration::from_millis(1000);
const STAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const STREAM_START_TIMEOUT: Duration = Duration::from_secs(10);
const DDI_MOUNT_TIMEOUT: Duration = Duration::from_secs(45);
const NO_INITIAL_RTP_TIMEOUT: Duration = Duration::from_secs(8);
const STREAM_SILENT_FATAL_AFTER: Duration = Duration::from_secs(6);
const STOP_STREAM_TIMEOUT: Duration = Duration::from_millis(500);
const WORKER_STOP_TIMEOUT: Duration = Duration::from_millis(1400);
const AUX_WORKER_STOP_TIMEOUT: Duration = Duration::from_millis(200);
const DECODER_JOIN_TIMEOUT: Duration = Duration::from_millis(500);
const THREAD_JOIN_TIMEOUT: Duration = Duration::from_secs(4);
const BACKPRESSURE_DROP_TIMEOUT: Duration = Duration::from_millis(350);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchdogAction {
    Ok,
    ProbeAndKeyframe,
    FatalNoInitialRtp,
    FatalStreamSilent,
}

fn evaluate_media_watchdog(
    has_received_rtp: bool,
    elapsed_since_start: Duration,
    elapsed_since_last_rtp: Duration,
    gesture_active: bool,
) -> WatchdogAction {
    if gesture_active {
        return WatchdogAction::Ok;
    }
    if !has_received_rtp {
        if elapsed_since_start >= NO_INITIAL_RTP_TIMEOUT {
            return WatchdogAction::FatalNoInitialRtp;
        }
        return WatchdogAction::Ok;
    }
    if elapsed_since_last_rtp >= STREAM_SILENT_FATAL_AFTER {
        WatchdogAction::FatalStreamSilent
    } else if elapsed_since_last_rtp >= STREAM_STALL_PROBE_AFTER {
        WatchdogAction::ProbeAndKeyframe
    } else {
        WatchdogAction::Ok
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryAction {
    None,
    StartupKeyframe,
    FlushAndKeyframe(&'static str),
}

#[derive(Debug, Clone, Copy)]
struct RecoveryState {
    aus: u64,
    decoded: u64,
    bp_drops: u64,
    dec_stalled_for: Duration,
    since_last_kf: Duration,
    startup_kf_sent: u32,
    stall_kf_sent: u32,
}

fn evaluate_decoder_recovery(state: RecoveryState) -> RecoveryAction {
    // 1. Immediate IDR request on backpressure drop so a lost P-frame cannot stall D3D11VA silently.
    if state.bp_drops > 0 && state.since_last_kf >= RECOVERY_KF_COOLDOWN {
        return RecoveryAction::FlushAndKeyframe("drop_bp");
    }
    // 2. Bounded aggressive keyframe burst before the first decoded frame arrives.
    if state.decoded == 0
        && state.aus > 0
        && state.startup_kf_sent < STARTUP_KF_MAX_ATTEMPTS
        && state.since_last_kf >= RECOVERY_TICK_INTERVAL
    {
        return RecoveryAction::StartupKeyframe;
    }
    // 3. Recover when AUs keep arriving while decoded frame count stops advancing (dec_err may stay 0).
    if state.decoded > 0
        && state.aus > 0
        && state.dec_stalled_for >= DEC_STALL_RECOVER_AFTER
        && state.stall_kf_sent < DEC_STALL_MAX_ATTEMPTS
        && state.since_last_kf >= DEC_STALL_RECOVER_AFTER
    {
        return RecoveryAction::FlushAndKeyframe("dec_stall");
    }
    RecoveryAction::None
}

async fn run_cancellable_stage<T, F>(
    cancel_rx: &mut watch::Receiver<bool>,
    timeout: Duration,
    stage: &'static str,
    label: &str,
    fut: F,
) -> Result<Option<T>, (&'static str, String)>
where
    F: Future<Output = T>,
{
    if *cancel_rx.borrow() {
        return Ok(None);
    }
    tokio::select! {
        biased;
        _ = cancel_rx.changed() => Ok(None),
        res = tokio::time::timeout(timeout, fut) => match res {
            Ok(val) => Ok(Some(val)),
            Err(_) => Err((
                stage,
                format!("{label} timed out after {:.1}s", timeout.as_secs_f32()),
            )),
        },
    }
}

/// Wraps a USB provider with an in-memory pairing record (persistent storage lands in Phase 2B).
#[derive(Debug)]
struct MemPairedProvider {
    inner: Box<dyn IdeviceProvider>,
    pairing: PairingFile,
}

impl IdeviceProvider for MemPairedProvider {
    fn connect(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Idevice, IdeviceError>> + Send>> {
        self.inner.connect(port)
    }

    fn label(&self) -> &str {
        self.inner.label()
    }

    fn get_pairing_file(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<PairingFile, IdeviceError>> + Send>> {
        let pf = self.pairing.clone();
        Box::pin(async move { Ok(pf) })
    }
}

struct ActiveIosSession {
    cancel_tx: watch::Sender<bool>,
    thread: std::thread::JoinHandle<()>,
}

fn sanitize_udid_filename(udid: &str) -> Option<String> {
    if udid.is_empty()
        || udid.len() > 128
        || !udid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(format!("{udid}.plist"))
}

fn appdata_pairing_path(udid: &str) -> Option<PathBuf> {
    let fname = sanitize_udid_filename(udid)?;
    let appdata = std::env::var_os("APPDATA")?;
    Some(
        PathBuf::from(appdata)
            .join("AchlysSync")
            .join("pairing")
            .join(fname),
    )
}

fn restrict_file_permissions_current_user(path: &std::path::Path) {
    #[cfg(windows)]
    {
        let Ok(user) = std::env::var("USERNAME") else {
            return;
        };
        if user.is_empty() {
            return;
        }
        let grant = format!("{user}:(R,W)");
        let path_str = path.to_string_lossy().into_owned();
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new("icacls");
        cmd.args([
            path_str.as_str(),
            "/inheritance:r",
            "/grant:r",
            grant.as_str(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.status();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn load_app_pairing_file(udid: &str) -> Option<(PairingFile, PathBuf)> {
    let path = appdata_pairing_path(udid)?;
    if !path.is_file() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let pf = PairingFile::from_bytes(&bytes).ok()?;
    Some((pf, path))
}

fn save_app_pairing_file(udid: &str, serialized: &[u8]) -> Result<PathBuf, String> {
    let path = appdata_pairing_path(udid)
        .ok_or_else(|| "cannot resolve per-user pairing path".to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "pairing path has no parent directory".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("create pairing dir failed: {e}"))?;
    std::fs::write(&path, serialized).map_err(|e| format!("write pairing file failed: {e}"))?;
    restrict_file_permissions_current_user(&path);
    Ok(path)
}

fn remove_app_pairing_file(udid: &str) {
    if let Some(path) = appdata_pairing_path(udid) {
        let _ = std::fs::remove_file(path);
    }
}

type PendingDdiConsent = Arc<
    Mutex<
        Option<(
            DdiConsentRequest,
            tokio::sync::oneshot::Sender<DdiConsentDecision>,
        )>,
    >,
>;

/// Manages one active iOS DisplayService mirroring session over USB CoreDevice tunnel.
pub struct IosBackend {
    runtime: Handle,
    counters: Arc<PipelineCounters>,
    latest_frame: Arc<LatestFrameSlot>,
    snapshot_tx: watch::Sender<SessionSnapshot>,
    snapshot_rx: watch::Receiver<SessionSnapshot>,
    session_gen: Arc<AtomicU64>,
    input_tx: Arc<Mutex<Option<mpsc::Sender<InputEvent>>>>,
    pending_ddi_consent: PendingDdiConsent,
    /// In-memory pairing cache (never persisted to disk/repo) so rapid unplug/replug avoids re-prompting Trust.
    cached_pairings: Arc<Mutex<HashMap<String, PairingFile>>>,
    audio_enabled: Arc<AtomicBool>,
    audio_phone_only: Arc<AtomicBool>,
    mute_phone_speaker: Arc<AtomicBool>,
    speaker_notify: Arc<Notify>,
    audio_volume_bits: Arc<AtomicU32>,
    audio_muted: Arc<AtomicBool>,
    active: Option<ActiveIosSession>,
}

impl IosBackend {
    pub fn new(
        runtime: Handle,
        counters: Arc<PipelineCounters>,
        latest_frame: Arc<LatestFrameSlot>,
    ) -> Self {
        let (snapshot_tx, snapshot_rx) = watch::channel(SessionSnapshot::default());
        Self {
            runtime,
            counters,
            latest_frame,
            snapshot_tx,
            snapshot_rx,
            session_gen: Arc::new(AtomicU64::new(0)),
            input_tx: Arc::new(Mutex::new(None)),
            pending_ddi_consent: Arc::new(Mutex::new(None)),
            cached_pairings: Arc::new(Mutex::new(HashMap::new())),
            audio_enabled: Arc::new(AtomicBool::new(true)),
            audio_phone_only: Arc::new(AtomicBool::new(false)),
            mute_phone_speaker: Arc::new(AtomicBool::new(true)),
            speaker_notify: Arc::new(Notify::new()),
            audio_volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            audio_muted: Arc::new(AtomicBool::new(false)),
            active: None,
        }
    }

    pub fn set_audio_volume(&self, volume: f32) {
        self.audio_volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Release);
    }

    pub fn set_audio_muted(&self, muted: bool) {
        self.audio_muted.store(muted, Ordering::Release);
    }

    pub fn reload_settings(&self, settings: &MirrorSettings) {
        let routing = settings.ios_audio_routing;
        let phone_only = !routing.plays_on_pc();
        let pc_enabled = settings.audio_enabled && routing.plays_on_pc();
        let mute_phone = pc_enabled && routing.mutes_phone_speaker();
        self.audio_phone_only.store(phone_only, Ordering::Release);
        self.audio_enabled.store(pc_enabled, Ordering::Release);
        self.mute_phone_speaker.store(mute_phone, Ordering::Release);
        self.speaker_notify.notify_one();
        self.set_audio_volume(settings.audio_volume);
        self.set_audio_muted(settings.audio_muted);
    }

    pub fn pending_ddi_consent(&self) -> Option<DdiConsentRequest> {
        self.pending_ddi_consent
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|(req, _)| req.clone()))
    }

    pub fn respond_ddi_consent(&self, decision: DdiConsentDecision) {
        let sender = self
            .pending_ddi_consent
            .lock()
            .ok()
            .and_then(|mut g| g.take().map(|(_, tx)| tx));
        if let Some(tx) = sender {
            let _ = tx.send(decision);
        }
    }

    pub fn input_sender(&self) -> Option<mpsc::Sender<InputEvent>> {
        if !matches!(self.snapshot_rx.borrow().phase, SessionPhase::Active) {
            return None;
        }
        self.input_tx.lock().ok().and_then(|g| g.clone())
    }

    pub fn counters(&self) -> Arc<PipelineCounters> {
        Arc::clone(&self.counters)
    }

    pub fn latest_frame_slot(&self) -> Arc<LatestFrameSlot> {
        Arc::clone(&self.latest_frame)
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    pub fn is_busy(&self) -> bool {
        self.active.is_some()
            && !matches!(
                self.snapshot_rx.borrow().phase,
                SessionPhase::Idle | SessionPhase::Error(_)
            )
    }

    pub fn start_session(
        &mut self,
        udid: String,
        device_name: String,
        settings: MirrorSettings,
        egui_ctx: egui::Context,
    ) {
        if self.active.is_some() && !self.stop_session_internal() {
            let msg = "display: previous iOS session did not finish shutting down in time. Wait a moment and click Start Mirroring again.".to_string();
            warn!("{msg}");
            let mut snap = self.snapshot_tx.borrow().clone();
            snap.phase = SessionPhase::Error(msg);
            snap.metrics.fps = 0.0;
            snap.metrics.video_bitrate_mbps = 0.0;
            let _ = self.snapshot_tx.send(snap);
            egui_ctx.request_repaint();
            return;
        }
        let gen = self.session_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.reload_settings(&settings);
        self.latest_frame.clear();
        self.counters.reset_stream_counters();

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let snapshot_tx = self.snapshot_tx.clone();
        let counters = Arc::clone(&self.counters);
        let latest_frame = Arc::clone(&self.latest_frame);
        let session_gen = Arc::clone(&self.session_gen);
        let input_tx_slot = Arc::clone(&self.input_tx);
        let pending_ddi_consent = Arc::clone(&self.pending_ddi_consent);
        let cached_pairings = Arc::clone(&self.cached_pairings);
        let audio_enabled = Arc::clone(&self.audio_enabled);
        let audio_phone_only = Arc::clone(&self.audio_phone_only);
        let mute_phone_speaker = Arc::clone(&self.mute_phone_speaker);
        let speaker_notify = Arc::clone(&self.speaker_notify);
        let audio_volume_bits = Arc::clone(&self.audio_volume_bits);
        let audio_muted = Arc::clone(&self.audio_muted);
        let runtime = self.runtime.clone();
        if let Ok(mut g) = input_tx_slot.lock() {
            *g = None;
        }
        if let Ok(mut g) = pending_ddi_consent.lock() {
            *g = None;
        }

        publish_phase(
            &snapshot_tx,
            &egui_ctx,
            &session_gen,
            gen,
            SessionPhase::Starting("pairing: connecting to iPhone over USB...".into()),
            SessionMetrics {
                device_name: device_name.clone(),
                serial: udid.clone(),
                transport_type: TransportKind::Usb,
                video_transport: Some(TransportKind::Usb),
                video_codec_label: "H.265 (HEVC)".into(),
                ..Default::default()
            },
        );

        let rt_thread = runtime.clone();
        let thread = std::thread::Builder::new()
            .name("achlys-ios".into())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                let res = rt_thread.block_on(run_ios_session(IosSessionCtx {
                    udid,
                    initial_name: device_name,
                    settings,
                    runtime,
                    counters,
                    latest_frame: Arc::clone(&latest_frame),
                    snapshot_tx: snapshot_tx.clone(),
                    session_gen: Arc::clone(&session_gen),
                    gen,
                    input_tx_slot: Arc::clone(&input_tx_slot),
                    pending_ddi_consent: Arc::clone(&pending_ddi_consent),
                    cached_pairings,
                    audio_enabled,
                    audio_phone_only,
                    mute_phone_speaker,
                    speaker_notify,
                    audio_volume_bits,
                    audio_muted,
                    cancel_rx,
                    egui_ctx: egui_ctx.clone(),
                }));

                if let Ok(mut g) = input_tx_slot.lock() {
                    *g = None;
                }
                if let Ok(mut g) = pending_ddi_consent.lock() {
                    *g = None;
                }
                if session_gen.load(Ordering::Acquire) != gen {
                    return;
                }
                match res {
                    Ok(()) => {
                        let mut snap = snapshot_tx.borrow().clone();
                        snap.phase = SessionPhase::Idle;
                        snap.metrics.fps = 0.0;
                        snap.metrics.video_bitrate_mbps = 0.0;
                        let _ = snapshot_tx.send(snap);
                        egui_ctx.request_repaint();
                    }
                    Err((stage, msg)) => {
                        latest_frame.clear();
                        let full = format!("{stage}: {msg}");
                        warn!("iOS session ended with error [{full}]");
                        let mut snap = snapshot_tx.borrow().clone();
                        snap.phase = SessionPhase::Error(full);
                        snap.metrics.fps = 0.0;
                        snap.metrics.video_bitrate_mbps = 0.0;
                        let _ = snapshot_tx.send(snap);
                        egui_ctx.request_repaint();
                    }
                }
            })
            .expect("spawn achlys-ios thread");

        self.active = Some(ActiveIosSession { cancel_tx, thread });
    }

    pub fn stop_session_sync(&mut self) {
        let _ = self.stop_session_internal();
    }

    fn stop_session_internal(&mut self) -> bool {
        self.session_gen.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut g) = self.input_tx.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.pending_ddi_consent.lock() {
            *g = None;
        }
        let mut clean_join = true;
        if let Some(active) = self.active.take() {
            let stop_started = Instant::now();
            let mut snap = self.snapshot_tx.borrow().clone();
            snap.phase = SessionPhase::Stopping;
            let _ = self.snapshot_tx.send(snap);

            let _ = active.cancel_tx.send(true);
            let thread = active.thread;
            let joined = self.runtime.block_on(async move {
                tokio::time::timeout(
                    THREAD_JOIN_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = thread.join();
                    }),
                )
                .await
                .is_ok()
            });
            if joined {
                info!(
                    "iOS session teardown joined in {:.1} ms",
                    stop_started.elapsed().as_secs_f64() * 1000.0
                );
            } else {
                clean_join = false;
                warn!(
                    "Timed out waiting for achlys-ios thread to exit after {} ms",
                    THREAD_JOIN_TIMEOUT.as_millis()
                );
            }
        }
        self.latest_frame.clear();
        let idle = SessionSnapshot {
            phase: SessionPhase::Idle,
            ..Default::default()
        };
        let _ = self.snapshot_tx.send(idle);
        clean_join
    }

    pub fn clear_error_to_idle(&mut self) {
        // Always join any exiting achlys-ios thread before transitioning back to Idle.
        self.stop_session_sync();
    }
}

impl Drop for IosBackend {
    fn drop(&mut self) {
        self.session_gen.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut g) = self.input_tx.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.pending_ddi_consent.lock() {
            *g = None;
        }
        if let Some(active) = self.active.take() {
            let _ = active.cancel_tx.send(true);
        }
    }
}

fn is_stale_gen(session_gen: &AtomicU64, gen: u64) -> bool {
    session_gen.load(Ordering::Acquire) != gen
}

fn publish_phase(
    tx: &watch::Sender<SessionSnapshot>,
    ctx: &egui::Context,
    session_gen: &AtomicU64,
    gen: u64,
    phase: SessionPhase,
    metrics: SessionMetrics,
) {
    if is_stale_gen(session_gen, gen) {
        return;
    }
    let _ = tx.send(SessionSnapshot { phase, metrics });
    ctx.request_repaint();
}

fn update_status(
    tx: &watch::Sender<SessionSnapshot>,
    ctx: &egui::Context,
    session_gen: &AtomicU64,
    gen: u64,
    stage: String,
) {
    if is_stale_gen(session_gen, gen) {
        return;
    }
    let mut snap = tx.borrow().clone();
    snap.phase = SessionPhase::Starting(stage);
    let _ = tx.send(snap);
    ctx.request_repaint();
}

fn is_cancelled(cancel_rx: &watch::Receiver<bool>) -> bool {
    *cancel_rx.borrow()
}

fn cache_mounted_ddi(src_dir: &std::path::Path, build_version: &str) -> Option<PathBuf> {
    let dest = appdata_ddi_target_dir(build_version)?;
    match copy_ddi_to_dir(src_dir, &dest) {
        Ok(()) => Some(dest),
        Err(e) => {
            warn!(
                "Failed caching mounted DDI from {} to {}: {e}",
                src_dir.display(),
                dest.display()
            );
            None
        }
    }
}

#[derive(Debug, Default)]
struct NegotiatedVideoInfo {
    width: u32,
    height: u32,
    sender_port: u16,
    remote_ssrc: u32,
}

fn parse_video_server_status(status: &plist::Value) -> NegotiatedVideoInfo {
    let mut out = NegotiatedVideoInfo::default();
    let Some(sessions) = status
        .as_dictionary()
        .and_then(|d| d.get("sessions"))
        .and_then(|v| v.as_array())
    else {
        return out;
    };
    for sess in sessions {
        let Some(dict) = sess.as_dictionary() else {
            continue;
        };
        if dict.get("type").and_then(|v| v.as_string()) != Some("video") {
            continue;
        }
        if let Some(port) = dict
            .get("sender")
            .and_then(|v| v.as_dictionary())
            .and_then(|d| d.get("port"))
            .and_then(|v| v.as_unsigned_integer())
        {
            out.sender_port = port as u16;
        }
        if let Some(cfg) = dict
            .get("connection")
            .and_then(|v| v.as_dictionary())
            .and_then(|d| d.get("streamConfig"))
            .and_then(|v| v.as_dictionary())
        {
            if out.sender_port == 0 {
                if let Some(port) = cfg.get("SourcePort").and_then(|v| v.as_unsigned_integer()) {
                    out.sender_port = port as u16;
                }
            }
            if let Some(w) = cfg.get("CustomWidth").and_then(|v| v.as_unsigned_integer()) {
                out.width = w as u32;
            }
            if let Some(h) = cfg
                .get("CustomHeight")
                .and_then(|v| v.as_unsigned_integer())
            {
                out.height = h as u32;
            }
            // On the iPhone's server status, `LocalSSRC` is the iPhone's outgoing media SSRC.
            if let Some(ssrc) = cfg.get("LocalSSRC").and_then(|v| v.as_unsigned_integer()) {
                out.remote_ssrc = ssrc as u32;
            }
        }
        break;
    }
    out
}

fn has_hevc_irap(annexb: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 4 < annexb.len() {
        if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 0 && annexb[i + 3] == 1 {
            let nal_type = (annexb[i + 4] >> 1) & 0x3f;
            if (16..=23).contains(&nal_type) {
                return true;
            }
            i += 5;
        } else {
            i += 1;
        }
    }
    false
}

struct IosSessionCtx {
    udid: String,
    initial_name: String,
    settings: MirrorSettings,
    runtime: Handle,
    counters: Arc<PipelineCounters>,
    latest_frame: Arc<LatestFrameSlot>,
    snapshot_tx: watch::Sender<SessionSnapshot>,
    session_gen: Arc<AtomicU64>,
    gen: u64,
    input_tx_slot: Arc<Mutex<Option<mpsc::Sender<InputEvent>>>>,
    pending_ddi_consent: PendingDdiConsent,
    cached_pairings: Arc<Mutex<HashMap<String, PairingFile>>>,
    audio_enabled: Arc<AtomicBool>,
    audio_phone_only: Arc<AtomicBool>,
    mute_phone_speaker: Arc<AtomicBool>,
    speaker_notify: Arc<Notify>,
    audio_volume_bits: Arc<AtomicU32>,
    audio_muted: Arc<AtomicBool>,
    cancel_rx: watch::Receiver<bool>,
    egui_ctx: egui::Context,
}

async fn run_ios_session(ctx: IosSessionCtx) -> Result<(), (&'static str, String)> {
    let IosSessionCtx {
        udid,
        initial_name,
        settings,
        runtime,
        counters,
        latest_frame,
        snapshot_tx,
        session_gen,
        gen,
        input_tx_slot,
        pending_ddi_consent,
        cached_pairings,
        audio_enabled,
        audio_phone_only,
        mute_phone_speaker,
        speaker_notify,
        audio_volume_bits,
        audio_muted,
        mut cancel_rx,
        egui_ctx,
    } = ctx;
    let session_started = Instant::now();
    info!("iOS session start (gen={gen}, udid={udid})");

    // Stage 1: USB connection + pairing via usbmuxd / lockdownd
    let Some(mux_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "pairing",
        "usbmuxd connect",
        UsbmuxdConnection::default(),
    )
    .await?
    else {
        return Ok(());
    };
    let mut mux = mux_res.map_err(|e| ("pairing", format!("usbmuxd connect failed: {e:?}")))?;
    let Some(devs_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "pairing",
        "usbmuxd get_devices",
        mux.get_devices(),
    )
    .await?
    else {
        return Ok(());
    };
    let devs = devs_res.map_err(|e| ("pairing", format!("usbmuxd get_devices failed: {e:?}")))?;
    let usb_dev = devs
        .into_iter()
        .find(|d| d.connection_type == Connection::Usb && d.udid == udid)
        .ok_or_else(|| {
            (
                "pairing",
                format!("iPhone {udid} is not connected over USB"),
            )
        })?;
    let addr = UsbmuxdAddr::from_env_var().map_err(|e| {
        (
            "pairing",
            format!("UsbmuxdAddr::from_env_var failed: {e:?}"),
        )
    })?;
    let mut provider: Box<dyn IdeviceProvider> =
        Box::new(usb_dev.to_provider(addr, "achlys-sync-ios"));

    let mut lockdown = Box::pin(LockdownClient::connect(&*provider))
        .await
        .map_err(|e| ("pairing", format!("lockdownd connect failed: {e:?}")))?;

    // Load order: (1) per-user app pairing file, (2) in-memory cache, (3) system usbmuxd record,
    // (4) fresh lockdownd pairing only if all existing records are missing or rejected.
    let mut paired_ok = false;
    let mut pairing_source = "none";

    if let Some((pf, path)) = load_app_pairing_file(&udid) {
        if Box::pin(lockdown.start_session(&pf)).await.is_ok() {
            info!(
                "Loaded iOS pairing record from per-user store ({})",
                path.display()
            );
            if let Ok(mut map) = cached_pairings.lock() {
                map.insert(udid.clone(), pf.clone());
            }
            provider = Box::new(MemPairedProvider {
                inner: provider,
                pairing: pf,
            });
            paired_ok = true;
            pairing_source = "app-appdata";
        } else {
            warn!(
                "Per-user iOS pairing record at {} rejected; removing stale record",
                path.display()
            );
            remove_app_pairing_file(&udid);
        }
    }

    if !paired_ok {
        let cached_pf = cached_pairings
            .lock()
            .ok()
            .and_then(|map| map.get(&udid).cloned());
        if let Some(pf) = cached_pf {
            if Box::pin(lockdown.start_session(&pf)).await.is_ok() {
                info!("Loaded iOS pairing record from in-memory cache");
                provider = Box::new(MemPairedProvider {
                    inner: provider,
                    pairing: pf,
                });
                paired_ok = true;
                pairing_source = "memory";
            } else if let Ok(mut map) = cached_pairings.lock() {
                map.remove(&udid);
            }
        }
    }

    if !paired_ok {
        if let Ok(pf) = provider.get_pairing_file().await {
            if Box::pin(lockdown.start_session(&pf)).await.is_ok() {
                info!("Loaded iOS pairing record from usbmuxd system store");
                if let Ok(serialized) = pf.clone().serialize() {
                    if let Ok(saved) = save_app_pairing_file(&udid, &serialized) {
                        info!("Mirrored system pairing record to {}", saved.display());
                    }
                }
                if let Ok(mut map) = cached_pairings.lock() {
                    map.insert(udid.clone(), pf.clone());
                }
                provider = Box::new(MemPairedProvider {
                    inner: provider,
                    pairing: pf,
                });
                paired_ok = true;
                pairing_source = "usbmuxd-system";
            }
        }
    }

    if !paired_ok {
        update_status(
            &snapshot_tx,
            &egui_ctx,
            &session_gen,
            gen,
            "pairing: waiting for Trust confirmation on iPhone...".into(),
        );
        let buid = mux
            .get_buid()
            .await
            .map_err(|e| ("pairing", format!("usbmuxd get_buid failed: {e:?}")))?;
        let host_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let mut pf = Box::pin(lockdown.pair(host_id, buid, Some("AchlysSync")))
            .await
            .map_err(|e| {
                let msg = format!("{e:?}");
                if msg.contains("PasswordProtected") {
                    (
                        "pairing",
                        "iPhone screen is locked. Unlock your iPhone, tap Trust if prompted, then click Reconnect.".into(),
                    )
                } else if msg.contains("UserDeniedPairing") {
                    (
                        "pairing",
                        "Pairing was denied on iPhone. Unplug/replug or click Reconnect, then tap Trust and enter your passcode.".into(),
                    )
                } else if msg.contains("PairingDialogResponsePending") {
                    (
                        "pairing",
                        "Waiting for Trust prompt on iPhone. Unlock your iPhone, tap Trust, then click Reconnect.".into(),
                    )
                } else {
                    ("pairing", format!("lockdownd pair failed: {msg}"))
                }
            })?;
        Box::pin(lockdown.start_session(&pf))
            .await
            .map_err(|e| ("pairing", format!("post-pair start_session failed: {e:?}")))?;
        pf.udid = Some(udid.clone());

        match pf.clone().serialize() {
            Ok(serialized) => {
                // Retry usbmuxd persistence via delete_pair_record -> save_pair_record to clear code 183.
                let _ = mux.delete_pair_record(&udid).await;
                match mux.save_pair_record(&udid, serialized.clone()).await {
                    Ok(()) => {
                        info!("Saved fresh iOS pairing record via usbmuxd (delete+save)");
                        pairing_source = "fresh-pair (usbmuxd)";
                    }
                    Err(e) => {
                        warn!("usbmuxd save_pair_record after delete still failed: {e:?}");
                        pairing_source = "fresh-pair (app-appdata fallback)";
                    }
                }
                match save_app_pairing_file(&udid, &serialized) {
                    Ok(path) => {
                        info!(
                            "Saved fresh iOS pairing record to per-user store ({})",
                            path.display()
                        );
                    }
                    Err(e) => {
                        warn!("Failed saving per-user pairing file: {e}");
                    }
                }
            }
            Err(e) => {
                warn!("Pairing file serialize warning: {e:?}");
                pairing_source = "fresh-pair (memory only)";
            }
        }
        if let Ok(mut map) = cached_pairings.lock() {
            map.insert(udid.clone(), pf.clone());
        }
        provider = Box::new(MemPairedProvider {
            inner: provider,
            pairing: pf,
        });
    }
    info!(
        "[stage=pairing] ready (gen={gen}, source={pairing_source}, elapsed_ms={:.1})",
        session_started.elapsed().as_secs_f64() * 1000.0
    );

    if is_cancelled(&cancel_rx) {
        return Ok(());
    }

    let device_name = lockdown
        .get_value(Some("DeviceName"), None)
        .await
        .ok()
        .and_then(|v| v.as_string().map(str::to_string))
        .unwrap_or(initial_name);
    let product_version = lockdown
        .get_value(Some("ProductVersion"), None)
        .await
        .ok()
        .and_then(|v| v.as_string().map(str::to_string))
        .unwrap_or_default();
    let build_version = lockdown
        .get_value(Some("BuildVersion"), None)
        .await
        .ok()
        .and_then(|v| v.as_string().map(str::to_string))
        .unwrap_or_default();
    let unique_chip_id = lockdown
        .get_value(Some("UniqueChipID"), None)
        .await
        .ok()
        .and_then(|v| v.as_unsigned_integer())
        .unwrap_or(0);
    let major_ios: u8 = product_version
        .split('.')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    // Stage 0: Developer Mode check & reveal via com.apple.amfi.lockdown
    update_status(
        &snapshot_tx,
        &egui_ctx,
        &session_gen,
        gen,
        "developer mode: checking AMFI status...".into(),
    );
    let Some(amfi_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "developer mode",
        "AmfiClient::connect",
        Box::pin(AmfiClient::connect(&*provider)),
    )
    .await?
    else {
        return Ok(());
    };
    let mut amfi = amfi_res.map_err(|e| {
        (
            "developer mode",
            format!("AmfiClient::connect failed: {e:?}"),
        )
    })?;
    let Some(dev_mode_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "developer mode",
        "get_developer_mode_status",
        Box::pin(amfi.get_developer_mode_status()),
    )
    .await?
    else {
        return Ok(());
    };
    let dev_mode_enabled = dev_mode_res.map_err(|e| {
        (
            "developer mode",
            format!("get_developer_mode_status failed: {e:?}"),
        )
    })?;
    info!(
        "[stage=developer_mode] enabled={dev_mode_enabled} (gen={gen}, elapsed_ms={:.1})",
        session_started.elapsed().as_secs_f64() * 1000.0
    );
    if !dev_mode_enabled {
        // com.apple.amfi.lockdown closes the socket after one request on iOS 27.2.
        let mut amfi_reveal = Box::pin(AmfiClient::connect(&*provider))
            .await
            .map_err(|e| {
                (
                    "developer mode",
                    format!("AmfiClient reconnect for reveal failed: {e:?}"),
                )
            })?;
        Box::pin(amfi_reveal.reveal_developer_mode_option_in_ui())
            .await
            .map_err(|e| {
                (
                    "developer mode",
                    format!(
                        "Developer Mode is OFF and reveal_developer_mode_option_in_ui failed: {e:?}"
                    ),
                )
            })?;
        return Err((
            "developer mode",
            "Developer Mode is OFF. Menu has been revealed on your iPhone. Open Settings -> Privacy & Security -> Developer Mode -> turn ON -> Restart -> tap Turn On after reboot, then click Start Mirroring again.".into(),
        ));
    }

    if is_cancelled(&cancel_rx) {
        return Ok(());
    }

    // Stage 2: CoreDeviceProxy / RemoteXPC software TCP tunnel
    update_status(
        &snapshot_tx,
        &egui_ctx,
        &session_gen,
        gen,
        "tunnel: opening CoreDeviceProxy tunnel...".into(),
    );
    let Some(proxy_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "tunnel",
        "CoreDeviceProxy::connect",
        Box::pin(CoreDeviceProxy::connect(&*provider)),
    )
    .await?
    else {
        return Ok(());
    };
    let proxy =
        proxy_res.map_err(|e| ("tunnel", format!("CoreDeviceProxy::connect failed: {e:?}")))?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let adapter = proxy
        .create_software_tunnel()
        .map_err(|e| ("tunnel", format!("create_software_tunnel failed: {e:?}")))?;
    let mut adapter = adapter.to_async_handle();
    let Some(rsd_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "tunnel",
        "RSD TCP connect",
        Box::pin(adapter.connect(rsd_port)),
    )
    .await?
    else {
        return Ok(());
    };
    let rsd_stream = rsd_res.map_err(|e| ("tunnel", format!("RSD TCP connect failed: {e:?}")))?;
    let Some(hs_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "tunnel",
        "RSD handshake",
        Box::pin(RsdHandshake::new(rsd_stream)),
    )
    .await?
    else {
        return Ok(());
    };
    let mut handshake =
        hs_res.map_err(|e| ("tunnel", format!("RsdHandshake::new failed: {e:?}")))?;
    info!(
        "[stage=tunnel] ready (gen={gen}, services={}, elapsed_ms={:.1})",
        handshake.services.len(),
        session_started.elapsed().as_secs_f64() * 1000.0
    );

    if is_cancelled(&cancel_rx) {
        return Ok(());
    }

    // Stage 3: Idempotent Personalized DDI check / mount
    update_status(
        &snapshot_tx,
        &egui_ctx,
        &session_gen,
        gen,
        "DDI: checking Developer Disk Image...".into(),
    );
    let image_type = if major_ios > 0 && major_ios < 17 {
        "Developer"
    } else {
        "Personalized"
    };
    let Some(mounter_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "DDI",
        "ImageMounter::connect",
        Box::pin(ImageMounter::connect(&*provider)),
    )
    .await?
    else {
        return Ok(());
    };
    let mut mounter =
        mounter_res.map_err(|e| ("DDI", format!("ImageMounter::connect failed: {e:?}")))?;
    let Some(lookup_res) = run_cancellable_stage(
        &mut cancel_rx,
        STAGE_CONNECT_TIMEOUT,
        "DDI",
        "lookup_image",
        mounter.lookup_image(image_type),
    )
    .await?
    else {
        return Ok(());
    };
    let already_mounted = matches!(lookup_res, Ok(sig) if !sig.is_empty());
    info!(
        "[stage=ddi] already_mounted={already_mounted} (gen={gen}, elapsed_ms={:.1})",
        session_started.elapsed().as_secs_f64() * 1000.0
    );

    if !already_mounted {
        if major_ios > 0 && major_ios < 17 {
            return Err((
                "DDI",
                format!("iOS {product_version} requires legacy DDI; Phase 2 supports iOS 17+ personalized DDI"),
            ));
        }

        let ddi_dir = loop {
            update_status(
                &snapshot_tx,
                &egui_ctx,
                &session_gen,
                gen,
                "DDI: verifying local cache...".into(),
            );
            let (found_ddi, validation, searched_paths) = locate_verified_local_ddi(&build_version);
            if let Some(valid_dir) = found_ddi {
                break valid_dir;
            }

            let target_dir = appdata_ddi_target_dir(&build_version).ok_or_else(|| {
                (
                    "DDI",
                    "Cannot resolve %APPDATA% DDI cache directory. Use 'Import DDI Folder' to supply files manually.".to_string(),
                )
            })?;
            let Some(manifest) = lookup_ddi_manifest(&build_version) else {
                let searched_list = searched_paths
                    .iter()
                    .map(|p| format!("- {}", p.display()))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err((
                    "DDI",
                    format!(
                        "DDI untuk build iOS {product_version} ({build_version}) belum didukung untuk unduhan otomatis.\nUse 'Import DDI Folder' to select a folder containing {}.\nPaths checked:\n{searched_list}",
                        DDI_REQUIRED_FILES.join(", ")
                    ),
                ));
            };

            let reason = match validation {
                DdiCacheValidation::Corrupt { detail } => DdiConsentReason::CorruptCache(detail),
                DdiCacheValidation::Missing | DdiCacheValidation::Valid => {
                    DdiConsentReason::MissingCache
                }
            };
            let req = DdiConsentRequest {
                ios_version: product_version.clone(),
                build_version: build_version.clone(),
                source_label: manifest.source_label.to_string(),
                release_url: manifest.release_url.to_string(),
                target_dir: target_dir.clone(),
                total_bytes: manifest.total_bytes(),
                reason,
            };

            let (decision_tx, decision_rx) = tokio::sync::oneshot::channel();
            if let Ok(mut slot) = pending_ddi_consent.lock() {
                *slot = Some((req, decision_tx));
            }
            update_status(
                &snapshot_tx,
                &egui_ctx,
                &session_gen,
                gen,
                "DDI: waiting for download approval...".into(),
            );
            let decision = tokio::select! {
                biased;
                _ = cancel_rx.changed() => {
                    if let Ok(mut slot) = pending_ddi_consent.lock() {
                        *slot = None;
                    }
                    return Ok(());
                }
                res = decision_rx => {
                    if let Ok(mut slot) = pending_ddi_consent.lock() {
                        *slot = None;
                    }
                    res.unwrap_or(DdiConsentDecision::Decline)
                }
            };

            match decision {
                DdiConsentDecision::Decline => {
                    return Err((
                        "DDI",
                        "DDI download declined. No files were downloaded. Connect an Android device or click Reconnect / Import DDI Folder when ready.".into(),
                    ));
                }
                DdiConsentDecision::RetryCache => {
                    continue;
                }
                DdiConsentDecision::Download => {
                    update_status(
                        &snapshot_tx,
                        &egui_ctx,
                        &session_gen,
                        gen,
                        format!("DDI: downloading {}...", manifest.ddi_tag),
                    );
                    let mut last_pct_logged: u32 = u32::MAX;
                    let mut last_file_logged = String::new();
                    let tx_dl = snapshot_tx.clone();
                    let ctx_dl = egui_ctx.clone();
                    let sg_dl = Arc::clone(&session_gen);
                    let dl_res = download_and_verify_ddi(
                        manifest,
                        &target_dir,
                        &mut cancel_rx,
                        |done, total, file_name| {
                            let pct = ((done as f64 / total.max(1) as f64) * 100.0)
                                .round()
                                .clamp(0.0, 100.0) as u32;
                            if pct != last_pct_logged || file_name != last_file_logged {
                                last_pct_logged = pct;
                                last_file_logged.clear();
                                last_file_logged.push_str(file_name);
                                let done_mib = done as f64 / (1024.0 * 1024.0);
                                let total_mib = total as f64 / (1024.0 * 1024.0);
                                update_status(
                                    &tx_dl,
                                    &ctx_dl,
                                    &sg_dl,
                                    gen,
                                    format!(
                                        "DDI: downloading {file_name} ({pct}%, {done_mib:.1}/{total_mib:.1} MiB)..."
                                    ),
                                );
                            }
                        },
                    )
                    .await;
                    match dl_res {
                        Ok(()) => {
                            update_status(
                                &snapshot_tx,
                                &egui_ctx,
                                &session_gen,
                                gen,
                                "DDI: SHA-256 verified, mounting...".into(),
                            );
                            continue;
                        }
                        Err(DdiDownloadError::Cancelled) => return Ok(()),
                        Err(DdiDownloadError::Network(msg)) => {
                            return Err((
                                "DDI",
                                format!(
                                    "Offline or download source unreachable ({msg}). Check your internet connection or use 'Import DDI Folder' to import local files manually. No partial cache was saved."
                                ),
                            ));
                        }
                        Err(err @ DdiDownloadError::ChecksumMismatch { .. })
                        | Err(err @ DdiDownloadError::SizeMismatch { .. }) => {
                            return Err((
                                "DDI",
                                format!(
                                    "Downloaded DDI failed verification ({err}). Temporary files were deleted and NOT mounted."
                                ),
                            ));
                        }
                        Err(err) => {
                            return Err((
                                "DDI",
                                format!(
                                    "DDI download failed ({err}). Use 'Import DDI Folder' to import local files manually. No partial cache was saved."
                                ),
                            ));
                        }
                    }
                }
            }
        };

        info!(
            "Using verified local DDI cache from {} for iOS {} ({})",
            ddi_dir.display(),
            product_version,
            build_version
        );
        update_status(
            &snapshot_tx,
            &egui_ctx,
            &session_gen,
            gen,
            format!("DDI: loading cache from {}...", ddi_dir.display()),
        );
        let image = std::fs::read(ddi_dir.join("Image.dmg"))
            .map_err(|e| ("DDI", format!("failed reading Image.dmg: {e}")))?;
        let manifest = std::fs::read(ddi_dir.join("BuildManifest.plist"))
            .map_err(|e| ("DDI", format!("failed reading BuildManifest.plist: {e}")))?;
        let trustcache = std::fs::read(ddi_dir.join("Image.dmg.trustcache"))
            .map_err(|e| ("DDI", format!("failed reading Image.dmg.trustcache: {e}")))?;

        #[derive(Clone)]
        struct DdiProgressCtx {
            tx: watch::Sender<SessionSnapshot>,
            ctx: egui::Context,
            sg: Arc<AtomicU64>,
        }
        let prog_ctx = DdiProgressCtx {
            tx: snapshot_tx.clone(),
            ctx: egui_ctx.clone(),
            sg: Arc::clone(&session_gen),
        };
        let Some(mount_res) = run_cancellable_stage(
            &mut cancel_rx,
            DDI_MOUNT_TIMEOUT,
            "DDI",
            "mount_personalized",
            Box::pin(mounter.mount_personalized_with_callback(
                &*provider,
                image,
                trustcache,
                &manifest,
                None,
                unique_chip_id,
                |((n, d), p): ((usize, usize), DdiProgressCtx)| async move {
                    let pct = (n as f64 / d.max(1) as f64) * 100.0;
                    update_status(
                        &p.tx,
                        &p.ctx,
                        &p.sg,
                        gen,
                        format!("DDI: uploading personalized image ({pct:.0}%)..."),
                    );
                },
                prog_ctx,
            )),
        )
        .await?
        else {
            return Ok(());
        };
        mount_res.map_err(|e| ("DDI", format!("mount_personalized failed: {e:?}")))?;

        if let Some(cached_dir) = cache_mounted_ddi(&ddi_dir, &build_version) {
            info!(
                "DDI mounted from {} and cached to {}",
                ddi_dir.display(),
                cached_dir.display()
            );
        }

        let rsd_stream = Box::pin(adapter.connect(rsd_port))
            .await
            .map_err(|e| ("DDI", format!("post-DDI RSD reconnect failed: {e:?}")))?;
        handshake = Box::pin(RsdHandshake::new(rsd_stream))
            .await
            .map_err(|e| ("DDI", format!("post-DDI RsdHandshake failed: {e:?}")))?;
    }

    if is_cancelled(&cancel_rx) {
        return Ok(());
    }

    // Stage 4: DisplayService stream (retry transient RST right after DDI mount)
    update_status(
        &snapshot_tx,
        &egui_ctx,
        &session_gen,
        gen,
        "display: starting CoreDevice DisplayService...".into(),
    );
    let mut display = {
        let mut last_err = None;
        let mut connected = None;
        for attempt in 1..=DISPLAY_CONNECT_RETRIES {
            match Box::pin(DisplayServiceClient::connect_rsd(
                &mut adapter,
                &mut handshake,
            ))
            .await
            {
                Ok(c) => {
                    connected = Some(c);
                    break;
                }
                Err(e) => {
                    debug!("DisplayService connect_rsd attempt {attempt}/{DISPLAY_CONNECT_RETRIES} failed: {e:?}");
                    last_err = Some(e);
                    if attempt < DISPLAY_CONNECT_RETRIES {
                        tokio::select! {
                            biased;
                            _ = cancel_rx.changed() => return Ok(()),
                            _ = tokio::time::sleep(DISPLAY_CONNECT_RETRY_DELAY) => {}
                        }
                        if let Ok(s) = Box::pin(adapter.connect(rsd_port)).await {
                            if let Ok(hs) = Box::pin(RsdHandshake::new(s)).await {
                                handshake = hs;
                            }
                        }
                    }
                }
            }
        }
        match connected {
            Some(c) => c,
            None => {
                return Err((
                    "display",
                    format!(
                        "DisplayServiceClient::connect_rsd failed after {DISPLAY_CONNECT_RETRIES} attempts: {:?}",
                        last_err.expect("last_err present")
                    ),
                ));
            }
        }
    };

    let audio_udp = adapter
        .bind_udp(0)
        .await
        .map_err(|e| ("display", format!("bind_udp(audio) failed: {e:?}")))?;
    let video_udp = adapter
        .bind_udp(0)
        .await
        .map_err(|e| ("display", format!("bind_udp(video) failed: {e:?}")))?;
    let receiver_ip = adapter.host_ip().to_string();
    let audio_port = audio_udp.local_port();
    let video_port = video_udp.local_port();
    let sender_ip = adapter.peer_ip().to_string();
    let cname = format!("achlys-sync@{receiver_ip}");

    let call_info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };

    let client_session_id = uuid::Uuid::new_v4();
    let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let audio_offer = build_screen_audio_offer(&audio_call_id, &call_info)
        .map_err(|e| ("display", format!("build_screen_audio_offer failed: {e:?}")))?;
    let audio_params = build_start_audio_parameters(
        &receiver_ip,
        audio_port,
        &sender_ip,
        50000,
        audio_offer,
        CLIENT_SUPPORTED_FEATURES,
        client_session_id,
    );
    let Some(audio_start_res) = run_cancellable_stage(
        &mut cancel_rx,
        STREAM_START_TIMEOUT,
        "display",
        "audio start_media_stream",
        Box::pin(display.start_media_stream(audio_params)),
    )
    .await?
    else {
        return Ok(());
    };
    let audio_start_ans = audio_start_res
        .map_err(|e| ("display", format!("audio start_media_stream failed: {e:?}")))?;
    let audio_info = parse_audio_server_status(&audio_start_ans);
    let mut sender_audio_port = audio_info.sender_port;
    let mut remote_audio_ssrc = audio_info.remote_ssrc;
    let audio_pt = audio_info.payload_type;
    info!(
        "[stage=audio] negotiated (gen={gen}, mode={}, pt={}, sample_rate={}, ch={}, codec=AAC-ELD-480, sender_port={}, remote_ssrc={:#x})",
        audio_info.audio_stream_mode,
        audio_pt,
        IOS_AUDIO_SAMPLE_RATE,
        IOS_AUDIO_CHANNELS,
        sender_audio_port,
        remote_audio_ssrc
    );

    let video_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let our_ssrc = uuid::Uuid::new_v4().as_u128() as u32;
    let video_offer = build_screen_video_offer(&video_call_id, &call_info, our_ssrc)
        .map_err(|e| ("display", format!("build_screen_video_offer failed: {e:?}")))?;
    let video_params = build_start_video_parameters(
        &receiver_ip,
        video_port,
        &sender_ip,
        50001,
        video_offer,
        CLIENT_SUPPORTED_FEATURES,
        1,
        client_session_id,
    );
    let Some(video_start_res) = run_cancellable_stage(
        &mut cancel_rx,
        STREAM_START_TIMEOUT,
        "display",
        "video start_media_stream",
        Box::pin(display.start_media_stream(video_params)),
    )
    .await?
    else {
        return Ok(());
    };
    video_start_res.map_err(|e| ("display", format!("video start_media_stream failed: {e:?}")))?;

    let negotiated = match tokio::time::timeout(
        CONTROL_RPC_TIMEOUT,
        display.get_media_stream_server_status(),
    )
    .await
    {
        Ok(Ok(status)) => {
            let parsed = parse_video_server_status(&status);
            if parsed.sender_port == 0 || parsed.remote_ssrc == 0 {
                warn!(
                    "get_media_stream_server_status returned incomplete video config (gen={gen}, port={}, ssrc={:#x})",
                    parsed.sender_port, parsed.remote_ssrc
                );
            }
            parsed
        }
        Ok(Err(e)) => {
            warn!("get_media_stream_server_status warning (gen={gen}): {e:?}");
            NegotiatedVideoInfo::default()
        }
        Err(_) => {
            warn!("get_media_stream_server_status timed out (gen={gen})");
            NegotiatedVideoInfo::default()
        }
    };
    let mut sender_video_port = negotiated.sender_port;
    let mut remote_ssrc = negotiated.remote_ssrc;

    info!(
        "[stage=display] started (gen={gen}, {} ({}) {}x{}, sender_port={}, remote_ssrc={:#x}, elapsed_ms={:.1})",
        device_name,
        product_version,
        negotiated.width,
        negotiated.height,
        sender_video_port,
        remote_ssrc,
        session_started.elapsed().as_secs_f64() * 1000.0
    );

    // Reuse existing bounded FFmpeg VideoDecoderRunner -> LatestFrameSlot pipeline.
    let pool = PacketPool::with_counters(Arc::clone(&counters));
    let (video_tx, video_rx) = mpsc::channel::<VideoEvent>(VIDEO_PACKET_CHANNEL_CAP);
    let _ = video_tx.send(VideoEvent::Codec(CODEC_ID_H265)).await;

    let snap_tx_dec = snapshot_tx.clone();
    let ctx_dec = egui_ctx.clone();
    let gen_dec = Arc::clone(&session_gen);
    let slot_dec = Arc::clone(&latest_frame);
    let pool_dec = Arc::clone(&pool);
    let counters_dec = Arc::clone(&counters);
    let hw_mode = settings.hw_decode;
    let active_rotation_deg = Arc::new(AtomicU16::new(0));
    let rot_dec = Arc::clone(&active_rotation_deg);
    let last_dec_dims = Arc::new(Mutex::new((negotiated.width, negotiated.height)));
    let dims_dec = Arc::clone(&last_dec_dims);
    let logged_first_decode = Arc::new(AtomicBool::new(false));
    let first_dec_flag = Arc::clone(&logged_first_decode);
    let decoder_task = runtime.spawn_blocking(move || {
        VideoDecoderRunner::run_blocking(
            video_rx,
            slot_dec,
            pool_dec,
            counters_dec,
            ctx_dec.clone(),
            hw_mode,
            move |w, h, fps, latency_ms, backend| {
                if is_stale_gen(&gen_dec, gen) {
                    return;
                }
                if !first_dec_flag.swap(true, Ordering::AcqRel) {
                    info!(
                        "[stage=decode] first frame (gen={gen}, {}x{}, backend={backend}, elapsed_ms={:.1})",
                        w,
                        h,
                        session_started.elapsed().as_secs_f64() * 1000.0
                    );
                }
                if let Ok(mut prev) = dims_dec.lock() {
                    if *prev != (w, h) {
                        info!(
                            "iOS video resolution changed: {}x{} -> {}x{}",
                            prev.0, prev.1, w, h
                        );
                        *prev = (w, h);
                    }
                }
                let rot = rot_dec.load(Ordering::Acquire);
                let (disp_w, disp_h) = display_dims_for_rotation(w, h, rot);
                let mut snap = snap_tx_dec.borrow().clone();
                snap.metrics.video_width = disp_w;
                snap.metrics.video_height = disp_h;
                snap.metrics.video_rotation_deg = rot;
                snap.metrics.fps = fps;
                snap.metrics.decode_latency_ms = latency_ms;
                snap.metrics.decoder_backend = backend.to_string();
                let _ = snap_tx_dec.send(snap);
            },
        )
    });

    // Request an initial IDR right away if the peer port and SSRC are already known.
    let mut fir_seq: u8 = 1;
    if remote_ssrc != 0 && sender_video_port != 0 {
        let kf = build_keyframe_request(our_ssrc, &cname, remote_ssrc, &[], fir_seq);
        let _ = video_udp.send_to(sender_video_port, kf).await;
        fir_seq = fir_seq.wrapping_add(1);
    }

    update_status(
        &snapshot_tx,
        &egui_ctx,
        &session_gen,
        gen,
        "display: attaching orientation & HID control...".into(),
    );
    // Connect SpringBoardServices over lockdownd for live interface orientation polling.
    let mut springboard = match tokio::time::timeout(
        Duration::from_millis(1500),
        SpringBoardServicesClient::connect(&*provider),
    )
    .await
    {
        Ok(Ok(mut sb)) => {
            if let Ok(Ok(orient)) =
                tokio::time::timeout(CONTROL_RPC_TIMEOUT, sb.get_interface_orientation()).await
            {
                if let Some(deg) = orientation_to_rotation_deg(orient) {
                    active_rotation_deg.store(deg, Ordering::Release);
                    info!(
                        "iOS initial interface orientation: {:?} ({}) -> {} deg",
                        orient, orient as u8, deg
                    );
                }
            }
            Some(sb)
        }
        Ok(Err(e)) => {
            warn!("SpringBoardServices connect failed (auto-rotation disabled): {e:?}");
            None
        }
        Err(_) => {
            warn!("SpringBoardServices connect timed out (auto-rotation disabled)");
            None
        }
    };
    let initial_rot = active_rotation_deg.load(Ordering::Acquire);
    let (initial_disp_w, initial_disp_h) =
        display_dims_for_rotation(negotiated.width, negotiated.height, initial_rot);

    // Attach CoreDevice HID only after DisplayService media stream is live (iOS 27+ auth gate).
    // Spawn HID, orientation polling, and USB watchdog onto separate async tasks so NO slow RPC
    // or multi-step gesture ever blocks RTP draining or RTCP keepalives (frame_ack/rctl/liveness).
    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(INPUT_EVENT_CHANNEL_CAP);
    let hid_bridge = IosHidBridge::connect(&mut adapter, &mut handshake).await;
    info!(
        "[stage=hid] connected={} (gen={gen}, elapsed_ms={:.1})",
        hid_bridge.is_some(),
        session_started.elapsed().as_secs_f64() * 1000.0
    );
    let gesture_active = Arc::new(AtomicBool::new(false));
    let keyframe_notify = Arc::new(Notify::new());
    let (worker_cancel_tx, worker_cancel_rx) = watch::channel(false);

    // Spawn isolated iOS system audio pipeline (AAC-ELD 48kHz stereo -> FFmpeg -> CPAL).
    // Any audio init/decode failure stays strictly inside this task and never kills video.
    let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(IOS_AUDIO_CHANNEL_CAP);
    let audio_status_slot = Arc::new(Mutex::new((false, None::<String>)));
    let audio_task = {
        let cancel_audio = worker_cancel_rx.clone();
        let snap_audio = snapshot_tx.clone();
        let ctx_audio = egui_ctx.clone();
        let gen_audio = Arc::clone(&session_gen);
        let slot_audio = Arc::clone(&audio_status_slot);
        let audio_cfg = IosAudioConfig {
            enabled: Arc::clone(&audio_enabled),
            routing_phone_only: Arc::clone(&audio_phone_only),
            volume_bits: Arc::clone(&audio_volume_bits),
            muted: Arc::clone(&audio_muted),
            preferred_output_device: settings.audio_output_device.clone(),
            buffer_mode: settings.audio_buffer_mode,
            counters: Arc::clone(&counters),
            expected_payload_type: audio_pt,
            session_gen: gen,
        };
        tokio::spawn(run_ios_audio_worker(
            audio_rx,
            audio_cfg,
            cancel_audio,
            move |active, note| {
                if let Ok(mut g) = slot_audio.lock() {
                    *g = (active, note.clone());
                }
                if is_stale_gen(&gen_audio, gen) {
                    return;
                }
                let mut snap = snap_audio.borrow().clone();
                if matches!(snap.phase, SessionPhase::Active) {
                    snap.metrics.audio_active = active;
                    snap.metrics.audio_transport = active.then_some(TransportKind::Usb);
                    snap.metrics.audio_note = note;
                    let _ = snap_audio.send(snap);
                    ctx_audio.request_repaint();
                }
            },
        ))
    };

    let hid_task = if let Some(hid) = hid_bridge {
        if let Ok(mut g) = input_tx_slot.lock() {
            *g = Some(input_tx.clone());
        }
        let cancel_hid = worker_cancel_rx.clone();
        let state_hid = HidWorkerState {
            active_rotation_deg: Arc::clone(&active_rotation_deg),
            gesture_active: Arc::clone(&gesture_active),
            keyframe_notify: Arc::clone(&keyframe_notify),
            mute_phone_speaker: Arc::clone(&mute_phone_speaker),
            speaker_notify: Arc::clone(&speaker_notify),
        };
        Some(tokio::spawn(run_ios_hid_worker(
            hid, input_rx, cancel_hid, state_hid,
        )))
    } else {
        drop(input_rx);
        None
    };

    let orient_task = if let Some(mut sb) = springboard.take() {
        let mut cancel_orient = worker_cancel_rx.clone();
        let rot_orient = Arc::clone(&active_rotation_deg);
        let dims_orient = Arc::clone(&last_dec_dims);
        let snap_orient = snapshot_tx.clone();
        let ctx_orient = egui_ctx.clone();
        let gen_orient = Arc::clone(&session_gen);
        let default_dims = (negotiated.width, negotiated.height);
        Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(ORIENTATION_POLL_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_orient.changed() => break,
                    _ = tick.tick() => {
                        match tokio::time::timeout(CONTROL_RPC_TIMEOUT, sb.get_interface_orientation()).await {
                            Ok(Ok(orient)) => {
                                if let Some(next_deg) = orientation_to_rotation_deg(orient) {
                                    let prev_deg = rot_orient.swap(next_deg, Ordering::AcqRel);
                                    if prev_deg != next_deg && !is_stale_gen(&gen_orient, gen) {
                                        let (raw_w, raw_h) = dims_orient.lock().map(|g| *g).unwrap_or(default_dims);
                                        let (disp_w, disp_h) = display_dims_for_rotation(raw_w, raw_h, next_deg);
                                        info!(
                                            "iOS orientation changed: {:?} ({}) | {} deg -> {} deg | display {}x{}",
                                            orient, orient as u8, prev_deg, next_deg, disp_w, disp_h
                                        );
                                        let mut snap = snap_orient.borrow().clone();
                                        snap.metrics.video_rotation_deg = next_deg;
                                        snap.metrics.video_width = disp_w;
                                        snap.metrics.video_height = disp_h;
                                        let _ = snap_orient.send(snap);
                                        ctx_orient.request_repaint();
                                    }
                                }
                            }
                            Ok(Err(e)) => {
                                warn!("SpringBoardServices get_interface_orientation failed; stopping orientation polling: {e:?}");
                                break;
                            }
                            Err(_) => {
                                debug!("SpringBoardServices get_interface_orientation timed out");
                            }
                        }
                    }
                }
            }
        }))
    } else {
        None
    };

    let (usb_lost_tx, mut usb_lost_rx) = watch::channel(false);
    let usb_task = {
        let mut cancel_usb = worker_cancel_rx;
        let udid_usb = udid.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(USB_PRESENCE_CHECK_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_usb.changed() => break,
                    _ = tick.tick() => {
                        if !crate::ios::is_usb_device_attached(&udid_usb).await {
                            let _ = usb_lost_tx.send(true);
                            break;
                        }
                    }
                }
            }
        })
    };

    let (init_audio_active, init_audio_note) = audio_status_slot
        .lock()
        .map(|g| g.clone())
        .unwrap_or((false, None));
    publish_phase(
        &snapshot_tx,
        &egui_ctx,
        &session_gen,
        gen,
        SessionPhase::Active,
        SessionMetrics {
            device_name,
            serial: udid.clone(),
            transport_type: TransportKind::Usb,
            video_transport: Some(TransportKind::Usb),
            audio_transport: init_audio_active.then_some(TransportKind::Usb),
            audio_active: init_audio_active,
            video_codec_label: "H.265 (HEVC)".into(),
            video_width: initial_disp_w,
            video_height: initial_disp_h,
            video_rotation_deg: initial_rot,
            audio_note: init_audio_note,
            ..Default::default()
        },
    );

    // Re-request IDR keyframe right as Active loop begins draining RTP.
    if remote_ssrc != 0 && sender_video_port != 0 {
        let kf = build_keyframe_request(our_ssrc, &cname, remote_ssrc, &[], fir_seq);
        let _ = video_udp.send_to(sender_video_port, kf).await;
        fir_seq = fir_seq.wrapping_add(1);
    }

    let mut depacketizer = HevcDepacketizer::new();
    let mut last_ts: Option<u32> = None;
    let mut base_seq: Option<u16> = None;
    let mut highest_seq: u32 = 0;
    let mut frames_acked: u16 = 0;
    let mut last_sr_ntp: u32 = 0;
    let mut last_sr_at: Option<Instant> = None;
    let our_audio_ssrc = our_ssrc.wrapping_add(1);
    let mut audio_last_sr_ntp: u32 = 0;
    let mut audio_last_sr_at: Option<Instant> = None;
    let mut audio_base_seq: Option<u16> = None;
    let mut audio_highest_seq: u32 = 0;
    let mut audio_pkts_dropped: u64 = 0;
    let mut last_rtp_at: Option<Instant> = None;
    let start_instant = Instant::now();

    let mut liveness_tick = tokio::time::interval(RTCP_LIVENESS_INTERVAL);
    liveness_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut rctl_tick = tokio::time::interval(RTCP_RCTL_INTERVAL);
    rctl_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut metrics_tick = tokio::time::interval(METRICS_TICK_INTERVAL);
    metrics_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut recovery_tick = tokio::time::interval(RECOVERY_TICK_INTERVAL);
    recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut rate_tracker = RateTracker::default();
    let mut sys_sampler = ProcessTelemetrySampler::new();
    let mut bitrate_bytes_window: u64 = 0;
    let mut bitrate_window_start = Instant::now();
    let mut last_rate_tick = Instant::now();
    let mut current_bitrate_mbps: f32 = 0.0;
    let mut rtp_pkts_total: u64 = 0;
    let mut aus_emitted_total: u64 = 0;
    let mut last_hb_at = Instant::now();
    let mut last_kf_sent_at = Instant::now() - RECOVERY_KF_COOLDOWN;
    let mut startup_kf_sent: u32 = 0;
    let mut stall_kf_sent: u32 = 0;
    let mut last_seen_au: u64 = 0;
    let mut last_seen_dec: u64 = 0;
    let mut last_seen_bp_drops: u64 = 0;
    let mut last_dec_progress_at = Instant::now();

    let mut stream_err: Option<(&'static str, String)> = None;

    loop {
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                debug!("iOS DisplayService session cancelled");
                break;
            }
            _ = usb_lost_rx.changed(), if *usb_lost_rx.borrow() => {
                stream_err = Some((
                    "display",
                    "iPhone USB cable disconnected. Reconnect the cable and click Reconnect.".into(),
                ));
                break;
            }
            _ = keyframe_notify.notified() => {
                if remote_ssrc != 0 && sender_video_port != 0 {
                    let kf = build_keyframe_request(our_ssrc, &cname, remote_ssrc, &[], fir_seq);
                    if let Err(e) = video_udp.send_to(sender_video_port, kf).await {
                        stream_err = Some(("tunnel", format!("RTCP keyframe request failed: {e:?}")));
                        break;
                    }
                    fir_seq = fir_seq.wrapping_add(1);
                }
            }
            audio_dg = audio_udp.recv() => {
                let dg = match audio_dg {
                    Ok(d) => d,
                    Err(e) => {
                        let usb_ok = crate::ios::is_usb_device_attached(&udid).await;
                        warn!(
                            "iOS audio UDP stream closed: {e:?} (gen={gen}, usb_attached={usb_ok}, last_rtp_age_ms={})",
                            last_rtp_at.map(|t| t.elapsed().as_millis()).unwrap_or(0)
                        );
                        stream_err = Some(("display", format!("iOS audio UDP stream closed: {e:?}")));
                        break;
                    }
                };
                if dg.source_port != 0 && dg.source_port != sender_audio_port {
                    sender_audio_port = dg.source_port;
                }
                if is_rtcp(&dg.data) {
                    if let Some(sr) = SenderReport::parse_first(&dg.data) {
                        if remote_audio_ssrc == 0 {
                            remote_audio_ssrc = sr.ssrc;
                        }
                        audio_last_sr_ntp = sr.ntp_middle;
                        audio_last_sr_at = Some(Instant::now());
                    }
                    continue;
                }
                if let Some(pkt) = RtpPacket::parse(&dg.data) {
                    if remote_audio_ssrc == 0 {
                        remote_audio_ssrc = pkt.ssrc;
                    }
                    let seq_base = *audio_base_seq.get_or_insert(pkt.sequence_number);
                    let rel_seq = pkt.sequence_number.wrapping_sub(seq_base) as u32;
                    if rel_seq >= audio_highest_seq {
                        audio_highest_seq = rel_seq;
                    }
                }
                if audio_tx.try_send(dg.data).is_err() {
                    audio_pkts_dropped = audio_pkts_dropped.saturating_add(1);
                }
            }
            video_dg = video_udp.recv() => {
                let dg = match video_dg {
                    Ok(d) => d,
                    Err(e) => {
                        let usb_ok = crate::ios::is_usb_device_attached(&udid).await;
                        warn!(
                            "iOS video UDP recv error: {e:?} (gen={gen}, usb_attached={usb_ok}, last_rtp_age_ms={})",
                            last_rtp_at.map(|t| t.elapsed().as_millis()).unwrap_or(0)
                        );
                        stream_err = Some(("display", format!("video UDP recv error: {e:?}")));
                        break;
                    }
                };
                if dg.source_port != 0 && dg.source_port != sender_video_port {
                    info!(
                        "[stage=rtp] latched iPhone sender_video_port={} (was {}, gen={gen})",
                        dg.source_port, sender_video_port
                    );
                    sender_video_port = dg.source_port;
                }
                if is_rtcp(&dg.data) {
                    if let Some(sr) = SenderReport::parse_first(&dg.data) {
                        if remote_ssrc == 0 {
                            remote_ssrc = sr.ssrc;
                        }
                        last_sr_ntp = sr.ntp_middle;
                        last_sr_at = Some(Instant::now());
                    }
                    continue;
                }
                let Some(pkt) = RtpPacket::parse(&dg.data) else {
                    continue;
                };
                if last_rtp_at.is_none() {
                    info!(
                        "[stage=rtp] first RTP packet (gen={gen}, pt={}, seq={}, ssrc={:#x}, src_port={}, elapsed_ms={:.1})",
                        pkt.payload_type,
                        pkt.sequence_number,
                        pkt.ssrc,
                        dg.source_port,
                        session_started.elapsed().as_secs_f64() * 1000.0
                    );
                }
                last_rtp_at = Some(Instant::now());
                rtp_pkts_total = rtp_pkts_total.saturating_add(1);
                if remote_ssrc == 0 {
                    remote_ssrc = pkt.ssrc;
                }
                if last_rtp_at.is_some() && sender_video_port != 0 && remote_ssrc != 0 && startup_kf_sent == 0 {
                    let kf = build_keyframe_request(our_ssrc, &cname, remote_ssrc, &[], fir_seq);
                    if video_udp.send_to(sender_video_port, kf).await.is_ok() {
                        fir_seq = fir_seq.wrapping_add(1);
                        startup_kf_sent = 1;
                        last_kf_sent_at = Instant::now();
                        info!("[stage=kf] reason=startup attempt=1 gen={gen} port={sender_video_port} ssrc={remote_ssrc:#x}");
                    }
                }
                let seq_base = *base_seq.get_or_insert(pkt.sequence_number);
                let rel_seq = pkt.sequence_number.wrapping_sub(seq_base) as u32;
                if rel_seq >= highest_seq {
                    highest_seq = rel_seq;
                }

                // Flush completed previous access unit when RTP timestamp advances.
                if let Some(prev_ts) = last_ts {
                    if prev_ts != pkt.timestamp {
                        let au = depacketizer.take_output();
                        if !au.is_empty() {
                            let is_kf = has_hevc_irap(&au);
                            bitrate_bytes_window = bitrate_bytes_window.saturating_add(au.len() as u64);
                            counters.video_packets_received.fetch_add(1, Ordering::Relaxed);
                            aus_emitted_total = aus_emitted_total.saturating_add(1);
                            let mut pooled = pool.take(au.len());
                            pooled.copy_from_slice(&au);
                            let ev = VideoEvent::Packet(VideoPacket {
                                data: pooled,
                                is_keyframe: is_kf,
                                recv_at: Instant::now(),
                            });
                            if let Err(e) = enqueue_video_event(&video_tx, ev, &pool, &counters).await {
                                stream_err = Some(("display", e));
                                break;
                            }
                            if sender_video_port != 0 {
                                let ack = build_frame_ack(our_ssrc, prev_ts);
                                if let Err(e) = video_udp.send_to(sender_video_port, ack).await {
                                    stream_err = Some(("tunnel", format!("RTCP frame ACK failed: {e:?}")));
                                    break;
                                }
                            }
                            frames_acked = frames_acked.wrapping_add(1);
                        }
                    }
                }
                last_ts = Some(pkt.timestamp);
                depacketizer.push(pkt.sequence_number, pkt.timestamp, pkt.payload);
            }
            _ = rctl_tick.tick() => {
                if remote_ssrc != 0 && sender_video_port != 0 && base_seq.is_some() {
                    let clock_ms = start_instant.elapsed().as_millis() as u16;
                    let rctl = build_rctl(our_ssrc, clock_ms, frames_acked, highest_seq as u16);
                    if let Err(e) = video_udp.send_to(sender_video_port, rctl).await {
                        stream_err = Some(("tunnel", format!("RTCP RCTL send failed: {e:?}")));
                        break;
                    }
                }
            }
            _ = liveness_tick.tick() => {
                let action = evaluate_media_watchdog(
                    last_rtp_at.is_some(),
                    start_instant.elapsed(),
                    last_rtp_at.map(|t| t.elapsed()).unwrap_or_default(),
                    gesture_active.load(Ordering::Acquire),
                );
                match action {
                    WatchdogAction::Ok => {}
                    WatchdogAction::FatalNoInitialRtp => {
                        warn!(
                            "iOS session received 0 RTP packets after {:.1}s (gen={gen})",
                            start_instant.elapsed().as_secs_f32()
                        );
                        stream_err = Some((
                            "display",
                            "DisplayService started, but no RTP video packets arrived after 8s. Auto-reconnecting or click Reconnect.".into(),
                        ));
                        break;
                    }
                    WatchdogAction::FatalStreamSilent => {
                        let age_ms = last_rtp_at.map(|t| t.elapsed().as_millis()).unwrap_or(0);
                        warn!(
                            "iOS RTP stream stopped for {} ms (gen={gen})",
                            age_ms
                        );
                        stream_err = Some((
                            "display",
                            format!(
                                "iOS RTP video stream stopped receiving packets for {:.1}s. Reconnecting...",
                                age_ms as f32 / 1000.0
                            ),
                        ));
                        break;
                    }
                    WatchdogAction::ProbeAndKeyframe => {
                        let age_ms = last_rtp_at.map(|t| t.elapsed().as_millis()).unwrap_or(0);
                        let alive = matches!(
                            tokio::time::timeout(
                                CONTROL_RPC_TIMEOUT,
                                display.get_media_stream_server_status(),
                            )
                            .await,
                            Ok(Ok(_))
                        );
                        if !alive {
                            warn!(
                                "iOS stream stall probe failed (gen={gen}, last_rtp_age_ms={age_ms})"
                            );
                            stream_err = Some((
                                "tunnel",
                                "iOS stream stalled and CoreDevice tunnel did not respond. Reconnect cable and click Reconnect.".into(),
                            ));
                            break;
                        }
                        if remote_ssrc != 0 && sender_video_port != 0 {
                            let kf = build_keyframe_request(our_ssrc, &cname, remote_ssrc, &[], fir_seq);
                            let _ = video_udp.send_to(sender_video_port, kf).await;
                            fir_seq = fir_seq.wrapping_add(1);
                        }
                    }
                }
                let dlsr = last_sr_at
                    .map(|t| (t.elapsed().as_secs_f64() * 65536.0) as u32)
                    .unwrap_or(0);
                let blocks = if remote_ssrc != 0 {
                    vec![ReportBlock {
                        source_ssrc: remote_ssrc,
                        highest_seq,
                        lsr: last_sr_ntp,
                        dlsr,
                        ..Default::default()
                    }]
                } else {
                    Vec::new()
                };
                if sender_video_port != 0 {
                    let liveness = build_liveness(our_ssrc, &cname, &blocks);
                    if let Err(e) = video_udp.send_to(sender_video_port, liveness).await {
                        stream_err = Some(("tunnel", format!("RTCP liveness send failed: {e:?}")));
                        break;
                    }
                }
                if sender_audio_port != 0 && remote_audio_ssrc != 0 {
                    let audio_dlsr = audio_last_sr_at
                        .map(|t| (t.elapsed().as_secs_f64() * 65536.0) as u32)
                        .unwrap_or(0);
                    let audio_blocks = vec![ReportBlock {
                        source_ssrc: remote_audio_ssrc,
                        highest_seq: audio_highest_seq,
                        lsr: audio_last_sr_ntp,
                        dlsr: audio_dlsr,
                        ..Default::default()
                    }];
                    let audio_liveness = build_liveness(our_audio_ssrc, &cname, &audio_blocks);
                    if let Err(e) = audio_udp.send_to(sender_audio_port, audio_liveness).await {
                        debug!("Non-fatal iOS audio RTCP liveness send warning: {e:?}");
                    }
                }
            }
            _ = recovery_tick.tick() => {
                if sender_video_port == 0 || remote_ssrc == 0 {
                    continue;
                }
                let dec_now = counters.video_frames_decoded.load(Ordering::Relaxed);
                let bp_now = counters.video_packets_dropped_backpressure.load(Ordering::Relaxed);
                if dec_now > last_seen_dec {
                    last_seen_dec = dec_now;
                    last_seen_au = aus_emitted_total;
                    last_dec_progress_at = Instant::now();
                    stall_kf_sent = 0;
                }
                let new_aus = aus_emitted_total.saturating_sub(last_seen_au);
                let new_bp = bp_now.saturating_sub(last_seen_bp_drops);
                let dec_stalled_for = if new_aus > 0 {
                    last_dec_progress_at.elapsed()
                } else {
                    Duration::ZERO
                };
                let action = evaluate_decoder_recovery(RecoveryState {
                    aus: new_aus,
                    decoded: dec_now,
                    bp_drops: new_bp,
                    dec_stalled_for,
                    since_last_kf: last_kf_sent_at.elapsed(),
                    startup_kf_sent,
                    stall_kf_sent,
                });
                match action {
                    RecoveryAction::None => {}
                    RecoveryAction::StartupKeyframe => {
                        let kf = build_keyframe_request(our_ssrc, &cname, remote_ssrc, &[], fir_seq);
                        if video_udp.send_to(sender_video_port, kf).await.is_ok() {
                            fir_seq = fir_seq.wrapping_add(1);
                            startup_kf_sent = startup_kf_sent.saturating_add(1);
                            last_kf_sent_at = Instant::now();
                            info!(
                                "[stage=kf] reason=startup attempt={startup_kf_sent}/{STARTUP_KF_MAX_ATTEMPTS} gen={gen} au={aus_emitted_total}"
                            );
                        }
                    }
                    RecoveryAction::FlushAndKeyframe(reason) => {
                        let _ = video_tx.try_send(VideoEvent::FlushDecoder);
                        let kf = build_keyframe_request(our_ssrc, &cname, remote_ssrc, &[], fir_seq);
                        if video_udp.send_to(sender_video_port, kf).await.is_ok() {
                            fir_seq = fir_seq.wrapping_add(1);
                            last_kf_sent_at = Instant::now();
                            last_seen_bp_drops = bp_now;
                            if reason == "dec_stall" {
                                stall_kf_sent = stall_kf_sent.saturating_add(1);
                                last_seen_au = aus_emitted_total;
                                last_dec_progress_at = Instant::now();
                            }
                            warn!(
                                "[stage=kf] reason={reason} gen={gen} au={aus_emitted_total} dec={dec_now} bp={bp_now} stall_attempt={stall_kf_sent}/{DEC_STALL_MAX_ATTEMPTS}"
                            );
                        }
                    }
                }
            }
            _ = metrics_tick.tick() => {
                if is_stale_gen(&session_gen, gen) {
                    break;
                }
                let bw_dt = bitrate_window_start.elapsed().as_secs_f64();
                if bw_dt >= 0.4 {
                    current_bitrate_mbps = ((bitrate_bytes_window as f64 * 8.0) / bw_dt / 1_000_000.0) as f32;
                    bitrate_bytes_window = 0;
                    bitrate_window_start = Instant::now();
                }
                sys_sampler.sample_into(&counters);
                let rate_dt = last_rate_tick.elapsed().as_secs_f32();
                last_rate_tick = Instant::now();
                let totals = counters.snapshot_totals();
                let rates = rate_tracker.compute_step(&totals, rate_dt);
                if last_hb_at.elapsed() >= Duration::from_secs(1) {
                    last_hb_at = Instant::now();
                    let (dw, dh) = last_dec_dims.lock().map(|g| *g).unwrap_or((0, 0));
                    info!(
                        "[hb gen={gen}] rtp={rtp_pkts_total} au={aus_emitted_total} dec={} ren={} slot_seq={} drop_stale={} drop_bp={} dec_err={} gl_reset={} hw_fb={} aud_dec={} aud_err={} aud_drop={} last_rtp_age_ms={} dims={dw}x{dh} port={sender_video_port} ssrc={remote_ssrc:#x}",
                        totals.video_frames_decoded,
                        totals.video_frames_rendered,
                        latest_frame.last_seq(),
                        totals.video_frames_dropped_stale,
                        totals.video_packets_dropped_backpressure,
                        totals.video_decoder_errors,
                        totals.video_gl_resets,
                        totals.video_hw_fallbacks,
                        totals.audio_packets_decoded,
                        totals.audio_decode_errors,
                        audio_pkts_dropped,
                        last_rtp_at.map(|t| t.elapsed().as_millis()).unwrap_or(0),
                    );
                }
                let mut snap = snapshot_tx.borrow().clone();
                snap.metrics.totals = totals;
                snap.metrics.rates = rates;
                snap.metrics.video_bitrate_mbps = current_bitrate_mbps;
                let _ = snapshot_tx.send(snap);
                egui_ctx.request_repaint();
            }
        }
    }

    // Signal all background workers (HID, orientation polling, USB watchdog) to stop cleanly.
    // Abort any worker that exceeds its bounded exit budget so worst-case teardown stays well
    // under THREAD_JOIN_TIMEOUT (4s) and zero orphan tasks can fight a new session.
    if let Ok(mut g) = input_tx_slot.lock() {
        *g = None;
    }
    let _ = worker_cancel_tx.send(true);
    drop(input_tx);
    drop(audio_tx);
    let mut audio_task = audio_task;
    if tokio::time::timeout(AUX_WORKER_STOP_TIMEOUT, &mut audio_task)
        .await
        .is_err()
    {
        audio_task.abort();
    }
    if let Some(mut task) = hid_task {
        if tokio::time::timeout(WORKER_STOP_TIMEOUT, &mut task)
            .await
            .is_err()
        {
            warn!("Aborting lingering iOS HID worker task");
            task.abort();
        }
    }
    if let Some(mut task) = orient_task {
        if tokio::time::timeout(AUX_WORKER_STOP_TIMEOUT, &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
    let mut usb_task = usb_task;
    if tokio::time::timeout(AUX_WORKER_STOP_TIMEOUT, &mut usb_task)
        .await
        .is_err()
    {
        usb_task.abort();
    }
    // Bound stop_media_stream so an unplugged USB cable never traps the achlys-ios thread.
    let _ = tokio::time::timeout(STOP_STREAM_TIMEOUT, display.stop_media_stream()).await;
    drop(video_tx);
    drop(audio_udp);
    drop(video_udp);
    let mut decoder_task = decoder_task;
    if tokio::time::timeout(DECODER_JOIN_TIMEOUT, &mut decoder_task)
        .await
        .is_err()
    {
        warn!("iOS decoder task did not exit within timeout");
    }

    if let Some(err) = stream_err {
        Err(err)
    } else {
        Ok(())
    }
}

fn orientation_to_rotation_deg(orient: InterfaceOrientation) -> Option<u16> {
    match orient {
        InterfaceOrientation::Portrait => Some(0),
        InterfaceOrientation::PortraitUpsideDown => Some(180),
        // Notch on left, home bar on right -> rotate portrait frame 270 deg CW (90 deg CCW) upright.
        InterfaceOrientation::LandscapeRight => Some(270),
        // Notch on right, home bar on left -> rotate portrait frame 90 deg CW upright.
        InterfaceOrientation::LandscapeLeft => Some(90),
        InterfaceOrientation::Unknown => None,
    }
}

fn display_dims_for_rotation(w: u32, h: u32, rotation_deg: u16) -> (u32, u32) {
    if rotation_deg == 90 || rotation_deg == 270 {
        (h, w)
    } else {
        (w, h)
    }
}

async fn enqueue_video_event(
    tx: &mpsc::Sender<VideoEvent>,
    ev: VideoEvent,
    pool: &Arc<PacketPool>,
    counters: &Arc<PipelineCounters>,
) -> Result<(), String> {
    let is_keyframe = matches!(&ev, VideoEvent::Packet(p) if p.is_keyframe);
    match tx.try_send(ev) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Closed(_)) => {
            Err("video decoder channel closed unexpectedly".into())
        }
        Err(mpsc::error::TrySendError::Full(returned)) => {
            if !is_keyframe {
                counters
                    .video_packets_dropped_backpressure
                    .fetch_add(1, Ordering::Relaxed);
                if let VideoEvent::Packet(p) = returned {
                    pool.give(p.data);
                }
                return Ok(());
            }
            tokio::time::timeout(BACKPRESSURE_DROP_TIMEOUT, tx.send(returned))
                .await
                .map_err(|_| "video decoder backpressure timeout on keyframe".to_string())?
                .map_err(|_| "video decoder channel closed unexpectedly".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_udid_filename_rejects_traversal() {
        assert_eq!(
            sanitize_udid_filename("00008101-000104E63AD8001E"),
            Some("00008101-000104E63AD8001E.plist".to_string())
        );
        assert_eq!(sanitize_udid_filename("../secret"), None);
        assert_eq!(sanitize_udid_filename("a/b"), None);
        assert_eq!(sanitize_udid_filename(""), None);
    }

    #[test]
    fn orientation_enum_maps_to_expected_rotation_and_dims() {
        assert_eq!(
            orientation_to_rotation_deg(InterfaceOrientation::Portrait),
            Some(0)
        );
        assert_eq!(
            orientation_to_rotation_deg(InterfaceOrientation::PortraitUpsideDown),
            Some(180)
        );
        assert_eq!(
            orientation_to_rotation_deg(InterfaceOrientation::LandscapeRight),
            Some(270)
        );
        assert_eq!(
            orientation_to_rotation_deg(InterfaceOrientation::LandscapeLeft),
            Some(90)
        );
        assert_eq!(
            orientation_to_rotation_deg(InterfaceOrientation::Unknown),
            None
        );
        assert_eq!(display_dims_for_rotation(1184, 2544, 0), (1184, 2544));
        assert_eq!(display_dims_for_rotation(1184, 2544, 180), (1184, 2544));
        assert_eq!(display_dims_for_rotation(1184, 2544, 90), (2544, 1184));
        assert_eq!(display_dims_for_rotation(1184, 2544, 270), (2544, 1184));
    }

    #[test]
    fn decoder_recovery_handles_startup_backpressure_and_stall() {
        assert_eq!(
            evaluate_decoder_recovery(RecoveryState {
                aus: 5,
                decoded: 0,
                bp_drops: 0,
                dec_stalled_for: Duration::ZERO,
                since_last_kf: Duration::from_millis(300),
                startup_kf_sent: 1,
                stall_kf_sent: 0,
            }),
            RecoveryAction::StartupKeyframe
        );
        // Startup keyframe burst is strictly bounded.
        assert_eq!(
            evaluate_decoder_recovery(RecoveryState {
                aus: 20,
                decoded: 0,
                bp_drops: 0,
                dec_stalled_for: Duration::from_secs(3),
                since_last_kf: Duration::from_secs(1),
                startup_kf_sent: STARTUP_KF_MAX_ATTEMPTS,
                stall_kf_sent: 0,
            }),
            RecoveryAction::None
        );
        assert_eq!(
            evaluate_decoder_recovery(RecoveryState {
                aus: 83,
                decoded: 17,
                bp_drops: 14,
                dec_stalled_for: Duration::from_millis(200),
                since_last_kf: Duration::from_millis(600),
                startup_kf_sent: 1,
                stall_kf_sent: 0,
            }),
            RecoveryAction::FlushAndKeyframe("drop_bp")
        );
        assert_eq!(
            evaluate_decoder_recovery(RecoveryState {
                aus: 50,
                decoded: 17,
                bp_drops: 0,
                dec_stalled_for: Duration::from_millis(1100),
                since_last_kf: Duration::from_millis(1100),
                startup_kf_sent: 1,
                stall_kf_sent: 0,
            }),
            RecoveryAction::FlushAndKeyframe("dec_stall")
        );
        // Healthy stream decoding normally does not flush or spam keyframes.
        assert_eq!(
            evaluate_decoder_recovery(RecoveryState {
                aus: 0,
                decoded: 120,
                bp_drops: 0,
                dec_stalled_for: Duration::ZERO,
                since_last_kf: Duration::from_secs(5),
                startup_kf_sent: 1,
                stall_kf_sent: 0,
            }),
            RecoveryAction::None
        );
    }

    #[test]
    fn media_watchdog_detects_missing_initial_rtp_and_silent_stream() {
        assert_eq!(
            evaluate_media_watchdog(false, Duration::from_secs(2), Duration::ZERO, false),
            WatchdogAction::Ok
        );
        assert_eq!(
            evaluate_media_watchdog(false, Duration::from_secs(8), Duration::ZERO, false),
            WatchdogAction::FatalNoInitialRtp
        );
        assert_eq!(
            evaluate_media_watchdog(true, Duration::from_secs(20), Duration::from_secs(4), false),
            WatchdogAction::ProbeAndKeyframe
        );
        assert_eq!(
            evaluate_media_watchdog(true, Duration::from_secs(20), Duration::from_secs(6), false),
            WatchdogAction::FatalStreamSilent
        );
        assert_eq!(
            evaluate_media_watchdog(true, Duration::from_secs(20), Duration::from_secs(10), true),
            WatchdogAction::Ok
        );
    }

    #[test]
    fn parse_video_server_status_reads_source_port_and_local_ssrc() {
        let mut cfg = plist::Dictionary::new();
        cfg.insert("SourcePort".into(), plist::Value::Integer(56908.into()));
        cfg.insert("CustomWidth".into(), plist::Value::Integer(1184.into()));
        cfg.insert("CustomHeight".into(), plist::Value::Integer(2544.into()));
        cfg.insert(
            "LocalSSRC".into(),
            plist::Value::Integer(2016801855i64.into()),
        );
        cfg.insert(
            "RemoteSSRC".into(),
            plist::Value::Integer(3432185233i64.into()),
        );
        let mut conn = plist::Dictionary::new();
        conn.insert("streamConfig".into(), plist::Value::Dictionary(cfg));
        let mut sess = plist::Dictionary::new();
        sess.insert("type".into(), plist::Value::String("video".into()));
        sess.insert("connection".into(), plist::Value::Dictionary(conn));
        let mut root = plist::Dictionary::new();
        root.insert(
            "sessions".into(),
            plist::Value::Array(vec![plist::Value::Dictionary(sess)]),
        );
        let info = parse_video_server_status(&plist::Value::Dictionary(root));
        assert_eq!(info.sender_port, 56908);
        assert_eq!(info.width, 1184);
        assert_eq!(info.height, 2544);
        assert_eq!(info.remote_ssrc, 2016801855);
    }
}
