use crate::audio::player::AudioPlayer;
use crate::mirror::protocol::{parse_packet_header, PacketHeader, CODEC_ID_OPUS, PACKET_HEADER_SIZE};
use crate::state::{AppError, AppResult, AudioBufferMode};
use std::ffi::{c_char, c_int, CStr};
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::{info, warn};

const MAX_DECODED_AUDIO_FRAMES: usize = 8192;

#[repr(C)]
struct RmAudioDecoder {
    _private: [u8; 0],
}

extern "C" {
    fn rm_audio_decoder_create(
        target_sample_rate: c_int,
        err_buf: *mut c_char,
        err_len: c_int,
    ) -> *mut RmAudioDecoder;
    fn rm_audio_decoder_decode(
        dec: *mut RmAudioDecoder,
        data: *const u8,
        len: c_int,
        out_samples: *mut f32,
        max_frames: c_int,
        err_buf: *mut c_char,
        err_len: c_int,
    ) -> c_int;
    fn rm_audio_decoder_destroy(dec: *mut RmAudioDecoder);
}

pub struct FfmpegOpusDecoder {
    ptr: *mut RmAudioDecoder,
}

unsafe impl Send for FfmpegOpusDecoder {}

impl FfmpegOpusDecoder {
    pub fn new(target_sample_rate: u32) -> AppResult<Self> {
        let mut err_buf = [0 as c_char; 256];
        let ptr = unsafe {
            rm_audio_decoder_create(
                target_sample_rate as c_int,
                err_buf.as_mut_ptr(),
                err_buf.len() as c_int,
            )
        };
        if ptr.is_null() {
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(AppError::AudioError(msg));
        }
        Ok(Self { ptr })
    }

    pub fn decode_into(&mut self, data: &[u8], out_pcm: &mut [f32]) -> AppResult<usize> {
        let max_frames = (out_pcm.len() / 2) as c_int;
        let mut err_buf = [0 as c_char; 256];
        let frames = unsafe {
            rm_audio_decoder_decode(
                self.ptr,
                data.as_ptr(),
                data.len() as c_int,
                out_pcm.as_mut_ptr(),
                max_frames,
                err_buf.as_mut_ptr(),
                err_buf.len() as c_int,
            )
        };
        if frames < 0 {
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(AppError::AudioError(msg));
        }
        Ok(frames as usize)
    }
}

impl Drop for FfmpegOpusDecoder {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { rm_audio_decoder_destroy(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

pub struct AudioPipeline;

impl AudioPipeline {
    /// Runs the isolated audio reception, Opus decoding, and CPAL playback task.
    /// Any device-side audio refusal or codec limitation is reported gracefully via `on_status`
    /// without interrupting the video pipeline.
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        mut stream: TcpStream,
        volume_bits: Arc<AtomicU32>,
        muted: Arc<AtomicBool>,
        preferred_output_device: Option<String>,
        buffer_mode: AudioBufferMode,
        mut cancel_rx: watch::Receiver<bool>,
        mut on_status: impl FnMut(bool, Option<String>) + Send + 'static,
    ) {
        let mut codec_buf = [0u8; 4];
        if read_exact_or_cancel(&mut stream, &mut codec_buf, &mut cancel_rx)
            .await
            .is_err()
        {
            on_status(false, Some("Audio stream closed".into()));
            return;
        }

        let codec_id = u32::from_be_bytes(codec_buf);
        if codec_id == 0 {
            warn!("Android device disabled audio forwarding (unsupported Android version or app policy)");
            on_status(
                false,
                Some("Audio disabled by device (Android 11+ or app policy required)".into()),
            );
            return;
        }
        if codec_id == 1 {
            warn!("Android audio encoder configuration failed");
            on_status(false, Some("Audio capture failed on Android device".into()));
            return;
        }
        if codec_id != CODEC_ID_OPUS {
            warn!("Unsupported audio codec 0x{:08x}", codec_id);
            on_status(
                false,
                Some(format!("Unsupported audio codec 0x{codec_id:08x}")),
            );
            return;
        }

        let (mut player, sample_rate) = match AudioPlayer::start(
            volume_bits,
            muted,
            preferred_output_device.as_deref(),
            buffer_mode,
        ) {
            Ok(res) => res,
            Err(err) => {
                warn!("Windows audio playback unavailable: {}", err);
                on_status(false, Some(format!("Audio output unavailable: {err}")));
                return;
            }
        };

        let mut decoder = match FfmpegOpusDecoder::new(sample_rate) {
            Ok(dec) => dec,
            Err(err) => {
                warn!("Opus decoder initialization failed: {}", err);
                on_status(false, Some(format!("Opus decoder error: {err}")));
                return;
            }
        };

        info!("Audio pipeline active (Opus -> {} Hz stereo)", sample_rate);
        on_status(true, None);

        let mut header_buf = [0u8; PACKET_HEADER_SIZE];
        let mut payload = Vec::with_capacity(4096);
        let mut pcm_scratch = vec![0.0f32; MAX_DECODED_AUDIO_FRAMES * 2];
        let mut logged_first_audio = false;

        loop {
            if *cancel_rx.borrow() {
                break;
            }
            if read_exact_or_cancel(&mut stream, &mut header_buf, &mut cancel_rx)
                .await
                .is_err()
            {
                break;
            }
            let media = match parse_packet_header(&header_buf) {
                Ok(PacketHeader::Media(m)) => m,
                Ok(PacketHeader::Session(_)) => continue,
                Err(err) => {
                    warn!("Invalid audio packet header: {}", err);
                    on_status(false, Some("Audio stream framing interrupted".into()));
                    break;
                }
            };

            let len = media.payload_len as usize;
            if payload.len() < len {
                payload.resize(len, 0);
            }
            if read_exact_or_cancel(&mut stream, &mut payload[..len], &mut cancel_rx)
                .await
                .is_err()
            {
                break;
            }
            if media.is_config {
                // Opus config metadata packet precedes raw 48kHz Opus access units.
                continue;
            }
            match decoder.decode_into(&payload[..len], &mut pcm_scratch) {
                Ok(frames) if frames > 0 => {
                    if !logged_first_audio {
                        logged_first_audio = true;
                        info!("Receiving and playing Android Opus audio frames ({} samples/frame)", frames);
                    }
                    player.push_samples(&pcm_scratch[..frames * 2]);
                }
                Ok(_) => {}
                Err(err) => {
                    warn!("Audio packet decode warning: {}", err);
                }
            }
        }

        on_status(false, None);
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
            Err(AppError::AudioError("Audio cancelled".into()))
        }
        res = stream.read_exact(buf) => {
            res.map(|_| ()).map_err(|e| AppError::AudioError(format!("Audio socket closed: {e}")))
        }
    }
}
