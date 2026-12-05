use crate::adb::{AdbClient, ConnectionType};
use crate::audio::{AudioPipeline, AudioStreamConfig};
use crate::input::controller::run_input_router;
use crate::mirror::decoder::LatestFrameSlot;
use crate::mirror::protocol::ControlMessage;
use crate::mirror::server::{
    launch_server, ServerHandle, ServerLaunchConfig, ServerStreams, StreamScope,
};
use crate::mirror::video::{PacketPool, VideoEvent, VideoReceiver};
use crate::mirror::VideoDecoderRunner;
use crate::state::metrics::{
    ComputedRates, CounterTotals, PipelineCounters, ProcessTelemetrySampler, RateTracker,
};
use crate::state::{AppError, ConnectionPreference, MirrorSettings};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

const VIDEO_PACKET_CHANNEL_CAP: usize = 16;
const CONTROL_CHANNEL_CAP: usize = 128;
const SWITCH_CHANNEL_CAP: usize = 4;
const SOCKET_SWAP_CAP: usize = 4;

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
    pub transport_type: ConnectionType,
    pub video_transport: Option<ConnectionType>,
    pub audio_transport: Option<ConnectionType>,
    pub multi_link_active: bool,
    pub video_codec_label: String,
    pub video_width: u32,
    pub video_height: u32,
    pub fps: f32,
    pub decode_latency_ms: f32,
    pub decoder_backend: String,
    pub audio_active: bool,
    pub audio_note: Option<String>,
    pub totals: CounterTotals,
    pub rates: ComputedRates,
}

