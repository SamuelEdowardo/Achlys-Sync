#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/buffer.h>
#include <libavutil/channel_layout.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/mathematics.h>
#include <libavutil/pixfmt.h>
#include <libavutil/samplefmt.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>

/* Function pointer table loaded dynamically from resources/ffmpeg/. */
typedef struct RmFfmpegApi {
    HMODULE avutil;
    HMODULE swresample;
    HMODULE swscale;
    HMODULE avcodec;
    int initialized;
    char init_error[256];

    const AVCodec *(*avcodec_find_decoder)(enum AVCodecID id);
    const AVCodecHWConfig *(*avcodec_get_hw_config)(const AVCodec *codec, int index);
    AVCodecContext *(*avcodec_alloc_context3)(const AVCodec *codec);
    int (*avcodec_open2)(AVCodecContext *avctx, const AVCodec *codec, AVDictionary **options);
    void (*avcodec_free_context)(AVCodecContext **avctx);
    int (*avcodec_send_packet)(AVCodecContext *avctx, const AVPacket *avpkt);
    int (*avcodec_receive_frame)(AVCodecContext *avctx, AVFrame *frame);
    void (*avcodec_flush_buffers)(AVCodecContext *avctx);

    AVPacket *(*av_packet_alloc)(void);
    void (*av_packet_free)(AVPacket **pkt);
    int (*av_new_packet)(AVPacket *pkt, int size);
    void (*av_packet_unref)(AVPacket *pkt);

    AVFrame *(*av_frame_alloc)(void);
    void (*av_frame_free)(AVFrame **frame);
    void (*av_frame_unref)(AVFrame *frame);
    int (*av_hwdevice_ctx_create)(AVBufferRef **device_ctx, enum AVHWDeviceType type,
                                  const char *device, AVDictionary *opts, int flags);
    int (*av_hwframe_transfer_data)(AVFrame *dst, const AVFrame *src, int flags);
    AVBufferRef *(*av_buffer_ref)(const AVBufferRef *buf);
    void (*av_buffer_unref)(AVBufferRef **buf);
    int (*av_strerror)(int errnum, char *errbuf, size_t errbuf_size);

    struct SwsContext *(*sws_getCachedContext)(
        struct SwsContext *context, int srcW, int srcH, enum AVPixelFormat srcFormat,
        int dstW, int dstH, enum AVPixelFormat dstFormat, int flags,
        SwsFilter *srcFilter, SwsFilter *dstFilter, const double *param);
    int (*sws_scale)(struct SwsContext *c, const uint8_t *const srcSlice[],
                     const int srcStride[], int srcSliceY, int srcSliceH,
                     uint8_t *const dst[], const int dstStride[]);
    void (*sws_freeContext)(struct SwsContext *swsContext);

    int (*swr_alloc_set_opts2)(struct SwrContext **ps,
                               const AVChannelLayout *out_ch_layout, enum AVSampleFormat out_sample_fmt,
                               int out_sample_rate,
                               const AVChannelLayout *in_ch_layout, enum AVSampleFormat in_sample_fmt,
                               int in_sample_rate, int log_offset, void *log_ctx);
    int (*swr_init)(struct SwrContext *s);
    int (*swr_convert)(struct SwrContext *s, uint8_t *const *out, int out_count,
                       const uint8_t *const *in, int in_count);
    void (*swr_free)(struct SwrContext **s);
} RmFfmpegApi;

static RmFfmpegApi g_ff = {0};
static INIT_ONCE g_ff_once = INIT_ONCE_STATIC_INIT;

static void write_err(char *buf, int cap, const char *msg) {
    if (!buf || cap <= 0) {
        return;
    }
    if (!msg) {
        buf[0] = '\0';
        return;
    }
    snprintf(buf, (size_t)cap, "%s", msg);
}

