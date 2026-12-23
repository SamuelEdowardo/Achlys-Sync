use crate::mirror::protocol::CODEC_ID_H265;
use crate::mirror::video::{PacketPool, VideoEvent};
use crate::state::metrics::PipelineCounters;
use crate::state::{AppError, AppResult, HwDecodeMode};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;
use tracing::{info, warn};

const MAX_SPARE_FRAMES: usize = 4;
const HW_MIDSTREAM_ERROR_FALLBACK_THRESHOLD: u32 = 12;

const RM_PIX_NV12: c_int = 1;
const RM_PIX_I420: c_int = 2;

#[repr(C)]
struct RmVideoDecoder {
    _private: [u8; 0],
}

type AllocCallback = extern "C" fn(
    user_ctx: *mut c_void,
    width: c_int,
    height: c_int,
    pix_fmt: c_int,
    byte_len: c_int,
    out_ptr: *mut *mut u8,
) -> c_int;

type CommitCallback = extern "C" fn(
    user_ctx: *mut c_void,
    width: c_int,
    height: c_int,
    pix_fmt: c_int,
    hw_active: c_int,
    is_bt709: c_int,
    full_range: c_int,
);

extern "C" {
    fn rm_ffmpeg_init(err_buf: *mut c_char, err_len: c_int) -> c_int;
    fn rm_video_decoder_create(
        is_hevc: c_int,
        prefer_hw: c_int,
        err_buf: *mut c_char,
        err_len: c_int,
    ) -> *mut RmVideoDecoder;
    fn rm_video_decoder_hw_type(dec: *const RmVideoDecoder) -> c_int;
    fn rm_video_decoder_is_hw(dec: *const RmVideoDecoder) -> c_int;
    fn rm_video_decoder_flush(dec: *mut RmVideoDecoder);
    fn rm_video_decoder_decode(
        dec: *mut RmVideoDecoder,
        data: *const u8,
        len: c_int,
        alloc_cb: AllocCallback,
        commit_cb: CommitCallback,
        user_ctx: *mut c_void,
        err_buf: *mut c_char,
        err_len: c_int,
    ) -> c_int;
    fn rm_video_decoder_destroy(dec: *mut RmVideoDecoder);
}

