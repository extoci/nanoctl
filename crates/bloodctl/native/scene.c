// Test scenes that are at least as hard to encode as real use, with the time
// drawn into the picture so the viewer can measure the real delay.
#include "common.h"

struct bc_scene {
    uint32_t kind, w, h, frame, noise;
    uint32_t *art; // SIZE x SIZE
};
#define SIZE 2048u
#define BLOCK 32u

static uint32_t hash(uint32_t x) {
    x = (x ^ (x >> 16)) * 0x45d9f3bu;
    x = (x ^ (x >> 16)) * 0x45d9f3bu;
    return x ^ (x >> 16);
}

static float lattice(uint32_t x, uint32_t y, uint32_t n) { return (float)(hash((x % n) * 7919u + (y % n) * 104729u + n) & 255u); }

static float smooth(uint32_t x, uint32_t y, uint32_t cell) {
    uint32_t n = SIZE / cell, cx = x / cell, cy = y / cell;
    float fx = (float)(x % cell) / (float)cell, fy = (float)(y % cell) / (float)cell;
    float a = lattice(cx, cy, n) * (1 - fx) + lattice(cx + 1, cy, n) * fx;
    float b = lattice(cx, cy + 1, n) * (1 - fx) + lattice(cx + 1, cy + 1, n) * fx;
    return a * (1 - fy) + b * fy;
}

bc_scene *bc_scene_new(uint32_t kind, uint32_t w, uint32_t h) {
    bc_scene *s = calloc(1, sizeof *s);
    s->kind = kind;
    s->w = w;
    s->h = h;
    s->noise = 1;
    s->art = malloc((size_t)SIZE * SIZE * 4);
    for (uint32_t y = 0; y < SIZE; y++)
        for (uint32_t x = 0; x < SIZE; x++) {
            uint32_t *p = &s->art[y * SIZE + x];
            if (kind == 2) {
                // Lines of small dark glyphs on a light page.
                uint32_t row = y / 20, col = x / 9, gx = x % 9, gy = y % 20;
                uint32_t bits = hash(row * 5449u + col), word = hash(row * 31u + col / 6) % 6;
                int ink = gx < 7 && gy >= 4 && gy < 15 && col % 6 != word && (bits >> ((gx / 2) + (gy - 4) / 2 * 4)) & 1u;
                *p = ink ? 0xff202428u : 0xfffafafau;
            } else {
                float v = smooth(x, y, 128) * .5f + smooth(x, y, 32) * .3f + smooth(x, y, 8) * .2f;
                uint32_t g = (uint32_t)v, fine = hash(y * SIZE + x) & 15u;
                *p = 0xff000000u | ((g * 3 / 4 + fine) << 16) | ((g + fine > 255 ? 255 : g + fine) << 8) | (g / 2 + fine);
            }
        }
    return s;
}

static void copy_row(bc_scene *s, uint32_t *dst, uint32_t sx, uint32_t sy) {
    const uint32_t *src = &s->art[(sy % SIZE) * SIZE];
    for (uint32_t x = 0; x < s->w;) {
        uint32_t at = (sx + x) % SIZE, n = SIZE - at;
        if (n > s->w - x) n = s->w - x;
        memcpy(dst + x, src + at, (size_t)n * 4);
        x += n;
    }
}

static void stamp(uint8_t *bgra, size_t stride, uint32_t value) {
    uint8_t check = (uint8_t)(value ^ value >> 8 ^ value >> 16 ^ value >> 24 ^ 0x5a);
    uint64_t bits = (uint64_t)check << 32 | value;
    for (uint32_t i = 0; i < 40; i++) {
        uint32_t color = bits >> i & 1 ? 0xffffffffu : 0xff000000u;
        for (uint32_t y = 0; y < BLOCK; y++) {
            uint32_t *row = (uint32_t *)(bgra + (i / 20 * BLOCK + y) * stride) + i % 20 * BLOCK;
            for (uint32_t x = 0; x < BLOCK; x++) row[x] = color;
        }
    }
}

