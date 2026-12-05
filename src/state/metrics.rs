use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[repr(C)]
#[derive(Default)]
struct RmProcessMetrics {
    working_set_bytes: u64,
    private_bytes: u64,
    cpu_kernel_100ns: u64,
    cpu_user_100ns: u64,
    thread_count: u32,
    cpu_cores: u32,
}

extern "C" {
    fn rm_query_process_metrics(out: *mut RmProcessMetrics) -> std::ffi::c_int;
}

/// Lock-free performance and reliability counters shared across isolated pipeline tasks.
#[derive(Debug, Default)]
pub struct PipelineCounters {
    pub video_packets_received: AtomicU64,
    pub video_packets_dropped_backpressure: AtomicU64,
    pub video_frames_decoded: AtomicU64,
    pub video_decoder_errors: AtomicU64,
    pub video_hw_fallbacks: AtomicU64,
    pub video_frames_dropped_stale: AtomicU64,
    pub video_frames_rendered: AtomicU64,
    pub video_last_decode_us: AtomicU64,
    pub video_last_present_interval_us: AtomicU64,
    pub video_gl_resets: AtomicU64,

    pub pool_allocations: AtomicU64,
    pub pool_reuses: AtomicU64,

    pub audio_packets_decoded: AtomicU64,
    pub audio_decode_errors: AtomicU64,
    pub audio_underruns: AtomicU64,
    pub audio_overflows: AtomicU64,
    pub audio_trimmed_frames: AtomicU64,
    pub audio_last_decode_us: AtomicU64,
    pub audio_occupancy_pct: AtomicU32,
    pub audio_latency_ms_x10: AtomicU32,

    pub sys_cpu_pct_x10: AtomicU32,
    pub sys_ram_working_mb_x10: AtomicU32,
    pub sys_ram_private_mb_x10: AtomicU32,
    pub sys_thread_count: AtomicU32,
}

impl PipelineCounters {
    pub fn reset_stream_counters(&self) {
        self.video_packets_received.store(0, Ordering::Relaxed);
        self.video_packets_dropped_backpressure
            .store(0, Ordering::Relaxed);
        self.video_frames_decoded.store(0, Ordering::Relaxed);
        self.video_decoder_errors.store(0, Ordering::Relaxed);
        self.video_hw_fallbacks.store(0, Ordering::Relaxed);
        self.video_frames_dropped_stale.store(0, Ordering::Relaxed);
        self.video_frames_rendered.store(0, Ordering::Relaxed);
        self.video_last_decode_us.store(0, Ordering::Relaxed);
        self.video_last_present_interval_us
            .store(0, Ordering::Relaxed);
        self.video_gl_resets.store(0, Ordering::Relaxed);

        self.pool_allocations.store(0, Ordering::Relaxed);
        self.pool_reuses.store(0, Ordering::Relaxed);

        self.audio_packets_decoded.store(0, Ordering::Relaxed);
        self.audio_decode_errors.store(0, Ordering::Relaxed);
        self.audio_underruns.store(0, Ordering::Relaxed);
        self.audio_overflows.store(0, Ordering::Relaxed);
        self.audio_trimmed_frames.store(0, Ordering::Relaxed);
        self.audio_last_decode_us.store(0, Ordering::Relaxed);
        self.audio_occupancy_pct.store(0, Ordering::Relaxed);
        self.audio_latency_ms_x10.store(0, Ordering::Relaxed);
    }

