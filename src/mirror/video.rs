use crate::mirror::protocol::{
    parse_packet_header, ConfigPacketMerger, PacketHeader, StreamSessionMeta, CODEC_ID_H264,
    CODEC_ID_H265, PACKET_HEADER_SIZE,
};
use crate::state::metrics::PipelineCounters;
use crate::state::{AppError, AppResult};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

const MAX_POOLED_BUFFERS: usize = 16;
const MAX_RETAINED_PACKET_CAP: usize = 2 * 1024 * 1024;
const DECODER_BACKPRESSURE_DROP_TIMEOUT: Duration = Duration::from_millis(350);

/// Bounded pool of reusable byte buffers so steady video streaming minimizes packet Vec allocations.
#[derive(Debug, Default)]
pub struct PacketPool {
    buffers: Mutex<Vec<Vec<u8>>>,
    counters: Option<Arc<PipelineCounters>>,
}

impl PacketPool {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            buffers: Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)),
            counters: None,
        })
    }

    pub fn with_counters(counters: Arc<PipelineCounters>) -> Arc<Self> {
        Arc::new(Self {
            buffers: Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)),
            counters: Some(counters),
        })
    }

    pub fn take(&self, len: usize) -> Vec<u8> {
        let reused = {
            let mut guard = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
            guard.pop()
        };
        if let Some(ref c) = self.counters {
            if reused.is_some() {
                c.pool_reuses.fetch_add(1, Ordering::Relaxed);
            } else {
                c.pool_allocations.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut buf = reused.unwrap_or_else(|| Vec::with_capacity(len.max(4096)));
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
    FlushDecoder,
}

pub struct VideoReceiver;

impl VideoReceiver {
    /// Reads the H.264/H.265 stream from scrcpy-server and forwards config-merged packets
    /// over a bounded channel using pooled buffers to keep RAM allocation flat.
    pub async fn run(
        stream: TcpStream,
        tx: mpsc::Sender<VideoEvent>,
        pool: Arc<PacketPool>,
        counters: Arc<PipelineCounters>,
        cancel_rx: watch::Receiver<bool>,
    ) -> AppResult<()> {
        Self::run_stream(stream, tx, pool, counters, cancel_rx).await
    }

    pub async fn run_stream<R: AsyncRead + Unpin + Send>(
        mut stream: R,
        tx: mpsc::Sender<VideoEvent>,
        pool: Arc<PacketPool>,
        counters: Arc<PipelineCounters>,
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
                    info!(
                        "Video orientation/size updated: {}x{}",
                        meta.width, meta.height
                    );
                    if tx.send(VideoEvent::SessionChanged(meta)).await.is_err() {
                        break;
                    }
                }
                PacketHeader::Media(media) => {
                    let mut payload = pool.take(media.payload_len as usize);
                    if let Err(err) =
                        read_exact_or_cancel(&mut stream, &mut payload, &mut cancel_rx).await
                    {
                        pool.give(payload);
                        return Err(err);
                    }
                    let recv_at = Instant::now();

                    if media.is_config {
                        if let Some(old_cfg) = merger.replace_config(payload) {
                            pool.give(old_cfg);
                        }
                        continue;
                    }

                    counters
                        .video_packets_received
                        .fetch_add(1, Ordering::Relaxed);

                    let merged = if let Some(cfg) = merger.take_config() {
                        let mut out = pool.take(cfg.len() + payload.len());
                        out[..cfg.len()].copy_from_slice(&cfg);
                        out[cfg.len()..].copy_from_slice(&payload);
                        pool.give(cfg);
                        pool.give(payload);
                        out
                    } else {
                        payload
                    };

                    let pkt = VideoEvent::Packet(VideoPacket {
                        data: merged,
                        is_keyframe: media.is_keyframe,
                        recv_at,
                    });
                    if let Err(mpsc::error::TrySendError::Full(pkt)) = tx.try_send(pkt) {
                        if !deliver_under_backpressure(&tx, pkt, &pool, &counters, &mut cancel_rx)
                            .await
                        {
                            break;
                        }
                    }
                }
            }
        }

        if let Some(cfg) = merger.take_config() {
            pool.give(cfg);
        }
        Ok(())
    }
}

async fn deliver_under_backpressure(
    tx: &mpsc::Sender<VideoEvent>,
    pkt: VideoEvent,
    pool: &PacketPool,
    counters: &PipelineCounters,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    let is_keyframe = matches!(&pkt, VideoEvent::Packet(vp) if vp.is_keyframe);
    if is_keyframe {
        warn!("Video decoder lagging behind; prioritizing keyframe delivery");
        let res = tokio::select! {
            biased;
            _ = cancel_rx.changed() => None,
            r = tx.send(pkt) => Some(r),
        };
        return match res {
            Some(Ok(())) => true,
            _ => {
                // Return buffer if we took ownership only on error variant:
                if let Some(Err(mpsc::error::SendError(VideoEvent::Packet(vp)))) = res {
                    pool.give(vp.data);
                }
                false
            }
        };
    }

    // For stalled non-keyframes, wait briefly to preserve P-frame integrity then drop safely to bound latency.
    let send_fut = tx.send_timeout(pkt, DECODER_BACKPRESSURE_DROP_TIMEOUT);
    let res = tokio::select! {
        biased;
        _ = cancel_rx.changed() => None,
        r = send_fut => Some(r),
    };
    match res {
        Some(Ok(())) => true,
        Some(Err(mpsc::error::SendTimeoutError::Timeout(VideoEvent::Packet(vp)))) => {
            pool.give(vp.data);
            counters
                .video_packets_dropped_backpressure
                .fetch_add(1, Ordering::Relaxed);
            true
        }
        Some(Err(mpsc::error::SendTimeoutError::Closed(VideoEvent::Packet(vp)))) => {
            pool.give(vp.data);
            false
        }
        _ => false,
    }
}

async fn read_exact_or_cancel<R: AsyncRead + Unpin>(
    stream: &mut R,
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
