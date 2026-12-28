/* Releases link SVT-AV1 statically. Developer builds may use dlopen/LoadLibrary. Only scalar values and opaque
   pointers cross the Rust/C ABI; all SVT-AV1 structs stay inside this file. */
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <EbSvtAv1Enc.h>

#ifdef NANO_SVT_STATIC
typedef void *Library;
#elif defined(_WIN32)
#include <windows.h>
typedef HMODULE Library;
static Library load(const char *name) {
    return LoadLibraryExA(name, NULL, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
}
static void unload(Library library) { FreeLibrary(library); }
static void *symbol(Library library, const char *name) {
    return (void *)GetProcAddress(library, name);
}
#else
#include <dlfcn.h>
#include <unistd.h>
typedef void *Library;
static Library load(const char *name) { return dlopen(name, RTLD_NOW | RTLD_LOCAL); }
static void unload(Library library) { dlclose(library); }
static void *symbol(Library library, const char *name) { return dlsym(library, name); }
#endif

typedef struct {
    Library library;
    EbComponentType *handle;
    int initialized;
    const char *(*version)(void);
    EbSvtAv1EncConfiguration config;
    EbErrorType (*init_handle)(EbComponentType **, EbSvtAv1EncConfiguration *);
    EbErrorType (*set_parameter)(EbComponentType *, EbSvtAv1EncConfiguration *);
    EbErrorType (*init)(EbComponentType *);
    EbErrorType (*send_picture)(EbComponentType *, EbBufferHeaderType *);
    EbErrorType (*get_packet)(EbComponentType *, EbBufferHeaderType **, uint8_t);
    void (*release_out_buffer)(EbBufferHeaderType **);
    EbErrorType (*deinit)(EbComponentType *);
    EbErrorType (*deinit_handle)(EbComponentType *);
    /* Persistent input picture: the encoder copies it internally on send. */
    EbBufferHeaderType input;
    EbSvtIOFormat input_format;
    uint8_t *input_planes;
    size_t input_planes_len;
    /* Reused output copy buffer so Rust receives stable memory. */
    uint8_t *output;
    size_t output_capacity;
    int width, height, kbps, fps, preset;
    /* Bitrate retarget queued by nano_svt_av1_set_bitrate: attached to the next
       input as a RATE_CHANGE_EVENT private-data node so the rate control
       follows without reconstructing the encoder or forcing a keyframe. */
    int pending_kbps;
    SvtAv1RateInfo rate_info;
    EbPrivDataNode rate_node;
} NanoSvtAv1;

#define RESOLVE(field, name)                                                   \
    do {                                                                       \
        void *address = symbol(context->library, name);                        \
        if (!address || sizeof(context->field) != sizeof(address)) goto fail;  \
        memcpy(&context->field, &address, sizeof(context->field));             \
    } while (0)

static int env_int(const char *name, int fallback) {
    const char *value = getenv(name);
    if (!value || !value[0]) return fallback;
    return atoi(value);
}

static void free_input(NanoSvtAv1 *context) {
    free(context->input_planes);
    context->input_planes = NULL;
    context->input_planes_len = 0;
}

/* Every submitted frame has already been consumed in low-delay mode.
   Stop at the EOS packet because another get_packet would block. */
static void finish_encoder(NanoSvtAv1 *context) {
    EbBufferHeaderType eos = {0};
    eos.size = sizeof(eos);
    eos.flags = EB_BUFFERFLAG_EOS;
    if (context->send_picture(context->handle, &eos) != EB_ErrorNone) return;
    for (;;) {
        EbBufferHeaderType *packet = NULL;
        EbErrorType status = context->get_packet(context->handle, &packet, 1);
        if (!packet) return;
        int done = (packet->flags & EB_BUFFERFLAG_EOS) != 0;
        context->release_out_buffer(&packet);
        if (done || status != EB_ErrorNone) return;
    }
}

void nano_svt_av1_close(NanoSvtAv1 *context) {
    if (!context) return;
    if (context->handle) {
        if (context->initialized) {
            finish_encoder(context);
            context->deinit(context->handle);
        }
        context->deinit_handle(context->handle);
    }
    free_input(context);
    free(context->output);
#ifndef NANO_SVT_STATIC
    if (context->library) unload(context->library);
#endif
    free(context);
}

static int configure(NanoSvtAv1 *context, int realtime) {
    EbSvtAv1EncConfiguration *c = &context->config;
    c->source_width = (uint32_t)context->width;
    c->source_height = (uint32_t)context->height;
    c->encoder_color_format = EB_YUV420;
    c->encoder_bit_depth = 8;
    c->profile = 0; /* main profile, 8-bit 4:2:0 */
    c->frame_rate_numerator = (uint32_t)context->fps;
    c->frame_rate_denominator = 1;

    /* Low-delay streaming: no frame reordering, no lookahead, no temporal
       filtering. Mirrors the tuning the media-bench sweeps validated. */
    c->pred_structure = LOW_DELAY;
    c->look_ahead_distance = 0;
    c->enable_tf = 0;

    c->enc_mode = (int8_t)context->preset;
    c->rate_control_mode = 2; /* CBR averaged over the rate-control buffer */
    c->target_bit_rate = (uint32_t)context->kbps * 1000;
    c->scene_change_detection = 1;
    c->intra_period_length = -1; /* keyframes only on demand */
    c->hierarchical_levels = 0;
    c->fast_decode = 1;
    int tune = env_int("NANOCTL_SVT_AV1_TUNE", -1);
    if (tune >= 0) c->tune = (uint8_t)tune;
    c->rtc = realtime != 0;
    /* Rate-control latency shaping: the VBV buffer bounds how many milliseconds
       of bits the encoder may bank or borrow. Large defaults let keyframes and
       hard scenes spike far above the link budget; interactive streaming wants
       a shallow buffer so frame sizes stay close to the per-frame target. */
    int vbv_ms = env_int("NANOCTL_SVT_AV1_VBV_MS", -1);
    if (vbv_ms > 0) {
        c->maximum_buffer_size_ms = vbv_ms;
        c->starting_buffer_level_ms = vbv_ms / 2;
        c->optimal_buffer_level_ms = vbv_ms / 2;
    }
    /* RTC alone can increase the initial burst on high-motion content. */
    int intra_pct = env_int("NANOCTL_SVT_AV1_MAX_INTRA_PCT", realtime ? 100 : -1);
    if (intra_pct >= 0) c->max_intra_bitrate_pct = (uint32_t)intra_pct;
    return 0;
}

static int start_encoder(NanoSvtAv1 *context) {
    if (context->set_parameter(context->handle, &context->config) != EB_ErrorNone) return -1;
    if (context->init(context->handle) != EB_ErrorNone) return -1;
    return 0;
}

static int allocate_input(NanoSvtAv1 *context) {
    size_t luma = (size_t)context->width * context->height;
    size_t chroma = luma / 4;
    free_input(context);
    context->input_planes = malloc(luma + 2 * chroma);
    if (!context->input_planes) return -1;
    context->input_planes_len = luma + 2 * chroma;
    memset(&context->input, 0, sizeof(context->input));
    memset(&context->input_format, 0, sizeof(context->input_format));
    context->input_format.luma = context->input_planes;
    context->input_format.cb = context->input_planes + luma;
    context->input_format.cr = context->input_planes + luma + chroma;
    context->input_format.y_stride = (uint32_t)context->width;
    context->input_format.cb_stride = (uint32_t)context->width / 2;
    context->input_format.cr_stride = (uint32_t)context->width / 2;
    context->input.size = sizeof(context->input);
    context->input.p_buffer = (uint8_t *)&context->input_format;
    context->input.n_alloc_len = sizeof(context->input_format);
    return 0;
}

/* library: explicit override path or NULL for platform defaults. */
NanoSvtAv1 *nano_svt_av1_open(int width, int height, int kbps, int fps, int preset,
                              int realtime, int bt709, const void *library) {
    if (width <= 0 || height <= 0 || kbps <= 0 || fps <= 0) return NULL;
    if ((uint32_t)kbps > UINT32_MAX / 1000) return NULL;
    NanoSvtAv1 *context = calloc(1, sizeof(*context));
    if (!context) return NULL;
    context->width = width;
    context->height = height;
    context->kbps = kbps;
    context->fps = fps;
    context->preset = preset;

#ifdef NANO_SVT_STATIC
    (void)library;
    context->init_handle = svt_av1_enc_init_handle;
    context->set_parameter = svt_av1_enc_set_parameter;
    context->init = svt_av1_enc_init;
    context->send_picture = svt_av1_enc_send_picture;
    context->get_packet = svt_av1_enc_get_packet;
    context->release_out_buffer = svt_av1_enc_release_out_buffer;
    context->deinit = svt_av1_enc_deinit;
    context->deinit_handle = svt_av1_enc_deinit_handle;
#else
    if (library) {
#ifdef _WIN32
        context->library = LoadLibraryExW(library, NULL, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
#else
        context->library = load(library);
#endif
    } else {
        const char *names[] = {
#ifdef _WIN32
            "SvtAv1Enc.dll",
#elif defined(__APPLE__)
            "libSvtAv1Enc.dylib",
            "libSvtAv1Enc.4.dylib",
            "/opt/homebrew/lib/libSvtAv1Enc.dylib",
            "/usr/local/lib/libSvtAv1Enc.dylib",
#else
            "libSvtAv1Enc.so.4",
            "libSvtAv1Enc.so",
#endif
        };
        for (size_t i = 0; i < sizeof(names) / sizeof(names[0]) && !context->library; i++)
            context->library = load(names[i]);
    }
    if (!context->library) goto fail;

    /* Check the runtime before it writes into the caller-sized config.
       Older libraries even have a different init_handle signature. */
    RESOLVE(version, "svt_av1_get_version");
    const char *version = context->version();
    if (!version) goto fail;
    if (*version == 'v') version++;
    char *end;
    long major = strtol(version, &end, 10);
    if (major != SVT_AV1_VERSION_MAJOR || *end != '.') goto fail;
    long minor = strtol(end + 1, &end, 10);
    if (minor != SVT_AV1_VERSION_MINOR || *end != '.') goto fail;

    RESOLVE(init_handle, "svt_av1_enc_init_handle");
    RESOLVE(set_parameter, "svt_av1_enc_set_parameter");
    RESOLVE(init, "svt_av1_enc_init");
    RESOLVE(send_picture, "svt_av1_enc_send_picture");
    RESOLVE(get_packet, "svt_av1_enc_get_packet");
    RESOLVE(release_out_buffer, "svt_av1_enc_release_out_buffer");
    RESOLVE(deinit, "svt_av1_enc_deinit");
    RESOLVE(deinit_handle, "svt_av1_enc_deinit_handle");
#endif

    memset(&context->config, 0, sizeof(context->config));
    if (context->init_handle(&context->handle, &context->config) != EB_ErrorNone) goto fail;
    if (!context->handle) goto fail;
    configure(context, realtime);
    if (bt709) context->config.matrix_coefficients = EB_CICP_MC_BT_709;
    if (start_encoder(context) != 0) goto fail;
    context->initialized = 1;
    if (allocate_input(context) != 0) goto fail;
    return context;

fail:
    nano_svt_av1_close(context);
    return NULL;
}


/* Encodes one I420 frame. Copies planes into the persistent input picture,
   sends it and blocks for the encoded packet. Returns the temporal-unit byte
   count in *bytes (memory owned by the shim, valid until the next call),
   0 when the encoder produced no packet for this input, or a negative error. */
int nano_svt_av1_encode(NanoSvtAv1 *context, const uint8_t *y, const uint8_t *u,
                        const uint8_t *v, int64_t pts, int keyframe, const uint8_t **bytes) {
    if (!context || !y || !u || !v || !bytes) return -1;
    size_t luma = (size_t)context->width * context->height;
    size_t chroma = luma / 4;
    memcpy(context->input_planes, y, luma);
    memcpy(context->input_planes + luma, u, chroma);
    memcpy(context->input_planes + luma + chroma, v, chroma);
    /* n_filled_len is the total sample byte count, not the IO-format struct size. */
    context->input.n_filled_len = (uint32_t)context->input_planes_len;
    context->input.pts = pts;
    context->input.pic_type = EB_AV1_INTER_PICTURE;
    if (keyframe) context->input.pic_type = EB_AV1_KEY_PICTURE;
    context->input.flags = 0;
    context->input.p_app_private = NULL;
    if (context->pending_kbps > 0) {
        context->rate_info.seq_qp = 0;
        context->rate_info.target_bit_rate = (uint32_t)context->pending_kbps * 1000;
        context->rate_node.node_type = RATE_CHANGE_EVENT;
        context->rate_node.data = &context->rate_info;
        context->rate_node.size = sizeof(context->rate_info);
        context->rate_node.next = NULL;
        context->input.p_app_private = &context->rate_node;
    }
    if (context->send_picture(context->handle, &context->input) != EB_ErrorNone) return -2;
    /* Only consume the event once SVT has accepted the picture. */
    context->pending_kbps = 0;

    EbBufferHeaderType *packet = NULL;
    EbErrorType status = context->get_packet(context->handle, &packet, 0);
    if (!packet) return status == EB_NoErrorEmptyQueue ? 0 : -3;
    if (status != EB_ErrorNone || !packet->n_filled_len || !packet->p_buffer) {
        context->release_out_buffer(&packet);
        return -3;
    }

    size_t length = packet->n_filled_len;
    if (length > context->output_capacity) {
        size_t capacity = length + length / 2;
        uint8_t *grown = realloc(context->output, capacity);
        if (!grown) {
            context->release_out_buffer(&packet);
            return -4;
        }
        context->output = grown;
        context->output_capacity = capacity;
    }
    memcpy(context->output, packet->p_buffer, length);
    context->release_out_buffer(&packet);
    *bytes = context->output;
    return (int)length;
}

/* Multiple rate decisions before a picture coalesce to the latest target. */
int nano_svt_av1_set_bitrate(NanoSvtAv1 *context, int kbps) {
    if (!context || kbps <= 0 || (uint32_t)kbps > UINT32_MAX / 1000) return -1;
    /* The library errors out of a rate-change event unless the encoder runs
       RTC low-delay CBR; callers fall back to reconstruction then. */
    if (!context->config.rtc) return -2;
    context->pending_kbps = kbps;
    return 0;
}
