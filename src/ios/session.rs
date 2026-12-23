use crate::mirror::decoder::LatestFrameSlot;
use crate::mirror::protocol::CODEC_ID_H265;
use crate::mirror::video::{PacketPool, VideoEvent, VideoPacket};
use crate::mirror::VideoDecoderRunner;
use crate::state::backend::{SessionMetrics, SessionPhase, SessionSnapshot, TransportKind};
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
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection};
use idevice::{Idevice, IdeviceError, IdeviceService, RsdService};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

/// Controller feature mask accepted by CoreDevice screen sharing negotiation.
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
const VIDEO_PACKET_CHANNEL_CAP: usize = 16;
const DISPLAY_CONNECT_RETRIES: u32 = 4;
const DISPLAY_CONNECT_RETRY_DELAY: Duration = Duration::from_millis(800);
const RTCP_LIVENESS_INTERVAL: Duration = Duration::from_secs(1);
const RTCP_RCTL_INTERVAL: Duration = Duration::from_millis(50);
const METRICS_TICK_INTERVAL: Duration = Duration::from_millis(500);
const USB_PRESENCE_CHECK_INTERVAL: Duration = Duration::from_millis(1200);
const STREAM_STALL_PROBE_AFTER: Duration = Duration::from_secs(3);
const CONTROL_RPC_TIMEOUT: Duration = Duration::from_millis(1000);
const STOP_STREAM_TIMEOUT: Duration = Duration::from_millis(800);
const THREAD_JOIN_TIMEOUT: Duration = Duration::from_secs(4);
const BACKPRESSURE_DROP_TIMEOUT: Duration = Duration::from_millis(350);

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

/// Manages one active iOS DisplayService mirroring session over USB CoreDevice tunnel.
pub struct IosBackend {
    runtime: Handle,
    counters: Arc<PipelineCounters>,
    latest_frame: Arc<LatestFrameSlot>,
    snapshot_tx: watch::Sender<SessionSnapshot>,
    snapshot_rx: watch::Receiver<SessionSnapshot>,
    session_gen: Arc<AtomicU64>,
    /// In-memory pairing cache (never persisted to disk/repo) so rapid unplug/replug avoids re-prompting Trust.
    cached_pairings: Arc<Mutex<HashMap<String, PairingFile>>>,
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
            cached_pairings: Arc::new(Mutex::new(HashMap::new())),
            active: None,
        }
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
        if self.active.is_some() {
            self.stop_session_sync();
        }
        let gen = self.session_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.latest_frame.clear();
        self.counters.reset_stream_counters();

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let snapshot_tx = self.snapshot_tx.clone();
        let counters = Arc::clone(&self.counters);
        let latest_frame = Arc::clone(&self.latest_frame);
        let session_gen = Arc::clone(&self.session_gen);
        let cached_pairings = Arc::clone(&self.cached_pairings);
        let runtime = self.runtime.clone();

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
                    cached_pairings,
                    cancel_rx,
                    egui_ctx: egui_ctx.clone(),
                }));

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
        self.session_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(active) = self.active.take() {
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
            if !joined {
                warn!("Timed out waiting for achlys-ios thread to exit during stop");
            }
        }
        self.latest_frame.clear();
        let idle = SessionSnapshot {
            phase: SessionPhase::Idle,
            ..Default::default()
        };
        let _ = self.snapshot_tx.send(idle);
    }

    pub fn clear_error_to_idle(&mut self) {
        // Always join any exiting achlys-ios thread before transitioning back to Idle.
        self.stop_session_sync();
    }
}

