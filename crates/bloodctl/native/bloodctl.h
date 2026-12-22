// The operating system layer under bloodctl. Blood calls these functions and
// makes every decision: protocol, pacing, bitrate, access and sessions.
//
// A handle of 0 means failure. Slices arrive as a pointer and a length.
#pragma once
#include <stddef.h>
#include <stdint.h>

void bc_init(void);
void bc_sleep_us(uint32_t us);
// Monotonic time in units of 100 microseconds. It wraps.
uint32_t bc_stamp(void);

// Addresses are `ip << 16 | port` in host order.
uint64_t bc_udp_open(uint32_t ip, uint32_t port);
int64_t bc_udp_recv(uint64_t h, uint32_t timeout_ms, uint8_t *out, size_t cap, uint64_t *from, size_t n);
int64_t bc_udp_send(uint64_t h, uint64_t to, const uint8_t *data, size_t len);
void bc_udp_close(uint64_t h);

// Host. `scene` is 0 for the real screen, 1 for a game and 2 for scrolling text.
uint64_t bc_video_open(uint32_t display, uint32_t fps, uint32_t kbps, uint32_t scene, uint8_t *err, size_t err_cap);
// Returns the size of the encoded frame, 0 if nothing changed, or -1 if the
// source must be opened again. info = keyframe, width, height, encode
// microseconds, cursor visible.
int64_t bc_video_next(uint64_t h, uint32_t timeout_ms, uint8_t *out, size_t cap, uint32_t *info, size_t n);
void bc_video_control(uint64_t h, uint32_t kbps, uint32_t keyframe);
// Which encoder is in use, as text.
int64_t bc_video_describe(uint64_t h, uint8_t *out, size_t cap);
void bc_video_close(uint64_t h);

// Audio is always 48 kHz stereo signed 16 bit.
uint64_t bc_audio_open(void);
int64_t bc_audio_read(uint64_t h, uint8_t *out, size_t cap);
void bc_audio_close(uint64_t h);

void bc_input_key(uint32_t native, uint32_t down);
void bc_input_move(int32_t dx, int32_t dy);
void bc_input_point(uint32_t display, uint32_t x, uint32_t y);
void bc_input_button(uint32_t button, uint32_t down);
void bc_input_wheel(int32_t dx, int32_t dy);
void bc_input_pad(uint32_t slot, const uint8_t *report, size_t len);
void bc_input_unplug(void);

// Returns -1 when the clipboard has not changed since `seen`.
int64_t bc_clip_get(uint32_t *seen, size_t n, uint8_t *out, size_t cap);
void bc_clip_set(const uint8_t *text, size_t len);

// 1 if the process may capture and control this computer.
uint32_t bc_ready(uint8_t *why, size_t cap);

// Viewer. Open and pump on the main thread. Video and audio come from another.
uint64_t bc_view_open(uint32_t headless, uint8_t *err, size_t err_cap);
// Fills `events` with groups of four: kind | slot << 8, a, b, c.
int64_t bc_view_pump(uint64_t h, uint32_t timeout_ms, int32_t *events, size_t n);
// Returns 0, or -1 when a keyframe is needed. info = width, height, frames
// shown, then the scene's timestamp and 1 if it could be read.
int64_t bc_view_video(uint64_t h, const uint8_t *data, size_t len, uint32_t *info, size_t n);
void bc_view_audio(uint64_t h, const uint8_t *pcm, size_t len);
void bc_view_cursor(uint64_t h, uint32_t visible);
void bc_view_close(uint64_t h);

enum { EV_KEY = 1, EV_MOVE, EV_POINT, EV_BUTTON, EV_WHEEL, EV_BLUR, EV_CLOSE, EV_PAD };
