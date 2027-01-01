// One codec instance per stream. The worker isolates driver and decoder crashes.
// All integers on the local pipes are 32-bit little endian. stdout is binary.
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <vector>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif
#ifndef DECODE_ONLY
#include "solo_av2_api.h"
#endif
extern "C" {
#include <dav2d/dav2d.h>
}

static bool read_bytes(void *p, size_t n) { return fread(p, 1, n, stdin) == n; }
static bool write_bytes(const void *p, size_t n) { return fwrite(p, 1, n, stdout) == n; }
static bool valid(uint32_t w, uint32_t h) {
    return w >= 16 && h >= 16 && w <= 8192 && h <= 8192 && !((w | h) & 1);
}

#ifndef DECODE_ONLY
static int encode() {
    uint32_t header[4];
    if (!read_bytes(header, sizeof header) || !valid(header[0], header[1])) return 1;
    SoloAv2Config cfg{};
    solo_av2_config_default(&cfg);
    cfg.width = header[0];
    cfg.height = header[1];
    cfg.fps_num = header[2];
    cfg.fps_den = 1;
    cfg.kbps = header[3];
    cfg.asset_dir = ".";
    cfg.preset = "fast";
    char error[512]{};
    auto *enc = solo_av2_create(&cfg, error, sizeof error);
    if (!enc) { fprintf(stderr, "%s\n", error); return 1; }
    const auto n = cfg.width * cfg.height;
    std::vector<uint8_t> pixels(n + n / 2);
    uint32_t request[2];
    while (read_bytes(request, sizeof request)) {
        if (!read_bytes(pixels.data(), pixels.size())) return 1;
        if (cfg.kbps != request[0]) {
            if (solo_av2_update_bitrate(enc, request[0])) return 1;
            cfg.kbps = request[0];
        }
        SoloAv2Packet packet{};
        auto *y = pixels.data();
        if (solo_av2_encode_i420(enc, y, cfg.width, y+n, cfg.width/2,
                y+n+n/4, cfg.width/2, request[1] != 0, &packet, error, sizeof error)) {
            fprintf(stderr, "%s\n", error);
            return 1;
        }
        uint8_t key = packet.is_keyframe != 0;
        if (!write_bytes(&packet.size, 4) || !write_bytes(&key, 1) ||
            !write_bytes(packet.data, packet.size) || fflush(stdout)) return 1;
    }
    solo_av2_destroy(enc);
    return 0;
}

#endif

static int decode() {
    Dav2dSettings s;
    dav2d_default_settings(&s);
    s.max_frame_delay = 1;
    s.frame_size_limit = 8192 * 8192;
    Dav2dContext *ctx = nullptr;
    if (dav2d_open(&ctx, &s)) return 1;
    uint32_t size;
    std::vector<uint8_t> uv;
    while (read_bytes(&size, 4)) {
        if (!size || size > 32 * 1024 * 1024) return 1;
        Dav2dData data{};
        auto *dst = dav2d_data_create(&data, size);
        if (!dst || !read_bytes(dst, size) || dav2d_send_data(ctx, &data)) return 1;
        Dav2dPicture p{};
        if (dav2d_get_picture(ctx, &p)) return 1;
        const uint32_t w = p.p.w, h = p.p.h;
        if (!valid(w,h) || p.p.layout != DAV2D_PIXEL_LAYOUT_I420 || p.p.bpc != 8) return 1;
        if (!write_bytes(&w, 4) || !write_bytes(&h, 4)) return 1;
        for (uint32_t r=0; r<h; ++r)
            if (!write_bytes(static_cast<uint8_t*>(p.data[0])+r*p.stride[0], w)) return 1;
        uv.resize(w*h/2);
        for (uint32_t r=0; r<h/2; ++r) {
            auto *u = static_cast<uint8_t*>(p.data[1])+r*p.stride[1];
            auto *v = static_cast<uint8_t*>(p.data[2])+r*p.stride[1];
            for (uint32_t x=0; x<w/2; ++x) {
                uv[r*w+2*x] = u[x];
                uv[r*w+2*x+1] = v[x];
            }
        }
        dav2d_picture_unref(&p);
        if (!write_bytes(uv.data(), uv.size()) || fflush(stdout)) return 1;
    }
    dav2d_close(&ctx);
    return 0;
}

int main(int argc, char **argv) {
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
#ifndef DECODE_ONLY
    if (argc == 2 && !strcmp(argv[1], "encode")) return encode();
#endif
    if (argc == 2 && !strcmp(argv[1], "decode")) return decode();
    return 1;
}
