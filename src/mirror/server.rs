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
            match self.tunnel_kind {
                TunnelKind::Reverse => {
                    let _ = self.adb.reverse_remove(&self.serial, &self.socket_name).await;
                }
                TunnelKind::Forward { local_port } => {
                    let _ = self.adb.forward_remove(&self.serial, local_port).await;
                }
            }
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

pub async fn launch_server(adb: &AdbClient, config: &ServerLaunchConfig) -> AppResult<ServerStreams> {
    validate_serial(&config.serial)?;
    let server_path = locate_scrcpy_server()?;

    if !matches!(config.scope, StreamScope::AudioOnly) {
        adb.push_file(&config.serial, &server_path, DEVICE_SERVER_PATH)
            .await?;
    }

    let scid = generate_scid();
    let socket_name = format!("scrcpy_{scid:08x}");
    let port_count = TUNNEL_PORT_END - TUNNEL_PORT_START + 1;
    let port_offset = (scid as u16) % port_count;

    // Try `adb reverse` first (lowest setup friction over USB); fall back to `adb forward`.
    let mut reverse_listener: Option<TcpListener> = None;
    let mut tunnel_kind: Option<TunnelKind> = None;

    for i in 0..port_count {
        let port = TUNNEL_PORT_START + ((port_offset + i) % port_count);
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
            if adb.reverse(&config.serial, &socket_name, port).await.is_ok() {
                reverse_listener = Some(listener);
                tunnel_kind = Some(TunnelKind::Reverse);
                info!("ADB reverse tunnel active on 127.0.0.1:{} (scid={:08x})", port, scid);
                break;
            }
        }
    }

    if tunnel_kind.is_none() {
        for i in 0..port_count {
            let port = TUNNEL_PORT_START + ((port_offset + i) % port_count);
            if adb.forward(&config.serial, port, &socket_name).await.is_ok() {
                tunnel_kind = Some(TunnelKind::Forward { local_port: port });
                info!("ADB forward tunnel active on 127.0.0.1:{} (scid={:08x})", port, scid);
                break;
            }
        }
    }

    let tunnel_kind = tunnel_kind.ok_or_else(|| {
        AppError::ServerStartFailed("Could not open ADB reverse or forward tunnel".into())
    })?;

    let tunnel_forward = matches!(tunnel_kind, TunnelKind::Forward { .. });
    let want_video = matches!(config.scope, StreamScope::Full | StreamScope::VideoControlOnly);
    let want_control = want_video;
    let want_audio = match config.scope {
        StreamScope::Full => config.settings.audio_enabled,
        StreamScope::VideoControlOnly => false,
        StreamScope::AudioOnly => true,
    };

    let audio_dup = config.settings.audio_dup;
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
        if audio_dup {
            args.push("audio_dup=true".to_string());
        }
    }
    if tunnel_forward {
        args.push("tunnel_forward=true".to_string());
    }

    let mut cmd = adb.base_command();
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| AppError::ServerStartFailed(format!("Failed spawning scrcpy-server: {e}")))?;

    let log_task = spawn_server_logger(&mut child);

    let mut handle = ServerHandle {
        adb: adb.clone(),
        serial: config.serial.clone(),
        scid,
        socket_name: socket_name.clone(),
        tunnel_kind,
        tunnel_removed: false,
        child: Some(child),
        log_task: Some(log_task),
    };

    let connect_res = match tunnel_kind {
        TunnelKind::Reverse => {
            let listener = reverse_listener.take().expect("listener present for reverse");
            accept_reverse_sockets(listener, want_video, want_audio, want_control).await
        }
        TunnelKind::Forward { local_port } => {
            connect_forward_sockets(local_port, want_video, want_audio, want_control).await
        }
    };

    // Always clean up ADB port forwarding rules once sockets are opened (or on failure).
    match tunnel_kind {
        TunnelKind::Reverse => {
            let _ = adb.reverse_remove(&config.serial, &socket_name).await;
        }
        TunnelKind::Forward { local_port } => {
            let _ = adb.forward_remove(&config.serial, local_port).await;
        }
    }
    handle.tunnel_removed = true;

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

async fn accept_reverse_sockets(
    listener: TcpListener,
    want_video: bool,
    want_audio: bool,
    want_control: bool,
) -> AppResult<(Option<TcpStream>, Option<TcpStream>, Option<TcpStream>)> {
    let accept_timeout = Duration::from_secs(10);

    let video = if want_video {
        let (sock, _) = tokio::time::timeout(accept_timeout, listener.accept())
            .await
            .map_err(|_| AppError::ServerStartFailed("Timed out waiting for video socket".into()))??;
        Some(sock)
    } else {
        None
    };

    let audio = if want_audio {
        let (sock, _) = tokio::time::timeout(accept_timeout, listener.accept())
            .await
            .map_err(|_| AppError::ServerStartFailed("Timed out waiting for audio socket".into()))??;
        Some(sock)
    } else {
        None
    };

    let control = if want_control {
        let (sock, _) = tokio::time::timeout(accept_timeout, listener.accept())
            .await
            .map_err(|_| {
                AppError::ServerStartFailed("Timed out waiting for control socket".into())
            })??;
        Some(sock)
    } else {
        None
    };

    Ok((video, audio, control))
}

async fn connect_first_forward_socket(local_port: u16, label: &str) -> AppResult<TcpStream> {
    for _ in 0..80 {
        if let Ok(mut sock) = TcpStream::connect(("127.0.0.1", local_port)).await {
            let mut dummy = [0u8; 1];
            match tokio::time::timeout(Duration::from_millis(250), sock.read_exact(&mut dummy)).await
            {
                Ok(Ok(1)) => return Ok(sock),
                _ => {}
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
    .map_err(|_| {
        AppError::ServerStartFailed(format!("Timed out connecting {label} socket"))
    })?
    .map_err(Into::into)
}

async fn connect_forward_sockets(
    local_port: u16,
    want_video: bool,
    want_audio: bool,
    want_control: bool,
) -> AppResult<(Option<TcpStream>, Option<TcpStream>, Option<TcpStream>)> {
    let mut connected_first = false;

    let video = if want_video {
        connected_first = true;
        Some(connect_first_forward_socket(local_port, "video").await?)
    } else {
        None
    };

    let audio = if want_audio {
        let sock = if !connected_first {
            connected_first = true;
            connect_first_forward_socket(local_port, "audio").await?
        } else {
            connect_next_forward_socket(local_port, "audio").await?
        };
        Some(sock)
    } else {
        None
    };

    let control = if want_control {
        let sock = if !connected_first {
            connect_first_forward_socket(local_port, "control").await?
        } else {
            connect_next_forward_socket(local_port, "control").await?
        };
        Some(sock)
    } else {
        None
    };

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