impl Default for SessionMetrics {
    fn default() -> Self {
        Self {
            device_name: String::new(),
            serial: String::new(),
            transport_type: ConnectionType::Usb,
            video_transport: None,
            audio_transport: None,
            multi_link_active: false,
            video_codec_label: String::from("H.264 (AVC)"),
            video_width: 0,
            video_height: 0,
            fps: 0.0,
            decode_latency_ms: 0.0,
            decoder_backend: String::from("Automatic"),
            audio_active: false,
            audio_note: None,
            totals: CounterTotals::default(),
            rates: ComputedRates::default(),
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

enum SessionCommand {
    SwitchTransport(String),
    ReloadSettings(MirrorSettings),
}

struct ActiveSession {
    cancel_tx: watch::Sender<bool>,
    control_tx: mpsc::Sender<ControlMessage>,
    failover_tx: watch::Sender<Option<String>>,
    offload_tx: watch::Sender<Option<String>>,
    cmd_tx: mpsc::Sender<SessionCommand>,
    coordinator_task: JoinHandle<()>,
}

/// Manages strictly one active mirroring session and hybrid USB/Wi-Fi transport switching.
pub struct SessionManager {
    runtime: Handle,
    adb: AdbClient,
    counters: Arc<PipelineCounters>,
    latest_frame: Arc<LatestFrameSlot>,
    snapshot_tx: watch::Sender<SessionSnapshot>,
    snapshot_rx: watch::Receiver<SessionSnapshot>,
    active: Option<ActiveSession>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
}

impl SessionManager {
    pub fn new(runtime: Handle, adb: AdbClient, settings: &MirrorSettings) -> Self {
        let counters = Arc::new(PipelineCounters::default());
        let (snapshot_tx, snapshot_rx) = watch::channel(SessionSnapshot::default());
        Self {
            runtime,
            adb,
            counters: Arc::clone(&counters),
            latest_frame: Arc::new(LatestFrameSlot::with_counters(counters)),
            snapshot_tx,
            snapshot_rx,
            active: None,
            volume_bits: Arc::new(AtomicU32::new(settings.audio_volume.to_bits())),
            muted: Arc::new(AtomicBool::new(settings.audio_muted)),
        }
    }

    pub fn counters(&self) -> Arc<PipelineCounters> {
        Arc::clone(&self.counters)
    }

    pub fn update_adb(&mut self, adb: AdbClient) {
        self.adb = adb;
    }

    pub fn set_audio_volume(&self, volume: f32) {
        self.volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_audio_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn update_fallback_serial(&self, fallback: Option<String>) {
        if let Some(ref active) = self.active {
            let _ = active.failover_tx.send(fallback);
        }
    }

    pub fn update_offload_serial(&self, offload: Option<String>) {
        if let Some(ref active) = self.active {
            let _ = active.offload_tx.send(offload);
        }
    }

    pub fn switch_transport(&self, target_serial: String) {
        if let Some(ref active) = self.active {
            let _ = active
                .cmd_tx
                .try_send(SessionCommand::SwitchTransport(target_serial));
        }
    }

    pub fn reload_settings(&self, settings: MirrorSettings) {
        self.set_audio_volume(settings.audio_volume);
        self.set_audio_muted(settings.audio_muted);
        if let Some(ref active) = self.active {
            let _ = active
                .cmd_tx
                .try_send(SessionCommand::ReloadSettings(settings));
        }
    }

    pub fn latest_frame_slot(&self) -> Arc<LatestFrameSlot> {
        Arc::clone(&self.latest_frame)
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    pub fn control_sender(&self) -> Option<mpsc::Sender<ControlMessage>> {
        self.active.as_ref().map(|a| a.control_tx.clone())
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
        serial: String,
        initial_device_name: String,
        fallback_serial: Option<String>,
        audio_offload_serial: Option<String>,
        settings: MirrorSettings,
        egui_ctx: egui::Context,
    ) {
        if self.active.is_some() {
            self.stop_session_sync();
        }

        self.latest_frame.clear();
        self.counters.reset_stream_counters();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (control_tx, control_rx) = mpsc::channel::<ControlMessage>(CONTROL_CHANNEL_CAP);
        let (failover_tx, failover_rx) = watch::channel(fallback_serial);
        let (offload_tx, offload_rx) = watch::channel(audio_offload_serial);
        let (cmd_tx, cmd_rx) = mpsc::channel::<SessionCommand>(SWITCH_CHANNEL_CAP);

        let transport_type = ConnectionType::from_serial(&serial);
        let init_snapshot = SessionSnapshot {
            phase: SessionPhase::Starting(format!(
                "Starting {} mirror stream...",
                transport_type.label()
            )),
            metrics: SessionMetrics {
                device_name: initial_device_name,
                serial: serial.clone(),
                transport_type,
                video_codec_label: settings.video_codec.label().to_string(),
                ..Default::default()
            },
        };
        let _ = self.snapshot_tx.send(init_snapshot);
        egui_ctx.request_repaint();

        let runtime_ctx = SessionRuntime {
            adb: self.adb.clone(),
            egui_ctx,
            counters: Arc::clone(&self.counters),
            latest_frame: Arc::clone(&self.latest_frame),
            snapshot_tx: self.snapshot_tx.clone(),
            cancel_rx,
            failover_rx,
            offload_rx,
            cmd_rx,
            volume_bits: Arc::clone(&self.volume_bits),
            muted: Arc::clone(&self.muted),
            packet_pool: PacketPool::with_counters(Arc::clone(&self.counters)),
        };

        let coordinator_task = self.runtime.spawn(async move {
            runtime_ctx
                .run_lifecycle(serial, settings, control_rx)
                .await;
        });

        self.active = Some(ActiveSession {
            cancel_tx,
            control_tx,
            failover_tx,
            offload_tx,
            cmd_tx,
            coordinator_task,
        });
    }

    pub fn stop_session_sync(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };

        update_phase(&self.snapshot_tx, SessionPhase::Stopping);
        let _ = active.cancel_tx.send(true);
        drop(active.control_tx);
        drop(active.cmd_tx);

        // Bound wait on UI thread and force abort if ADB/socket teardown stalls so GUI never freezes.
        let handle = active.coordinator_task;
        let abort_handle = handle.abort_handle();
        let finished = self.runtime.block_on(async move {
            tokio::time::timeout(Duration::from_millis(350), handle)
                .await
                .is_ok()
        });
        if !finished {
            warn!("Session shutdown exceeded 350ms grace window; forcing coordinator abort");
            abort_handle.abort();
        }

        self.latest_frame.clear();
        let current = self.snapshot_rx.borrow().clone();
        if !matches!(current.phase, SessionPhase::Error(_)) {
            update_phase(&self.snapshot_tx, SessionPhase::Idle);
        }
    }

    pub fn clear_error_to_idle(&mut self) {
        if matches!(self.snapshot_rx.borrow().phase, SessionPhase::Error(_)) {
            self.active = None;
            update_phase(&self.snapshot_tx, SessionPhase::Idle);
        }
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        if self.active.is_some() {
            self.stop_session_sync();
        }
    }
}

struct SessionRuntime {
    adb: AdbClient,
    egui_ctx: egui::Context,
    counters: Arc<PipelineCounters>,
    latest_frame: Arc<LatestFrameSlot>,
    snapshot_tx: watch::Sender<SessionSnapshot>,
    cancel_rx: watch::Receiver<bool>,
    failover_rx: watch::Receiver<Option<String>>,
    offload_rx: watch::Receiver<Option<String>>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    packet_pool: Arc<PacketPool>,
}

enum AttemptOutcome {
    Cancelled,
    SwitchTo(String),
    Reload(MirrorSettings),
    Ended(Option<AppError>),
}

enum PrimaryStep {
    Ready(Box<ServerStreams>),
    RetryWith(String, MirrorSettings, bool),
    Finish(Option<AppError>),
}

struct AttachedOffload {
    companion: Option<ServerHandle>,
    audio_sock: Option<TcpStream>,
    audio_transport: Option<ConnectionType>,
    multi_link_active: bool,
}

enum OffloadStep {
    Attached(Box<AttachedOffload>),
    RetryWith {
        next_serial: String,
        next_settings: MirrorSettings,
        failover_attempted: bool,
        skip_offload_once: bool,
    },
    Cancelled,
}

impl SessionRuntime {
    async fn run_lifecycle(
        mut self,
        mut current_serial: String,
        mut settings: MirrorSettings,
        control_rx: mpsc::Receiver<ControlMessage>,
    ) {
        let (input_socket_tx, input_socket_rx) =
            mpsc::channel::<Option<TcpStream>>(SOCKET_SWAP_CAP);
        let input_task = {
            let cancel_rx = self.cancel_rx.clone();
            tokio::spawn(async move {
                run_input_router(input_socket_rx, control_rx, cancel_rx).await;
            })
        };

        let mut failover_attempted = false;
        let mut skip_offload_once = false;

        let final_error: Option<AppError> = loop {
            if *self.cancel_rx.borrow() {
                break None;
            }

            let current_transport = ConnectionType::from_serial(&current_serial);
            let offload_target = resolve_offload_target(
                &self.offload_rx,
                &current_serial,
                &settings,
                skip_offload_once,
            );
            skip_offload_once = false;

            let primary_scope = if offload_target.is_some() {
                StreamScope::VideoControlOnly
            } else {
                StreamScope::Full
            };
            self.mark_attempt_starting(
                &current_serial,
                current_transport,
                &settings,
                primary_scope,
            );

            let streams = match self
                .launch_primary_with_commands(
                    &current_serial,
                    current_transport,
                    &settings,
                    primary_scope,
                    failover_attempted,
                )
                .await
            {
                PrimaryStep::Ready(s) => *s,
                PrimaryStep::RetryWith(next_serial, next_settings, next_failover) => {
                    current_serial = next_serial;
                    settings = next_settings;
                    failover_attempted = next_failover;
                    continue;
                }
                PrimaryStep::Finish(err) => break err,
            };

            let device_name = streams.device_name;
            let video_stream = streams
                .video
                .expect("Primary scrcpy launch must provide a video stream");
            let control_stream = streams
                .control
                .expect("Primary scrcpy launch must provide a control stream");
            let mut server_handle = streams.handle;
            let mut audio_sock = streams.audio;
            let mut companion_handle: Option<ServerHandle> = None;
            let mut active_audio_transport = audio_sock.as_ref().map(|_| current_transport);
            let mut multi_link_active = false;

            if primary_scope == StreamScope::VideoControlOnly {
                if let Some(wifi_serial) = offload_target {
                    match self
                        .link_wifi_audio_offload(
                            &current_serial,
                            &wifi_serial,
                            &settings,
                            &mut server_handle,
                            failover_attempted,
                        )
                        .await
                    {
                        OffloadStep::Attached(attached) => {
                            let AttachedOffload {
                                companion,
                                audio_sock: off_audio,
                                audio_transport,
                                multi_link_active: ml_active,
                            } = *attached;
                            if companion.is_some() {
                                companion_handle = companion;
                                audio_sock = off_audio;
                                active_audio_transport = audio_transport;
                                multi_link_active = ml_active;
                            }
                        }
                        OffloadStep::RetryWith {
                            next_serial,
                            next_settings,
                            failover_attempted: next_failover,
                            skip_offload_once: next_skip,
                        } => {
                            current_serial = next_serial;
                            settings = next_settings;
                            failover_attempted = next_failover;
                            skip_offload_once = next_skip;
                            continue;
                        }
                        OffloadStep::Cancelled => break None,
                    }
                }
            }

            let attempt_started = Instant::now();
            self.mark_attempt_active(
                &current_serial,
                current_transport,
                active_audio_transport,
                multi_link_active,
                &settings,
                &device_name,
            );
            let _ = input_socket_tx.send(Some(control_stream)).await;

            let outcome = self
                .run_active_attempt(
                    &settings,
                    video_stream,
                    audio_sock,
                    server_handle,
                    companion_handle,
                    &input_socket_tx,
                )
                .await;

            if attempt_started.elapsed() >= Duration::from_secs(4) {
                failover_attempted = false;
            }

            match outcome {
                AttemptOutcome::Cancelled => break None,
                AttemptOutcome::SwitchTo(target) => {
                    info!(
                        "Switching active mirror transport from {} to {}",
                        current_serial, target
                    );
                    current_serial = target;
                    failover_attempted = false;
                }
                AttemptOutcome::Reload(new_settings) => {
                    info!(
                        "Restarting mirror session cleanly to apply updated audio/stream settings"
                    );
                    settings = new_settings;
                    failover_attempted = false;
                }
                AttemptOutcome::Ended(maybe_err) => {
                    let err = maybe_err.unwrap_or_else(|| {
                        AppError::StreamError("Video stream ended unexpectedly".into())
                    });
                    if let Some(alt) = pick_failover_target(
                        &settings,
                        &self.failover_rx,
                        &current_serial,
                        failover_attempted,
                    ) {
                        warn!(
                            "{} connection dropped ({}); automatically switching to {}",
                            current_transport.label(),
                            err,
                            alt
                        );
                        update_phase_and_repaint(
                            &self.snapshot_tx,
                            &self.egui_ctx,
                            SessionPhase::Starting(format!(
                                "{} dropped, switching to {}...",
                                current_transport.label(),
                                ConnectionType::from_serial(&alt).label()
                            )),
                        );
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        current_serial = alt;
                        failover_attempted = true;
                        continue;
                    }
                    break Some(err);
                }
            }
        };

        drop(input_socket_tx);
        input_task.abort();
        self.latest_frame.clear();

        if let Some(err) = final_error {
            if !*self.cancel_rx.borrow() {
                update_phase_and_repaint(
                    &self.snapshot_tx,
                    &self.egui_ctx,
                    SessionPhase::Error(err.to_string()),
                );
                return;
            }
        }

        update_phase_and_repaint(&self.snapshot_tx, &self.egui_ctx, SessionPhase::Idle);
    }

    fn mark_attempt_starting(
        &self,
        serial: &str,
        transport: ConnectionType,
        settings: &MirrorSettings,
        primary_scope: StreamScope,
    ) {
        self.snapshot_tx.send_modify(|s| {
            s.metrics.serial = serial.to_string();
            s.metrics.transport_type = transport;
            s.metrics.video_transport = None;
            s.metrics.audio_transport = None;
            s.metrics.multi_link_active = false;
            s.metrics.video_codec_label = settings.video_codec.label().to_string();
            s.metrics.audio_active = false;
            s.metrics.audio_note = None;
            s.phase = SessionPhase::Starting(if primary_scope == StreamScope::VideoControlOnly {
                "Starting USB video + control (Dual-Link Offload)...".into()
            } else {
                format!("Starting {} mirror stream...", transport.label())
            });
        });
        self.egui_ctx.request_repaint();
    }

    fn mark_attempt_active(
        &self,
        serial: &str,
        video_transport: ConnectionType,
        audio_transport: Option<ConnectionType>,
        multi_link_active: bool,
        settings: &MirrorSettings,
        device_name: &str,
    ) {
        self.snapshot_tx.send_modify(|s| {
            s.phase = SessionPhase::Active;
            s.metrics.serial = serial.to_string();
            s.metrics.transport_type = video_transport;
            s.metrics.video_transport = Some(video_transport);
            s.metrics.audio_transport = audio_transport;
            s.metrics.multi_link_active = multi_link_active;
            s.metrics.video_codec_label = settings.video_codec.label().to_string();
            if !device_name.is_empty() {
                s.metrics.device_name = device_name.to_string();
            }
        });
        self.egui_ctx.request_repaint();
    }

    async fn launch_primary_with_commands(
        &mut self,
        current_serial: &str,
        current_transport: ConnectionType,
        settings: &MirrorSettings,
        scope: StreamScope,
        failover_attempted: bool,
    ) -> PrimaryStep {
        let launch_cfg = ServerLaunchConfig {
            serial: current_serial.to_string(),
            settings: settings.clone(),
            scope,
        };

        tokio::select! {
            biased;
            _ = self.cancel_rx.changed() => PrimaryStep::Finish(None),
            maybe_cmd = self.cmd_rx.recv() => match maybe_cmd {
                Some(SessionCommand::SwitchTransport(target)) => {
                    PrimaryStep::RetryWith(target, settings.clone(), false)
                }
                Some(SessionCommand::ReloadSettings(new_settings)) => {
                    PrimaryStep::RetryWith(current_serial.to_string(), new_settings, false)
                }
                None => PrimaryStep::Finish(None),
            },
            res = launch_server(&self.adb, &launch_cfg) => match res {
                Ok(s) => PrimaryStep::Ready(Box::new(s)),
                Err(err) => {
                    if let Some(alt) = pick_failover_target(settings, &self.failover_rx, current_serial, failover_attempted) {
                        warn!(
                            "{} stream failed to start ({}); attempting failover to {}",
                            current_transport.label(),
                            err,
                            alt
                        );
                        return PrimaryStep::RetryWith(alt, settings.clone(), true);
                    }
                    error!("Session start failed: {}", err);
                    PrimaryStep::Finish(Some(err))
                }
            }
        }
    }

    async fn link_wifi_audio_offload(
        &mut self,
        primary_serial: &str,
        wifi_serial: &str,
        settings: &MirrorSettings,
        primary_handle: &mut ServerHandle,
        failover_attempted: bool,
    ) -> OffloadStep {
        update_phase_and_repaint(
            &self.snapshot_tx,
            &self.egui_ctx,
            SessionPhase::Starting("USB video active, linking Wi-Fi audio offload...".into()),
        );
        let audio_cfg = ServerLaunchConfig {
            serial: wifi_serial.to_string(),
            settings: settings.clone(),
            scope: StreamScope::AudioOnly,
        };

        enum OffloadInit {
            Cancelled,
            Switch(String),
            Reload(MirrorSettings),
            Ready(Box<Result<ServerStreams, AppError>>),
        }

        let offload_init = tokio::select! {
            biased;
            _ = self.cancel_rx.changed() => OffloadInit::Cancelled,
            maybe_cmd = self.cmd_rx.recv() => match maybe_cmd {
                Some(SessionCommand::SwitchTransport(t)) => OffloadInit::Switch(t),
                Some(SessionCommand::ReloadSettings(s)) => OffloadInit::Reload(s),
                None => OffloadInit::Cancelled,
            },
            res = launch_server(&self.adb, &audio_cfg) => OffloadInit::Ready(Box::new(res)),
        };

        match offload_init {
            OffloadInit::Cancelled => {
                primary_handle.shutdown().await;
                OffloadStep::Cancelled
            }
            OffloadInit::Switch(t) => {
                primary_handle.shutdown().await;
                OffloadStep::RetryWith {
                    next_serial: t,
                    next_settings: settings.clone(),
                    failover_attempted: false,
                    skip_offload_once: false,
                }
            }
            OffloadInit::Reload(new_settings) => {
                primary_handle.shutdown().await;
                OffloadStep::RetryWith {
                    next_serial: primary_serial.to_string(),
                    next_settings: new_settings,
                    failover_attempted: false,
                    skip_offload_once: false,
                }
            }
            OffloadInit::Ready(boxed_res) => match *boxed_res {
                Ok(audio_streams) => {
                    info!(
                        "Dual-Link Offload active: Video+Control on USB ({}), Audio on Wi-Fi ({})",
                        primary_serial, wifi_serial
                    );
                    let multi_link = audio_streams.audio.is_some();
                    OffloadStep::Attached(Box::new(AttachedOffload {
                        companion: Some(audio_streams.handle),
                        audio_sock: audio_streams.audio,
                        audio_transport: Some(ConnectionType::Wifi),
                        multi_link_active: multi_link,
                    }))
                }
                Err(err) => {
                    warn!(
                        "Wi-Fi audio offload failed ({}); falling back to single-link USB audio",
                        err
                    );
                    primary_handle.shutdown().await;
                    OffloadStep::RetryWith {
                        next_serial: primary_serial.to_string(),
                        next_settings: settings.clone(),
                        failover_attempted,
                        skip_offload_once: true,
                    }
                }
            },
        }
    }

    async fn run_active_attempt(
        &mut self,
        settings: &MirrorSettings,
        video_stream: TcpStream,
        audio_sock: Option<TcpStream>,
        mut server_handle: ServerHandle,
        companion_handle: Option<ServerHandle>,
        input_socket_tx: &mpsc::Sender<Option<TcpStream>>,
    ) -> AttemptOutcome {
        let (video_tx, video_rx) = mpsc::channel::<VideoEvent>(VIDEO_PACKET_CHANNEL_CAP);
        let mut video_task = {
            let cancel_rx = self.cancel_rx.clone();
            let pool = Arc::clone(&self.packet_pool);
            let counters = Arc::clone(&self.counters);
            tokio::spawn(async move {
                VideoReceiver::run(video_stream, video_tx, pool, counters, cancel_rx).await
            })
        };
        let video_abort = video_task.abort_handle();

        let mut decoder_task = {
            let latest_frame = Arc::clone(&self.latest_frame);
            let pool = Arc::clone(&self.packet_pool);
            let counters = Arc::clone(&self.counters);
            let egui_ctx = self.egui_ctx.clone();
            let snapshot_tx = self.snapshot_tx.clone();
            let hw_mode = settings.hw_decode;
            tokio::task::spawn_blocking(move || {
                VideoDecoderRunner::run_blocking(
                    video_rx,
                    latest_frame,
                    pool,
                    counters,
                    egui_ctx,
                    hw_mode,
                    move |w, h, fps, latency_ms, backend| {
                        snapshot_tx.send_modify(|s| {
                            s.metrics.video_width = w;
                            s.metrics.video_height = h;
                            if fps > 0.0 {
                                s.metrics.fps = fps;
                            }
                            s.metrics.decode_latency_ms = latency_ms;
                            s.metrics.decoder_backend = backend.to_string();
                        });
                    },
                )
            })
        };
        let decoder_abort = decoder_task.abort_handle();

        let audio_task = audio_sock.map(|audio_stream| {
            let cancel_rx = self.cancel_rx.clone();
            let snapshot_tx = self.snapshot_tx.clone();
            let egui_ctx = self.egui_ctx.clone();
            let audio_cfg = AudioStreamConfig {
                volume_bits: Arc::clone(&self.volume_bits),
                muted: Arc::clone(&self.muted),
                preferred_output_device: settings.audio_output_device.clone(),
                buffer_mode: settings.audio_buffer_mode,
                counters: Arc::clone(&self.counters),
            };
            tokio::spawn(async move {
                AudioPipeline::run(audio_stream, audio_cfg, cancel_rx, move |active, note| {
                    snapshot_tx.send_modify(|s| {
                        s.metrics.audio_active = active;
                        if !active {
                            s.metrics.multi_link_active = false;
                            if note.is_some() {
                                s.metrics.audio_transport = None;
                            }
                        }
                        s.metrics.audio_note = note;
                    });
                    egui_ctx.request_repaint();
                })
                .await;
            })
        });

        let mut metrics_tick = tokio::time::interval(Duration::from_secs(1));
        metrics_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut rate_tracker = RateTracker::default();
        let mut sys_sampler = ProcessTelemetrySampler::new();
        sys_sampler.sample_into(&self.counters);
        let mut last_tick_at = Instant::now();

        let outcome = loop {
            tokio::select! {
                biased;
                _ = self.cancel_rx.changed() => {
                    info!("Mirroring session cancelled by user");
                    break AttemptOutcome::Cancelled;
                }
                maybe_cmd = self.cmd_rx.recv() => match maybe_cmd {
                    Some(SessionCommand::SwitchTransport(target)) => {
                        break AttemptOutcome::SwitchTo(target);
                    }
                    Some(SessionCommand::ReloadSettings(new_settings)) => {
                        break AttemptOutcome::Reload(new_settings);
                    }
                    None => break AttemptOutcome::Cancelled,
                },
                res = &mut video_task => {
                    break AttemptOutcome::Ended(match res {
                        Ok(Ok(())) => None,
                        Ok(Err(err)) => Some(err),
                        Err(join_err) => Some(AppError::StreamError(join_err.to_string())),
                    });
                }
                res = &mut decoder_task => {
                    break AttemptOutcome::Ended(match res {
                        Ok(Ok(())) => None,
                        Ok(Err(err)) => Some(err),
                        Err(join_err) => Some(AppError::DecoderError(join_err.to_string())),
                    });
                }
                _ = metrics_tick.tick() => {
                    sys_sampler.sample_into(&self.counters);
                    let elapsed = last_tick_at.elapsed().as_secs_f32();
                    last_tick_at = Instant::now();
                    let totals = self.counters.snapshot_totals();
                    let rates = rate_tracker.compute_step(&totals, elapsed);
                    self.snapshot_tx.send_modify(|s| {
                        s.metrics.totals = totals;
                        s.metrics.rates = rates;
                    });
                    self.egui_ctx.request_repaint();
                }
            }
        };

        // Strict attempt cleanup before any switch/failover or final exit.
        let _ = input_socket_tx.send(None).await;
        video_abort.abort();
        decoder_abort.abort();
        if let Some(at) = audio_task {
            at.abort();
        }
        if let Some(mut companion) = companion_handle {
            companion.shutdown().await;
        }
        server_handle.shutdown().await;

        outcome
    }
}

fn resolve_offload_target(
    offload_rx: &watch::Receiver<Option<String>>,
    current_serial: &str,
    settings: &MirrorSettings,
    skip_offload_once: bool,
) -> Option<String> {
    if skip_offload_once
        || !settings.multi_link_offload
        || settings.connection_preference != ConnectionPreference::Any
        || !settings.audio_enabled
        || ConnectionType::from_serial(current_serial) != ConnectionType::Usb
    {
        return None;
    }
    offload_rx
        .borrow()
        .as_ref()
        .filter(|s| {
            !s.is_empty()
                && s.as_str() != current_serial
                && ConnectionType::from_serial(s) == ConnectionType::Wifi
        })
        .cloned()
}

fn pick_failover_target(
    settings: &MirrorSettings,
    failover_rx: &watch::Receiver<Option<String>>,
    current_serial: &str,
    already_attempted: bool,
) -> Option<String> {
    if !settings.hybrid_failover || already_attempted {
        return None;
    }
    failover_rx
        .borrow()
        .as_ref()
        .filter(|alt| !alt.is_empty() && alt.as_str() != current_serial)
        .cloned()
}

fn update_phase(tx: &watch::Sender<SessionSnapshot>, phase: SessionPhase) {
    tx.send_modify(|s| {
        s.phase = phase;
    });
}

fn update_phase_and_repaint(
    tx: &watch::Sender<SessionSnapshot>,
    egui_ctx: &egui::Context,
    phase: SessionPhase,
) {
    update_phase(tx, phase);
    egui_ctx.request_repaint();
}
