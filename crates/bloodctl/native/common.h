#pragma once
#include "bloodctl.h"
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static inline void bc_fail(uint8_t *err, size_t cap, const char *text, long code) {
    if (cap) snprintf((char *)err, cap, code ? "%s (0x%08lx)" : "%s", text, (unsigned long)code);
}

typedef struct bc_scene bc_scene;
bc_scene *bc_scene_new(uint32_t kind, uint32_t w, uint32_t h);
void bc_scene_draw(bc_scene *s, uint8_t *bgra, size_t stride);
void bc_scene_free(bc_scene *s);
int bc_scene_read(const uint8_t *luma, size_t stride, uint32_t w, uint32_t h, uint32_t *stamp);
void bc_nv12(const uint8_t *bgra, size_t stride, uint32_t w, uint32_t h, uint8_t *y, uint8_t *uv, size_t out_stride);

// One producer and one consumer of 48 kHz stereo samples.
#define BC_RING 16384u
typedef struct {
    _Atomic uint32_t head, tail;
    int16_t s[BC_RING][2];
    int playing;
} bc_ring;

static inline uint32_t bc_ring_len(bc_ring *r) { return atomic_load(&r->head) - atomic_load(&r->tail); }

static inline void bc_ring_put(bc_ring *r, const int16_t *src, uint32_t n) {
    uint32_t head = atomic_load_explicit(&r->head, memory_order_relaxed);
    uint32_t room = BC_RING - (head - atomic_load_explicit(&r->tail, memory_order_acquire));
    if (n > room) n = room;
    for (uint32_t i = 0; i < n; i++) {
        r->s[(head + i) % BC_RING][0] = src ? src[i * 2] : 0;
        r->s[(head + i) % BC_RING][1] = src ? src[i * 2 + 1] : 0;
    }
    atomic_store_explicit(&r->head, head + n, memory_order_release);
}

static inline uint32_t bc_ring_get(bc_ring *r, int16_t *dst, uint32_t n) {
    uint32_t tail = atomic_load_explicit(&r->tail, memory_order_relaxed);
    uint32_t have = atomic_load_explicit(&r->head, memory_order_acquire) - tail;
    if (n > have) n = have;
    for (uint32_t i = 0; i < n; i++) {
        dst[i * 2] = r->s[(tail + i) % BC_RING][0];
        dst[i * 2 + 1] = r->s[(tail + i) % BC_RING][1];
    }
    atomic_store_explicit(&r->tail, tail + n, memory_order_release);
    return n;
}

// Fills a playback buffer. Waits for 40 ms of sound before it starts, and
// skips ahead when more than 120 ms has piled up.
static inline void bc_ring_play(bc_ring *r, int16_t *dst, uint32_t n) {
    uint32_t have = bc_ring_len(r);
    if (!r->playing && have >= 1920) r->playing = 1;
    if (have > 5760) atomic_fetch_add(&r->tail, have - 1920);
    uint32_t got = r->playing ? bc_ring_get(r, dst, n) : 0;
    if (got < n) {
        r->playing = 0;
        memset(dst + got * 2, 0, (size_t)(n - got) * 4);
    }
}
