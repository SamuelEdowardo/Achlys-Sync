use crate::mirror::decoder::{LatestFrameSlot, PixelLayout, VideoFrameBuffer};
use crate::state::metrics::PipelineCounters;
use eframe::egui_glow;
use eframe::glow::{self, HasContext as _};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{error, info, warn};

#[rustfmt::skip]
const QUAD_VERTICES_0: [f32; 16] = [
    // pos_x, pos_y, u, v (upright)
    -1.0,  1.0, 0.0, 0.0,
    -1.0, -1.0, 0.0, 1.0,
     1.0,  1.0, 1.0, 0.0,
     1.0, -1.0, 1.0, 1.0,
];

#[rustfmt::skip]
const QUAD_VERTICES_90: [f32; 16] = [
    // 90 deg clockwise
    -1.0,  1.0, 0.0, 1.0,
    -1.0, -1.0, 1.0, 1.0,
     1.0,  1.0, 0.0, 0.0,
     1.0, -1.0, 1.0, 0.0,
];

#[rustfmt::skip]
const QUAD_VERTICES_180: [f32; 16] = [
    // 180 deg
    -1.0,  1.0, 1.0, 1.0,
    -1.0, -1.0, 1.0, 0.0,
     1.0,  1.0, 0.0, 1.0,
     1.0, -1.0, 0.0, 0.0,
];

#[rustfmt::skip]
const QUAD_VERTICES_270: [f32; 16] = [
    // 270 deg clockwise (90 deg counter-clockwise)
    -1.0,  1.0, 1.0, 0.0,
    -1.0, -1.0, 0.0, 0.0,
     1.0,  1.0, 1.0, 1.0,
     1.0, -1.0, 0.0, 1.0,
];

fn normalize_rotation_deg(deg: u16) -> u16 {
    match deg % 360 {
        90 => 90,
        180 => 180,
        270 => 270,
        _ => 0,
    }
}

fn quad_vertices_for_rotation(deg: u16) -> &'static [f32; 16] {
    match normalize_rotation_deg(deg) {
        90 => &QUAD_VERTICES_90,
        180 => &QUAD_VERTICES_180,
        270 => &QUAD_VERTICES_270,
        _ => &QUAD_VERTICES_0,
    }
}

const VERT_140: &str = r#"#version 140
in vec2 a_pos;
in vec2 a_uv;
out vec2 v_uv;
void main() {
    gl_Position = vec4(a_pos, 0.0, 1.0);
    v_uv = a_uv;
}
"#;

const FRAG_140: &str = r#"#version 140
uniform sampler2D u_tex_y;
uniform sampler2D u_tex_uv;
uniform sampler2D u_tex_v;
uniform int u_mode;
uniform int u_bt709;
uniform int u_full_range;
in vec2 v_uv;
out vec4 frag_color;

