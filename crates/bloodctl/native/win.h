#pragma once
#ifndef COBJMACROS
#define COBJMACROS
#endif
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <initguid.h>
#include <d3d11_4.h>
#include <dxgi1_5.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <icodecapi.h>
#include "common.h"

#pragma comment(lib, "avrt.lib")
#pragma comment(lib, "advapi32.lib")
#pragma comment(lib, "d3d11.lib")
#pragma comment(lib, "dxgi.lib")
#pragma comment(lib, "gdi32.lib")
#pragma comment(lib, "mf.lib")
#pragma comment(lib, "mfplat.lib")
#pragma comment(lib, "mfuuid.lib")
#pragma comment(lib, "ole32.lib")
#pragma comment(lib, "setupapi.lib")
#pragma comment(lib, "strmiids.lib")
#pragma comment(lib, "user32.lib")
#pragma comment(lib, "winmm.lib")
#pragma comment(lib, "ws2_32.lib")

#define DROP(p) do { if (p) { IUnknown_Release((IUnknown *)(p)); (p) = NULL; } } while (0)
#define PAIR(a, b) ((UINT64)(a) << 32 | (UINT32)(b))

static inline int64_t win_us(void) {
    static LARGE_INTEGER f;
    LARGE_INTEGER t;
    if (!f.QuadPart) QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&t);
    return t.QuadPart / f.QuadPart * 1000000 + t.QuadPart % f.QuadPart * 1000000 / f.QuadPart;
}

// Converts between BGRA and NV12 on the GPU, scaling to fit.
typedef struct {
    ID3D11VideoDevice *dev;
    ID3D11VideoContext *ctx;
    ID3D11VideoProcessorEnumerator *list;
    ID3D11VideoProcessor *proc;
    UINT iw, ih, ow, oh;
} win_blit;
HRESULT win_blit_size(win_blit *b, ID3D11Device *dev, ID3D11DeviceContext *ctx, UINT iw, UINT ih, UINT ow, UINT oh);
HRESULT win_blit_run(win_blit *b, ID3D11Texture2D *in, UINT slice, ID3D11Texture2D *out, const RECT *src, const RECT *dst, int to_yuv);
void win_blit_free(win_blit *b);
