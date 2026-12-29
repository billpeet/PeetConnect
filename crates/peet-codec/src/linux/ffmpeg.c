/* H.264 through FFmpeg: encoding from packed BGRA, decoding to planar YUV in system memory.
 *
 * In C because AVCodecContext and AVFrame are structs whose layout changes between FFmpeg
 * versions. Compiled against the installed headers, this works with whichever version is there
 * without generating bindings at build time. ffmpeg.rs repeats the declarations.
 *
 * Colour is BT.709, limited range, both ways: what the Windows side produces and expects.
 */

#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void explain(char *error, size_t len, const char *what, int code) {
    char reason[AV_ERROR_MAX_STRING_SIZE] = "";
    av_strerror(code, reason, sizeof(reason));
    snprintf(error, len, "%s: %s", what, reason);
}

/* ---- encoder ------------------------------------------------------------------------------ */

struct peet_encoder {
    AVCodecContext *codec;
    struct SwsContext *convert;
    AVFrame *source;
    AVFrame *picture;
    /* The picture uploaded to the GPU, for encoders that need that (VA-API). */
    AVFrame *surface;
    AVPacket *packet;
};

typedef void (*peet_emit)(void *user, const uint8_t *data, size_t len, int key, int64_t pts_us);

void peet_encoder_close(struct peet_encoder *e) {
    if (e == NULL) {
        return;
    }
    avcodec_free_context(&e->codec);
    sws_freeContext(e->convert);
    av_frame_free(&e->source);
    av_frame_free(&e->picture);
    av_frame_free(&e->surface);
    av_packet_free(&e->packet);
    free(e);
}

static void set_rate(AVCodecContext *c, int64_t bits_per_second) {
    c->bit_rate = bits_per_second;
    c->rc_max_rate = bits_per_second;
    /* A sixth of a second: room for a keyframe, without letting a burst queue for long. */
    c->rc_buffer_size = (int)(bits_per_second / 6);
}

static int attach_surfaces(struct peet_encoder *e, const char *device) {
    AVBufferRef *gpu = NULL;
    int ret = av_hwdevice_ctx_create(&gpu, AV_HWDEVICE_TYPE_VAAPI, device, NULL, 0);
    if (ret < 0) {
        return ret;
    }
    AVBufferRef *pool = av_hwframe_ctx_alloc(gpu);
    av_buffer_unref(&gpu);
    if (pool == NULL) {
        return AVERROR(ENOMEM);
    }
    AVHWFramesContext *frames = (AVHWFramesContext *)pool->data;
    frames->format = AV_PIX_FMT_VAAPI;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = e->codec->width;
    frames->height = e->codec->height;
    frames->initial_pool_size = 4;
    ret = av_hwframe_ctx_init(pool);
    if (ret < 0) {
        av_buffer_unref(&pool);
        return ret;
    }
    e->codec->hw_frames_ctx = pool;
    e->codec->pix_fmt = AV_PIX_FMT_VAAPI;
    return 0;
}