void main() {
    float y_raw = texture(u_tex_y, v_uv).r;
    float u_raw;
    float v_raw;
    if (u_mode == 1) {
        vec2 uv = texture(u_tex_uv, v_uv).rg;
        u_raw = uv.r;
        v_raw = uv.g;
    } else {
        u_raw = texture(u_tex_uv, v_uv).r;
        v_raw = texture(u_tex_v, v_uv).r;
    }

    float y = u_full_range != 0 ? y_raw : (y_raw - 0.0627451) * 1.16438356;
    float u = u_full_range != 0 ? (u_raw - 0.5) : (u_raw - 0.5019608) * 1.13839286;
    float v = u_full_range != 0 ? (v_raw - 0.5) : (v_raw - 0.5019608) * 1.13839286;

    vec3 rgb;
    if (u_bt709 != 0) {
        rgb.r = y + 1.5748 * v;
        rgb.g = y - 0.187324 * u - 0.468124 * v;
        rgb.b = y + 1.8556 * u;
    } else {
        rgb.r = y + 1.402 * v;
        rgb.g = y - 0.344136 * u - 0.714136 * v;
        rgb.b = y + 1.772 * u;
    }
    frag_color = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
"#;

const VERT_120: &str = r#"#version 120
attribute vec2 a_pos;
attribute vec2 a_uv;
varying vec2 v_uv;
void main() {
    gl_Position = vec4(a_pos, 0.0, 1.0);
    v_uv = a_uv;
}
"#;

const FRAG_120: &str = r#"#version 120
uniform sampler2D u_tex_y;
uniform sampler2D u_tex_uv;
uniform sampler2D u_tex_v;
uniform int u_mode;
uniform int u_bt709;
uniform int u_full_range;
varying vec2 v_uv;

void main() {
    float y_raw = texture2D(u_tex_y, v_uv).r;
    float u_raw;
    float v_raw;
    if (u_mode == 1) {
        vec4 uv = texture2D(u_tex_uv, v_uv);
        u_raw = uv.r;
        v_raw = uv.a;
    } else {
        u_raw = texture2D(u_tex_uv, v_uv).r;
        v_raw = texture2D(u_tex_v, v_uv).r;
    }

    float y = u_full_range != 0 ? y_raw : (y_raw - 0.0627451) * 1.16438356;
    float u = u_full_range != 0 ? (u_raw - 0.5) : (u_raw - 0.5019608) * 1.13839286;
    float v = u_full_range != 0 ? (v_raw - 0.5) : (v_raw - 0.5019608) * 1.13839286;

    vec3 rgb;
    if (u_bt709 != 0) {
        rgb.r = y + 1.5748 * v;
        rgb.g = y - 0.187324 * u - 0.468124 * v;
        rgb.b = y + 1.8556 * u;
    } else {
        rgb.r = y + 1.402 * v;
        rgb.g = y - 0.344136 * u - 0.714136 * v;
        rgb.b = y + 1.772 * u;
    }
    gl_FragColor = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
"#;

struct GlResources {
    program: glow::Program,
    vao: Option<glow::VertexArray>,
    vbo: glow::Buffer,
    tex_y: glow::Texture,
    tex_u_or_uv: glow::Texture,
    tex_v: glow::Texture,
    u_tex_y: Option<glow::UniformLocation>,
    u_tex_uv: Option<glow::UniformLocation>,
    u_tex_v: Option<glow::UniformLocation>,
    u_mode: Option<glow::UniformLocation>,
    u_bt709: Option<glow::UniformLocation>,
    u_full_range: Option<glow::UniformLocation>,
    attr_pos: u32,
    attr_uv: u32,
    use_r8_rg8: bool,
    uploaded_rot: u16,
    alloc_w: u32,
    alloc_h: u32,
    alloc_layout: Option<PixelLayout>,
    last_is_bt709: bool,
    last_full_range: bool,
}

impl GlResources {
    unsafe fn create(gl: &glow::Context) -> Result<Self, String> {
        let glsl_ver = gl.get_parameter_string(glow::SHADING_LANGUAGE_VERSION);
        let use_140 = supports_glsl_140(&glsl_ver);
        let (vert_src, frag_src) = if use_140 {
            (VERT_140, FRAG_140)
        } else {
            (VERT_120, FRAG_120)
        };

        let vs = compile_gl_shader(gl, glow::VERTEX_SHADER, vert_src)?;
        let fs = match compile_gl_shader(gl, glow::FRAGMENT_SHADER, frag_src) {
            Ok(s) => s,
            Err(e) => {
                gl.delete_shader(vs);
                return Err(e);
            }
        };

        let program = gl
            .create_program()
            .map_err(|e| format!("create_program: {e}"))?;
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(format!("YUV shader link failed: {log}"));
        }

        let attr_pos = gl.get_attrib_location(program, "a_pos").unwrap_or(0);
        let attr_uv = gl.get_attrib_location(program, "a_uv").unwrap_or(1);

        let vao = gl.create_vertex_array().ok();
        let vbo = gl
            .create_buffer()
            .map_err(|e| format!("create_buffer: {e}"))?;

        if let Some(v) = vao {
            gl.bind_vertex_array(Some(v));
        }
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        let vert_bytes = std::slice::from_raw_parts(
            QUAD_VERTICES_0.as_ptr() as *const u8,
            std::mem::size_of_val(&QUAD_VERTICES_0),
        );
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vert_bytes, glow::STATIC_DRAW);

        let stride = (4 * std::mem::size_of::<f32>()) as i32;
        gl.enable_vertex_attrib_array(attr_pos);
        gl.vertex_attrib_pointer_f32(attr_pos, 2, glow::FLOAT, false, stride, 0);
        gl.enable_vertex_attrib_array(attr_uv);
        gl.vertex_attrib_pointer_f32(
            attr_uv,
            2,
            glow::FLOAT,
            false,
            stride,
            (2 * std::mem::size_of::<f32>()) as i32,
        );
        if vao.is_some() {
            gl.bind_vertex_array(None);
        }
        gl.bind_buffer(glow::ARRAY_BUFFER, None);

        let tex_y = create_video_texture(gl)?;
        let tex_u_or_uv = create_video_texture(gl)?;
        let tex_v = create_video_texture(gl)?;

        let u_tex_y = gl.get_uniform_location(program, "u_tex_y");
        let u_tex_uv = gl.get_uniform_location(program, "u_tex_uv");
        let u_tex_v = gl.get_uniform_location(program, "u_tex_v");
        let u_mode = gl.get_uniform_location(program, "u_mode");
        let u_bt709 = gl.get_uniform_location(program, "u_bt709");
        let u_full_range = gl.get_uniform_location(program, "u_full_range");

        info!(
            "Initialized OpenGL YUV/NV12 shader renderer (GLSL='{}', core_r8={})",
            glsl_ver, use_140
        );

        Ok(Self {
            program,
            vao,
            vbo,
            tex_y,
            tex_u_or_uv,
            tex_v,
            u_tex_y,
            u_tex_uv,
            u_tex_v,
            u_mode,
            u_bt709,
            u_full_range,
            attr_pos,
            attr_uv,
            use_r8_rg8: use_140,
            uploaded_rot: 0,
            alloc_w: 0,
            alloc_h: 0,
            alloc_layout: None,
            last_is_bt709: false,
            last_full_range: false,
        })
    }

    unsafe fn upload_frame(&mut self, gl: &glow::Context, frame: &VideoFrameBuffer) {
        if frame.width == 0 || frame.height == 0 || frame.layout == PixelLayout::Rgba {
            return;
        }
        let w = frame.width;
        let h = frame.height;
        let (cw, ch) = frame.chroma_dims();
        let realloc =
            self.alloc_w != w || self.alloc_h != h || self.alloc_layout != Some(frame.layout);

        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);

        let (single_internal, single_fmt) = if self.use_r8_rg8 {
            (glow::R8 as i32, glow::RED)
        } else {
            (glow::LUMINANCE as i32, glow::LUMINANCE)
        };
        let (dual_internal, dual_fmt) = if self.use_r8_rg8 {
            (glow::RG8 as i32, glow::RG)
        } else {
            (glow::LUMINANCE_ALPHA as i32, glow::LUMINANCE_ALPHA)
        };

        let y_bytes = frame.y_plane();
        upload_plane_2d(
            gl,
            PlaneUpload {
                tex: self.tex_y,
                width: w as i32,
                height: h as i32,
                internal_format: single_internal,
                format: single_fmt,
                bytes: y_bytes,
                realloc,
            },
        );

        let (c0, c1_opt) = frame.chroma_planes();
        match frame.layout {
            PixelLayout::Nv12 => {
                upload_plane_2d(
                    gl,
                    PlaneUpload {
                        tex: self.tex_u_or_uv,
                        width: cw as i32,
                        height: ch as i32,
                        internal_format: dual_internal,
                        format: dual_fmt,
                        bytes: c0,
                        realloc,
                    },
                );
            }
            PixelLayout::I420 => {
                upload_plane_2d(
                    gl,
                    PlaneUpload {
                        tex: self.tex_u_or_uv,
                        width: cw as i32,
                        height: ch as i32,
                        internal_format: single_internal,
                        format: single_fmt,
                        bytes: c0,
                        realloc,
                    },
                );
                if let Some(v_bytes) = c1_opt {
                    upload_plane_2d(
                        gl,
                        PlaneUpload {
                            tex: self.tex_v,
                            width: cw as i32,
                            height: ch as i32,
                            internal_format: single_internal,
                            format: single_fmt,
                            bytes: v_bytes,
                            realloc,
                        },
                    );
                }
            }
            PixelLayout::Rgba => {}
        }

        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);

        self.alloc_w = w;
        self.alloc_h = h;
        self.alloc_layout = Some(frame.layout);
        self.last_is_bt709 = frame.is_bt709;
        self.last_full_range = frame.full_range;
    }

    unsafe fn draw(&mut self, gl: &glow::Context, rotation_deg: u16) {
        let Some(layout) = self.alloc_layout else {
            return;
        };
        let norm_rot = normalize_rotation_deg(rotation_deg);
        if self.uploaded_rot != norm_rot {
            let verts = quad_vertices_for_rotation(norm_rot);
            let vert_bytes = std::slice::from_raw_parts(
                verts.as_ptr() as *const u8,
                std::mem::size_of_val(verts),
            );
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vert_bytes, glow::STATIC_DRAW);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            self.uploaded_rot = norm_rot;
        }
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::CULL_FACE);
        gl.disable(glow::BLEND);

        gl.use_program(Some(self.program));

        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_y));
        gl.uniform_1_i32(self.u_tex_y.as_ref(), 0);

        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_u_or_uv));
        gl.uniform_1_i32(self.u_tex_uv.as_ref(), 1);

        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_v));
        gl.uniform_1_i32(self.u_tex_v.as_ref(), 2);

        let mode_val = match layout {
            PixelLayout::Nv12 => 1,
            PixelLayout::I420 => 2,
            PixelLayout::Rgba => 0,
        };
        gl.uniform_1_i32(self.u_mode.as_ref(), mode_val);
        gl.uniform_1_i32(self.u_bt709.as_ref(), i32::from(self.last_is_bt709));
        gl.uniform_1_i32(self.u_full_range.as_ref(), i32::from(self.last_full_range));

        if let Some(vao) = self.vao {
            gl.bind_vertex_array(Some(vao));
        } else {
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            let stride = (4 * std::mem::size_of::<f32>()) as i32;
            gl.enable_vertex_attrib_array(self.attr_pos);
            gl.vertex_attrib_pointer_f32(self.attr_pos, 2, glow::FLOAT, false, stride, 0);
            gl.enable_vertex_attrib_array(self.attr_uv);
            gl.vertex_attrib_pointer_f32(
                self.attr_uv,
                2,
                glow::FLOAT,
                false,
                stride,
                (2 * std::mem::size_of::<f32>()) as i32,
            );
        }

        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

        if self.vao.is_some() {
            gl.bind_vertex_array(None);
        } else {
            gl.disable_vertex_attrib_array(self.attr_pos);
            gl.disable_vertex_attrib_array(self.attr_uv);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.use_program(None);
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        gl.delete_texture(self.tex_y);
        gl.delete_texture(self.tex_u_or_uv);
        gl.delete_texture(self.tex_v);
        gl.delete_buffer(self.vbo);
        if let Some(vao) = self.vao {
            gl.delete_vertex_array(vao);
        }
        gl.delete_program(self.program);
    }
}