impl Drop for IosBackend {
    fn drop(&mut self) {
        self.session_gen.fetch_add(1, Ordering::AcqRel);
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

const DDI_REQUIRED_FILES: [&str; 3] = ["Image.dmg", "BuildManifest.plist", "Image.dmg.trustcache"];

fn push_unique_path(out: &mut Vec<PathBuf>, p: PathBuf) {
    if !out.iter().any(|existing| existing == &p) {
        out.push(p);
    }
}

fn appdata_ddi_target_dir(build_version: &str) -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    let base = PathBuf::from(appdata).join("AchlysSync").join("ddi");
    if build_version.is_empty() {
        Some(base)
    } else {
        Some(base.join(build_version))
    }
}

fn build_ddi_search_paths(
    build_version: &str,
    appdata_dir: Option<PathBuf>,
    exe_path: Option<PathBuf>,
    cwd_path: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    // 1. Primary persistent per-user cache: %APPDATA%\AchlysSync\ddi\<build> (then base dir).
    if let Some(appdata) = appdata_dir {
        let base = appdata.join("AchlysSync").join("ddi");
        if !build_version.is_empty() {
            push_unique_path(&mut paths, base.join(build_version));
        }
        push_unique_path(&mut paths, base);
    }

    // 2. Relative to executable directory (independent of process working directory).
    if let Some(exe_dir) = exe_path.and_then(|p| p.parent().map(PathBuf::from)) {
        for sub in ["ddi", "resources\\ddi"] {
            let base = exe_dir.join(sub);
            if !build_version.is_empty() {
                push_unique_path(&mut paths, base.join(build_version));
            }
            push_unique_path(&mut paths, base);
        }

        // 3. Dev fallback relative to exe ancestors (handles dist\Achlys-Sync\ and target\release\).
        let mut ancestor = exe_dir.as_path();
        for _ in 0..4 {
            let spike_base = ancestor.join("spikes").join("iphone_spike").join("ddi");
            if !build_version.is_empty() {
                push_unique_path(&mut paths, spike_base.join(build_version));
            }
            push_unique_path(&mut paths, spike_base);
            let Some(parent) = ancestor.parent() else {
                break;
            };
            ancestor = parent;
        }
    }

    // 4. Last-resort cwd dev fallback.
    if let Some(cwd) = cwd_path {
        let spike_base = cwd.join("spikes").join("iphone_spike").join("ddi");
        if !build_version.is_empty() {
            push_unique_path(&mut paths, spike_base.join(build_version));
        }
        push_unique_path(&mut paths, spike_base);
    }

    paths
}

fn default_ddi_search_paths(build_version: &str) -> Vec<PathBuf> {
    build_ddi_search_paths(
        build_version,
        std::env::var_os("APPDATA").map(PathBuf::from),
        std::env::current_exe().ok(),
        std::env::current_dir().ok(),
    )
}

fn is_valid_ddi_dir(dir: &std::path::Path) -> bool {
    DDI_REQUIRED_FILES
        .iter()
        .all(|name| dir.join(name).is_file())
}

fn locate_local_ddi(build_version: &str) -> (Option<PathBuf>, Vec<PathBuf>) {
    let searched = default_ddi_search_paths(build_version);
    let found = searched.iter().find(|dir| is_valid_ddi_dir(dir)).cloned();
    (found, searched)
}

fn copy_ddi_to_dir(src_dir: &std::path::Path, dest_dir: &std::path::Path) -> std::io::Result<()> {
    if src_dir == dest_dir {
        return Ok(());
    }
    std::fs::create_dir_all(dest_dir)?;
    for name in DDI_REQUIRED_FILES {
        let src = src_dir.join(name);
        let dst = dest_dir.join(name);
        let same_size = match (std::fs::metadata(&src), std::fs::metadata(&dst)) {
            (Ok(sm), Ok(dm)) => dm.is_file() && sm.len() == dm.len(),
            _ => false,
        };
        if !same_size {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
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
            if let Some(w) = cfg.get("CustomWidth").and_then(|v| v.as_unsigned_integer()) {
                out.width = w as u32;
            }
            if let Some(h) = cfg
                .get("CustomHeight")
                .and_then(|v| v.as_unsigned_integer())
            {
                out.height = h as u32;
            }
            if let Some(ssrc) = cfg.get("RemoteSSRC").and_then(|v| v.as_unsigned_integer()) {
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
    cached_pairings: Arc<Mutex<HashMap<String, PairingFile>>>,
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
        cached_pairings,
        mut cancel_rx,
        egui_ctx,
    } = ctx;
    // Stage 1: USB connection + pairing via usbmuxd / lockdownd
    let mut mux = UsbmuxdConnection::default()
        .await
        .map_err(|e| ("pairing", format!("usbmuxd connect failed: {e:?}")))?;
    let devs = mux
        .get_devices()
        .await
        .map_err(|e| ("pairing", format!("usbmuxd get_devices failed: {e:?}")))?;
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
    info!("iOS pairing ready (source={pairing_source})");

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
    let mut amfi = Box::pin(AmfiClient::connect(&*provider))
        .await
        .map_err(|e| {
            (
                "developer mode",
                format!("AmfiClient::connect failed: {e:?}"),
            )
        })?;
    let dev_mode_enabled = Box::pin(amfi.get_developer_mode_status())
        .await
        .map_err(|e| {
            (
                "developer mode",
                format!("get_developer_mode_status failed: {e:?}"),
            )
        })?;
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
    let proxy = Box::pin(CoreDeviceProxy::connect(&*provider))
        .await
        .map_err(|e| ("tunnel", format!("CoreDeviceProxy::connect failed: {e:?}")))?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let adapter = proxy
        .create_software_tunnel()
        .map_err(|e| ("tunnel", format!("create_software_tunnel failed: {e:?}")))?;
    let mut adapter = adapter.to_async_handle();
    let rsd_stream = Box::pin(adapter.connect(rsd_port))
        .await
        .map_err(|e| ("tunnel", format!("RSD TCP connect failed: {e:?}")))?;
    let mut handshake = Box::pin(RsdHandshake::new(rsd_stream))
        .await
        .map_err(|e| ("tunnel", format!("RsdHandshake::new failed: {e:?}")))?;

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
    let mut mounter = Box::pin(ImageMounter::connect(&*provider))
        .await
        .map_err(|e| ("DDI", format!("ImageMounter::connect failed: {e:?}")))?;
    let already_mounted =
        matches!(mounter.lookup_image(image_type).await, Ok(sig) if !sig.is_empty());

    if !already_mounted {
        if major_ios > 0 && major_ios < 17 {
            return Err((
                "DDI",
                format!("iOS {product_version} requires legacy DDI; Phase 2A supports iOS 17+ personalized DDI"),
            ));
        }
        let (found_ddi, searched_paths) = locate_local_ddi(&build_version);
        let Some(ddi_dir) = found_ddi else {
            let target_hint = appdata_ddi_target_dir(&build_version)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| format!("%APPDATA%\\AchlysSync\\ddi\\{build_version}"));
            let searched_list = searched_paths
                .iter()
                .map(|p| format!("- {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n");
            return Err((
                "DDI",
                format!(
                    "Personalized DDI for iOS {product_version} ({build_version}) is not mounted and no valid local cache was found.\nRequired files: {}\nRecommended cache location: {target_hint}\nPaths checked:\n{searched_list}",
                    DDI_REQUIRED_FILES.join(", ")
                ),
            ));
        };
        info!(
            "Using local DDI cache from {} for iOS {} ({})",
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
        ))
        .await
        .map_err(|e| ("DDI", format!("mount_personalized failed: {e:?}")))?;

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
    Box::pin(display.start_media_stream(audio_params))
        .await
        .map_err(|e| ("display", format!("audio start_media_stream failed: {e:?}")))?;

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
    Box::pin(display.start_media_stream(video_params))
        .await
        .map_err(|e| ("display", format!("video start_media_stream failed: {e:?}")))?;

    let negotiated = match display.get_media_stream_server_status().await {
        Ok(status) => parse_video_server_status(&status),
        Err(e) => {
            debug!("get_media_stream_server_status warning: {e:?}");
            NegotiatedVideoInfo::default()
        }
    };
    let sender_video_port = if negotiated.sender_port > 0 {
        negotiated.sender_port
    } else {
        50001
    };
    let mut remote_ssrc = negotiated.remote_ssrc;

    info!(
        "iOS DisplayService started: {} ({}) {}x{}, sender_port={}, remote_ssrc={:#x}",
        device_name,
        product_version,
        negotiated.width,
        negotiated.height,
        sender_video_port,
        remote_ssrc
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
                let mut snap = snap_tx_dec.borrow().clone();
                snap.metrics.video_width = w;
                snap.metrics.video_height = h;
                snap.metrics.fps = fps;
                snap.metrics.decode_latency_ms = latency_ms;
                snap.metrics.decoder_backend = backend.to_string();
                let _ = snap_tx_dec.send(snap);
            },
        )
    });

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
            video_codec_label: "H.265 (HEVC)".into(),
            video_width: negotiated.width,
            video_height: negotiated.height,
            audio_note: Some("iOS audio deferred (Phase 2A)".into()),
            ..Default::default()
        },
    );

    // Request initial IDR keyframe immediately over RTCP.
    let mut fir_seq: u8 = 1;
    if remote_ssrc != 0 {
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
    let mut last_media_at = Instant::now();
    let start_instant = Instant::now();

    let mut liveness_tick = tokio::time::interval(RTCP_LIVENESS_INTERVAL);
    liveness_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut rctl_tick = tokio::time::interval(RTCP_RCTL_INTERVAL);
    rctl_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut usb_check_tick = tokio::time::interval(USB_PRESENCE_CHECK_INTERVAL);
    usb_check_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    usb_check_tick.tick().await;
    let mut metrics_tick = tokio::time::interval(METRICS_TICK_INTERVAL);
    metrics_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut rate_tracker = RateTracker::default();
    let mut sys_sampler = ProcessTelemetrySampler::new();
    let mut bitrate_bytes_window: u64 = 0;
    let mut bitrate_window_start = Instant::now();
    let mut last_rate_tick = Instant::now();
    let mut current_bitrate_mbps: f32 = 0.0;

    let mut stream_err: Option<(&'static str, String)> = None;

    loop {
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                debug!("iOS DisplayService session cancelled");
                break;
            }
            _ = usb_check_tick.tick() => {
                if !crate::ios::is_usb_device_attached(&udid).await {
                    stream_err = Some((
                        "display",
                        "iPhone USB cable disconnected. Reconnect the cable and click Reconnect.".into(),
                    ));
                    break;
                }
            }
            audio_dg = audio_udp.recv() => {
                // Drain audio UDP datagrams in Phase 2A so tunnel buffers stay clear.
                if let Err(e) = audio_dg {
                    stream_err = Some(("display", format!("iOS audio UDP stream closed: {e:?}")));
                    break;
                }
            }
            video_dg = video_udp.recv() => {
                let dg = match video_dg {
                    Ok(d) => d,
                    Err(e) => {
                        stream_err = Some(("display", format!("video UDP recv error: {e:?}")));
                        break;
                    }
                };
                last_media_at = Instant::now();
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
                if remote_ssrc == 0 {
                    remote_ssrc = pkt.ssrc;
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
                            let ack = build_frame_ack(our_ssrc, prev_ts);
                            if let Err(e) = video_udp.send_to(sender_video_port, ack).await {
                                stream_err = Some(("tunnel", format!("RTCP frame ACK failed: {e:?}")));
                                break;
                            }
                            frames_acked = frames_acked.wrapping_add(1);
                        }
                    }
                }
                last_ts = Some(pkt.timestamp);
                depacketizer.push(pkt.sequence_number, pkt.timestamp, pkt.payload);
            }
            _ = rctl_tick.tick() => {
                if remote_ssrc != 0 && base_seq.is_some() {
                    let clock_ms = start_instant.elapsed().as_millis() as u16;
                    let rctl = build_rctl(our_ssrc, clock_ms, frames_acked, highest_seq as u16);
                    if let Err(e) = video_udp.send_to(sender_video_port, rctl).await {
                        stream_err = Some(("tunnel", format!("RTCP RCTL send failed: {e:?}")));
                        break;
                    }
                }
            }
            _ = liveness_tick.tick() => {
                if last_media_at.elapsed() >= STREAM_STALL_PROBE_AFTER {
                    if !crate::ios::is_usb_device_attached(&udid).await {
                        stream_err = Some((
                            "display",
                            "iPhone USB cable disconnected. Reconnect the cable and click Reconnect.".into(),
                        ));
                        break;
                    }
                    let alive = matches!(
                        tokio::time::timeout(
                            CONTROL_RPC_TIMEOUT,
                            display.get_media_stream_server_status(),
                        )
                        .await,
                        Ok(Ok(_))
                    );
                    if !alive {
                        stream_err = Some((
                            "tunnel",
                            "iOS stream stalled and CoreDevice tunnel did not respond. Reconnect cable and click Reconnect.".into(),
                        ));
                        break;
                    }
                    last_media_at = Instant::now();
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
                let liveness = build_liveness(our_ssrc, &cname, &blocks);
                if let Err(e) = video_udp.send_to(sender_video_port, liveness).await {
                    stream_err = Some(("tunnel", format!("RTCP liveness send failed: {e:?}")));
                    break;
                }
                if counters.video_frames_decoded.load(Ordering::Relaxed) == 0 && remote_ssrc != 0 {
                    let kf = build_keyframe_request(our_ssrc, &cname, remote_ssrc, &blocks, fir_seq);
                    let _ = video_udp.send_to(sender_video_port, kf).await;
                    fir_seq = fir_seq.wrapping_add(1);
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
                let mut snap = snapshot_tx.borrow().clone();
                snap.metrics.totals = totals;
                snap.metrics.rates = rates;
                snap.metrics.video_bitrate_mbps = current_bitrate_mbps;
                let _ = snapshot_tx.send(snap);
                egui_ctx.request_repaint();
            }
        }
    }

    // Bound stop_media_stream so an unplugged USB cable never traps the achlys-ios thread.
    let _ = tokio::time::timeout(STOP_STREAM_TIMEOUT, display.stop_media_stream()).await;
    drop(video_tx);
    drop(audio_udp);
    drop(video_udp);
    let _ = tokio::time::timeout(Duration::from_secs(1), decoder_task).await;

    if let Some(err) = stream_err {
        Err(err)
    } else {
        Ok(())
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
    fn ddi_search_order_prefers_appdata_then_exe_then_spike_ancestor() {
        let appdata = PathBuf::from(r"C:\Users\u\AppData\Roaming");
        let exe = PathBuf::from(r"D:\repo\dist\Achlys-Sync\AchlysSync.exe");
        let cwd = PathBuf::from(r"C:\Windows\System32");
        let paths = build_ddi_search_paths("24B119", Some(appdata), Some(exe), Some(cwd));
        assert_eq!(
            paths[0],
            PathBuf::from(r"C:\Users\u\AppData\Roaming\AchlysSync\ddi\24B119")
        );
        assert_eq!(
            paths[1],
            PathBuf::from(r"C:\Users\u\AppData\Roaming\AchlysSync\ddi")
        );
        assert_eq!(
            paths[2],
            PathBuf::from(r"D:\repo\dist\Achlys-Sync\ddi\24B119")
        );
        assert!(paths.contains(&PathBuf::from(r"D:\repo\spikes\iphone_spike\ddi")));
    }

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
    fn copy_ddi_to_dir_copies_all_required_files() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("achlys_ddi_test_{stamp}"));
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        for name in DDI_REQUIRED_FILES {
            std::fs::write(src.join(name), name.as_bytes()).unwrap();
        }
        assert!(is_valid_ddi_dir(&src));
        copy_ddi_to_dir(&src, &dst).unwrap();
        assert!(is_valid_ddi_dir(&dst));
        // Second call is idempotent.
        copy_ddi_to_dir(&src, &dst).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