void bc_scene_draw(bc_scene *s, uint8_t *bgra, size_t stride) {
    uint32_t t = s->frame++;
    for (uint32_t y = 0; y < s->h; y++) {
        uint32_t *row = (uint32_t *)(bgra + y * stride);
        if (s->kind == 2) copy_row(s, row, 0, y + t * 24);
        // The camera pans fast, and the far half moves slower than the near one.
        else if (y < s->h / 3) copy_row(s, row, t * 6, y + t);
        else copy_row(s, row, t * 22, y * 2 + t * 5);
    }
    if (s->kind == 1) {
        for (uint32_t i = 0; i < 24; i++) {
            uint32_t size = 40 + hash(i) % 120, color = 0xff000000u | hash(i * 77u);
            uint32_t x0 = (hash(i * 3u) + t * (4 + i % 17)) % (s->w - size), y0 = (hash(i * 5u) + t * (2 + i % 9)) % (s->h - size);
            for (uint32_t y = 0; y < size; y++) {
                uint32_t *row = (uint32_t *)(bgra + (y0 + y) * stride) + x0;
                for (uint32_t x = 0; x < size; x++) row[x] = color ^ (s->art[(y + i * 64) * SIZE + x] & 0x3f3f3fu);
            }
        }
        // Sparks, which no encoder can predict.
        for (uint32_t i = 0; i < 6000; i++) {
            s->noise = s->noise * 1664525u + 1013904223u;
            uint32_t x = (s->noise >> 8) % (s->w - 2), y = hash(s->noise) % (s->h - 2);
            uint32_t *p = (uint32_t *)(bgra + y * stride) + x;
            p[0] = p[1] = 0xffffe0a0u;
        }
    }
    stamp(bgra, stride, bc_stamp());
}

void bc_scene_free(bc_scene *s) {
    if (s) free(s->art);
    free(s);
}

int bc_scene_read(const uint8_t *luma, size_t stride, uint32_t w, uint32_t h, uint32_t *value) {
    if (w < 20 * BLOCK || h < 2 * BLOCK) return 0;
    uint64_t bits = 0;
    for (uint32_t i = 0; i < 40; i++) {
        uint32_t sum = 0;
        for (uint32_t y = 12; y < 20; y++)
            for (uint32_t x = 12; x < 20; x++) sum += luma[(i / 20 * BLOCK + y) * stride + i % 20 * BLOCK + x];
        if (sum / 64 > 125) bits |= 1ull << i;
    }
    *value = (uint32_t)bits;
    uint8_t check = (uint8_t)(*value ^ *value >> 8 ^ *value >> 16 ^ *value >> 24 ^ 0x5a);
    return check == (uint8_t)(bits >> 32);
}

// BT.709, limited range.
#ifdef __x86_64__
__attribute__((target("avx2")))
#endif
void bc_nv12(const uint8_t *bgra, size_t stride, uint32_t w, uint32_t h, uint8_t *yp, uint8_t *uv, size_t out) {
    for (uint32_t y = 0; y < h; y++) {
        const uint8_t *restrict p = bgra + y * stride;
        uint8_t *restrict d = yp + y * out;
        for (uint32_t x = 0; x < w; x++) d[x] = (uint8_t)(16 + ((47 * p[x * 4 + 2] + 157 * p[x * 4 + 1] + 16 * p[x * 4] + 128) >> 8));
    }
    for (uint32_t y = 0; y < h / 2; y++) {
        const uint8_t *restrict a = bgra + y * 2 * stride, *restrict b = a + stride;
        uint8_t *restrict d = uv + y * out;
        for (uint32_t x = 0; x < w / 2; x++) {
            int bl = a[x * 8] + a[x * 8 + 4] + b[x * 8] + b[x * 8 + 4];
            int g = a[x * 8 + 1] + a[x * 8 + 5] + b[x * 8 + 1] + b[x * 8 + 5];
            int r = a[x * 8 + 2] + a[x * 8 + 6] + b[x * 8 + 2] + b[x * 8 + 6];
            d[x * 2] = (uint8_t)(128 + ((-26 * r - 86 * g + 112 * bl + 512) >> 10));
            d[x * 2 + 1] = (uint8_t)(128 + ((112 * r - 102 * g - 10 * bl + 512) >> 10));
        }
    }
}