/// Checks that the bundled FFmpeg runtime DLLs load cleanly without blocking GUI startup.
pub fn verify_ffmpeg_runtime() -> AppResult<()> {
    let mut err_buf = [0 as c_char; 256];
    // SAFETY: `err_buf` is a fixed stack buffer whose capacity matches `err_len`.
    let rc = unsafe { rm_ffmpeg_init(err_buf.as_mut_ptr(), err_buf.len() as c_int) };
    if rc != 0 {
        return Err(AppError::DecoderError(c_err_to_string(&err_buf)));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelLayout {
    Nv12,
    I420,
    Rgba,
}

impl PixelLayout {
    fn from_ffi(code: c_int) -> Self {
        match code {
            RM_PIX_NV12 => Self::Nv12,
            RM_PIX_I420 => Self::I420,
            _ => Self::Rgba,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::I420 => "I420",
            Self::Rgba => "RGBA",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoFrameBuffer {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub layout: PixelLayout,
    pub is_bt709: bool,
    pub full_range: bool,
}

impl VideoFrameBuffer {
    pub fn expected_byte_len(width: u32, height: u32, layout: PixelLayout) -> usize {
        let w = width as usize;
        let h = height as usize;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let y_bytes = w.saturating_mul(h);
        match layout {
            PixelLayout::Nv12 => y_bytes.saturating_add(cw.saturating_mul(2).saturating_mul(ch)),
            PixelLayout::I420 => y_bytes.saturating_add(cw.saturating_mul(ch).saturating_mul(2)),
            PixelLayout::Rgba => y_bytes.saturating_mul(4),
        }
    }

    pub fn chroma_dims(&self) -> (u32, u32) {
        (self.width.div_ceil(2), self.height.div_ceil(2))
    }

    pub fn y_plane(&self) -> &[u8] {
        let y_len = (self.width as usize).saturating_mul(self.height as usize);
        &self.data[..y_len.min(self.data.len())]
    }

    /// Returns `(u_or_uv_slice, optional_v_slice)` depending on NV12 vs I420 layout.
    pub fn chroma_planes(&self) -> (&[u8], Option<&[u8]>) {
        let y_len = (self.width as usize).saturating_mul(self.height as usize);
        let (cw, ch) = self.chroma_dims();
        let cw = cw as usize;
        let ch = ch as usize;
        match self.layout {
            PixelLayout::Nv12 => {
                let uv_len = cw.saturating_mul(2).saturating_mul(ch);
                let end = y_len.saturating_add(uv_len).min(self.data.len());
                (&self.data[y_len.min(end)..end], None)
            }
            PixelLayout::I420 => {
                let plane_len = cw.saturating_mul(ch);
                let u_end = y_len.saturating_add(plane_len).min(self.data.len());
                let v_end = u_end.saturating_add(plane_len).min(self.data.len());
                (
                    &self.data[y_len.min(u_end)..u_end],
                    Some(&self.data[u_end..v_end]),
                )
            }
            PixelLayout::Rgba => (&[], None),
        }
    }
}

pub struct DecodedFrame {
    pub frame: Arc<VideoFrameBuffer>,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub decode_latency_ms: f32,
    pub backend_label: &'static str,
}

/// Latest-frame exchange with bounded zero-allocation `Vec<u8>` buffer recycling.
/// Older unrendered frames are dropped immediately and GPU-uploaded buffers return for reuse.
pub struct LatestFrameSlot {
    inner: Mutex<LatestSlotInner>,
    counters: Option<Arc<PipelineCounters>>,
}

struct LatestSlotInner {
    ready: Option<DecodedFrame>,
    spares: Vec<Vec<u8>>,
    next_seq: u64,
}

impl LatestFrameSlot {
    pub fn new() -> Self {
        Self::build(None)
    }

    pub fn with_counters(counters: Arc<PipelineCounters>) -> Self {
        Self::build(Some(counters))
    }

    fn build(counters: Option<Arc<PipelineCounters>>) -> Self {
        Self {
            inner: Mutex::new(LatestSlotInner {
                ready: None,
                spares: Vec::with_capacity(MAX_SPARE_FRAMES),
                next_seq: 1,
            }),
            counters,
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.ready = None;
            guard.spares.clear();
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.inner
            .lock()
            .map(|g| g.next_seq.saturating_sub(1))
            .unwrap_or(0)
    }

    pub fn return_spare(&self, buf: Vec<u8>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.spares.len() < MAX_SPARE_FRAMES {
            guard.spares.push(buf);
        }
    }

    pub fn take_spare_or_alloc(&self, byte_len: usize) -> Vec<u8> {
        let reused = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.spares.pop()
        };
        if let Some(ref c) = self.counters {
            if reused.is_some() {
                c.pool_reuses.fetch_add(1, Ordering::Relaxed);
            } else {
                c.pool_allocations.fetch_add(1, Ordering::Relaxed);
            }
        }
        match reused {
            Some(mut buf) => {
                buf.resize(byte_len, 0);
                buf
            }
            None => vec![0u8; byte_len],
        }
    }

    pub fn publish(
        &self,
        frame: VideoFrameBuffer,
        decode_latency_ms: f32,
        backend_label: &'static str,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = guard.next_seq;
        guard.next_seq += 1;

        if let Some(dropped) = guard.ready.take() {
            if let Some(ref c) = self.counters {
                c.video_frames_dropped_stale.fetch_add(1, Ordering::Relaxed);
            }
            if let Ok(unwrapped) = Arc::try_unwrap(dropped.frame) {
                if guard.spares.len() < MAX_SPARE_FRAMES {
                    guard.spares.push(unwrapped.data);
                }
            }
        }
        let width = frame.width;
        let height = frame.height;
        guard.ready = Some(DecodedFrame {
            frame: Arc::new(frame),
            width,
            height,
            seq,
            decode_latency_ms,
            backend_label,
        });
    }

    /// Pops the latest frame if its sequence exceeds `last_seq`, returning finished buffers for reuse.
    pub fn take_if_newer(&self, last_seq: u64, recycle: Option<Vec<u8>>) -> Option<DecodedFrame> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = recycle {
            if guard.spares.len() < MAX_SPARE_FRAMES {
                guard.spares.push(buf);
            }
        }
        if let Some(ref ready) = guard.ready {
            if ready.seq > last_seq {
                return guard.ready.take();
            }
        }
        None
    }
}

impl Default for LatestFrameSlot {
    fn default() -> Self {
        Self::new()
    }
}

struct BridgeCallbackState {
    slot: Arc<LatestFrameSlot>,
    counters: Arc<PipelineCounters>,
    egui_ctx: egui::Context,
    staging: Option<Vec<u8>>,
    packet_recv_at: Instant,
    hw_type: c_int,
    on_frame_metrics: Box<dyn FnMut(u32, u32, f32, &'static str)>,
}

impl Drop for BridgeCallbackState {
    fn drop(&mut self) {
        if let Some(buf) = self.staging.take() {
            self.slot.return_spare(buf);
        }
    }
}

extern "C" fn on_alloc_frame(
    user_ctx: *mut c_void,
    width: c_int,
    height: c_int,
    _pix_fmt: c_int,
    byte_len: c_int,
    out_ptr: *mut *mut u8,
) -> c_int {
    if user_ctx.is_null() || out_ptr.is_null() || width <= 0 || height <= 0 || byte_len <= 0 {
        return -1;
    }
    // SAFETY: `user_ctx` points to live `&mut BridgeCallbackState` for the synchronous call duration.
    let state = unsafe { &mut *(user_ctx as *mut BridgeCallbackState) };
    let need = byte_len as usize;

    let mut buf = match state.staging.take() {
        Some(mut existing) => {
            existing.resize(need, 0);
            existing
        }
        None => state.slot.take_spare_or_alloc(need),
    };

    // SAFETY: `out_ptr` is non-null and valid for a single pointer write; `buf` remains owned in `state.staging`.
    unsafe {
        *out_ptr = buf.as_mut_ptr();
    }
    state.staging = Some(buf);
    0
}

extern "C" fn on_commit_frame(
    user_ctx: *mut c_void,
    width: c_int,
    height: c_int,
    pix_fmt: c_int,
    hw_active: c_int,
    is_bt709: c_int,
    full_range: c_int,
) {
    if user_ctx.is_null() || width <= 0 || height <= 0 {
        return;
    }
    // SAFETY: `user_ctx` points to live `&mut BridgeCallbackState` during synchronous `rm_video_decoder_decode`.
    let state = unsafe { &mut *(user_ctx as *mut BridgeCallbackState) };
    let Some(data) = state.staging.take() else {
        return;
    };
    let layout = PixelLayout::from_ffi(pix_fmt);
    let latency_us = state
        .packet_recv_at
        .elapsed()
        .as_micros()
        .min(u64::MAX as u128) as u64;
    let latency_ms = latency_us as f32 / 1000.0;
    state
        .counters
        .video_frames_decoded
        .fetch_add(1, Ordering::Relaxed);
    state
        .counters
        .video_last_decode_us
        .store(latency_us, Ordering::Relaxed);

    let backend = match (hw_active != 0, state.hw_type) {
        (true, 7) => "Hardware (D3D11VA)",
        (true, 4) => "Hardware (DXVA2)",
        (true, _) => "Hardware",
        (false, _) => "Software (FFmpeg)",
    };

    let w = width as u32;
    let h = height as u32;
    (state.on_frame_metrics)(w, h, latency_ms, backend);
    state.slot.publish(
        VideoFrameBuffer {
            data,
            width: w,
            height: h,
            layout,
            is_bt709: is_bt709 != 0,
            full_range: full_range != 0,
        },
        latency_ms,
        backend,
    );
    state.egui_ctx.request_repaint();
}

struct FfmpegVideoDecoder {
    ptr: *mut RmVideoDecoder,
}

unsafe impl Send for FfmpegVideoDecoder {}

impl FfmpegVideoDecoder {
    fn new(is_hevc: bool, prefer_hw: bool) -> AppResult<Self> {
        let mut err_buf = [0 as c_char; 256];
        // SAFETY: `err_buf` lives for the entire FFI call and matches `err_len`.
        let ptr = unsafe {
            rm_video_decoder_create(
                i32::from(is_hevc),
                i32::from(prefer_hw),
                err_buf.as_mut_ptr(),
                err_buf.len() as c_int,
            )
        };
        if ptr.is_null() {
            return Err(AppError::DecoderError(c_err_to_string(&err_buf)));
        }
        Ok(Self { ptr })
    }

    fn hw_type(&self) -> c_int {
        // SAFETY: `self.ptr` is non-null until `Drop`.
        unsafe { rm_video_decoder_hw_type(self.ptr) }
    }

    fn is_hw(&self) -> bool {
        // SAFETY: `self.ptr` is non-null until `Drop`.
        unsafe { rm_video_decoder_is_hw(self.ptr) != 0 }
    }

    fn flush(&mut self) {
        // SAFETY: `self.ptr` is non-null and exclusively borrowed via `&mut self`.
        unsafe { rm_video_decoder_flush(self.ptr) };
    }

    fn decode(&mut self, data: &[u8], state: &mut BridgeCallbackState) -> AppResult<()> {
        let pkt_len = c_int::try_from(data.len()).map_err(|_| {
            AppError::DecoderError("Encoded video packet exceeds c_int bounds".into())
        })?;
        let mut err_buf = [0 as c_char; 256];
        // SAFETY: `self.ptr` is valid, `data` is readable for `pkt_len` bytes, and `state` outlives the call.
        let rc = unsafe {
            rm_video_decoder_decode(
                self.ptr,
                data.as_ptr(),
                pkt_len,
                on_alloc_frame,
                on_commit_frame,
                state as *mut BridgeCallbackState as *mut c_void,
                err_buf.as_mut_ptr(),
                err_buf.len() as c_int,
            )
        };
        if rc < 0 {
            return Err(AppError::DecoderError(c_err_to_string(&err_buf)));
        }
        state.hw_type = self.hw_type();
        Ok(())
    }
}

impl Drop for FfmpegVideoDecoder {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by `rm_video_decoder_create` and is destroyed once.
            unsafe { rm_video_decoder_destroy(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

pub struct VideoDecoderRunner;

impl VideoDecoderRunner {
    pub fn run_blocking(
        mut rx: mpsc::Receiver<VideoEvent>,
        slot: Arc<LatestFrameSlot>,
        pool: Arc<PacketPool>,
        counters: Arc<PipelineCounters>,
        egui_ctx: egui::Context,
        hw_mode: HwDecodeMode,
        mut on_metrics: impl FnMut(u32, u32, f32, f32, &'static str) + Send + 'static,
    ) -> AppResult<()> {
        let mut prefer_hw = hw_mode == HwDecodeMode::Automatic;
        let mut is_hevc = false;
        let mut decoder: Option<FfmpegVideoDecoder> = None;
        let mut consecutive_decode_errors: u32 = 0;

        let mut fps_window_start = Instant::now();
        let mut fps_frames = 0u32;
        let mut current_fps = 0.0f32;

        let mut cb_state = BridgeCallbackState {
            slot,
            counters: Arc::clone(&counters),
            egui_ctx,
            staging: None,
            packet_recv_at: Instant::now(),
            hw_type: 0,
            on_frame_metrics: Box::new(move |w, h, latency_ms, backend| {
                fps_frames += 1;
                let elapsed = fps_window_start.elapsed().as_secs_f32();
                if elapsed >= 0.5 {
                    current_fps = fps_frames as f32 / elapsed;
                    fps_frames = 0;
                    fps_window_start = Instant::now();
                }
                on_metrics(w, h, current_fps, latency_ms, backend);
            }),
        };

        while let Some(event) = rx.blocking_recv() {
            match event {
                VideoEvent::Codec(codec_id) => {
                    is_hevc = codec_id == CODEC_ID_H265;
                    let dec = FfmpegVideoDecoder::new(is_hevc, prefer_hw)?;
                    cb_state.hw_type = dec.hw_type();
                    info!(
                        "{} decoder initialized (hw_type={})",
                        if is_hevc { "H.265" } else { "H.264" },
                        cb_state.hw_type
                    );
                    decoder = Some(dec);
                    consecutive_decode_errors = 0;
                }
                VideoEvent::SessionChanged(meta) => {
                    info!(
                        "Decoder observed stream session change: {}x{}",
                        meta.width, meta.height
                    );
                    if let Some(ref mut dec) = decoder {
                        dec.flush();
                    }
                }
                VideoEvent::FlushDecoder => {
                    if let Some(ref mut dec) = decoder {
                        dec.flush();
                    }
                }
                VideoEvent::Packet(pkt) => {
                    if decoder.is_none() {
                        let dec = FfmpegVideoDecoder::new(is_hevc, prefer_hw)?;
                        cb_state.hw_type = dec.hw_type();
                        decoder = Some(dec);
                    }
                    cb_state.packet_recv_at = pkt.recv_at;
                    if let Some(ref mut dec) = decoder {
                        match dec.decode(&pkt.data, &mut cb_state) {
                            Ok(()) => {
                                consecutive_decode_errors = 0;
                            }
                            Err(err) => {
                                counters
                                    .video_decoder_errors
                                    .fetch_add(1, Ordering::Relaxed);
                                consecutive_decode_errors =
                                    consecutive_decode_errors.saturating_add(1);
                                warn!("Video packet decode warning: {}", err);

                                if dec.is_hw()
                                    && consecutive_decode_errors
                                        >= HW_MIDSTREAM_ERROR_FALLBACK_THRESHOLD
                                {
                                    warn!("Repeated hardware decoder failures; switching cleanly to software decoder");
                                    prefer_hw = false;
                                    let sw_dec = FfmpegVideoDecoder::new(is_hevc, false)?;
                                    cb_state.hw_type = sw_dec.hw_type();
                                    decoder = Some(sw_dec);
                                    consecutive_decode_errors = 0;
                                    counters.video_hw_fallbacks.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                    pool.give(pkt.data);
                }
            }
        }

        Ok(())
    }
}

fn c_err_to_string(buf: &[c_char]) -> String {
    // SAFETY: `buf` is populated by C helpers using `snprintf`, guaranteeing NUL termination.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}
