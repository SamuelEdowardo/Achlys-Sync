use crate::mirror::protocol::{
    parse_packet_header, ConfigPacketMerger, PacketHeader, StreamSessionMeta, CODEC_ID_H264,
    CODEC_ID_H265, PACKET_HEADER_SIZE,
};
use crate::state::{AppError, AppResult};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

const MAX_POOLED_BUFFERS: usize = 16;
const MAX_RETAINED_PACKET_CAP: usize = 2 * 1024 * 1024;

/// Bounded pool of reusable byte buffers so steady 60 FPS video streaming allocates 0 packet Vecs.
#[derive(Debug, Default)]
pub struct PacketPool {
    buffers: Mutex<Vec<Vec<u8>>>,
}

impl PacketPool {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            buffers: Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)),
        })
    }

    pub fn take(&self, len: usize) -> Vec<u8> {
        let mut buf = {
            let mut guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
            guard.pop()
        }
        .unwrap_or_else(|| Vec::with_capacity(len.max(4096)));
        buf.resize(len, 0);
        buf
    }

    pub fn give(&self, mut buf: Vec<u8>) {
        if buf.capacity() > MAX_RETAINED_PACKET_CAP {
            return;
        }
        buf.clear();
        let mut guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < MAX_POOLED_BUFFERS {
            guard.push(buf);
        }
    }
}

#[derive(Debug)]
pub struct VideoPacket {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub recv_at: Instant,
}

#[derive(Debug)]
pub enum VideoEvent {
    Codec(u32),
    SessionChanged(StreamSessionMeta),
    Packet(VideoPacket),
}

pub struct VideoReceiver;

impl VideoReceiver {
    /// Reads the H.264/H.265 stream from scrcpy-server and forwards config-merged packets
    /// over a bounded channel using pooled buffers to keep RAM allocation flat.
    pub async fn run(
        mut stream: TcpStream,
        tx: mpsc::Sender<VideoEvent>,
        pool: Arc<PacketPool>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> AppResult<()> {
        let mut codec_buf = [0u8; 4];
        read_exact_or_cancel(&mut stream, &mut codec_buf, &mut cancel_rx).await?;
        let codec_id = u32::from_be_bytes(codec_buf);

        if codec_id == 0 {
            return Err(AppError::StreamError(
                "Video stream disabled by Android device".into(),
            ));
        }
        if codec_id == 1 {
            return Err(AppError::StreamError(
                "Android video encoder configuration failed".into(),
            ));
        }
        if codec_id != CODEC_ID_H264 && codec_id != CODEC_ID_H265 {
            return Err(AppError::StreamError(format!(
                "Unsupported video codec 0x{codec_id:08x}; expected H.264 or H.265"
            )));
        }

        if tx.send(VideoEvent::Codec(codec_id)).await.is_err() {
            return Ok(());
        }

        let mut header_buf = [0u8; PACKET_HEADER_SIZE];
        read_exact_or_cancel(&mut stream, &mut header_buf, &mut cancel_rx).await?;
        let initial_session = match parse_packet_header(&header_buf)? {
            PacketHeader::Session(meta) => meta,
            PacketHeader::Media(_) => {
                return Err(AppError::StreamError(
                    "Expected initial video session header from scrcpy-server".into(),
                ));
            }
        };

        info!(
            "Initial Android video stream size: {}x{}",
            initial_session.width, initial_session.height
        );
        if tx
            .send(VideoEvent::SessionChanged(initial_session))
            .await
            .is_err()
        {
            return Ok(());
        }

        let mut merger = ConfigPacketMerger::new();

        loop {
            if *cancel_rx.borrow() {
                break;
            }
            read_exact_or_cancel(&mut stream, &mut header_buf, &mut cancel_rx).await?;
            match parse_packet_header(&header_buf)? {
                PacketHeader::Session(meta) => {
                    info!("Video orientation/size updated: {}x{}", meta.width, meta.height);
                    if tx.send(VideoEvent::SessionChanged(meta)).await.is_err() {
                        break;
                    }
                }
                PacketHeader::Media(media) => {
                    let mut payload = pool.take(media.payload_len as usize);
                    if let Err(err) = read_exact_or_cancel(&mut stream, &mut payload, &mut cancel_rx).await {
                        pool.give(payload);
                        return Err(err);
                    }
                    let recv_at = Instant::now();

                    if let Some(merged) = merger.push(media.is_config, payload) {
                        let pkt = VideoEvent::Packet(VideoPacket {
                            data: merged,
                            is_keyframe: media.is_keyframe,
                            recv_at,
                        });
                        if let Err(mpsc::error::TrySendError::Full(pkt)) = tx.try_send(pkt) {
                            if media.is_keyframe {
                                warn!("Video decoder lagging behind; waiting to deliver fresh keyframe");
                            }
                            if tx.send(pkt).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

async fn read_exact_or_cancel(
    stream: &mut TcpStream,
    buf: &mut [u8],
    cancel_rx: &mut watch::Receiver<bool>,
) -> AppResult<()> {
    tokio::select! {
        biased;
        _ = cancel_rx.changed() => {
            Err(AppError::StreamError("Stream cancelled".into()))
        }
        res = stream.read_exact(buf) => {
            res.map(|_| ()).map_err(|e| AppError::StreamError(format!("Video socket closed: {e}")))
        }
    }
}