struct GlState {
    pending_frame: Option<Arc<VideoFrameBuffer>>,
    retired_frame: Option<Arc<VideoFrameBuffer>>,
    has_frame: bool,
    frame_dims: (u32, u32),
    rotation_deg: u16,
    resources: Option<GlResources>,
    init_failed: bool,
    last_present_at: Option<Instant>,
    consecutive_gl_errors: u32,
}

#[derive(Clone)]
pub struct GlYuvVideoView {
    state: Arc<Mutex<GlState>>,
    counters: Option<Arc<PipelineCounters>>,
}

impl GlYuvVideoView {
    pub fn new() -> Self {
        Self::build(None)
    }

    pub fn with_counters(counters: Arc<PipelineCounters>) -> Self {
        Self::build(Some(counters))
    }

    fn build(counters: Option<Arc<PipelineCounters>>) -> Self {
        Self {
            state: Arc::new(Mutex::new(GlState {
                pending_frame: None,
                retired_frame: None,
                has_frame: false,
                frame_dims: (0, 0),
                rotation_deg: 0,
                resources: None,
                init_failed: false,
                last_present_at: None,
                consecutive_gl_errors: 0,
            })),
            counters,
        }
    }

    pub fn has_frame(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_frame
    }

    pub fn set_rotation_deg(&self, deg: u16) {
        let norm = normalize_rotation_deg(deg);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.rotation_deg = norm;
    }

