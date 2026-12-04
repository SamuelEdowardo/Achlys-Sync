use crate::mirror::video::VideoEvent;
use crate::state::{AppError, AppResult, HwDecodeMode};
use egui::{Color32, ColorImage};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;
use tracing::{info, warn};

#[repr(C)]
struct RmVideoDecoder {
    _private: [u8; 0],
}

type AllocCallback = extern "C" fn(
    user_ctx: *mut c_void,
    width: c_int,
    height: c_int,
    hw_active: c_int,
    out_ptr: *mut *mut u8,
    out_stride: *mut c_int,
) -> c_int;

type CommitCallback =
    extern "C" fn(user_ctx: *mut c_void, width: c_int, height: c_int, hw_active: c_int);

extern "C" {
    fn rm_ffmpeg_init(err_buf: *mut c_char, err_len: c_int) -> c_int;
    fn rm_video_decoder_create(
        prefer_hw: c_int,
        err_buf: *mut c_char,
        err_len: c_int,
    ) -> *mut RmVideoDecoder;
    fn rm_video_decoder_hw_type(dec: *const RmVideoDecoder) -> c_int;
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
    let rc = unsafe { rm_ffmpeg_init(err_buf.as_mut_ptr(), err_buf.len() as c_int) };
    if rc != 0 {
        return Err(AppError::DecoderError(c_err_to_string(&err_buf)));
    }
    Ok(())
}

pub struct DecodedFrame {
    pub image: ColorImage,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub decode_latency_ms: f32,
    pub backend_label: &'static str,
}

/// Single-slot latest-frame exchange with buffer recycling.
/// Older unrendered frames are dropped immediately and their pixel allocation is reused.
pub struct LatestFrameSlot {
    inner: Mutex<LatestSlotInner>,
}

struct LatestSlotInner {
    ready: Option<DecodedFrame>,
    spare: Option<ColorImage>,
    next_seq: u64,
}

impl LatestFrameSlot {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(LatestSlotInner {
                ready: None,
                spare: None,
                next_seq: 1,
            }),
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.ready = None;
        }
    }

    pub fn take_spare_or_alloc(&self, width: usize, height: usize) -> ColorImage {
        let img = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.spare.take()
        };
        match img {
            Some(existing) if existing.resolution() == [width, height] => existing,
            _ => ColorImage::filled([width, height], Color32::BLACK),
        }
    }

    pub fn publish(
        &self,
        image: ColorImage,
        width: u32,
        height: u32,
        decode_latency_ms: f32,
        backend_label: &'static str,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = guard.next_seq;
        guard.next_seq += 1;

        // If the renderer has not consumed the previous frame yet, drop it and recycle its buffer.
        if let Some(dropped) = guard.ready.take() {
            guard.spare = Some(dropped.image);
        }
        guard.ready = Some(DecodedFrame {
            image,
            width,
            height,
            seq,
            decode_latency_ms,
            backend_label,
        });
    }

    /// Pops the latest frame if its sequence exceeds `last_seq`, returning the previous buffer for reuse.
    pub fn take_if_newer(
        &self,
        last_seq: u64,
        recycle: Option<ColorImage>,
    ) -> Option<DecodedFrame> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = recycle {
            guard.spare = Some(buf);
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
    egui_ctx: egui::Context,
    staging: Option<ColorImage>,
    packet_recv_at: Instant,
    hw_type: c_int,
    on_frame_metrics: Box<dyn FnMut(u32, u32, f32, &'static str)>,
}

extern "C" fn on_alloc_frame(
    user_ctx: *mut c_void,
    width: c_int,
    height: c_int,
    _hw_active: c_int,
    out_ptr: *mut *mut u8,
    out_stride: *mut c_int,
) -> c_int {
    if user_ctx.is_null() || width <= 0 || height <= 0 {
        return -1;
    }
    let state = unsafe { &mut *(user_ctx as *mut BridgeCallbackState) };
    let w = width as usize;
    let h = height as usize;

    let mut img = match state.staging.take() {
        Some(existing) if existing.resolution() == [w, h] => existing,
        _ => state.slot.take_spare_or_alloc(w, h),
    };

    // SAFETY: `Color32` is #[repr(C)] over `[u8; 4]`, so `pixels_mut` is contiguous RGBA bytes.
    unsafe {
        *out_ptr = img.pixels_mut().as_mut_ptr() as *mut u8;
        *out_stride = (w * 4) as c_int;
    }
    state.staging = Some(img);
    0
}

extern "C" fn on_commit_frame(
    user_ctx: *mut c_void,
    width: c_int,
    height: c_int,
    hw_active: c_int,
) {
    if user_ctx.is_null() {
        return;
    }
    let state = unsafe { &mut *(user_ctx as *mut BridgeCallbackState) };
    let Some(img) = state.staging.take() else {
        return;
    };
    let latency_ms = state.packet_recv_at.elapsed().as_secs_f32() * 1000.0;
    let backend = match (hw_active != 0, state.hw_type) {
        (true, 7) => "Hardware (D3D11VA)",
        (true, 4) => "Hardware (DXVA2)",
        (true, _) => "Hardware",
        (false, _) => "Software (FFmpeg)",
    };

    (state.on_frame_metrics)(width as u32, height as u32, latency_ms, backend);
    state
        .slot
        .publish(img, width as u32, height as u32, latency_ms, backend);
    state.egui_ctx.request_repaint();
}

struct FfmpegVideoDecoder {
    ptr: *mut RmVideoDecoder,
}

unsafe impl Send for FfmpegVideoDecoder {}

impl FfmpegVideoDecoder {
    fn new(prefer_hw: bool) -> AppResult<Self> {
        let mut err_buf = [0 as c_char; 256];
        let ptr = unsafe {
            rm_video_decoder_create(
                if prefer_hw { 1 } else { 0 },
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
        unsafe { rm_video_decoder_hw_type(self.ptr) }
    }

    fn decode(&mut self, data: &[u8], state: &mut BridgeCallbackState) -> AppResult<()> {
        let mut err_buf = [0 as c_char; 256];
        let rc = unsafe {
            rm_video_decoder_decode(
                self.ptr,
                data.as_ptr(),
                data.len() as c_int,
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
        egui_ctx: egui::Context,
        hw_mode: HwDecodeMode,
        mut on_metrics: impl FnMut(u32, u32, f32, f32, &'static str) + Send + 'static,
    ) -> AppResult<()> {
        let prefer_hw = hw_mode == HwDecodeMode::Automatic;
        let mut decoder = FfmpegVideoDecoder::new(prefer_hw)?;
        info!("H.264 decoder initialized (hw_type={})", decoder.hw_type());

        let mut fps_window_start = Instant::now();
        let mut fps_frames = 0u32;
        let mut current_fps = 0.0f32;

        let mut cb_state = BridgeCallbackState {
            slot,
            egui_ctx,
            staging: None,
            packet_recv_at: Instant::now(),
            hw_type: decoder.hw_type(),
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
                VideoEvent::SessionChanged(meta) => {
                    info!(
                        "Decoder observed stream session change: {}x{}",
                        meta.width, meta.height
                    );
                }
                VideoEvent::Packet(pkt) => {
                    // Drain stale backlog only if the queue backed up to a keyframe.
                    cb_state.packet_recv_at = pkt.recv_at;
                    if let Err(err) = decoder.decode(&pkt.data, &mut cb_state) {
                        warn!("H.264 packet decode warning: {}", err);
                    }
                }
            }
        }

        Ok(())
    }
}

fn c_err_to_string(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}