    pub fn snapshot_totals(&self) -> CounterTotals {
        CounterTotals {
            video_packets_received: self.video_packets_received.load(Ordering::Relaxed),
            video_packets_dropped_backpressure: self
                .video_packets_dropped_backpressure
                .load(Ordering::Relaxed),
            video_frames_decoded: self.video_frames_decoded.load(Ordering::Relaxed),
            video_decoder_errors: self.video_decoder_errors.load(Ordering::Relaxed),
            video_hw_fallbacks: self.video_hw_fallbacks.load(Ordering::Relaxed),
            video_frames_dropped_stale: self.video_frames_dropped_stale.load(Ordering::Relaxed),
            video_frames_rendered: self.video_frames_rendered.load(Ordering::Relaxed),
            video_last_decode_us: self.video_last_decode_us.load(Ordering::Relaxed),
            video_last_present_interval_us: self
                .video_last_present_interval_us
                .load(Ordering::Relaxed),
            video_gl_resets: self.video_gl_resets.load(Ordering::Relaxed),
            pool_allocations: self.pool_allocations.load(Ordering::Relaxed),
            pool_reuses: self.pool_reuses.load(Ordering::Relaxed),
            audio_packets_decoded: self.audio_packets_decoded.load(Ordering::Relaxed),
            audio_decode_errors: self.audio_decode_errors.load(Ordering::Relaxed),
            audio_underruns: self.audio_underruns.load(Ordering::Relaxed),
            audio_overflows: self.audio_overflows.load(Ordering::Relaxed),
            audio_trimmed_frames: self.audio_trimmed_frames.load(Ordering::Relaxed),
            audio_last_decode_us: self.audio_last_decode_us.load(Ordering::Relaxed),
            audio_occupancy_pct: self.audio_occupancy_pct.load(Ordering::Relaxed),
            audio_latency_ms_x10: self.audio_latency_ms_x10.load(Ordering::Relaxed),
            sys_cpu_pct_x10: self.sys_cpu_pct_x10.load(Ordering::Relaxed),
            sys_ram_working_mb_x10: self.sys_ram_working_mb_x10.load(Ordering::Relaxed),
            sys_ram_private_mb_x10: self.sys_ram_private_mb_x10.load(Ordering::Relaxed),
            sys_thread_count: self.sys_thread_count.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CounterTotals {
    pub video_packets_received: u64,
    pub video_packets_dropped_backpressure: u64,
    pub video_frames_decoded: u64,
    pub video_decoder_errors: u64,
    pub video_hw_fallbacks: u64,
    pub video_frames_dropped_stale: u64,
    pub video_frames_rendered: u64,
    pub video_last_decode_us: u64,
    pub video_last_present_interval_us: u64,
    pub video_gl_resets: u64,
    pub pool_allocations: u64,
    pub pool_reuses: u64,
    pub audio_packets_decoded: u64,
    pub audio_decode_errors: u64,
    pub audio_underruns: u64,
    pub audio_overflows: u64,
    pub audio_trimmed_frames: u64,
    pub audio_last_decode_us: u64,
    pub audio_occupancy_pct: u32,
    pub audio_latency_ms_x10: u32,
    pub sys_cpu_pct_x10: u32,
    pub sys_ram_working_mb_x10: u32,
    pub sys_ram_private_mb_x10: u32,
    pub sys_thread_count: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ComputedRates {
    pub received_fps: f32,
    pub decoded_fps: f32,
    pub rendered_fps: f32,
    pub frame_drop_pct: f32,
    pub pool_reuse_pct: f32,
    pub decoder_processing_ms: f32,
    pub present_interval_ms: f32,
    pub audio_decode_ms: f32,
    pub audio_latency_ms: f32,
    pub cpu_percent: f32,
    pub ram_working_mb: f32,
    pub ram_private_mb: f32,
}

/// Derives per-second FPS, drop rate, and pool efficiency without allocating.
#[derive(Debug, Default)]
pub struct RateTracker {
    prev_recv: u64,
    prev_dec: u64,
    prev_ren: u64,
    prev_stale: u64,
}

impl RateTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn compute_step(&mut self, totals: &CounterTotals, elapsed_secs: f32) -> ComputedRates {
        let secs = elapsed_secs.max(0.05);
        let d_recv = totals.video_packets_received.saturating_sub(self.prev_recv);
        let d_dec = totals.video_frames_decoded.saturating_sub(self.prev_dec);
        let d_ren = totals.video_frames_rendered.saturating_sub(self.prev_ren);
        let d_stale = totals
            .video_frames_dropped_stale
            .saturating_sub(self.prev_stale);

        self.prev_recv = totals.video_packets_received;
        self.prev_dec = totals.video_frames_decoded;
        self.prev_ren = totals.video_frames_rendered;
        self.prev_stale = totals.video_frames_dropped_stale;

        let total_pool = totals.pool_allocations + totals.pool_reuses;
        let pool_reuse_pct = if total_pool > 0 {
            (totals.pool_reuses as f32 / total_pool as f32) * 100.0
        } else {
            100.0
        };

        let frame_drop_pct = if d_dec > 0 {
            ((d_stale as f32 / d_dec as f32) * 100.0).clamp(0.0, 100.0)
        } else if totals.video_frames_decoded > 0 {
            ((totals.video_frames_dropped_stale as f32 / totals.video_frames_decoded as f32)
                * 100.0)
                .clamp(0.0, 100.0)
        } else {
            0.0
        };

        ComputedRates {
            received_fps: d_recv as f32 / secs,
            decoded_fps: d_dec as f32 / secs,
            rendered_fps: d_ren as f32 / secs,
            frame_drop_pct,
            pool_reuse_pct,
            decoder_processing_ms: totals.video_last_decode_us as f32 / 1000.0,
            present_interval_ms: totals.video_last_present_interval_us as f32 / 1000.0,
            audio_decode_ms: totals.audio_last_decode_us as f32 / 1000.0,
            audio_latency_ms: totals.audio_latency_ms_x10 as f32 / 10.0,
            cpu_percent: totals.sys_cpu_pct_x10 as f32 / 10.0,
            ram_working_mb: totals.sys_ram_working_mb_x10 as f32 / 10.0,
            ram_private_mb: totals.sys_ram_private_mb_x10 as f32 / 10.0,
        }
    }
}

pub struct ProcessTelemetrySampler {
    prev_cpu_100ns: Option<u64>,
    prev_at: Instant,
}

impl Default for ProcessTelemetrySampler {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessTelemetrySampler {
    pub fn new() -> Self {
        Self {
            prev_cpu_100ns: None,
            prev_at: Instant::now(),
        }
    }

    pub fn sample_into(&mut self, counters: &PipelineCounters) {
        let mut raw = RmProcessMetrics::default();
        // SAFETY: `raw` is a properly aligned stack-allocated C-repr struct passed mutably.
        let ok = unsafe { rm_query_process_metrics(&mut raw as *mut RmProcessMetrics) };
        if ok == 0 {
            return;
        }

        let ws_mb_x10 = ((raw.working_set_bytes as f64 / (1024.0 * 1024.0)) * 10.0)
            .round()
            .clamp(0.0, u32::MAX as f64) as u32;
        let priv_mb_x10 = ((raw.private_bytes as f64 / (1024.0 * 1024.0)) * 10.0)
            .round()
            .clamp(0.0, u32::MAX as f64) as u32;

        counters
            .sys_ram_working_mb_x10
            .store(ws_mb_x10, Ordering::Relaxed);
        counters
            .sys_ram_private_mb_x10
            .store(priv_mb_x10, Ordering::Relaxed);
        counters
            .sys_thread_count
            .store(raw.thread_count, Ordering::Relaxed);

        let now = Instant::now();
        let cpu_100ns = raw.cpu_kernel_100ns.saturating_add(raw.cpu_user_100ns);
        if let Some(prev_cpu) = self.prev_cpu_100ns {
            let wall_100ns = now.duration_since(self.prev_at).as_nanos() as f64 / 100.0;
            let cores = raw.cpu_cores.max(1) as f64;
            if wall_100ns > 1_000.0 {
                let d_cpu = cpu_100ns.saturating_sub(prev_cpu) as f64;
                let pct = ((d_cpu / (wall_100ns * cores)) * 100.0).clamp(0.0, 100.0);
                counters
                    .sys_cpu_pct_x10
                    .store((pct * 10.0).round() as u32, Ordering::Relaxed);
            }
        }
        self.prev_cpu_100ns = Some(cpu_100ns);
        self.prev_at = now;
    }
}

/// Sanitized offline benchmark snapshot containing zero device serials or user credentials.
#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkSnapshot {
    pub app_version: String,
    pub captured_unix_s: u64,
    pub transport_mode: String,
    pub multi_link_active: bool,
    pub video_codec: String,
    pub decoder_backend: String,
    pub resolution: String,
    pub target_fps: u32,
    pub totals: CounterTotals,
    pub rates: ComputedRates,
}

pub fn export_benchmark_snapshot(snapshot: &BenchmarkSnapshot) -> std::io::Result<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("AchlysSync")
        .join("benchmarks");
    std::fs::create_dir_all(&base)?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let file_path = base.join(format!("benchmark-{ts}.json"));
    let json = serde_json::to_string_pretty(snapshot)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(&file_path, json)?;
    Ok(file_path)
}
