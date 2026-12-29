/* A PipeWire video consumer for one screencast stream.
 *
 * In C because SPA's format negotiation is macros and inline functions, which Rust can only
 * reach through bindgen (and so libclang) at build time. The interface below is all Rust sees;
 * its declarations are repeated in pipewire.rs.
 */

#include <pipewire/pipewire.h>
#include <spa/debug/types.h>
#include <spa/param/video/format-utils.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct peet_frame {
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    /* 0: BGRx/BGRA, 1: RGBx/RGBA. */
    uint32_t rgb;
    const uint8_t *data;
};

struct peet_cursor {
    int32_t x;
    int32_t y;
    uint32_t visible;
    /* The bitmap, when the shape changed; otherwise pixels is NULL. */
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t rgb;
    int32_t hotspot_x;
    int32_t hotspot_y;
    const uint8_t *pixels;
};

/* Called on the stream's own thread. Pointers are valid during the call. */
struct peet_callbacks {
    void (*frame)(void *user, const struct peet_frame *frame);
    void (*cursor)(void *user, const struct peet_cursor *cursor);
    void (*failed)(void *user, const char *message);
};

struct peet_stream {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook stream_listener;
    struct spa_hook core_listener;
    struct spa_video_info_raw format;
    struct peet_callbacks callbacks;
    void *user;
};

static bool is_rgb(enum spa_video_format format) {
    return format == SPA_VIDEO_FORMAT_RGBx || format == SPA_VIDEO_FORMAT_RGBA;
}

/* Reports the cursor carried by a buffer, if any. */
static void take_cursor(struct peet_stream *s, struct spa_buffer *buffer) {
    struct spa_meta *meta = spa_buffer_find_meta(buffer, SPA_META_Cursor);
    if (meta == NULL || meta->size < sizeof(struct spa_meta_cursor)) {
        return;
    }
    const struct spa_meta_cursor *c = meta->data;
    struct peet_cursor out = {
        .x = c->position.x,
        .y = c->position.y,
        .visible = spa_meta_cursor_is_valid(c),
        .hotspot_x = c->hotspot.x,
        .hotspot_y = c->hotspot.y,
    };
    if (out.visible && c->bitmap_offset >= sizeof(*c) &&
        c->bitmap_offset + sizeof(struct spa_meta_bitmap) <= meta->size) {
        const struct spa_meta_bitmap *b =
            SPA_PTROFF(c, c->bitmap_offset, const struct spa_meta_bitmap);
        uint64_t start = (uint64_t)c->bitmap_offset + b->offset;
        uint64_t bytes = b->stride > 0 ? (uint64_t)b->stride * b->size.height : 0;
        bool known = is_rgb(b->format) || b->format == SPA_VIDEO_FORMAT_BGRA ||
                     b->format == SPA_VIDEO_FORMAT_BGRx;
        if (known && b->offset >= sizeof(*b) && bytes > 0 && start + bytes <= meta->size &&
            (uint64_t)b->stride >= (uint64_t)b->size.width * 4) {
            out.width = b->size.width;
            out.height = b->size.height;
            out.stride = (uint32_t)b->stride;
            out.rgb = is_rgb(b->format);
            out.pixels = SPA_PTROFF(b, b->offset, const uint8_t);
        }
    }
    s->callbacks.cursor(s->user, &out);
}

/* The compositor marks buffers that only carry a cursor as corrupted: nothing to see here. */
static bool has_picture(const struct spa_buffer *buffer) {
    const struct spa_data *d = &buffer->datas[0];
    struct spa_meta_header *header =
        spa_buffer_find_meta_data(buffer, SPA_META_Header, sizeof(*header));
    return buffer->n_datas > 0 && d->data != NULL && d->chunk != NULL &&
           !(d->chunk->flags & (SPA_CHUNK_FLAG_CORRUPTED | SPA_CHUNK_FLAG_EMPTY)) &&
           !(header != NULL && (header->flags & SPA_META_HEADER_FLAG_CORRUPTED));
}

static void on_process(void *user) {
    struct peet_stream *s = user;
    struct pw_buffer *latest = NULL;
    struct pw_buffer *b;
    /* Every cursor counts (a shape is sent once), but of the pictures only the newest does. */
    while ((b = pw_stream_dequeue_buffer(s->stream)) != NULL) {
        take_cursor(s, b->buffer);
        if (has_picture(b->buffer)) {
            if (latest != NULL) {
                pw_stream_queue_buffer(s->stream, latest);
            }
            latest = b;
        } else {
            pw_stream_queue_buffer(s->stream, b);
        }
    }
    if (latest == NULL) {
        return;
    }
    const struct spa_data *d = &latest->buffer->datas[0];
    uint32_t width = s->format.size.width;
    uint32_t height = s->format.size.height;
    uint32_t stride = d->chunk->stride > 0 ? (uint32_t)d->chunk->stride : width * 4;
    uint64_t size = (uint64_t)stride * height;
    if (width > 0 && height > 0 && stride >= width * 4 && size <= d->chunk->size &&
        d->chunk->offset + size <= d->maxsize) {
        struct peet_frame frame = {
            .width = width,
            .height = height,
            .stride = stride,
            .rgb = is_rgb(s->format.format),
            .data = SPA_PTROFF(d->data, d->chunk->offset, const uint8_t),
        };
        s->callbacks.frame(s->user, &frame);
    }
    pw_stream_queue_buffer(s->stream, latest);
}

#define CURSOR_META_SIZE(w, h) \
    (int)(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + (w) * (h) * 4)

