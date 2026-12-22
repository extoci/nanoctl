// Stands in for the screen, encoder and window when testing on Linux, which
// bloodctl does not support. "Encoded" frames are a timestamp and a checksum.
#define _GNU_SOURCE
#include "common.h"
#include <time.h>
#include <unistd.h>

static uint64_t now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ull + (uint64_t)t.tv_nsec;
}
void bc_init(void) {}
void bc_sleep_us(uint32_t us) { usleep(us); }
uint32_t bc_stamp(void) { return (uint32_t)(now_ns() / 100000); }

typedef struct { uint32_t fps, kbps, n, key; uint64_t next; } source;
uint64_t bc_video_open(uint32_t display, uint32_t fps, uint32_t kbps, uint32_t scene, uint8_t *err, size_t cap) {
    if (!scene) return bc_fail(err, cap, "Linux has no screen capture", 0), 0;
    source *s = calloc(1, sizeof *s);
    *s = (source){fps, kbps, display * 0, 1, now_ns()};
    return (uint64_t)(uintptr_t)s;
}
static uint32_t sum(const uint8_t *p, size_t n) {
    uint32_t h = 2166136261u;
    for (size_t i = 0; i < n; i++) h = (h ^ p[i]) * 16777619u;
    return h;
}
int64_t bc_video_next(uint64_t h, uint32_t timeout_ms, uint8_t *out, size_t cap, uint32_t *info, size_t n) {
    source *s = (source *)(uintptr_t)h;
    (void)timeout_ms;
    uint64_t t = now_ns();
    if (t < s->next) usleep((useconds_t)((s->next - t) / 1000));
    s->next += 1000000000ull / s->fps;
    size_t len = s->kbps * 125u / s->fps;
    len = len / 2 + (s->n * 7919u) % (len + 1);
    if (s->key) len = len * 4;
    if (len < 16) len = 16;
    if (len > cap) len = cap;
    for (size_t i = 12; i < len; i++) out[i] = (uint8_t)(i * 31 + s->n);
    uint32_t head[2] = {bc_stamp(), s->key};
    memcpy(out + 4, head, 8);
    head[0] = sum(out + 4, len - 4);
    memcpy(out, head, 4);
    if (n >= 5) info[0] = s->key, info[1] = 1920, info[2] = 1080, info[3] = 0, info[4] = 1;
    s->key = 0;
    s->n++;
    return (int64_t)len;
}
void bc_video_control(uint64_t h, uint32_t kbps, uint32_t key) {
    source *s = (source *)(uintptr_t)h;
    s->kbps = kbps;
    s->key |= key;
}
int64_t bc_video_describe(uint64_t h, uint8_t *out, size_t cap) { return (void)h, snprintf((char *)out, cap, "test double"); }
void bc_video_close(uint64_t h) { free((void *)(uintptr_t)h); }

uint64_t bc_audio_open(void) { return 1; }
int64_t bc_audio_read(uint64_t h, uint8_t *out, size_t cap) { return (void)h, (void)out, (void)cap, 0; }
void bc_audio_close(uint64_t h) { (void)h; }
void bc_input_key(uint32_t native, uint32_t down) { printf("key %u %u\n", native, down); }
void bc_input_move(int32_t dx, int32_t dy) { printf("move %d %d\n", dx, dy); }
void bc_input_point(uint32_t d, uint32_t x, uint32_t y) { printf("point %u %u %u\n", d, x, y); }
void bc_input_button(uint32_t b, uint32_t down) { printf("button %u %u\n", b, down); }
void bc_input_wheel(int32_t dx, int32_t dy) { printf("wheel %d %d\n", dx, dy); }
void bc_input_pad(uint32_t slot, const uint8_t *r, size_t len) { (void)r; printf("pad %u %zu\n", slot, len); }
void bc_input_unplug(void) {}
int64_t bc_clip_get(uint32_t *seen, size_t n, uint8_t *out, size_t cap) { return (void)seen, (void)n, (void)out, (void)cap, -1; }
void bc_clip_set(const uint8_t *t, size_t len) { (void)t; printf("clip %zu\n", len); }
uint32_t bc_ready(uint8_t *why, size_t cap) { return bc_fail(why, cap, "bloodctl does not support Linux", 0), 0; }

typedef struct { uint32_t shown, synced, input; } view;
uint64_t bc_view_open(uint32_t headless, uint8_t *err, size_t cap) {
    if (!headless) return bc_fail(err, cap, "Linux has no viewer window", 0), 0;
    return (uint64_t)(uintptr_t)calloc(1, sizeof(view));
}
int64_t bc_view_pump(uint64_t h, uint32_t timeout_ms, int32_t *e, size_t n) {
    view *v = (view *)(uintptr_t)h;
    usleep(timeout_ms * 1000);
    if (!v->shown || v->input >= 4 || n < 8) return 0;
    v->input++;
    e[0] = EV_KEY, e[1] = 4, e[2] = v->input & 1, e[3] = 0;
    e[4] = EV_MOVE, e[5] = 3, e[6] = -2, e[7] = 0;
    return 2;
}
int64_t bc_view_video(uint64_t h, const uint8_t *data, size_t len, uint32_t *info, size_t n) {
    view *v = (view *)(uintptr_t)h;
    uint32_t head[3];
    if (len < 12) return -1;
    memcpy(head, data, 12);
    if (head[2]) v->synced = 1;
    if (!v->synced || sum(data + 4, len - 4) != head[0]) return v->synced = 0, -1;
    v->shown++;
    if (n >= 5) info[0] = 1920, info[1] = 1080, info[2] = v->shown, info[3] = head[1], info[4] = 1;
    return 0;
}
void bc_view_audio(uint64_t h, const uint8_t *pcm, size_t len) { (void)h, (void)pcm, (void)len; }
void bc_view_cursor(uint64_t h, uint32_t visible) { (void)h, (void)visible; }
void bc_view_close(uint64_t h) { free((void *)(uintptr_t)h); }
