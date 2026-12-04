use crate::mirror::protocol::{
    parse_packet_header, ConfigPacketMerger, PacketHeader, StreamSessionMeta, CODEC_ID_H264,
    PACKET_HEADER_SIZE,
};
use crate::state::{AppError, AppResult};
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

#[derive(Debug)]
pub struct VideoPacket {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub recv_at: Instant,
}

#[derive(Debug)]
pub enum VideoEvent {
    SessionChanged(StreamSessionMeta),
    Packet(VideoPacket),
}

pub struct VideoReceiver;

impl VideoReceiver {
    /// Reads the H.264 stream from scrcpy-server and forwards config-merged packets
    /// over a bounded channel, prioritizing freshness on keyframe boundaries.
    pub async fn run(
        mut stream: TcpStream,
        tx: mpsc::Sender<VideoEvent>,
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
        if codec_id != CODEC_ID_H264 {
            return Err(AppError::StreamError(format!(
                "Unsupported video codec 0x{codec_id:08x}; expected H.264"
            )));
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
                    let mut payload = vec![0u8; media.payload_len as usize];
                    read_exact_or_cancel(&mut stream, &mut payload, &mut cancel_rx).await?;
                    let recv_at = Instant::now();

                    if let Some(merged) = merger.push(media.is_config, payload) {
                        let pkt = VideoEvent::Packet(VideoPacket {
                            data: merged,
                            is_keyframe: media.is_keyframe,
                            recv_at,
                        });
                        // Bounded channel: apply backpressure normally, or fail cleanly on close.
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