    /// Returns the active rendered frame dimensions after applying quarter-turn rotation.
    pub fn display_dims(&self) -> (u32, u32) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = guard.frame_dims;
        if guard.rotation_deg == 90 || guard.rotation_deg == 270 {
            (h, w)
        } else {
            (w, h)
        }
    }

    pub fn submit_frame(&self, frame: Arc<VideoFrameBuffer>, slot: &LatestFrameSlot) {
        let (old_pending, old_retired) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.frame_dims = (frame.width, frame.height);
            let old_p = guard.pending_frame.replace(frame);
            let old_r = guard.retired_frame.take();
            guard.has_frame = true;
            (old_p, old_r)
        };
        if let Some(prev) = old_pending {
            if let Some(ref c) = self.counters {
                c.video_frames_dropped_stale.fetch_add(1, Ordering::Relaxed);
            }
            return_buffer_to_slot(prev, slot);
        }
        if let Some(prev) = old_retired {
            return_buffer_to_slot(prev, slot);
        }
    }

    pub fn reclaim_retired(&self, slot: &LatestFrameSlot) {
        let ret = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.retired_frame.take()
        };
        if let Some(prev) = ret {
            return_buffer_to_slot(prev, slot);
        }
    }

    pub fn clear(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_frame = None;
        guard.retired_frame = None;
        guard.has_frame = false;
        guard.frame_dims = (0, 0);
        guard.rotation_deg = 0;
        guard.last_present_at = None;
        guard.consecutive_gl_errors = 0;
    }

    pub fn paint_callback(
        &self,
        rect: egui::Rect,
        slot: Arc<LatestFrameSlot>,
    ) -> egui::PaintCallback {
        let state = Arc::clone(&self.state);
        let counters = self.counters.clone();
        egui::PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
                let gl = painter.gl();
                let mut released: Option<Arc<VideoFrameBuffer>> = None;
                {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.init_failed {
                        return;
                    }
                    if guard.resources.is_none() {
                        match unsafe { GlResources::create(gl) } {
                            Ok(res) => guard.resources = Some(res),
                            Err(err) => {
                                error!("Failed creating OpenGL YUV shader renderer: {}", err);
                                guard.init_failed = true;
                                return;
                            }
                        }
                    }

                    let pending = guard.pending_frame.take();
                    let has_frame = guard.has_frame;
                    let rotation_deg = guard.rotation_deg;
                    let mut frame_uploaded = false;
                    if let Some(ref mut res) = guard.resources {
                        if let Some(ref frame) = pending {
                            // SAFETY: Called synchronously on the active `egui_glow` GL render context.
                            unsafe { res.upload_frame(gl, frame) };
                            released = pending;
                            frame_uploaded = true;
                        }
                        if has_frame {
                            // SAFETY: `res` owns live GL shader/textures created in this context.
                            unsafe { res.draw(gl, rotation_deg) };
                        }
                    }

                    // Recover cleanly from GPU device/driver reset if repeated GL errors occur.
                    let gl_err = unsafe { gl.get_error() };
                    if gl_err != glow::NO_ERROR {
                        guard.consecutive_gl_errors += 1;
                        warn!(
                            "OpenGL error during video render: code={gl_err:#x} (streak={})",
                            guard.consecutive_gl_errors
                        );
                        if guard.consecutive_gl_errors >= 3 {
                            warn!("OpenGL error detected during video render; recreating shader resources");
                            if let Some(old_res) = guard.resources.take() {
                                unsafe { old_res.destroy(gl) };
                            }
                            guard.consecutive_gl_errors = 0;
                            if let Some(ref c) = counters {
                                c.video_gl_resets.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    } else {
                        guard.consecutive_gl_errors = 0;
                        if frame_uploaded {
                            let now = Instant::now();
                            if let Some(prev) = guard.last_present_at {
                                let interval_us =
                                    now.duration_since(prev).as_micros().min(u64::MAX as u128)
                                        as u64;
                                if let Some(ref c) = counters {
                                    c.video_last_present_interval_us
                                        .store(interval_us, Ordering::Relaxed);
                                }
                            }
                            guard.last_present_at = Some(now);
                            if let Some(ref c) = counters {
                                c.video_frames_rendered.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }

                    if let Some(ref rel) = released {
                        if Arc::strong_count(rel) > 1 {
                            guard.retired_frame = Some(Arc::clone(rel));
                        }
                    }
                }
                if let Some(rel) = released {
                    return_buffer_to_slot(rel, &slot);
                }
            })),
        }
    }

    pub fn destroy_gl(&self, gl: Option<&glow::Context>) {
        let res_opt = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending_frame = None;
            guard.retired_frame = None;
            guard.has_frame = false;
            guard.resources.take()
        };
        if let (Some(gl_ctx), Some(res)) = (gl, res_opt) {
            unsafe { res.destroy(gl_ctx) };
        }
    }
}

