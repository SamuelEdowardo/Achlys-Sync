use crate::state::metrics::PipelineCounters;
use crate::state::{AppError, AppResult, AudioBufferMode};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, FromSample, SampleFormat, SizedSample, Stream, StreamConfig, SupportedBufferSize,
};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

const TARGET_CHANNELS: u16 = 2;
const HIGH_WATERMARK_PCT: usize = 85;

/// Enumerates currently available Windows audio output device names cleanly.
pub fn list_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for dev in devices {
        if let Ok(desc) = dev.description() {
            let name = desc.name().trim().to_string();
            if !name.is_empty() && seen.insert(name.clone()) {
                names.push(name);
            }
        }
    }
    names
}

pub struct AudioPlayer {
    producer: HeapProd<f32>,
    _stream: Stream,
    sample_rate: u32,
    counters: Option<Arc<PipelineCounters>>,
}

impl AudioPlayer {
    pub fn start(
        volume_bits: Arc<AtomicU32>,
        muted: Arc<AtomicBool>,
        preferred_device: Option<&str>,
        buffer_mode: AudioBufferMode,
    ) -> AppResult<(Self, u32)> {
        Self::start_with_counters(volume_bits, muted, preferred_device, buffer_mode, None)
    }

    pub fn start_with_counters(
        volume_bits: Arc<AtomicU32>,
        muted: Arc<AtomicBool>,
        preferred_device: Option<&str>,
        buffer_mode: AudioBufferMode,
        counters: Option<Arc<PipelineCounters>>,
    ) -> AppResult<(Self, u32)> {
        let host = cpal::default_host();
        let device = select_output_device(&host, preferred_device)?;

        let default_cfg = device
            .default_output_config()
            .map_err(|e| AppError::AudioError(format!("Cannot query audio config: {e}")))?;

        let sample_format = default_cfg.sample_format();
        let sample_rate = default_cfg.sample_rate();
        let channels = default_cfg.channels().max(1);
        let dev_name = device
            .description()
            .map(|d| d.name().to_string())
            .unwrap_or_else(|_| "Default output".into());

        let chosen_buffer_size = match (buffer_mode, default_cfg.buffer_size()) {
            (AudioBufferMode::LowLatency, SupportedBufferSize::Range { min, max }) => {
                // ~10 ms target clamped to device supported bounds.
                let desired = (sample_rate / 100).max(256);
                BufferSize::Fixed(desired.clamp(*min, *max))
            }
            _ => BufferSize::Default,
        };

        info!(
            "Opening Windows audio output '{}' ({} Hz, {} ch, {:?}, {:?}, buffer={:?})",
            dev_name, sample_rate, channels, sample_format, buffer_mode, chosen_buffer_size
        );

        let stream_config = StreamConfig {
            channels,
            sample_rate,
            buffer_size: chosen_buffer_size,
        };

        let ring_ms = buffer_mode.ring_buffer_ms();
        let capacity = (sample_rate as usize * TARGET_CHANNELS as usize * ring_ms) / 1000;
        let rb = HeapRb::<f32>::new(capacity.max(4096));
        let (producer, consumer) = rb.split();

        let stream = build_for_format(
            sample_format,
            &device,
            &stream_config,
            channels,
            PlaybackSink {
                consumer,
                volume_bits,
                muted,
                counters: counters.clone(),
            },
        )?;

        stream
            .play()
            .map_err(|e| AppError::AudioError(format!("Failed starting audio playback: {e}")))?;

        Ok((
            Self {
                producer,
                _stream: stream,
                sample_rate,
                counters,
            },
            sample_rate,
        ))
    }

