/* SVT-AV1 encoder shim: compiles against the EbSvtAv1Enc headers but resolves
   every library symbol at runtime through dlopen/LoadLibrary, so nanoctl never
   hard-depends on libSvtAv1Enc being installed. Only scalar values and opaque
   pointers cross the Rust/C ABI; all SVT-AV1 structs stay inside this file. */
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <EbSvtAv1Enc.h>

#ifdef _WIN32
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
    size_t output_len;
    size_t output_capacity;
    int width, height, kbps, fps, preset;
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

static void send_eos(NanoSvtAv1 *context) {
    context->input.n_filled_len = 0;
    context->input.flags = EB_BUFFERFLAG_EOS;
    context->send_picture(context->handle, &context->input);
    context->input.flags = 0;
    for (;;) {
        EbBufferHeaderType *drain = NULL;
        EbErrorType drain_status = context->get_packet(context->handle, &drain, 0);
        if (drain_status != EB_ErrorNone || !drain) break;
        context->release_out_buffer(&drain);
    }
}

void nano_svt_av1_close(NanoSvtAv1 *context) {
    if (!context) return;
    if (context->handle) {
        send_eos(context);
        context->deinit(context->handle);
        context->deinit_handle(context->handle);
    }
    free_input(context);
    free(context->output);
    if (context->library) unload(context->library);
    free(context);
}

static int configure(NanoSvtAv1 *context) {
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
    c->rate_control_mode = 2; /* CBR: the bitrate target is a hard network ceiling */
    c->target_bit_rate = (uint32_t)context->kbps * 1000;
    c->scene_change_detection = 1;
    c->intra_period_length = -1; /* keyframes only on demand */
    c->force_key_frames = 1;
    c->hierarchical_levels = 0;
    c->fast_decode = 1;
    int tune = env_int("NANOCTL_SVT_AV1_TUNE", -1);
    if (tune >= 0) c->tune = (uint8_t)tune;
    /* RTC mode is the measured realtime operating point for interactive
       streaming: same per-frame bit budget, but encode latency drops ~26%,
       throughput rises ~27% and keyframe spikes shrink ~76% versus the
       offline-oriented default, at a barely measurable quality cost. */
    c->rtc = 1;
    int rtc = env_int("NANOCTL_SVT_AV1_RTC", -1);
    if (rtc >= 0) c->rtc = rtc != 0;
    /* Rate-control latency shaping: the VBV buffer bounds how many milliseconds
       of bits the encoder may bank or borrow. Large defaults let keyframes and
       hard scenes spike far above the link budget; interactive streaming wants
       a shallow buffer so frame sizes stay close to the per-frame target. */
    /* Default the VBV to a shallow 500 ms: without a cap the encoder banks
       bits on easy content and splurges them into keyframes that monopolise
       the link on viewer join or loss recovery. Measured on the 1080p text
       scene at a 15 Mbps target, a 500 ms buffer shrinks the largest access
       unit 37% (262 -> 166 KB) and improves per-frame bit adherence while
       SSIM/PSNR stay within run-to-run noise; on the gaming scene, where rtc
       mode already shapes frames tightly, nothing changes. */
    int vbv_ms = env_int("NANOCTL_SVT_AV1_VBV_MS", 500);
    if (vbv_ms > 0) {
        c->maximum_buffer_size_ms = vbv_ms;
        c->starting_buffer_level_ms = vbv_ms / 2;
        c->optimal_buffer_level_ms = vbv_ms / 2;
    }
    int intra_pct = env_int("NANOCTL_SVT_AV1_MAX_INTRA_PCT", -1);
    if (intra_pct > 0) c->max_intra_bitrate_pct = (uint32_t)intra_pct;
    int hier = env_int("NANOCTL_SVT_AV1_HIER_LEVELS", -1);
    if (hier >= 0) c->hierarchical_levels = (uint8_t)hier;
    int grain = env_int("NANOCTL_SVT_AV1_FILM_GRAIN", -1);
    if (grain > 0) {
        c->film_grain_denoise_strength = (uint32_t)grain;
        c->film_grain_denoise_apply = 1;
    }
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
                              const char *library) {
    if (width <= 0 || height <= 0 || kbps <= 0 || fps <= 0) return NULL;
    NanoSvtAv1 *context = calloc(1, sizeof(*context));
    if (!context) return NULL;
    context->width = width;
    context->height = height;
    context->kbps = kbps;
    context->fps = fps;
    context->preset = preset;

    const char *names[8];
    int count = 0;
    int explicit_override = library && library[0];
    if (explicit_override) names[count++] = library;
    /* An explicit override names the exact deployment layout: if it does not
       load, failing loudly beats silently encoding through a different build
       of the library than the operator intended. */
    if (!explicit_override) {
#ifdef _WIN32
        names[count++] = "SvtAv1Enc.dll";
#elif defined(__APPLE__)
        names[count++] = "libSvtAv1Enc.dylib";
        names[count++] = "libSvtAv1Enc.4.dylib";
        names[count++] = "/opt/homebrew/lib/libSvtAv1Enc.dylib";
        names[count++] = "/usr/local/lib/libSvtAv1Enc.dylib";
#else
        names[count++] = "libSvtAv1Enc.so.4";
        names[count++] = "libSvtAv1Enc.so";
#endif
    }
    for (int i = 0; i < count && !context->library; i++) context->library = load(names[i]);
    if (!context->library) goto fail;

    RESOLVE(init_handle, "svt_av1_enc_init_handle");
    RESOLVE(set_parameter, "svt_av1_enc_set_parameter");
    RESOLVE(init, "svt_av1_enc_init");
    RESOLVE(send_picture, "svt_av1_enc_send_picture");
    RESOLVE(get_packet, "svt_av1_enc_get_packet");
    RESOLVE(release_out_buffer, "svt_av1_enc_release_out_buffer");
    RESOLVE(deinit, "svt_av1_enc_deinit");
    RESOLVE(deinit_handle, "svt_av1_enc_deinit_handle");

    memset(&context->config, 0, sizeof(context->config));
    if (context->init_handle(&context->handle, &context->config) != EB_ErrorNone) goto fail;
    if (!context->handle) goto fail;
    configure(context);
    if (start_encoder(context) != 0) goto fail;
    if (allocate_input(context) != 0) goto fail;
    return context;

fail:
    nano_svt_av1_close(context);
    return NULL;
}