/* `name` is an FFmpeg encoder; `device` a DRM render node for VA-API, else NULL. */
struct peet_encoder *peet_encoder_open(const char *name, const char *device, int width,
                                       int height, int fps, int64_t bits_per_second, int gop,
                                       char *error, size_t error_len) {
    int ret = AVERROR(ENOMEM);
    const char *step = "allocating the encoder";
    AVDictionary *options = NULL;
    struct peet_encoder *e = calloc(1, sizeof(*e));
    if (e == NULL) {
        goto fail;
    }
    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (codec == NULL) {
        step = "not in this FFmpeg build";
        ret = AVERROR_ENCODER_NOT_FOUND;
        goto fail;
    }
    e->codec = avcodec_alloc_context3(codec);
    e->packet = av_packet_alloc();
    e->source = av_frame_alloc();
    e->picture = av_frame_alloc();
    if (!e->codec || !e->packet || !e->source || !e->picture) {
        goto fail;
    }
    AVCodecContext *c = e->codec;
    c->width = width;
    c->height = height;
    c->pix_fmt = AV_PIX_FMT_NV12;
    /* Timestamps are microseconds: frames come when the screen changes, not on a clock. */
    c->time_base = (AVRational){1, 1000000};
    c->framerate = (AVRational){fps, 1};
    c->gop_size = gop > 0 ? gop : 250;
    c->max_b_frames = 0;
    c->color_range = AVCOL_RANGE_MPEG;
    c->colorspace = AVCOL_SPC_BT709;
    c->color_primaries = AVCOL_PRI_BT709;
    c->color_trc = AVCOL_TRC_BT709;
    c->flags |= AV_CODEC_FLAG_LOW_DELAY;
    set_rate(c, bits_per_second);

    if (strcmp(name, "h264_nvenc") == 0) {
        av_dict_set(&options, "preset", "p3", 0);
        av_dict_set(&options, "tune", "ull", 0);
        av_dict_set(&options, "rc", "cbr", 0);
        av_dict_set(&options, "delay", "0", 0);
        av_dict_set(&options, "zerolatency", "1", 0);
        av_dict_set(&options, "forced-idr", "1", 0);
        /* Spend bits where the eye looks: text on flat backgrounds. */
        av_dict_set(&options, "spatial-aq", "1", 0);
    } else if (strcmp(name, "libx264") == 0) {
        av_dict_set(&options, "preset", "ultrafast", 0);
        av_dict_set(&options, "tune", "zerolatency", 0);
        av_dict_set(&options, "forced-idr", "1", 0);
    } else if (strcmp(name, "h264_vaapi") == 0) {
        av_dict_set(&options, "async_depth", "1", 0);
        step = "opening the VA-API device";
        if ((ret = attach_surfaces(e, device)) < 0) {
            goto fail;
        }
        if ((e->surface = av_frame_alloc()) == NULL) {
            goto fail;
        }
    }
    step = "opening the encoder";
    ret = avcodec_open2(c, codec, &options);
    av_dict_free(&options);
    if (ret < 0) {
        goto fail;
    }

    step = "allocating a picture";
    e->picture->format = AV_PIX_FMT_NV12;
    e->picture->width = width;
    e->picture->height = height;
    e->picture->colorspace = AVCOL_SPC_BT709;
    e->picture->color_range = AVCOL_RANGE_MPEG;
    e->picture->color_primaries = AVCOL_PRI_BT709;
    e->picture->color_trc = AVCOL_TRC_BT709;
    if ((ret = av_frame_get_buffer(e->picture, 0)) < 0) {
        goto fail;
    }

    step = "setting up colour conversion";
    ret = AVERROR(ENOMEM);
    e->convert = sws_alloc_context();
    if (e->convert == NULL) {
        goto fail;
    }
    av_opt_set_int(e->convert, "srcw", width, 0);
    av_opt_set_int(e->convert, "srch", height, 0);
    av_opt_set_int(e->convert, "src_format", AV_PIX_FMT_BGR0, 0);
    av_opt_set_int(e->convert, "dstw", width, 0);
    av_opt_set_int(e->convert, "dsth", height, 0);
    av_opt_set_int(e->convert, "dst_format", AV_PIX_FMT_NV12, 0);
    av_opt_set_int(e->convert, "sws_flags", SWS_BILINEAR, 0);
    av_opt_set_int(e->convert, "threads", 4, 0);
    const int *bt709 = sws_getCoefficients(SWS_CS_ITU709);
    if ((ret = sws_init_context(e->convert, NULL, NULL)) < 0) {
        goto fail;
    }
    sws_setColorspaceDetails(e->convert, bt709, 1, bt709, 0, 0, 1 << 16, 1 << 16);
    return e;

fail:
    av_dict_free(&options);
    explain(error, error_len, step, ret);
    peet_encoder_close(e);
    return NULL;
}

void peet_encoder_set_bitrate(struct peet_encoder *e, int64_t bits_per_second) {
    /* NVENC and x264 notice the change at the next frame; VA-API keeps its rate. */
    set_rate(e->codec, bits_per_second);
}

static void keep(void *opaque, uint8_t *data) {
    (void)opaque;
    (void)data;
}