static void format_av_err(int err, char *buf, int cap) {
    char tmp[128] = {0};
    if (g_ff.av_strerror) {
        g_ff.av_strerror(err, tmp, sizeof(tmp));
        snprintf(buf, (size_t)cap, "FFmpeg error %d (%s)", err, tmp);
    } else {
        snprintf(buf, (size_t)cap, "FFmpeg error %d", err);
    }
}

static int file_exists_w(const wchar_t *path) {
    DWORD attr = GetFileAttributesW(path);
    return attr != INVALID_FILE_ATTRIBUTES && !(attr & FILE_ATTRIBUTE_DIRECTORY);
}

static HMODULE load_dll_from_dir(const wchar_t *dir, const wchar_t *dll_name) {
    wchar_t full[MAX_PATH * 2];
    if (dir && dir[0] != L'\0') {
        _snwprintf(full, sizeof(full) / sizeof(full[0]) - 1, L"%s\\%s", dir, dll_name);
        full[sizeof(full) / sizeof(full[0]) - 1] = L'\0';
        if (file_exists_w(full)) {
            return LoadLibraryExW(full, NULL, LOAD_WITH_ALTERED_SEARCH_PATH);
        }
    }
    return LoadLibraryW(dll_name);
}

static int find_ffmpeg_dir(wchar_t *out_dir, size_t cap) {
    wchar_t exe_path[MAX_PATH * 2];
    DWORD n = GetModuleFileNameW(NULL, exe_path, (DWORD)(sizeof(exe_path) / sizeof(exe_path[0])));
    if (n > 0 && n < sizeof(exe_path) / sizeof(exe_path[0])) {
        wchar_t cur[MAX_PATH * 2];
        wcsncpy(cur, exe_path, sizeof(cur) / sizeof(cur[0]) - 1);
        cur[sizeof(cur) / sizeof(cur[0]) - 1] = L'\0';
        /* Walk up from executable directory to support dist/, target/release/, and deep test paths. */
        for (int depth = 0; depth < 12; ++depth) {
            wchar_t *slash = wcsrchr(cur, L'\\');
            if (!slash) {
                break;
            }
            *slash = L'\0';
            wchar_t candidate[MAX_PATH * 2];
            _snwprintf(candidate, sizeof(candidate) / sizeof(candidate[0]) - 1,
                       L"%s\\resources\\ffmpeg\\avcodec-63.dll", cur);
            candidate[sizeof(candidate) / sizeof(candidate[0]) - 1] = L'\0';
            if (file_exists_w(candidate)) {
                _snwprintf(out_dir, cap - 1, L"%s\\resources\\ffmpeg", cur);
                out_dir[cap - 1] = L'\0';
                return 1;
            }
        }
    }
    if (file_exists_w(L"resources\\ffmpeg\\avcodec-63.dll")) {
        DWORD full_len = GetFullPathNameW(L"resources\\ffmpeg", (DWORD)cap, out_dir, NULL);
        if (full_len > 0 && full_len < (DWORD)cap) {
            return 1;
        }
        wcsncpy(out_dir, L"resources\\ffmpeg", cap - 1);
        out_dir[cap - 1] = L'\0';
        return 1;
    }
    out_dir[0] = L'\0';
    return 0;
}