impl Default for GlYuvVideoView {
    fn default() -> Self {
        Self::new()
    }
}

unsafe fn compile_gl_shader(
    gl: &glow::Context,
    shader_type: u32,
    src: &str,
) -> Result<glow::Shader, String> {
    let shader = gl
        .create_shader(shader_type)
        .map_err(|e| format!("create_shader: {e}"))?;
    gl.shader_source(shader, src);
    gl.compile_shader(shader);
    if !gl.get_shader_compile_status(shader) {
        let log = gl.get_shader_info_log(shader);
        gl.delete_shader(shader);
        return Err(format!("shader compile failed: {log}"));
    }
    Ok(shader)
}

unsafe fn create_video_texture(gl: &glow::Context) -> Result<glow::Texture, String> {
    let tex = gl
        .create_texture()
        .map_err(|e| format!("create_texture: {e}"))?;
    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MIN_FILTER,
        glow::LINEAR as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MAG_FILTER,
        glow::LINEAR as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_WRAP_S,
        glow::CLAMP_TO_EDGE as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_WRAP_T,
        glow::CLAMP_TO_EDGE as i32,
    );
    gl.bind_texture(glow::TEXTURE_2D, None);
    Ok(tex)
}

fn return_buffer_to_slot(frame: Arc<VideoFrameBuffer>, slot: &LatestFrameSlot) {
    if let Ok(raw) = Arc::try_unwrap(frame) {
        slot.return_spare(raw.data);
    }
}