/* Encodes one frame of BGRx rows and emits what comes out, normally one packet. */
int peet_encoder_encode(struct peet_encoder *e, const uint8_t *bgra, int stride, int64_t pts_us,
                        int key, peet_emit emit, void *user, char *error, size_t error_len) {
    const char *step = "converting colours";
    int ret = av_frame_make_writable(e->picture);
    if (ret < 0) {
        goto fail;
    }
    /* A buffer reference around the caller's pixels, or the threaded scaler would copy them. */
    AVFrame *source = e->source;
    source->format = AV_PIX_FMT_BGR0;
    source->width = e->codec->width;
    source->height = e->codec->height;
    source->data[0] = (uint8_t *)bgra;
    source->linesize[0] = stride;
    source->buf[0] = av_buffer_create((uint8_t *)bgra, (size_t)stride * source->height, keep,
                                      NULL, AV_BUFFER_FLAG_READONLY);
    if (source->buf[0] == NULL) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    ret = sws_scale_frame(e->convert, e->picture, source);
    av_frame_unref(source);
    if (ret < 0) {
        goto fail;
    }

    AVFrame *input = e->picture;
    if (e->surface != NULL) {
        step = "uploading the picture";
        av_frame_unref(e->surface);
        if ((ret = av_hwframe_get_buffer(e->codec->hw_frames_ctx, e->surface, 0)) < 0 ||
            (ret = av_hwframe_transfer_data(e->surface, e->picture, 0)) < 0 ||
            (ret = av_frame_copy_props(e->surface, e->picture)) < 0) {
            goto fail;
        }
        input = e->surface;
    }
    input->pts = pts_us;
    input->pict_type = key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    step = "encoding";
    if ((ret = avcodec_send_frame(e->codec, input)) < 0) {
        goto fail;
    }
    while ((ret = avcodec_receive_packet(e->codec, e->packet)) >= 0) {
        emit(user, e->packet->data, (size_t)e->packet->size,
             (e->packet->flags & AV_PKT_FLAG_KEY) != 0, e->packet->pts);
        av_packet_unref(e->packet);
    }
    if (ret == AVERROR(EAGAIN)) {
        return 0;
    }
fail:
    explain(error, error_len, step, ret);
    return ret < 0 ? ret : AVERROR_UNKNOWN;
}

/* ---- decoder ------------------------------------------------------------------------------ */

struct peet_decoder {
    AVCodecContext *codec;
    AVPacket *packet;
    enum AVPixelFormat gpu_format;
};

/* A decoded picture. `handle` owns the planes; free it with peet_picture_free. */
struct peet_picture {
    void *handle;
    int width;
    int height;
    /* 0: NV12 (planes 0 and 1), 1: I420 (planes 0 to 2). */
    int planar;
    int full_range;
    const uint8_t *planes[3];
    int strides[3];
};

void peet_decoder_close(struct peet_decoder *d) {
    if (d == NULL) {
        return;
    }
    avcodec_free_context(&d->codec);
    av_packet_free(&d->packet);
    free(d);
}

static enum AVPixelFormat pick_format(AVCodecContext *c, const enum AVPixelFormat *offered) {
    const struct peet_decoder *d = c->opaque;
    for (const enum AVPixelFormat *f = offered; *f != AV_PIX_FMT_NONE; f++) {
        if (*f == d->gpu_format) {
            return *f;
        }
    }
    /* The GPU cannot take this stream after all; decode on the CPU. */
    return avcodec_default_get_format(c, offered);
}

