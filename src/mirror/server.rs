use crate::adb::client::find_resource_path;
use crate::adb::connection::validate_serial;
use crate::adb::AdbClient;
use crate::mirror::protocol::{
    decode_device_name, DEVICE_NAME_FIELD_LENGTH, SCRCPY_SERVER_VERSION,
};
use crate::state::{AppError, AppResult, MirrorSettings};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Child;
use tracing::{debug, info, warn};

const DEVICE_SERVER_PATH: &str = "/data/local/tmp/scrcpy-server.jar";
const TUNNEL_PORT_START: u16 = 27183;
const TUNNEL_PORT_END: u16 = 27199;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamScope {
    /// Normal single-link session carrying video + audio (if enabled) + control.
    Full,
    /// Primary low-latency link in Dual-Link Offload carrying video + control only.
    VideoControlOnly,
    /// Secondary offload link carrying audio only so USB stays uncontended.
    AudioOnly,
}

#[derive(Debug, Clone)]
pub struct ServerLaunchConfig {
    pub serial: String,
    pub settings: MirrorSettings,
    pub scope: StreamScope,
}

pub struct ServerStreams {
    pub device_name: String,
    pub video: Option<TcpStream>,
    pub audio: Option<TcpStream>,
    pub control: Option<TcpStream>,
    pub handle: ServerHandle,
}

#[derive(Debug, Clone, Copy)]
enum TunnelKind {
    Reverse,
    Forward { local_port: u16 },
}

struct LaunchCleanupGuard {
    adb: AdbClient,
    serial: String,
    scid: u32,
    socket_name: String,
    tunnel_kind: TunnelKind,
    tunnel_removed: bool,
    child: Option<Child>,
    log_task: Option<tokio::task::JoinHandle<()>>,
    disarmed: bool,
}

impl LaunchCleanupGuard {
    fn into_handle(mut self) -> ServerHandle {
        self.disarmed = true;
        ServerHandle {
            adb: self.adb.clone(),
            serial: std::mem::take(&mut self.serial),
            scid: self.scid,
            socket_name: std::mem::take(&mut self.socket_name),
            tunnel_kind: self.tunnel_kind,
            tunnel_removed: self.tunnel_removed,
            child: self.child.take(),
            log_task: self.log_task.take(),
        }
    }
}

impl Drop for LaunchCleanupGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        if let Some(ref mut child) = self.child {
            let _ = child.start_kill();
        }
        if let Some(ref log_task) = self.log_task {
            log_task.abort();
        }
        let adb = self.adb.clone();
        let serial = std::mem::take(&mut self.serial);
        let socket_name = std::mem::take(&mut self.socket_name);
        let tunnel_kind = self.tunnel_kind;
        let tunnel_removed = self.tunnel_removed;
        let scid = self.scid;
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if !tunnel_removed {
                    cleanup_adb_tunnel(&adb, &serial, &socket_name, tunnel_kind).await;
                }
                let _ = adb.kill_remote_scrcpy_scid(&serial, scid).await;
            });
        }
    }
}

pub struct ServerHandle {
    adb: AdbClient,
    serial: String,
    scid: u32,
    socket_name: String,
    tunnel_kind: TunnelKind,
    tunnel_removed: bool,
    child: Option<Child>,
    log_task: Option<tokio::task::JoinHandle<()>>,
}

impl ServerHandle {
    pub async fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
        }
        if let Some(log_task) = self.log_task.take() {
            log_task.abort();
        }
        if !self.tunnel_removed {
            cleanup_adb_tunnel(&self.adb, &self.serial, &self.socket_name, self.tunnel_kind).await;
            self.tunnel_removed = true;
        }
        let _ = self
            .adb
            .kill_remote_scrcpy_scid(&self.serial, self.scid)
            .await;
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.child {
            let _ = child.start_kill();
        }
        if let Some(ref log_task) = self.log_task {
            log_task.abort();
        }
    }
}

pub fn locate_scrcpy_server() -> AppResult<PathBuf> {
    find_resource_path("scrcpy-server").ok_or(AppError::ServerMissing)
}

fn generate_scid() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let pid = std::process::id();
    (nanos ^ pid.rotate_left(13)) & 0x7FFF_FFFF
}