struct PlaneUpload<'a> {
    tex: glow::Texture,
    width: i32,
    height: i32,
    internal_format: i32,
    format: u32,
    bytes: &'a [u8],
    realloc: bool,
}

unsafe fn upload_plane_2d(gl: &glow::Context, plane: PlaneUpload<'_>) {
    if plane.width <= 0 || plane.height <= 0 {
        return;
    }
    let bytes_per_texel = if plane.format == glow::RG || plane.format == glow::LUMINANCE_ALPHA {
        2usize
    } else {
        1usize
    };
    let Some(expected) = (plane.width as usize)
        .checked_mul(plane.height as usize)
        .and_then(|px| px.checked_mul(bytes_per_texel))
    else {
        return;
    };
    if plane.bytes.len() < expected {
        return;
    }
    gl.bind_texture(glow::TEXTURE_2D, Some(plane.tex));
    if plane.realloc {
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            plane.internal_format,
            plane.width,
            plane.height,
            0,
            plane.format,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&plane.bytes[..expected])),
        );
    } else {
        gl.tex_sub_image_2d(
            glow::TEXTURE_2D,
            0,
            0,
            0,
            plane.width,
            plane.height,
            plane.format,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&plane.bytes[..expected])),
        );
    }
}

pub fn supports_glsl_140(glsl_ver: &str) -> bool {
    let Some(idx) = glsl_ver.find(|c: char| c.is_ascii_digit()) else {
        return false;
    };
    if glsl_ver[..idx].contains(" ES ") {
        return false;
    }
    let ver = glsl_ver[idx..]
        .split_once(' ')
        .map_or(&glsl_ver[idx..], |(v, _)| v);
    let mut parts = ver.split('.');
    let maj: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let min: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    maj > 1 || (maj == 1 && min >= 40)
}