/* `gpu` names an FFmpeg hardware device type ("cuda", "vaapi"), or is NULL for the CPU. */
struct peet_decoder *peet_decoder_open(const char *gpu, char *error, size_t error_len) {
    int ret = AVERROR(ENOMEM);
    const char *step = "allocating the decoder";
    struct peet_decoder *d = calloc(1, sizeof(*d));
    if (d == NULL) {
        goto fail;
    }
    d->gpu_format = AV_PIX_FMT_NONE;
    const AVCodec *codec = avcodec_find_decoder_by_name("h264");
    if (codec == NULL) {
        step = "not in this FFmpeg build";
        ret = AVERROR_DECODER_NOT_FOUND;
        goto fail;
    }
    d->codec = avcodec_alloc_context3(codec);
    d->packet = av_packet_alloc();
    if (!d->codec || !d->packet) {
        goto fail;
    }
    d->codec->opaque = d;
    d->codec->pkt_timebase = (AVRational){1, 1000000};
    /* Show each picture as soon as it is decoded. Frame threads would each add a frame of
     * delay; slice threads do not. */
    d->codec->flags |= AV_CODEC_FLAG_LOW_DELAY;
    d->codec->thread_type = FF_THREAD_SLICE;
    d->codec->thread_count = gpu != NULL ? 1 : 4;
    if (gpu != NULL) {
        step = "opening the GPU";
        enum AVHWDeviceType type = av_hwdevice_find_type_by_name(gpu);
        for (int i = 0; type != AV_HWDEVICE_TYPE_NONE; i++) {
            const AVCodecHWConfig *config = avcodec_get_hw_config(codec, i);
            if (config == NULL) {
                break;
            }
            if (config->device_type == type &&
                (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) {
                d->gpu_format = config->pix_fmt;
                break;
            }
        }
        if (d->gpu_format == AV_PIX_FMT_NONE) {
            ret = AVERROR(ENOSYS);
            goto fail;
        }
        if ((ret = av_hwdevice_ctx_create(&d->codec->hw_device_ctx, type, NULL, NULL, 0)) < 0) {
            goto fail;
        }
        d->codec->get_format = pick_format;
    }
    step = "opening the decoder";
    if ((ret = avcodec_open2(d->codec, codec, NULL)) < 0) {
        goto fail;
    }
    return d;

fail:
    explain(error, error_len, step, ret);
    peet_decoder_close(d);
    return NULL;
}

int peet_decoder_send(struct peet_decoder *d, const uint8_t *data, size_t len, int64_t pts_us,
                      char *error, size_t error_len) {
    /* A copy, because the decoder reads a little past the end. */
    int ret = av_new_packet(d->packet, (int)len);
    if (ret >= 0) {
        memcpy(d->packet->data, data, len);
        d->packet->pts = pts_us;
        ret = avcodec_send_packet(d->codec, d->packet);
        av_packet_unref(d->packet);
    }
    if (ret < 0) {
        explain(error, error_len, "decoding", ret);
    }
    return ret;
}

/* 1: `out` holds a picture. 0: none ready. Negative: failed. */
int peet_decoder_receive(struct peet_decoder *d, struct peet_picture *out, char *error,
                         size_t error_len) {
    AVFrame *frame = av_frame_alloc();
    int ret = frame != NULL ? avcodec_receive_frame(d->codec, frame) : AVERROR(ENOMEM);
    if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
        av_frame_free(&frame);
        return 0;
    }
    if (ret < 0) {
        goto fail;
    }
    if (frame->hw_frames_ctx != NULL) {
        AVFrame *local = av_frame_alloc();
        ret = local != NULL ? av_hwframe_transfer_data(local, frame, 0) : AVERROR(ENOMEM);
        if (ret >= 0) {
            ret = av_frame_copy_props(local, frame);
        }
        av_frame_free(&frame);
        frame = local;
        if (ret < 0) {
            goto fail;
        }
    }
    int planar = frame->format == AV_PIX_FMT_YUV420P || frame->format == AV_PIX_FMT_YUVJ420P;
    if (!planar && frame->format != AV_PIX_FMT_NV12) {
        ret = AVERROR(ENOSYS);
        goto fail;
    }
    *out = (struct peet_picture){
        .handle = frame,
        .width = frame->width,
        .height = frame->height,
        .planar = planar,
        .full_range =
            frame->color_range == AVCOL_RANGE_JPEG || frame->format == AV_PIX_FMT_YUVJ420P,
    };
    for (int i = 0; i < 3; i++) {
        out->planes[i] = frame->data[i];
        out->strides[i] = frame->linesize[i];
    }
    return 1;

fail:
    explain(error, error_len, "decoding", ret);
    av_frame_free(&frame);
    return ret;
}

void peet_picture_free(void *handle) {
    AVFrame *frame = handle;
    av_frame_free(&frame);
}

/* FFmpeg logs to stderr on its own; only errors belong in our logs. */
void peet_ffmpeg_quiet(int verbose) {
    av_log_set_level(verbose ? AV_LOG_VERBOSE : AV_LOG_FATAL);
}