static int restart(NanoSvtAv1 *context) {
    /* Signal end-of-stream before teardown: the pipeline is empty by
       construction (every frame is consumed synchronously), so this costs
       nothing, but without it the library logs a scary "deinit called
       without sending EOS" error on every mid-stream retarget. */
    send_eos(context);
    /* A mid-stream bitrate change cannot drain the encoder cleanly, so the
       component is fully torn down and recreated with the updated config. */
    context->deinit(context->handle);
    context->deinit_handle(context->handle);
    context->handle = NULL;
    if (context->init_handle(&context->handle, &context->config) != EB_ErrorNone) return -1;
    if (!context->handle) return -1;
    /* init_handle reloads defaults, so the streaming configuration must be
       reapplied before the bitrate override below. */
    configure(context);
    return start_encoder(context);
}

/* Runtime bitrate change. SVT-AV1 has no mid-stream reconfig, so the encoder
   is deinitialised and reinitialised in place; the next forced keyframe from
   the Rust side re-establishes a clean reference chain. */
int nano_svt_av1_bitrate(NanoSvtAv1 *context, int kbps) {
    if (!context || kbps <= 0) return -1;
    context->kbps = kbps;
    context->config.target_bit_rate = (uint32_t)kbps * 1000;
    return restart(context);
}

/* Combined bitrate+preset reconfigure for the adaptive controller: the preset
   lives in context and is reapplied by configure() inside restart. */
int nano_svt_av1_reconfigure(NanoSvtAv1 *context, int kbps, int preset) {
    if (!context || kbps <= 0 || preset < 0) return -1;
    context->kbps = kbps;
    context->preset = preset;
    context->config.target_bit_rate = (uint32_t)kbps * 1000;
    return restart(context);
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
    if (context->send_picture(context->handle, &context->input) != EB_ErrorNone) return -2;

    EbBufferHeaderType *packet = NULL;
    EbErrorType status = context->get_packet(context->handle, &packet, 1);
    if (status == EB_NoErrorEmptyQueue || !packet) return 0;
    if (status != EB_ErrorNone) return -3;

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
    context->output_len = length;
    context->release_out_buffer(&packet);
    *bytes = context->output;
    return (int)length;
}