static void on_param_changed(void *user, uint32_t id, const struct spa_pod *param) {
    struct peet_stream *s = user;
    if (param == NULL || id != SPA_PARAM_Format) {
        return;
    }
    if (spa_format_video_raw_parse(param, &s->format) < 0) {
        s->callbacks.failed(s->user, "unusable video format");
        return;
    }
    uint8_t space[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(space, sizeof(space));
    const struct spa_pod *params[3];
    params[0] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 8),
        SPA_PARAM_BUFFERS_dataType,
        SPA_POD_CHOICE_FLAGS_Int((1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)));
    params[1] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
        SPA_PARAM_META_size, SPA_POD_Int(sizeof(struct spa_meta_header)));
    params[2] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
        SPA_PARAM_META_size,
        SPA_POD_CHOICE_RANGE_Int(CURSOR_META_SIZE(256, 256), CURSOR_META_SIZE(1, 1),
                                 CURSOR_META_SIZE(1024, 1024)));
    pw_stream_update_params(s->stream, params, 3);
}

static void on_state_changed(void *user, enum pw_stream_state old, enum pw_stream_state state,
                             const char *error) {
    struct peet_stream *s = user;
    if (state == PW_STREAM_STATE_ERROR) {
        s->callbacks.failed(s->user, error != NULL ? error : "stream error");
    } else if (state == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED) {
        s->callbacks.failed(s->user, "the stream ended");
    }
}

static const struct pw_stream_events stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_state_changed,
    .param_changed = on_param_changed,
    .process = on_process,
};

static void on_core_error(void *user, uint32_t id, int seq, int res, const char *message) {
    struct peet_stream *s = user;
    (void)seq;
    (void)res;
    if (id == PW_ID_CORE) {
        s->callbacks.failed(s->user, message);
    }
}

static const struct pw_core_events core_events = {
    PW_VERSION_CORE_EVENTS,
    .error = on_core_error,
};

void peet_stream_close(struct peet_stream *s) {
    if (s == NULL) {
        return;
    }
    if (s->loop != NULL) {
        pw_thread_loop_stop(s->loop);
    }
    if (s->stream != NULL) {
        spa_hook_remove(&s->stream_listener);
        pw_stream_destroy(s->stream);
    }
    if (s->core != NULL) {
        spa_hook_remove(&s->core_listener);
        pw_core_disconnect(s->core);
    }
    if (s->context != NULL) {
        pw_context_destroy(s->context);
    }
    if (s->loop != NULL) {
        pw_thread_loop_destroy(s->loop);
    }
    free(s);
}

/* Connects to `node` and starts delivering. Returns NULL with a message in `error`.
 *
 * `width` and `height` are the source's own size. KWin resizes a virtual display (a headless
 * session's, say) to the size its viewer prefers, so any other preference would change it. */
struct peet_stream *peet_stream_open(uint32_t node, uint32_t width, uint32_t height,
                                     uint32_t max_fps,
                                     const struct peet_callbacks *callbacks, void *user,
                                     char *error, size_t error_len) {
    const char *step = "out of memory";
    pw_init(NULL, NULL);
    struct peet_stream *s = calloc(1, sizeof(*s));
    if (s == NULL) {
        goto fail;
    }
    s->callbacks = *callbacks;
    s->user = user;
    step = "could not start a PipeWire loop";
    if ((s->loop = pw_thread_loop_new("peet-capture", NULL)) == NULL) {
        goto fail;
    }
    if ((s->context = pw_context_new(pw_thread_loop_get_loop(s->loop), NULL, 0)) == NULL) {
        goto fail;
    }
    step = "could not connect to PipeWire (is it running?)";
    if ((s->core = pw_context_connect(s->context, NULL, 0)) == NULL) {
        goto fail;
    }
    pw_core_add_listener(s->core, &s->core_listener, &core_events, s);
    step = "could not create a PipeWire stream";
    s->stream = pw_stream_new(s->core, "PeetConnect",
                              pw_properties_new(PW_KEY_MEDIA_TYPE, "Video",
                                                PW_KEY_MEDIA_CATEGORY, "Capture",
                                                PW_KEY_MEDIA_ROLE, "Screen",
                                                /* Never continue with another source, a camera
                                                 * say, when this one ends. */
                                                PW_KEY_NODE_DONT_RECONNECT, "true", NULL));
    if (s->stream == NULL) {
        goto fail;
    }
    pw_stream_add_listener(s->stream, &s->stream_listener, &stream_events, s);

    uint8_t space[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(space, sizeof(space));
    const struct spa_pod *params[1];
    params[0] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format,
        SPA_POD_CHOICE_ENUM_Id(5, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRx,
                               SPA_VIDEO_FORMAT_BGRA, SPA_VIDEO_FORMAT_RGBx,
                               SPA_VIDEO_FORMAT_RGBA),
        SPA_FORMAT_VIDEO_size,
        SPA_POD_CHOICE_RANGE_Rectangle(&SPA_RECTANGLE(width, height), &SPA_RECTANGLE(1, 1),
                                       &SPA_RECTANGLE(16384, 16384)),
        /* 0/1: frames come when the picture changes, up to maxFramerate. */
        SPA_FORMAT_VIDEO_framerate, SPA_POD_Fraction(&SPA_FRACTION(0, 1)),
        SPA_FORMAT_VIDEO_maxFramerate,
        SPA_POD_CHOICE_RANGE_Fraction(&SPA_FRACTION(max_fps, 1), &SPA_FRACTION(1, 1),
                                      &SPA_FRACTION(max_fps, 1)));
    step = "could not connect to the screen stream";
    if (pw_stream_connect(s->stream, PW_DIRECTION_INPUT, node,
                          PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS, params,
                          1) < 0) {
        goto fail;
    }
    if (pw_thread_loop_start(s->loop) < 0) {
        goto fail;
    }
    return s;

fail:
    snprintf(error, error_len, "%s", step);
    peet_stream_close(s);
    return NULL;
}
