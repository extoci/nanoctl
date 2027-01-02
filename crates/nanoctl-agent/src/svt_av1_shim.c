/* SVT-AV1 is linked statically. Only numbers and opaque pointers cross to Rust. All SVT-AV1 structs
   stay inside this file. */
#include <stdint.h>
#include <stdlib.h>
#include <EbSvtAv1Enc.h>

typedef struct {
    EbComponentType *handle;
    int initialized;
    EbSvtAv1EncConfiguration config;
    int width, height, kbps, fps, preset;
    /* Bitrate retarget queued by nano_svt_av1_set_bitrate: attached to the next
       input as a RATE_CHANGE_EVENT private-data node so the rate control
       follows without reconstructing the encoder or forcing a keyframe. */
    int pending_kbps;
    SvtAv1RateInfo rate_info;
    EbPrivDataNode rate_node;
} NanoSvtAv1;

/* Every submitted frame has already been consumed in low-delay mode.
   Stop at the EOS packet because another get_packet would block. */
static void finish_encoder(NanoSvtAv1 *context) {
    EbBufferHeaderType eos = {0};
    eos.size = sizeof(eos);
    eos.flags = EB_BUFFERFLAG_EOS;
    if (svt_av1_enc_send_picture(context->handle, &eos) != EB_ErrorNone) return;
    for (;;) {
        EbBufferHeaderType *packet = NULL;
        EbErrorType status = svt_av1_enc_get_packet(context->handle, &packet, 1);
        if (!packet) return;
        int done = (packet->flags & EB_BUFFERFLAG_EOS) != 0;
        svt_av1_enc_release_out_buffer(&packet);
        if (done || status != EB_ErrorNone) return;
    }
}

void nano_svt_av1_close(NanoSvtAv1 *context) {
    if (!context) return;
    if (context->handle) {
        if (context->initialized) {
            finish_encoder(context);
            svt_av1_enc_deinit(context->handle);
        }
        svt_av1_enc_deinit_handle(context->handle);
    }
    free(context);
}

static void configure(NanoSvtAv1 *context, int realtime) {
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
    c->rtc = realtime != 0;
    /* RTC alone can increase the initial burst on high-motion content. */
    if (realtime) c->max_intra_bitrate_pct = 100;
}

static int start_encoder(NanoSvtAv1 *context) {
    if (svt_av1_enc_set_parameter(context->handle, &context->config) != EB_ErrorNone) return -1;
    if (svt_av1_enc_init(context->handle) != EB_ErrorNone) return -1;
    return 0;
}

NanoSvtAv1 *nano_svt_av1_open(int width, int height, int kbps, int fps, int preset,
                              int realtime) {
    if (width <= 0 || height <= 0 || kbps <= 0 || fps <= 0) return NULL;
    if ((uint32_t)kbps > UINT32_MAX / 1000) return NULL;
    NanoSvtAv1 *context = calloc(1, sizeof(*context));
    if (!context) return NULL;
    context->width = width;
    context->height = height;
    context->kbps = kbps;
    context->fps = fps;
    context->preset = preset;

    if (svt_av1_enc_init_handle(&context->handle, &context->config) != EB_ErrorNone) goto fail;
    if (!context->handle) goto fail;
    configure(context, realtime);
    if (start_encoder(context) != 0) goto fail;
    context->initialized = 1;
    return context;

fail:
    nano_svt_av1_close(context);
    return NULL;
}

/* SVT copies the planes during send_picture. Keep the borrowed pointers local
   and hand the encoded packet to the caller before releasing it back to SVT. */
int nano_svt_av1_encode(NanoSvtAv1 *context, const uint8_t *y, const uint8_t *u,
                        const uint8_t *v, int64_t pts, int keyframe,
                        void (*write_packet)(void *, const uint8_t *, size_t), void *user) {
    if (!context || !y || !u || !v || !write_packet || !user) return -1;
    EbSvtIOFormat planes = {0};
    planes.luma = (uint8_t *)y;
    planes.cb = (uint8_t *)u;
    planes.cr = (uint8_t *)v;
    planes.y_stride = (uint32_t)context->width;
    planes.cb_stride = planes.cr_stride = planes.y_stride / 2;
    EbBufferHeaderType input = {0};
    input.size = sizeof(input);
    input.p_buffer = (uint8_t *)&planes;
    input.n_alloc_len = sizeof(planes);
    input.n_filled_len = (uint32_t)((size_t)context->width * context->height * 3 / 2);
    input.pts = pts;
    input.pic_type = EB_AV1_INTER_PICTURE;
    if (keyframe) {
        input.pic_type = EB_AV1_KEY_PICTURE;
    }
    if (context->pending_kbps > 0) {
        context->rate_info.seq_qp = 0;
        context->rate_info.target_bit_rate = (uint32_t)context->pending_kbps * 1000;
        context->rate_node.node_type = RATE_CHANGE_EVENT;
        context->rate_node.data = &context->rate_info;
        context->rate_node.size = sizeof(context->rate_info);
        context->rate_node.next = NULL;
        input.p_app_private = &context->rate_node;
    }
    if (svt_av1_enc_send_picture(context->handle, &input) != EB_ErrorNone) return -2;
    /* Only consume the event once SVT has accepted the picture. */
    context->pending_kbps = 0;

    EbBufferHeaderType *packet = NULL;
    EbErrorType status = svt_av1_enc_get_packet(context->handle, &packet, 0);
    if (!packet) return status == EB_NoErrorEmptyQueue ? 0 : -3;
    if (status != EB_ErrorNone || !packet->n_filled_len || !packet->p_buffer) {
        svt_av1_enc_release_out_buffer(&packet);
        return -3;
    }

    size_t length = packet->n_filled_len;
    write_packet(user, packet->p_buffer, length);
    svt_av1_enc_release_out_buffer(&packet);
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