pub async fn launch_server(
    adb: &AdbClient,
    config: &ServerLaunchConfig,
) -> AppResult<ServerStreams> {
    validate_serial(&config.serial)?;
    let server_path = locate_scrcpy_server()?;

    if !matches!(config.scope, StreamScope::AudioOnly) {
        adb.push_file(&config.serial, &server_path, DEVICE_SERVER_PATH)
            .await?;
    }

    let scid = generate_scid();
    let socket_name = format!("scrcpy_{scid:08x}");
    let (tunnel_kind, mut reverse_listener) =
        open_adb_tunnel(adb, &config.serial, scid, &socket_name).await?;

    // Guard ensures cancelled mid-launch attempts never leave tunnels or ADB child processes alive.
    let mut guard = LaunchCleanupGuard {
        adb: adb.clone(),
        serial: config.serial.clone(),
        scid,
        socket_name: socket_name.clone(),
        tunnel_kind,
        tunnel_removed: false,
        child: None,
        log_task: None,
        disarmed: false,
    };

    let want_video = matches!(
        config.scope,
        StreamScope::Full | StreamScope::VideoControlOnly
    );
    let want_control = want_video;
    let want_audio = matches!(config.scope, StreamScope::Full) && config.settings.audio_enabled
        || matches!(config.scope, StreamScope::AudioOnly);

    let tunnel_forward = matches!(tunnel_kind, TunnelKind::Forward { .. });
    let args = build_scrcpy_server_args(config, scid, tunnel_forward);

    let mut cmd = adb.base_command();
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::ServerStartFailed(format!("Failed spawning scrcpy-server: {e}")))?;

    let log_task = spawn_server_logger(&mut child);
    guard.child = Some(child);
    guard.log_task = Some(log_task);

    let connect_res = match tunnel_kind {
        TunnelKind::Reverse => {
            let listener = reverse_listener
                .take()
                .expect("listener present for reverse");
            accept_reverse_sockets(listener, want_video, want_audio, want_control).await
        }
        TunnelKind::Forward { local_port } => {
            connect_forward_sockets(local_port, want_video, want_audio, want_control).await
        }
    };

    // Always clean up ADB port forwarding rules once sockets are opened (or on failure).
    cleanup_adb_tunnel(adb, &config.serial, &socket_name, tunnel_kind).await;
    guard.tunnel_removed = true;

    let mut handle = guard.into_handle();

    let (mut video, mut audio, mut control) = match connect_res {
        Ok(streams) => streams,
        Err(err) => {
            handle.shutdown().await;
            return Err(err);
        }
    };

    if let Some(ref ctrl) = control {
        let _ = ctrl.set_nodelay(true);
    }

    let mut dev_meta = [0u8; DEVICE_NAME_FIELD_LENGTH];
    if let Some(first_sock) = video.as_mut().or(audio.as_mut()).or(control.as_mut()) {
        tokio::time::timeout(Duration::from_secs(6), first_sock.read_exact(&mut dev_meta))
            .await
            .map_err(|_| AppError::StreamError("Timed out waiting for device metadata".into()))?
            .map_err(|e| AppError::StreamError(format!("Failed reading device metadata: {e}")))?;
    }

    let device_name = decode_device_name(&dev_meta);
    info!(
        "Connected to scrcpy-server ({:?}, scid={:08x}) on device '{}'",
        config.scope, scid, device_name
    );

    Ok(ServerStreams {
        device_name,
        video,
        audio,
        control,
        handle,
    })
}

/// Builds ADB shell arguments for launching scrcpy-server with the requested stream scope.
pub fn build_scrcpy_server_args(
    config: &ServerLaunchConfig,
    scid: u32,
    tunnel_forward: bool,
) -> Vec<String> {
    let want_video = matches!(
        config.scope,
        StreamScope::Full | StreamScope::VideoControlOnly
    );
    let want_control = want_video;
    let want_audio = matches!(config.scope, StreamScope::Full) && config.settings.audio_enabled
        || matches!(config.scope, StreamScope::AudioOnly);

    let max_size = config.settings.resolution.max_size();
    let bitrate = config.settings.bitrate.bits_per_sec();
    let max_fps = config.settings.fps;

    let mut args = vec![
        "-s".to_string(),
        config.serial.clone(),
        "shell".to_string(),
        format!("CLASSPATH={DEVICE_SERVER_PATH}"),
        "app_process".to_string(),
        "/".to_string(),
        "com.genymobile.scrcpy.Server".to_string(),
        SCRCPY_SERVER_VERSION.to_string(),
        format!("scid={scid:08x}"),
        "log_level=info".to_string(),
        format!("video={want_video}"),
        format!("audio={want_audio}"),
        format!("control={want_control}"),
        "cleanup=true".to_string(),
        format!("power_on={want_video}"),
    ];
    if want_video {
        args.push(format!(
            "video_codec={}",
            config.settings.video_codec.scrcpy_arg_value()
        ));
        args.push(format!("video_bit_rate={bitrate}"));
        args.push(format!("max_fps={max_fps}"));
        if max_size > 0 {
            args.push(format!("max_size={max_size}"));
        }
        if let Some(orient) = config.settings.capture_orientation.scrcpy_arg() {
            args.push(format!("capture_orientation={orient}"));
        }
    }
    if want_control && config.settings.show_touches {
        args.push("show_touches=true".to_string());
    }
    if want_audio {
        args.push("audio_codec=opus".to_string());
        args.push("audio_bit_rate=128000".to_string());
        if config.settings.audio_dup {
            args.push("audio_dup=true".to_string());
        }
    }
    if tunnel_forward {
        args.push("tunnel_forward=true".to_string());
    }
    args
}

