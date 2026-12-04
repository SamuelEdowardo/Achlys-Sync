use crate::state::{AppError, AppResult};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

const TARGET_CHANNELS: u16 = 2;
const RING_BUFFER_MS: usize = 250;

pub struct AudioPlayer {
    producer: HeapProd<f32>,
    _stream: Stream,
}

impl AudioPlayer {
    pub fn start(
        volume_bits: Arc<AtomicU32>,
        muted: Arc<AtomicBool>,
    ) -> AppResult<(Self, u32)> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| AppError::AudioError("No Windows audio output device found".into()))?;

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

        info!(
            "Opening Windows audio output '{}' ({} Hz, {} ch, {:?})",
            dev_name, sample_rate, channels, sample_format
        );

        let stream_config = StreamConfig {
            channels,
            sample_rate,
            buffer_size: cpal::BufferSize::Default,
        };

        // Bounded ring buffer holds stereo f32 samples at the active output rate (~250 ms max).
        let capacity = (sample_rate as usize * TARGET_CHANNELS as usize * RING_BUFFER_MS) / 1000;
        let rb = HeapRb::<f32>::new(capacity.max(8192));
        let (producer, consumer) = rb.split();

        let stream = match sample_format {
            SampleFormat::F32 => build_stream::<f32>(
                &device,
                &stream_config,
                channels,
                consumer,
                volume_bits,
                muted,
            )?,
            SampleFormat::F64 => build_stream::<f64>(
                &device,
                &stream_config,
                channels,
                consumer,
                volume_bits,
                muted,
            )?,
            SampleFormat::I32 => build_stream::<i32>(
                &device,
                &stream_config,
                channels,
                consumer,
                volume_bits,
                muted,
            )?,
            SampleFormat::I16 => build_stream::<i16>(
                &device,
                &stream_config,
                channels,
                consumer,
                volume_bits,
                muted,
            )?,
            SampleFormat::U16 => build_stream::<u16>(
                &device,
                &stream_config,
                channels,
                consumer,
                volume_bits,
                muted,
            )?,
            SampleFormat::I8 => build_stream::<i8>(
                &device,
                &stream_config,
                channels,
                consumer,
                volume_bits,
                muted,
            )?,
            SampleFormat::U8 => build_stream::<u8>(
                &device,
                &stream_config,
                channels,
                consumer,
                volume_bits,
                muted,
            )?,
            other => {
                return Err(AppError::AudioError(format!(
                    "Unsupported Windows audio sample format: {other:?}"
                )));
            }
        };

        stream
            .play()
            .map_err(|e| AppError::AudioError(format!("Failed starting audio playback: {e}")))?;

        Ok((
            Self {
                producer,
                _stream: stream,
            },
            sample_rate,
        ))
    }

    pub fn push_samples(&mut self, interleaved_stereo: &[f32]) {
        // Drop excess if ring buffer is full rather than blocking or growing latency.
        let _ = self.producer.push_slice(interleaved_stereo);
    }
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    out_channels: u16,
    mut consumer: HeapCons<f32>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
) -> AppResult<Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let err_fn = |err| {
        warn!("CPAL audio stream error: {}", err);
    };

    let ch = out_channels as usize;
    let stream = device
        .build_output_stream(
            *config,
            move |data: &mut [T], _| {
                let gain = if muted.load(Ordering::Relaxed) {
                    0.0f32
                } else {
                    f32::from_bits(volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
                };

                if ch == 2 {
                    let mut tmp = [0.0f32; 512];
                    let mut offset = 0;
                    while offset < data.len() {
                        let chunk = (data.len() - offset).min(tmp.len());
                        let popped = consumer.pop_slice(&mut tmp[..chunk]);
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
                            for s in frame.iter_mut() {
                                *s = T::EQUILIBRIUM;
                            }
                        }
                    }
                }
            },
            err_fn,
            None,
        )
        .map_err(|e| AppError::AudioError(format!("Could not create audio stream: {e}")))?;

    Ok(stream)
}