#define LOAD_SYM(mod, name) \
    do { \
        FARPROC sym = GetProcAddress((mod), #name); \
        if (!sym) { \
            snprintf(g_ff.init_error, sizeof(g_ff.init_error), \
                     "Missing FFmpeg symbol: %s", #name); \
            return FALSE; \
        } \
        memcpy(&g_ff.name, &sym, sizeof(sym)); \
    } while (0)

static BOOL CALLBACK init_ffmpeg_once(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once;
    (void)param;
    (void)ctx;

    wchar_t ff_dir[MAX_PATH * 2] = {0};
    int has_dir = find_ffmpeg_dir(ff_dir, sizeof(ff_dir) / sizeof(ff_dir[0]));
    if (has_dir) {
        SetDllDirectoryW(ff_dir);
    }

    g_ff.avutil = load_dll_from_dir(has_dir ? ff_dir : NULL, L"avutil-61.dll");
    if (!g_ff.avutil) {
        snprintf(g_ff.init_error, sizeof(g_ff.init_error),
                 "Failed to load avutil-61.dll (resources/ffmpeg/avutil-61.dll missing or incompatible)");
        if (has_dir) SetDllDirectoryW(NULL);
        return TRUE;
    }

    g_ff.swresample = load_dll_from_dir(has_dir ? ff_dir : NULL, L"swresample-7.dll");
    g_ff.swscale = load_dll_from_dir(has_dir ? ff_dir : NULL, L"swscale-10.dll");
    g_ff.avcodec = load_dll_from_dir(has_dir ? ff_dir : NULL, L"avcodec-63.dll");

    if (has_dir) {
        SetDllDirectoryW(NULL);
    }

    if (!g_ff.swresample || !g_ff.swscale || !g_ff.avcodec) {
        snprintf(g_ff.init_error, sizeof(g_ff.init_error),
                 "Failed to load FFmpeg runtime DLLs from resources/ffmpeg (avcodec-63/swscale-10/swresample-7)");
        return TRUE;
    }

    LOAD_SYM(g_ff.avcodec, avcodec_find_decoder);
    LOAD_SYM(g_ff.avcodec, avcodec_get_hw_config);
    LOAD_SYM(g_ff.avcodec, avcodec_alloc_context3);
    LOAD_SYM(g_ff.avcodec, avcodec_open2);
    LOAD_SYM(g_ff.avcodec, avcodec_free_context);
    LOAD_SYM(g_ff.avcodec, avcodec_send_packet);
    LOAD_SYM(g_ff.avcodec, avcodec_receive_frame);
    LOAD_SYM(g_ff.avcodec, avcodec_flush_buffers);

    LOAD_SYM(g_ff.avcodec, av_packet_alloc);
    LOAD_SYM(g_ff.avcodec, av_packet_free);
    LOAD_SYM(g_ff.avcodec, av_new_packet);
    LOAD_SYM(g_ff.avcodec, av_packet_unref);

    LOAD_SYM(g_ff.avutil, av_frame_alloc);
    LOAD_SYM(g_ff.avutil, av_frame_free);
    LOAD_SYM(g_ff.avutil, av_frame_unref);
    LOAD_SYM(g_ff.avutil, av_hwdevice_ctx_create);
    LOAD_SYM(g_ff.avutil, av_hwframe_transfer_data);
    LOAD_SYM(g_ff.avutil, av_buffer_ref);
    LOAD_SYM(g_ff.avutil, av_buffer_unref);
    LOAD_SYM(g_ff.avutil, av_strerror);

    LOAD_SYM(g_ff.swscale, sws_getCachedContext);
    LOAD_SYM(g_ff.swscale, sws_scale);
    LOAD_SYM(g_ff.swscale, sws_freeContext);

    LOAD_SYM(g_ff.swresample, swr_alloc_set_opts2);
    LOAD_SYM(g_ff.swresample, swr_init);
    LOAD_SYM(g_ff.swresample, swr_convert);
    LOAD_SYM(g_ff.swresample, swr_free);

    g_ff.initialized = 1;
    return TRUE;
}

int rm_ffmpeg_init(char *err_buf, int err_len) {
    InitOnceExecuteOnce(&g_ff_once, init_ffmpeg_once, NULL, NULL);
    if (!g_ff.initialized) {
        write_err(err_buf, err_len,
                  g_ff.init_error[0] ? g_ff.init_error : "FFmpeg runtime failed to initialize");
        return -1;
    }
    return 0;
}

typedef struct RmVideoDecoder {
    const AVCodec *codec;
    AVCodecContext *ctx;
    AVBufferRef *hw_device_ctx;
    AVFrame *hw_frame;
    AVFrame *sw_frame;
    AVPacket *pkt;
    struct SwsContext *sws;
    int hw_active;
    int hw_type;
    int frame_decoded;
} RmVideoDecoder;

#define RM_PIX_RGBA 0
#define RM_PIX_NV12 1
#define RM_PIX_I420 2

typedef int (*RmVideoFrameAllocCb)(void *user_ctx, int width, int height, int pix_fmt,
                                   int byte_len, uint8_t **out_ptr);
typedef void (*RmVideoFrameCommitCb)(void *user_ctx, int width, int height, int pix_fmt,
                                     int hw_active, int is_bt709, int full_range);

static void copy_plane_tight(uint8_t *dst, const uint8_t *src, int src_stride, int row_bytes,
                             int rows) {
    if (src_stride == row_bytes) {
        memcpy(dst, src, (size_t)row_bytes * (size_t)rows);
    } else {
        for (int y = 0; y < rows; y++) {
            memcpy(dst + (size_t)y * (size_t)row_bytes,
                   src + (ptrdiff_t)y * (ptrdiff_t)src_stride,
                   (size_t)row_bytes);
        }
    }
}

static int codec_supports_hw_type(const AVCodec *codec, enum AVHWDeviceType hw_type) {
    for (int i = 0;; ++i) {
        const AVCodecHWConfig *cfg = g_ff.avcodec_get_hw_config(codec, i);
        if (!cfg) {
            return 0;
        }
        if ((cfg->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) && cfg->device_type == hw_type) {
            return 1;
        }
    }
}

static int open_video_context(RmVideoDecoder *dec, int prefer_hw, char *err_buf, int err_len) {
    if (dec->ctx) {
        g_ff.avcodec_free_context(&dec->ctx);
    }
    if (dec->hw_device_ctx) {
        g_ff.av_buffer_unref(&dec->hw_device_ctx);
    }
    dec->hw_active = 0;
    dec->hw_type = AV_HWDEVICE_TYPE_NONE;

    if (prefer_hw) {
        static const enum AVHWDeviceType candidates[] = {
            AV_HWDEVICE_TYPE_D3D11VA,
            AV_HWDEVICE_TYPE_DXVA2,
        };
        for (size_t i = 0; i < sizeof(candidates) / sizeof(candidates[0]); ++i) {
            enum AVHWDeviceType cand = candidates[i];
            if (!codec_supports_hw_type(dec->codec, cand)) {
                continue;
            }
            AVBufferRef *hw_ref = NULL;
            if (g_ff.av_hwdevice_ctx_create(&hw_ref, cand, NULL, NULL, 0) == 0 && hw_ref) {
                AVCodecContext *ctx = g_ff.avcodec_alloc_context3(dec->codec);
                if (!ctx) {
                    g_ff.av_buffer_unref(&hw_ref);
                    write_err(err_buf, err_len, "Out of memory allocating AVCodecContext");
                    return -1;
                }
                ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
                ctx->flags2 |= AV_CODEC_FLAG2_FAST;
                ctx->hwaccel_flags |= AV_HWACCEL_FLAG_ALLOW_PROFILE_MISMATCH;
                ctx->hw_device_ctx = g_ff.av_buffer_ref(hw_ref);
                if (ctx->hw_device_ctx && g_ff.avcodec_open2(ctx, dec->codec, NULL) == 0) {
                    dec->ctx = ctx;
                    dec->hw_device_ctx = hw_ref;
                    dec->hw_active = 1;
                    dec->hw_type = (int)cand;
                    return 0;
                }
                g_ff.avcodec_free_context(&ctx);
                g_ff.av_buffer_unref(&hw_ref);
            }
        }
    }

    AVCodecContext *ctx = g_ff.avcodec_alloc_context3(dec->codec);
    if (!ctx) {
        write_err(err_buf, err_len, "Out of memory allocating software AVCodecContext");
        return -1;
    }
    ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    ctx->flags2 |= AV_CODEC_FLAG2_FAST;
    ctx->thread_type = FF_THREAD_SLICE;
    ctx->thread_count = 4;

    int ret = g_ff.avcodec_open2(ctx, dec->codec, NULL);
    if (ret < 0) {
        format_av_err(ret, err_buf, err_len);
        g_ff.avcodec_free_context(&ctx);
        return -1;
    }
    dec->ctx = ctx;
    dec->hw_active = 0;
    dec->hw_type = AV_HWDEVICE_TYPE_NONE;
    return 0;
}

RmVideoDecoder *rm_video_decoder_create(int is_hevc, int prefer_hw, char *err_buf, int err_len) {
    if (rm_ffmpeg_init(err_buf, err_len) != 0) {
        return NULL;
    }

    enum AVCodecID codec_id = is_hevc ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264;
    const AVCodec *codec = g_ff.avcodec_find_decoder(codec_id);
    if (!codec) {
        write_err(err_buf, err_len,
                  is_hevc ? "HEVC (H.265) decoder not available in FFmpeg build"
                          : "H.264 decoder not available in FFmpeg build");
        return NULL;
    }

    RmVideoDecoder *dec = (RmVideoDecoder *)calloc(1, sizeof(RmVideoDecoder));
    if (!dec) {
        write_err(err_buf, err_len, "Out of memory allocating RmVideoDecoder");
        return NULL;
    }
    dec->codec = codec;
    dec->hw_frame = g_ff.av_frame_alloc();
    dec->sw_frame = g_ff.av_frame_alloc();
    dec->pkt = g_ff.av_packet_alloc();
    if (!dec->hw_frame || !dec->sw_frame || !dec->pkt) {
        write_err(err_buf, err_len, "Out of memory allocating FFmpeg frame/packet");
        if (dec->hw_frame) g_ff.av_frame_free(&dec->hw_frame);
        if (dec->sw_frame) g_ff.av_frame_free(&dec->sw_frame);
        if (dec->pkt) g_ff.av_packet_free(&dec->pkt);
        free(dec);
        return NULL;
    }

    if (open_video_context(dec, prefer_hw, err_buf, err_len) != 0) {
        g_ff.av_frame_free(&dec->hw_frame);
        g_ff.av_frame_free(&dec->sw_frame);
        g_ff.av_packet_free(&dec->pkt);
        free(dec);
        return NULL;
    }

    return dec;
}

int rm_video_decoder_hw_type(const RmVideoDecoder *dec) {
    if (!dec) return 0;
    return dec->hw_type;
}

int rm_video_decoder_decode(RmVideoDecoder *dec, const uint8_t *data, int len,
                            RmVideoFrameAllocCb alloc_cb, RmVideoFrameCommitCb commit_cb,
                            void *user_ctx, char *err_buf, int err_len) {
    if (!dec || !data || len <= 0 || !alloc_cb || !commit_cb) {
        write_err(err_buf, err_len, "Invalid video decoder arguments");
        return -1;
    }

    if (g_ff.av_new_packet(dec->pkt, len) < 0) {
        write_err(err_buf, err_len, "Out of memory allocating AVPacket");
        return -1;
    }
    memcpy(dec->pkt->data, data, (size_t)len);

    int ret = g_ff.avcodec_send_packet(dec->ctx, dec->pkt);
    if (ret < 0 && ret != AVERROR(EAGAIN) && dec->hw_active && !dec->frame_decoded) {
        /* Fallback to software H.264 decoding if hardware context rejects the stream. */
        if (open_video_context(dec, 0, err_buf, err_len) == 0) {
            ret = g_ff.avcodec_send_packet(dec->ctx, dec->pkt);
        }
    }
    g_ff.av_packet_unref(dec->pkt);

    if (ret < 0 && ret != AVERROR(EAGAIN)) {
        format_av_err(ret, err_buf, err_len);
        return -1;
    }

    int decoded_count = 0;
    for (;;) {
        ret = g_ff.avcodec_receive_frame(dec->ctx, dec->hw_frame);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            break;
        }
        if (ret < 0) {
            if (dec->hw_active && !dec->frame_decoded) {
                g_ff.av_frame_unref(dec->hw_frame);
                if (open_video_context(dec, 0, err_buf, err_len) == 0) {
                    return 0;
                }
            }
            format_av_err(ret, err_buf, err_len);
            g_ff.av_frame_unref(dec->hw_frame);
            return -1;
        }

        dec->frame_decoded = 1;
        AVFrame *src = dec->hw_frame;
        if (dec->hw_frame->hw_frames_ctx != NULL) {
            g_ff.av_frame_unref(dec->sw_frame);
            int tr = g_ff.av_hwframe_transfer_data(dec->sw_frame, dec->hw_frame, 0);
            if (tr < 0) {
                format_av_err(tr, err_buf, err_len);
                g_ff.av_frame_unref(dec->hw_frame);
                return -1;
            }
            src = dec->sw_frame;
        }

        if (src->width > 0 && src->height > 0) {
            int w = src->width;
            int h = src->height;
            int is_bt709 = (src->colorspace == AVCOL_SPC_BT709) ? 1 : 0;
            int full_range = (src->color_range == AVCOL_RANGE_JPEG ||
                              src->format == AV_PIX_FMT_YUVJ420P) ? 1 : 0;
            int cw = (w + 1) / 2;
            int ch = (h + 1) / 2;
            int uv_w = cw * 2;
            int y_bytes = w * h;

            if (src->format == AV_PIX_FMT_NV12 && src->data[0] && src->data[1]) {
                int total = y_bytes + uv_w * ch;
                uint8_t *dst_ptr = NULL;
                if (alloc_cb(user_ctx, w, h, RM_PIX_NV12, total, &dst_ptr) == 0 && dst_ptr) {
                    copy_plane_tight(dst_ptr, src->data[0], src->linesize[0], w, h);
                    copy_plane_tight(dst_ptr + y_bytes, src->data[1], src->linesize[1], uv_w, ch);
                    commit_cb(user_ctx, w, h, RM_PIX_NV12, dec->hw_active, is_bt709, full_range);
                    decoded_count++;
                }
            } else if ((src->format == AV_PIX_FMT_YUV420P ||
                        src->format == AV_PIX_FMT_YUVJ420P) &&
                       src->data[0] && src->data[1] && src->data[2]) {
                int uv_plane = cw * ch;
                int total = y_bytes + uv_plane * 2;
                uint8_t *dst_ptr = NULL;
                if (alloc_cb(user_ctx, w, h, RM_PIX_I420, total, &dst_ptr) == 0 && dst_ptr) {
                    copy_plane_tight(dst_ptr, src->data[0], src->linesize[0], w, h);
                    copy_plane_tight(dst_ptr + y_bytes, src->data[1], src->linesize[1], cw, ch);
                    copy_plane_tight(dst_ptr + y_bytes + uv_plane, src->data[2], src->linesize[2], cw, ch);
                    commit_cb(user_ctx, w, h, RM_PIX_I420, dec->hw_active, is_bt709, full_range);
                    decoded_count++;
                }
            } else {
                dec->sws = g_ff.sws_getCachedContext(
                    dec->sws,
                    w, h, (enum AVPixelFormat)src->format,
                    w, h, AV_PIX_FMT_NV12,
                    SWS_FAST_BILINEAR, NULL, NULL, NULL);
                if (!dec->sws) {
                    write_err(err_buf, err_len, "Failed to create swscale NV12 context");
                    g_ff.av_frame_unref(dec->hw_frame);
                    g_ff.av_frame_unref(dec->sw_frame);
                    return -1;
                }

                int total = y_bytes + uv_w * ch;
                uint8_t *dst_ptr = NULL;
                if (alloc_cb(user_ctx, w, h, RM_PIX_NV12, total, &dst_ptr) == 0 && dst_ptr) {
                    uint8_t *dst_slices[2] = { dst_ptr, dst_ptr + y_bytes };
                    int dst_strides[2] = { w, uv_w };
                    g_ff.sws_scale(dec->sws,
                                   (const uint8_t *const *)src->data, src->linesize,
                                   0, h,
                                   dst_slices, dst_strides);
                    commit_cb(user_ctx, w, h, RM_PIX_NV12, dec->hw_active, is_bt709, full_range);
                    decoded_count++;
                }
            }
        }

        g_ff.av_frame_unref(dec->hw_frame);
        g_ff.av_frame_unref(dec->sw_frame);
    }

    return decoded_count;
}

void rm_video_decoder_destroy(RmVideoDecoder *dec) {
    if (!dec) return;
    if (dec->sws && g_ff.sws_freeContext) {
        g_ff.sws_freeContext(dec->sws);
    }
    if (dec->pkt && g_ff.av_packet_free) {
        g_ff.av_packet_free(&dec->pkt);
    }
    if (dec->sw_frame && g_ff.av_frame_free) {
        g_ff.av_frame_free(&dec->sw_frame);
    }
    if (dec->hw_frame && g_ff.av_frame_free) {
        g_ff.av_frame_free(&dec->hw_frame);
    }
    if (dec->ctx && g_ff.avcodec_free_context) {
        g_ff.avcodec_free_context(&dec->ctx);
    }
    if (dec->hw_device_ctx && g_ff.av_buffer_unref) {
        g_ff.av_buffer_unref(&dec->hw_device_ctx);
    }
    free(dec);
}

typedef struct RmAudioDecoder {
    AVCodecContext *ctx;
    AVFrame *frame;
    AVPacket *pkt;
    struct SwrContext *swr;
    int target_sample_rate;
    int swr_in_fmt;
    int swr_in_rate;
    int swr_in_channels;
} RmAudioDecoder;

RmAudioDecoder *rm_audio_decoder_create(int target_sample_rate, char *err_buf, int err_len) {
    if (rm_ffmpeg_init(err_buf, err_len) != 0) {
        return NULL;
    }

    if (target_sample_rate <= 0) {
        target_sample_rate = 48000;
    }

    const AVCodec *codec = g_ff.avcodec_find_decoder(AV_CODEC_ID_OPUS);
    if (!codec) {
        write_err(err_buf, err_len, "Opus decoder not available in FFmpeg build");
        return NULL;
    }

    RmAudioDecoder *dec = (RmAudioDecoder *)calloc(1, sizeof(RmAudioDecoder));
    if (!dec) {
        write_err(err_buf, err_len, "Out of memory allocating RmAudioDecoder");
        return NULL;
    }

    dec->ctx = g_ff.avcodec_alloc_context3(codec);
    dec->frame = g_ff.av_frame_alloc();
    dec->pkt = g_ff.av_packet_alloc();
    if (!dec->ctx || !dec->frame || !dec->pkt) {
        write_err(err_buf, err_len, "Out of memory allocating audio decoder resources");
        if (dec->pkt) g_ff.av_packet_free(&dec->pkt);
        if (dec->frame) g_ff.av_frame_free(&dec->frame);
        if (dec->ctx) g_ff.avcodec_free_context(&dec->ctx);
        free(dec);
        return NULL;
    }

    AVChannelLayout stereo = AV_CHANNEL_LAYOUT_STEREO;
    dec->ctx->ch_layout = stereo;
    dec->ctx->sample_rate = 48000;
    dec->target_sample_rate = target_sample_rate;
    dec->swr_in_fmt = -1;

    int ret = g_ff.avcodec_open2(dec->ctx, codec, NULL);
    if (ret < 0) {
        format_av_err(ret, err_buf, err_len);
        g_ff.av_packet_free(&dec->pkt);
        g_ff.av_frame_free(&dec->frame);
        g_ff.avcodec_free_context(&dec->ctx);
        free(dec);
        return NULL;
    }

    return dec;
}

int rm_audio_decoder_decode(RmAudioDecoder *dec, const uint8_t *data, int len,
                            float *out_samples, int max_frames,
                            char *err_buf, int err_len) {
    if (!dec || !data || len <= 0 || !out_samples || max_frames <= 0) {
        return 0;
    }

    if (g_ff.av_new_packet(dec->pkt, len) < 0) {
        write_err(err_buf, err_len, "Out of memory allocating audio AVPacket");
        return -1;
    }
    memcpy(dec->pkt->data, data, (size_t)len);

    int ret = g_ff.avcodec_send_packet(dec->ctx, dec->pkt);
    g_ff.av_packet_unref(dec->pkt);
    if (ret < 0 && ret != AVERROR(EAGAIN)) {
        format_av_err(ret, err_buf, err_len);
        return -1;
    }

    int total_frames = 0;
    for (;;) {
        ret = g_ff.avcodec_receive_frame(dec->ctx, dec->frame);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            break;
        }
        if (ret < 0) {
            format_av_err(ret, err_buf, err_len);
            g_ff.av_frame_unref(dec->frame);
            return -1;
        }

        int in_rate = dec->frame->sample_rate > 0 ? dec->frame->sample_rate : 48000;
        int in_channels = dec->frame->ch_layout.nb_channels > 0 ? dec->frame->ch_layout.nb_channels : 2;
        if (!dec->swr || dec->swr_in_fmt != dec->frame->format ||
            dec->swr_in_rate != in_rate || dec->swr_in_channels != in_channels) {
            AVChannelLayout out_layout = AV_CHANNEL_LAYOUT_STEREO;
            AVChannelLayout in_layout = dec->frame->ch_layout;
            if (in_layout.nb_channels <= 0) {
                in_layout = out_layout;
            }
            int sret = g_ff.swr_alloc_set_opts2(
                &dec->swr,
                &out_layout, AV_SAMPLE_FMT_FLT, dec->target_sample_rate,
                &in_layout, (enum AVSampleFormat)dec->frame->format, in_rate,
                0, NULL);
            if (sret < 0 || !dec->swr || g_ff.swr_init(dec->swr) < 0) {
                write_err(err_buf, err_len, "Failed to initialize audio resampler");
                g_ff.av_frame_unref(dec->frame);
                return -1;
            }
            dec->swr_in_fmt = dec->frame->format;
            dec->swr_in_rate = in_rate;
            dec->swr_in_channels = in_channels;
        }

        int remaining = max_frames - total_frames;
        if (remaining > 0) {
            uint8_t *out_ptr[1] = { (uint8_t *)(out_samples + (size_t)total_frames * 2) };
            int converted = g_ff.swr_convert(
                dec->swr, out_ptr, remaining,
                (const uint8_t *const *)dec->frame->extended_data, dec->frame->nb_samples);
            if (converted > 0) {
                total_frames += converted;
            }
        }
        g_ff.av_frame_unref(dec->frame);
    }

    return total_frames;
}

void rm_audio_decoder_destroy(RmAudioDecoder *dec) {
    if (!dec) return;
    if (dec->swr && g_ff.swr_free) {
        g_ff.swr_free(&dec->swr);
    }
    if (dec->pkt && g_ff.av_packet_free) {
        g_ff.av_packet_free(&dec->pkt);
    }
    if (dec->frame && g_ff.av_frame_free) {
        g_ff.av_frame_free(&dec->frame);
    }
    if (dec->ctx && g_ff.avcodec_free_context) {
        g_ff.avcodec_free_context(&dec->ctx);
    }
    free(dec);
}
