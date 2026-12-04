use crate::adb::{AdbClient, ConnectionType};
use crate::audio::AudioPipeline;
use crate::input::controller::run_input_router;
use crate::mirror::decoder::LatestFrameSlot;
use crate::mirror::protocol::ControlMessage;
use crate::mirror::server::{launch_server, ServerHandle, ServerLaunchConfig};
use crate::mirror::video::{VideoEvent, VideoReceiver};
use crate::mirror::VideoDecoderRunner;
use crate::state::{AppError, MirrorSettings};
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
    pub video_width: u32,
    pub video_height: u32,
    pub fps: f32,
    pub decode_latency_ms: f32,
    pub decoder_backend: String,
    pub audio_active: bool,
    pub audio_note: Option<String>,
}

impl Default for SessionMetrics {
    fn default() -> Self {
        Self {
            device_name: String::new(),
            serial: String::new(),
            transport_type: ConnectionType::Usb,
            video_width: 0,
            video_height: 0,
            fps: 0.0,
            decode_latency_ms: 0.0,
            decoder_backend: String::from("Automatic"),
            audio_active: false,
            audio_note: None,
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
    cmd_tx: mpsc::Sender<SessionCommand>,
    coordinator_task: JoinHandle<()>,
}

/// Manages strictly one active mirroring session and hybrid USB/Wi-Fi transport switching.
pub struct SessionManager {
    runtime: Handle,
    adb: AdbClient,
    latest_frame: Arc<LatestFrameSlot>,
    snapshot_tx: watch::Sender<SessionSnapshot>,
    snapshot_rx: watch::Receiver<SessionSnapshot>,
    active: Option<ActiveSession>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
}

impl SessionManager {
    pub fn new(runtime: Handle, adb: AdbClient, settings: &MirrorSettings) -> Self {
        let (snapshot_tx, snapshot_rx) = watch::channel(SessionSnapshot::default());
        Self {
            runtime,
            adb,
            latest_frame: Arc::new(LatestFrameSlot::new()),
            snapshot_tx,
            snapshot_rx,
            active: None,
            volume_bits: Arc::new(AtomicU32::new(settings.audio_volume.to_bits())),
            muted: Arc::new(AtomicBool::new(settings.audio_muted)),
        }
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

    pub fn switch_transport(&self, target_serial: String) {
        if let Some(ref active) = self.active {
            let _ = active.cmd_tx.try_send(SessionCommand::SwitchTransport(target_serial));
        }
    }

    pub fn reload_settings(&self, settings: MirrorSettings) {
        self.set_audio_volume(settings.audio_volume);
        self.set_audio_muted(settings.audio_muted);
        if let Some(ref active) = self.active {
            let _ = active.cmd_tx.try_send(SessionCommand::ReloadSettings(settings));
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
        settings: MirrorSettings,
        egui_ctx: egui::Context,
    ) {
        if self.active.is_some() {
            self.stop_session_sync();
        }

        self.latest_frame.clear();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (control_tx, control_rx) = mpsc::channel::<ControlMessage>(CONTROL_CHANNEL_CAP);
        let (failover_tx, failover_rx) = watch::channel(fallback_serial);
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
                ..Default::default()
            },
        };
        let _ = self.snapshot_tx.send(init_snapshot);
        egui_ctx.request_repaint();

        let adb = self.adb.clone();
        let latest_frame = Arc::clone(&self.latest_frame);
        let snapshot_tx = self.snapshot_tx.clone();
        let volume_bits = Arc::clone(&self.volume_bits);
        let muted = Arc::clone(&self.muted);

        let coordinator_task = self.runtime.spawn(async move {
            run_session_lifecycle(
                adb,
                serial,
                settings,
                egui_ctx,
                latest_frame,
                snapshot_tx,
                cancel_rx,
                failover_rx,
                cmd_rx,
                control_rx,
                volume_bits,
                muted,
            )
            .await;
        });

        self.active = Some(ActiveSession {
            cancel_tx,
            control_tx,
            failover_tx,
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

        // Wait briefly for deterministic server/socket cleanup without hanging the GUI thread.
        let handle = active.coordinator_task;
        let _ = self.runtime.block_on(async {
            if tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .is_err()
            {
                warn!("Session shutdown wait exceeded 2s timeout");
            }
        });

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

#[allow(clippy::too_many_arguments)]
async fn run_session_lifecycle(
    adb: AdbClient,
    initial_serial: String,
    mut settings: MirrorSettings,
    egui_ctx: egui::Context,
    latest_frame: Arc<LatestFrameSlot>,
    snapshot_tx: watch::Sender<SessionSnapshot>,
    mut cancel_rx: watch::Receiver<bool>,
    failover_rx: watch::Receiver<Option<String>>,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    control_rx: mpsc::Receiver<ControlMessage>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
) {
    let (input_socket_tx, input_socket_rx) = mpsc::channel::<Option<TcpStream>>(SOCKET_SWAP_CAP);
    let input_task = {
        let cancel_rx = cancel_rx.clone();
        tokio::spawn(async move {
            run_input_router(input_socket_rx, control_rx, cancel_rx).await;
        })
    };

    let mut current_serial = initial_serial;
    let mut failover_attempted = false;

    let final_error: Option<AppError> = loop {
        if *cancel_rx.borrow() {
            break None;
        }

        let current_transport = ConnectionType::from_serial(&current_serial);
        snapshot_tx.send_modify(|s| {
            s.metrics.serial = current_serial.clone();
            s.metrics.transport_type = current_transport;
            s.metrics.audio_active = false;
            s.metrics.audio_note = None;
            s.phase = SessionPhase::Starting(format!(
                "Starting {} mirror stream...",
                current_transport.label()
            ));
        });
        egui_ctx.request_repaint();

        let launch_cfg = ServerLaunchConfig {
            serial: current_serial.clone(),
            settings: settings.clone(),
        };

        let streams = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                break None;
            }
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(SessionCommand::SwitchTransport(target)) => {
                        current_serial = target;
                        failover_attempted = false;
                        continue;
                    }
                    Some(SessionCommand::ReloadSettings(new_settings)) => {
                        settings = new_settings;
                        failover_attempted = false;
                        continue;
                    }
                    None => break None,
                }
            }
            res = launch_server(&adb, &launch_cfg) => {
                match res {
                    Ok(s) => s,
                    Err(err) => {
                        if let Some(alt) = pick_failover_target(&settings, &failover_rx, &current_serial, failover_attempted) {
                            warn!("{} stream failed to start ({}); attempting failover to {}", current_transport.label(), err, alt);
                            current_serial = alt;
                            failover_attempted = true;
                            continue;
                        }
                        error!("Session start failed: {}", err);
                        break Some(err);
                    }
                }
            }
        };

        let mut server_handle: ServerHandle = streams.handle;
        let attempt_started = Instant::now();

        snapshot_tx.send_modify(|s| {
            s.phase = SessionPhase::Active;
            s.metrics.serial = current_serial.clone();
            s.metrics.transport_type = current_transport;
            if !streams.device_name.is_empty() {
                s.metrics.device_name = streams.device_name.clone();
            }
        });
        egui_ctx.request_repaint();

        let _ = input_socket_tx.send(Some(streams.control)).await;

        let (video_tx, video_rx) = mpsc::channel::<VideoEvent>(VIDEO_PACKET_CHANNEL_CAP);
        let video_task = {
            let cancel_rx = cancel_rx.clone();
            tokio::spawn(async move { VideoReceiver::run(streams.video, video_tx, cancel_rx).await })
        };
        let video_abort = video_task.abort_handle();

        let decoder_task = {
            let latest_frame = Arc::clone(&latest_frame);
            let egui_ctx = egui_ctx.clone();
            let snapshot_tx = snapshot_tx.clone();
            let hw_mode = settings.hw_decode;
            tokio::task::spawn_blocking(move || {
                VideoDecoderRunner::run_blocking(
                    video_rx,
                    latest_frame,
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

        let audio_task = if let Some(audio_stream) = streams.audio {
            let cancel_rx = cancel_rx.clone();
            let snapshot_tx = snapshot_tx.clone();
            let egui_ctx = egui_ctx.clone();
            let volume_bits = Arc::clone(&volume_bits);
            let muted = Arc::clone(&muted);
            Some(tokio::spawn(async move {
                AudioPipeline::run(audio_stream, volume_bits, muted, cancel_rx, move |active, note| {
                    snapshot_tx.send_modify(|s| {
                        s.metrics.audio_active = active;
                        s.metrics.audio_note = note;
                    });
                    egui_ctx.request_repaint();
                })
                .await;
            }))
        } else {
            None
        };

        enum AttemptOutcome {
            Cancelled,
            SwitchTo(String),
            Reload(MirrorSettings),
            Ended(Option<AppError>),
        }

        let outcome = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                info!("Mirroring session cancelled by user");
                AttemptOutcome::Cancelled
            }
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(SessionCommand::SwitchTransport(target)) => AttemptOutcome::SwitchTo(target),
                    Some(SessionCommand::ReloadSettings(new_settings)) => AttemptOutcome::Reload(new_settings),
                    None => AttemptOutcome::Cancelled,
                }
            }
            res = video_task => {
                AttemptOutcome::Ended(match res {
                    Ok(Ok(())) => None,
                    Ok(Err(err)) => Some(err),
                    Err(join_err) => Some(AppError::StreamError(join_err.to_string())),
                })
            }
            res = decoder_task => {
                AttemptOutcome::Ended(match res {
                    Ok(Ok(())) => None,
                    Ok(Err(err)) => Some(err),
                    Err(join_err) => Some(AppError::DecoderError(join_err.to_string())),
                })
            }
        };

        // Strict attempt cleanup before any switch/failover or final exit.
        let _ = input_socket_tx.send(None).await;
        video_abort.abort();
        decoder_abort.abort();
        if let Some(at) = audio_task {
            at.abort();
        }
        server_handle.shutdown().await;

        if attempt_started.elapsed() >= Duration::from_secs(4) {
            failover_attempted = false;
        }

        match outcome {
            AttemptOutcome::Cancelled => break None,
            AttemptOutcome::SwitchTo(target) => {
                info!("Switching active mirror transport from {} to {}", current_serial, target);
                current_serial = target;
                failover_attempted = false;
                continue;
            }
            AttemptOutcome::Reload(new_settings) => {
                info!("Restarting mirror session cleanly to apply updated audio/stream settings");
                settings = new_settings;
                failover_attempted = false;
                continue;
            }
            AttemptOutcome::Ended(maybe_err) => {
                let err = maybe_err.unwrap_or_else(|| {
                    AppError::StreamError("Video stream ended unexpectedly".into())
                });
                if let Some(alt) = pick_failover_target(&settings, &failover_rx, &current_serial, failover_attempted) {
                    warn!("{} connection dropped ({}); automatically switching to {}", current_transport.label(), err, alt);
                    snapshot_tx.send_modify(|s| {
                        s.phase = SessionPhase::Starting(format!(
                            "{} dropped, switching to {}...",
                            current_transport.label(),
                            ConnectionType::from_serial(&alt).label()
                        ));
                    });
                    egui_ctx.request_repaint();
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
    latest_frame.clear();

    if let Some(err) = final_error {
        if !*cancel_rx.borrow() {
            update_phase_and_repaint(
                &snapshot_tx,
                &egui_ctx,
                SessionPhase::Error(err.to_string()),
            );
            return;
        }
    }

    update_phase_and_repaint(&snapshot_tx, &egui_ctx, SessionPhase::Idle);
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