    pub fn push_samples(&mut self, interleaved_stereo: &[f32]) {
        if interleaved_stereo.is_empty() {
            return;
        }
        let cap = self.producer.capacity().get().max(1);
        let occupied = self.producer.occupied_len();
        let occ_pct = ((occupied * 100) / cap).min(100);
        let est_ms_x10 = if self.sample_rate > 0 {
            let frames = occupied as f64 / TARGET_CHANNELS as f64;
            ((frames * 1000.0 / self.sample_rate as f64) * 10.0)
                .round()
                .clamp(0.0, u32::MAX as f64) as u32
        } else {
            0
        };

        if let Some(ref c) = self.counters {
            c.audio_occupancy_pct
                .store(occ_pct as u32, Ordering::Relaxed);
            c.audio_latency_ms_x10.store(est_ms_x10, Ordering::Relaxed);
        }

        // Prevent permanent latency creep when network jitter bursts saturate the ring buffer.
        if occ_pct >= HIGH_WATERMARK_PCT {
            let frames_skipped = (interleaved_stereo.len() / TARGET_CHANNELS as usize) as u64;
            if let Some(ref c) = self.counters {
                c.audio_overflows.fetch_add(1, Ordering::Relaxed);
                c.audio_trimmed_frames
                    .fetch_add(frames_skipped.max(1), Ordering::Relaxed);
            }
            return;
        }

        let written = self.producer.push_slice(interleaved_stereo);
        if written < interleaved_stereo.len() {
            if let Some(ref c) = self.counters {
                c.audio_overflows.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

struct PlaybackSink {
    consumer: HeapCons<f32>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    counters: Option<Arc<PipelineCounters>>,
}

fn select_output_device(
    host: &cpal::Host,
    preferred_device: Option<&str>,
) -> AppResult<cpal::Device> {
    if let Some(target_name) = preferred_device.map(str::trim).filter(|s| !s.is_empty()) {
        let matched = host.output_devices().ok().and_then(|mut list| {
            list.find(|d| {
                d.description()
                    .is_ok_and(|desc| desc.name().trim() == target_name)
            })
        });
        if let Some(dev) = matched {
            return Ok(dev);
        }
        warn!(
            "Selected audio output '{}' is unavailable; falling back to Windows default output",
            target_name
        );
    }

    host.default_output_device()
        .ok_or_else(|| AppError::AudioError("No Windows audio output device found".into()))
}

fn build_for_format(
    sample_format: SampleFormat,
    device: &cpal::Device,
    stream_config: &StreamConfig,
    channels: u16,
    sink: PlaybackSink,
) -> AppResult<Stream> {
    match sample_format {
        SampleFormat::F32 => build_stream::<f32>(device, stream_config, channels, sink),
        SampleFormat::F64 => build_stream::<f64>(device, stream_config, channels, sink),
        SampleFormat::I32 => build_stream::<i32>(device, stream_config, channels, sink),
        SampleFormat::I16 => build_stream::<i16>(device, stream_config, channels, sink),
        SampleFormat::U16 => build_stream::<u16>(device, stream_config, channels, sink),
        SampleFormat::I8 => build_stream::<i8>(device, stream_config, channels, sink),
        SampleFormat::U8 => build_stream::<u8>(device, stream_config, channels, sink),
        other => Err(AppError::AudioError(format!(
            "Unsupported Windows audio sample format: {other:?}"
        ))),
    }
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    out_channels: u16,
    sink: PlaybackSink,
) -> AppResult<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let err_fn = |err| {
        warn!("CPAL audio stream error: {}", err);
    };

    let ch = out_channels as usize;
    let PlaybackSink {
        mut consumer,
        volume_bits,
        muted,
        counters,
    } = sink;
    let stream = device
        .build_output_stream(
            *config,
            move |data: &mut [T], _| {
                let gain = if muted.load(Ordering::Relaxed) {
                    0.0f32
                } else {
                    f32::from_bits(volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
                };

                let mut underrun = false;
                if ch == 2 {
                    let mut tmp = [0.0f32; 512];
                    let mut offset = 0;
                    while offset < data.len() {
                        let chunk = (data.len() - offset).min(tmp.len());
                        let popped = consumer.pop_slice(&mut tmp[..chunk]);
                        if popped < chunk {
                            underrun = true;
                        }
                        for i in 0..popped {
                            data[offset + i] = T::from_sample((tmp[i] * gain).clamp(-1.0, 1.0));
                        }
                        for i in popped..chunk {
                            data[offset + i] = T::EQUILIBRIUM;
                        }
                        offset += chunk;
                    }
                } else {
                    for frame in data.chunks_mut(ch) {
                        let mut lr = [0.0f32; 2];
                        let popped = consumer.pop_slice(&mut lr);
                        if popped == 2 {
                            let mono = ((lr[0] + lr[1]) * 0.5 * gain).clamp(-1.0, 1.0);
                            for (idx, s) in frame.iter_mut().enumerate() {
                                let v = match idx {
                                    0 => (lr[0] * gain).clamp(-1.0, 1.0),
                                    1 => (lr[1] * gain).clamp(-1.0, 1.0),
                                    _ => mono,
                                };
                                *s = T::from_sample(v);
                            }
                        } else {
                            underrun = true;
                            for s in frame.iter_mut() {
                                *s = T::EQUILIBRIUM;
                            }
                        }
                    }
                }
                if underrun {
                    if let Some(ref c) = counters {
                        c.audio_underruns.fetch_add(1, Ordering::Relaxed);
                    }
                }
            },
            err_fn,
            None,
        )
        .map_err(|e| AppError::AudioError(format!("Could not create audio stream: {e}")))?;

    Ok(stream)
}
