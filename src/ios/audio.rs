use crate::audio::player::AudioPlayer;
use crate::state::metrics::PipelineCounters;
use crate::state::{AppError, AppResult, AudioBufferMode};
use idevice::core_device::{is_rtcp, RtpPacket};
use std::ffi::{c_char, c_int, CStr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

/// Matches `RM_AUDIO_CODEC_AAC` in `src/mirror/ffmpeg_bridge.c`.
const RM_AUDIO_CODEC_AAC: c_int = 1;
/// Verified live on iPhone 12 (iOS 27.2, 24B119): AudioStreamMode=8, PT=101,
/// raw AAC-ELD (no AU-header), 48 kHz stereo, 480 samples/frame (10 ms).
pub const IOS_AUDIO_DEFAULT_PT: u8 = 101;
pub const IOS_AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const IOS_AUDIO_CHANNELS: u16 = 2;
pub const AAC_ELD_48K_STEREO_480_ASC: [u8; 4] = [0xF8, 0xE6, 0x50, 0x00];
pub const IOS_AUDIO_CHANNEL_CAP: usize = 32;
const MAX_DECODED_AUDIO_FRAMES: usize = 4096;
const AUDIO_HB_INTERVAL: Duration = Duration::from_secs(5);
const MAX_WARNED_DECODE_ERRS: u64 = 5;

#[repr(C)]
struct RmAudioDecoder {
    _private: [u8; 0],
}

extern "C" {
    fn rm_audio_decoder_create_ext(
        codec_kind: c_int,
        in_sample_rate: c_int,
        in_channels: c_int,
        extradata: *const u8,
        extradata_len: c_int,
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

pub struct FfmpegAacEldDecoder {
    ptr: *mut RmAudioDecoder,
}

unsafe impl Send for FfmpegAacEldDecoder {}

impl FfmpegAacEldDecoder {
    pub fn new(target_sample_rate: u32, asc: &[u8]) -> AppResult<Self> {
        let mut err_buf = [0 as c_char; 256];
        let ptr = unsafe {
            rm_audio_decoder_create_ext(
                RM_AUDIO_CODEC_AAC,
                IOS_AUDIO_SAMPLE_RATE as c_int,
                IOS_AUDIO_CHANNELS as c_int,
                asc.as_ptr(),
                asc.len() as c_int,
                target_sample_rate as c_int,
                err_buf.as_mut_ptr(),
                err_buf.len() as c_int,
            )
        };
        if ptr.is_null() {
            return Err(AppError::AudioError(c_err_to_string(&err_buf)));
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
                out_samples_mut(out_pcm),
                max_frames,
                err_buf.as_mut_ptr(),
                err_buf.len() as c_int,
            )
        };
        if frames < 0 {
            return Err(AppError::AudioError(c_err_to_string(&err_buf)));
        }
        Ok(frames as usize)
    }
}

fn out_samples_mut(out_pcm: &mut [f32]) -> *mut f32 {
    out_pcm.as_mut_ptr()
}

impl Drop for FfmpegAacEldDecoder {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { rm_audio_decoder_destroy(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

fn c_err_to_string(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedAudioInfo {
    pub sender_port: u16,
    pub remote_ssrc: u32,
    pub payload_type: u8,
    pub audio_stream_mode: u32,
}

impl Default for NegotiatedAudioInfo {
    fn default() -> Self {
        Self {
            sender_port: 0,
            remote_ssrc: 0,
            payload_type: IOS_AUDIO_DEFAULT_PT,
            audio_stream_mode: 0,
        }
    }
}

/// Parses the `audio` session entry from `start_media_stream` response or `get_media_stream_server_status`.
pub fn parse_audio_server_status(status: &plist::Value) -> NegotiatedAudioInfo {
    let mut out = NegotiatedAudioInfo::default();
    let Some(root) = status.as_dictionary() else {
        return out;
    };
    if let Some(sessions) = root.get("sessions").and_then(|v| v.as_array()) {
        for sess in sessions {
            if let Some(dict) = sess.as_dictionary() {
                if dict.get("type").and_then(|v| v.as_string()) == Some("audio") {
                    fill_audio_info_from_conn(dict.get("connection"), &mut out);
                    return out;
                }
            }
        }
        return out;
    }
    fill_audio_info_from_conn(root.get("connection"), &mut out);
    out
}

fn fill_audio_info_from_conn(conn: Option<&plist::Value>, out: &mut NegotiatedAudioInfo) {
    let Some(conn_dict) = conn.and_then(|v| v.as_dictionary()) else {
        return;
    };
    if let Some(port) = conn_dict
        .get("sender")
        .and_then(|v| v.as_dictionary())
        .and_then(|d| d.get("port"))
        .and_then(|v| v.as_unsigned_integer())
    {
        out.sender_port = port as u16;
    }
    if let Some(cfg) = conn_dict
        .get("streamConfig")
        .and_then(|v| v.as_dictionary())
    {
        if out.sender_port == 0 {
            if let Some(port) = cfg.get("SourcePort").and_then(|v| v.as_unsigned_integer()) {
                out.sender_port = port as u16;
            }
        }
        if let Some(ssrc) = cfg.get("LocalSSRC").and_then(|v| v.as_unsigned_integer()) {
            out.remote_ssrc = ssrc as u32;
        }
        if let Some(pt) = cfg
            .get("TxPayloadType")
            .and_then(|v| v.as_unsigned_integer())
        {
            if pt > 0 && pt <= 127 {
                out.payload_type = pt as u8;
            }
        }
        if let Some(mode) = cfg
            .get("AudioStreamMode")
            .and_then(|v| v.as_unsigned_integer())
        {
            out.audio_stream_mode = mode as u32;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAudioRtp<'a> {
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

/// Parses an incoming iOS DisplayService audio RTP datagram, skipping RTCP or empty payloads.
pub fn parse_ios_audio_rtp(datagram: &[u8]) -> Option<ParsedAudioRtp<'_>> {
    if is_rtcp(datagram) {
        return None;
    }
    let pkt = RtpPacket::parse(datagram)?;
    if pkt.payload.is_empty() {
        return None;
    }
    Some(ParsedAudioRtp {
        payload_type: pkt.payload_type,
        sequence_number: pkt.sequence_number,
        timestamp: pkt.timestamp,
        ssrc: pkt.ssrc,
        payload: pkt.payload,
    })
}

pub struct IosAudioConfig {
    pub enabled: Arc<AtomicBool>,
    pub routing_phone_only: Arc<AtomicBool>,
    pub volume_bits: Arc<AtomicU32>,
    pub muted: Arc<AtomicBool>,
    pub preferred_output_device: Option<String>,
    pub buffer_mode: AudioBufferMode,
    pub counters: Arc<PipelineCounters>,
    pub expected_payload_type: u8,
    pub session_gen: u64,
}

/// Isolated async audio task for iOS DisplayService (AAC-ELD 48 kHz stereo -> FFmpeg -> CPAL).
/// Any output device failure, unsupported payload type, or decode error is reported via `on_status`
/// and NEVER propagates as a fatal video session error.
pub async fn run_ios_audio_worker(
    mut rx: mpsc::Receiver<Vec<u8>>,
    config: IosAudioConfig,
    mut cancel_rx: watch::Receiver<bool>,
    mut on_status: impl FnMut(bool, Option<String>) + Send + 'static,
) {
    let mut player: Option<AudioPlayer> = None;
    let mut decoder: Option<FfmpegAacEldDecoder> = None;
    let mut pcm_scratch = vec![0.0f32; MAX_DECODED_AUDIO_FRAMES * 2];

    let mut active_reported = false;
    let mut init_failed = false;
    let mut logged_first_pkt = false;
    let mut warned_bad_pt = false;
    let mut last_ts: Option<u32> = None;
    let mut pkts_total: u64 = 0;
    let mut payload_bytes_window: u64 = 0;
    let mut window_started = Instant::now();
    let mut last_hb = Instant::now();

    let counters = Arc::clone(&config.counters);

    if config.enabled.load(Ordering::Acquire) {
        match start_ios_audio_output(&config) {
            Ok((pl, dec, sample_rate)) => {
                info!(
                    "[stage=audio] pipeline active (gen={}, AAC-ELD {} Hz {} ch -> {} Hz stereo)",
                    config.session_gen, IOS_AUDIO_SAMPLE_RATE, IOS_AUDIO_CHANNELS, sample_rate
                );
                player = Some(pl);
                decoder = Some(dec);
                active_reported = true;
                on_status(true, None);
            }
            Err(msg) => {
                warn!("iOS audio unavailable (video continues): {msg}");
                init_failed = true;
                on_status(false, Some(msg));
            }
        }
    } else if config.routing_phone_only.load(Ordering::Acquire) {
        on_status(false, Some("Audio: iPhone saja".into()));
    } else {
        on_status(false, Some("Audio off".into()));
    }

    let mut last_off_phone_only = config.routing_phone_only.load(Ordering::Acquire);

    loop {
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                break;
            }
            maybe_dg = rx.recv() => {
                let Some(dg) = maybe_dg else {
                    break;
                };
                let want_enabled = config.enabled.load(Ordering::Acquire);
                let phone_only = config.routing_phone_only.load(Ordering::Acquire);
                if !want_enabled {
                    if player.is_some() || active_reported || phone_only != last_off_phone_only {
                        // Drop CPAL stream immediately so audio stops with zero tail loop.
                        player = None;
                        decoder = None;
                        active_reported = false;
                        init_failed = false;
                        last_off_phone_only = phone_only;
                        let msg = if phone_only {
                            "Audio: iPhone saja"
                        } else {
                            "Audio off"
                        };
                        on_status(false, Some(msg.into()));
                    }
                    continue;
                }
                last_off_phone_only = phone_only;
                if player.is_none() && !init_failed {
                    match start_ios_audio_output(&config) {
                        Ok((pl, dec, sample_rate)) => {
                            info!(
                                "[stage=audio] pipeline resumed (gen={}, AAC-ELD -> {} Hz stereo)",
                                config.session_gen, sample_rate
                            );
                            player = Some(pl);
                            decoder = Some(dec);
                            active_reported = true;
                            on_status(true, None);
                        }
                        Err(msg) => {
                            warn!("iOS audio unavailable (video continues): {msg}");
                            init_failed = true;
                            on_status(false, Some(msg));
                            continue;
                        }
                    }
                }
                let (Some(ref mut pl), Some(ref mut dec)) = (player.as_mut(), decoder.as_mut()) else {
                    continue;
                };
                let Some(pkt) = parse_ios_audio_rtp(&dg) else {
                    continue;
                };
                if pkt.payload_type != config.expected_payload_type {
                    if !warned_bad_pt {
                        warned_bad_pt = true;
                        warn!(
                            "Unexpected iOS audio RTP payload type {} (expected {}); skipping",
                            pkt.payload_type, config.expected_payload_type
                        );
                        on_status(
                            false,
                            Some(format!("Audio format mismatch (PT {})", pkt.payload_type)),
                        );
                    }
                    continue;
                }
                pkts_total = pkts_total.saturating_add(1);
                payload_bytes_window = payload_bytes_window.saturating_add(pkt.payload.len() as u64);
                let ts_delta = last_ts.map(|prev| pkt.timestamp.wrapping_sub(prev)).unwrap_or(0);
                last_ts = Some(pkt.timestamp);
                if !logged_first_pkt {
                    logged_first_pkt = true;
                    info!(
                        "[stage=audio] first RTP packet (gen={}, pt={}, seq={}, ts={}, len={}B, ssrc={:#x})",
                        config.session_gen,
                        pkt.payload_type,
                        pkt.sequence_number,
                        pkt.timestamp,
                        pkt.payload.len(),
                        pkt.ssrc
                    );
                }

                let dec_start = Instant::now();
                match dec.decode_into(pkt.payload, &mut pcm_scratch) {
                    Ok(frames) if frames > 0 => {
                        let dec_us = dec_start.elapsed().as_micros().min(u64::MAX as u128) as u64;
                        counters
                            .audio_packets_decoded
                            .fetch_add(1, Ordering::Relaxed);
                        counters
                            .audio_last_decode_us
                            .store(dec_us, Ordering::Relaxed);
                        pl.push_samples(&pcm_scratch[..frames * 2]);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        let errs = counters
                            .audio_decode_errors
                            .fetch_add(1, Ordering::Relaxed)
                            + 1;
                        if errs <= MAX_WARNED_DECODE_ERRS {
                            warn!(
                                "iOS AAC-ELD decode warning #{errs} (pt={}, len={}B): {err}",
                                pkt.payload_type,
                                pkt.payload.len()
                            );
                        }
                    }
                }

                if last_hb.elapsed() >= AUDIO_HB_INTERVAL {
                    let dt = window_started.elapsed().as_secs_f64().max(0.001);
                    let kbps = (payload_bytes_window as f64 * 8.0) / dt / 1000.0;
                    payload_bytes_window = 0;
                    window_started = Instant::now();
                    last_hb = Instant::now();
                    let t = counters.snapshot_totals();
                    info!(
                        "[audio-hb gen={}] pkts={pkts_total} dec={} err={} ts_dt={ts_delta} kbps={kbps:.1} ringbuf={}% lat_ms={:.1} underrun={} overflow={} trimmed={} dec_us={}",
                        config.session_gen,
                        t.audio_packets_decoded,
                        t.audio_decode_errors,
                        t.audio_occupancy_pct,
                        t.audio_latency_ms_x10 as f32 / 10.0,
                        t.audio_underruns,
                        t.audio_overflows,
                        t.audio_trimmed_frames,
                        t.audio_last_decode_us,
                    );
                }
            }
        }
    }

    drop(player);
    drop(decoder);
    on_status(false, None);
}

fn start_ios_audio_output(
    config: &IosAudioConfig,
) -> Result<(AudioPlayer, FfmpegAacEldDecoder, u32), String> {
    let (player, sample_rate) = AudioPlayer::start_with_counters(
        Arc::clone(&config.volume_bits),
        Arc::clone(&config.muted),
        config.preferred_output_device.as_deref(),
        config.buffer_mode,
        Some(Arc::clone(&config.counters)),
    )
    .map_err(|e| format!("Audio output unavailable: {e}"))?;

    let decoder = FfmpegAacEldDecoder::new(sample_rate, &AAC_ELD_48K_STEREO_480_ASC)
        .map_err(|e| format!("AAC-ELD decoder error: {e}"))?;

    Ok((player, decoder, sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ios_audio_rtp_accepts_pt101_and_skips_rtcp_and_empty() {
        // V=2, PT=101, marker=1, seq=42, ts=4800, ssrc=0x11223344, payload 3 bytes
        let pkt = vec![
            0x80,
            0x80 | 101,
            0x00,
            42,
            0x00,
            0x00,
            0x12,
            0xC0,
            0x11,
            0x22,
            0x33,
            0x44,
            0x89,
            0xFF,
            0x00,
        ];
        let parsed = parse_ios_audio_rtp(&pkt).expect("valid RTP audio packet");
        assert_eq!(parsed.payload_type, 101);
        assert_eq!(parsed.sequence_number, 42);
        assert_eq!(parsed.timestamp, 4800);
        assert_eq!(parsed.ssrc, 0x1122_3344);
        assert_eq!(parsed.payload, &[0x89, 0xFF, 0x00]);

        // RTCP Sender Report (PT=200) must be skipped.
        let rtcp = vec![0x81, 200, 0x00, 0x01, 0, 0, 0, 0];
        assert!(parse_ios_audio_rtp(&rtcp).is_none());

        // Header-only empty payload must be skipped.
        let empty = vec![0x80, 101, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
        assert!(parse_ios_audio_rtp(&empty).is_none());
    }

    #[test]
    fn parse_audio_server_status_extracts_fields_from_both_shapes() {
        let mut cfg = plist::Dictionary::new();
        cfg.insert("SourcePort".into(), plist::Value::Integer(58516.into()));
        cfg.insert("LocalSSRC".into(), plist::Value::Integer(679730564.into()));
        cfg.insert("TxPayloadType".into(), plist::Value::Integer(101.into()));
        cfg.insert("AudioStreamMode".into(), plist::Value::Integer(8.into()));
        let mut conn = plist::Dictionary::new();
        conn.insert("streamConfig".into(), plist::Value::Dictionary(cfg));
        let mut answer = plist::Dictionary::new();
        answer.insert("connection".into(), plist::Value::Dictionary(conn.clone()));

        let a = parse_audio_server_status(&plist::Value::Dictionary(answer));
        assert_eq!(a.sender_port, 58516);
        assert_eq!(a.remote_ssrc, 679730564);
        assert_eq!(a.payload_type, 101);
        assert_eq!(a.audio_stream_mode, 8);

        let mut sess = plist::Dictionary::new();
        sess.insert("type".into(), plist::Value::String("audio".into()));
        sess.insert("connection".into(), plist::Value::Dictionary(conn));
        let mut root = plist::Dictionary::new();
        root.insert(
            "sessions".into(),
            plist::Value::Array(vec![plist::Value::Dictionary(sess)]),
        );
        let b = parse_audio_server_status(&plist::Value::Dictionary(root));
        assert_eq!(b, a);
    }

    #[tokio::test]
    async fn audio_worker_disabled_exits_cleanly_without_error() {
        let (tx, rx) = mpsc::channel(4);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut statuses = Vec::new();
        let cfg = IosAudioConfig {
            enabled: Arc::new(AtomicBool::new(false)),
            routing_phone_only: Arc::new(AtomicBool::new(false)),
            volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            muted: Arc::new(AtomicBool::new(false)),
            preferred_output_device: None,
            buffer_mode: AudioBufferMode::LowLatency,
            counters: Arc::new(PipelineCounters::default()),
            expected_payload_type: IOS_AUDIO_DEFAULT_PT,
            session_gen: 1,
        };
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log_cb = Arc::clone(&log);
        let task = tokio::spawn(async move {
            run_ios_audio_worker(rx, cfg, cancel_rx, move |active, note| {
                if let Ok(mut g) = log_cb.lock() {
                    g.push((active, note));
                }
            })
            .await;
        });
        drop(tx);
        let _ = cancel_tx.send(true);
        task.await.expect("audio worker must not panic");
        statuses.extend(log.lock().unwrap().clone());
        assert_eq!(statuses.first(), Some(&(false, Some("Audio off".into()))));
    }

    #[test]
    fn aac_eld_decoder_rejects_oversized_extradata_without_panic() {
        let bogus = vec![0u8; 5000];
        let res = FfmpegAacEldDecoder::new(48_000, &bogus);
        assert!(res.is_err());
    }
}