async fn open_adb_tunnel(
    adb: &AdbClient,
    serial: &str,
    scid: u32,
    socket_name: &str,
) -> AppResult<(TunnelKind, Option<TcpListener>)> {
    let port_count = TUNNEL_PORT_END - TUNNEL_PORT_START + 1;
    let port_offset = (scid as u16) % port_count;

    // Try `adb reverse` first (lowest setup friction over USB); fall back to `adb forward`.
    for i in 0..port_count {
        let port = TUNNEL_PORT_START + ((port_offset + i) % port_count);
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
            if adb.reverse(serial, socket_name, port).await.is_ok() {
                info!(
                    "ADB reverse tunnel active on 127.0.0.1:{} (scid={:08x})",
                    port, scid
                );
                return Ok((TunnelKind::Reverse, Some(listener)));
            }
        }
    }

    for i in 0..port_count {
        let port = TUNNEL_PORT_START + ((port_offset + i) % port_count);
        if adb.forward(serial, port, socket_name).await.is_ok() {
            info!(
                "ADB forward tunnel active on 127.0.0.1:{} (scid={:08x})",
                port, scid
            );
            return Ok((TunnelKind::Forward { local_port: port }, None));
        }
    }

    Err(AppError::ServerStartFailed(
        "Could not open ADB reverse or forward tunnel".into(),
    ))
}

async fn cleanup_adb_tunnel(
    adb: &AdbClient,
    serial: &str,
    socket_name: &str,
    tunnel_kind: TunnelKind,
) {
    match tunnel_kind {
        TunnelKind::Reverse => {
            let _ = adb.reverse_remove(serial, socket_name).await;
        }
        TunnelKind::Forward { local_port } => {
            let _ = adb.forward_remove(serial, local_port).await;
        }
    }
}

async fn accept_optional_reverse(
    listener: &TcpListener,
    want: bool,
    label: &str,
) -> AppResult<Option<TcpStream>> {
    if !want {
        return Ok(None);
    }
    let (sock, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .map_err(|_| {
            AppError::ServerStartFailed(format!("Timed out waiting for {label} socket"))
        })??;
    Ok(Some(sock))
}

async fn accept_reverse_sockets(
    listener: TcpListener,
    want_video: bool,
    want_audio: bool,
    want_control: bool,
) -> AppResult<(Option<TcpStream>, Option<TcpStream>, Option<TcpStream>)> {
    let video = accept_optional_reverse(&listener, want_video, "video").await?;
    let audio = accept_optional_reverse(&listener, want_audio, "audio").await?;
    let control = accept_optional_reverse(&listener, want_control, "control").await?;
    Ok((video, audio, control))
}

async fn connect_first_forward_socket(local_port: u16, label: &str) -> AppResult<TcpStream> {
    for _ in 0..80 {
        if let Ok(mut sock) = TcpStream::connect(("127.0.0.1", local_port)).await {
            let mut dummy = [0u8; 1];
            if let Ok(Ok(1)) =
                tokio::time::timeout(Duration::from_millis(250), sock.read_exact(&mut dummy)).await
            {
                return Ok(sock);
            }
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    Err(AppError::ServerStartFailed(format!(
        "Timed out connecting to scrcpy-server {label} socket via adb forward"
    )))
}

async fn connect_next_forward_socket(local_port: u16, label: &str) -> AppResult<TcpStream> {
    tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect(("127.0.0.1", local_port)),
    )
    .await
    .map_err(|_| AppError::ServerStartFailed(format!("Timed out connecting {label} socket")))?
    .map_err(Into::into)
}

async fn connect_optional_forward(
    local_port: u16,
    want: bool,
    connected_first: &mut bool,
    label: &str,
) -> AppResult<Option<TcpStream>> {
    if !want {
        return Ok(None);
    }
    let sock = if !*connected_first {
        *connected_first = true;
        connect_first_forward_socket(local_port, label).await?
    } else {
        connect_next_forward_socket(local_port, label).await?
    };
    Ok(Some(sock))
}

async fn connect_forward_sockets(
    local_port: u16,
    want_video: bool,
    want_audio: bool,
    want_control: bool,
) -> AppResult<(Option<TcpStream>, Option<TcpStream>, Option<TcpStream>)> {
    let mut connected_first = false;
    let video =
        connect_optional_forward(local_port, want_video, &mut connected_first, "video").await?;
    let audio =
        connect_optional_forward(local_port, want_audio, &mut connected_first, "audio").await?;
    let control =
        connect_optional_forward(local_port, want_control, &mut connected_first, "control").await?;
    Ok((video, audio, control))
}

fn spawn_server_logger(child: &mut Child) -> tokio::task::JoinHandle<()> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    tokio::spawn(async move {
        let out_task = tokio::spawn(async move {
            if let Some(out) = stdout {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!("[scrcpy-server] {}", line);
                }
            }
        });
        let err_task = tokio::spawn(async move {
            if let Some(err) = stderr {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    warn!("[scrcpy-server] {}", line);
                }
            }
        });
        let _ = tokio::join!(out_task, err_task);
    })
}
