// Screen capture (DXGI) and H.264 encoding (Media Foundation).
#include "win.h"

DEFINE_GUID(K_LowLatency, 0x9c27891a, 0xed7a, 0x40e1, 0x88, 0xe8, 0xb2, 0x27, 0x27, 0xa0, 0x24, 0xee);
DEFINE_GUID(K_RateMode, 0x1c0608e9, 0x370c, 0x4710, 0x8a, 0x58, 0xcb, 0x61, 0x81, 0xc4, 0x24, 0x23);
DEFINE_GUID(K_BitRate, 0xf7222374, 0x2144, 0x4815, 0xb5, 0x50, 0xa3, 0x7f, 0x8e, 0x12, 0xee, 0x52);
DEFINE_GUID(K_GopSize, 0x95f31b26, 0x95a4, 0x41aa, 0x93, 0x03, 0x24, 0x6a, 0x7f, 0xc6, 0xee, 0xf1);
DEFINE_GUID(K_BFrames, 0x8d390aac, 0xdc5c, 0x4200, 0xb5, 0x7f, 0x81, 0x4d, 0x04, 0xba, 0xba, 0xb2);
DEFINE_GUID(K_ForceKey, 0x398c1b98, 0x8353, 0x475a, 0x9e, 0xf2, 0x8f, 0x26, 0x5d, 0x26, 0x03, 0x45);
DEFINE_GUID(K_Speed, 0x98332df8, 0x03cd, 0x476b, 0x89, 0xfa, 0x3f, 0x9e, 0x44, 0x2d, 0xec, 0x9f);
DEFINE_GUID(K_Cabac, 0xee6cad62, 0xd305, 0x4248, 0xa5, 0x0e, 0xe1, 0xb2, 0x55, 0xf7, 0xca, 0xf8);
DEFINE_GUID(K_Threads, 0xb0c8bf60, 0x16f7, 0x4951, 0xa3, 0x0b, 0x1d, 0xb1, 0x60, 0x92, 0x93, 0xd6);
DEFINE_GUID(K_SoftEncoder, 0x6ca50344, 0x051a, 0x4ded, 0x97, 0x79, 0xa4, 0x33, 0x05, 0x16, 0x5e, 0x35);

HRESULT win_blit_size(win_blit *b, ID3D11Device *dev, ID3D11DeviceContext *ctx, UINT iw, UINT ih, UINT ow, UINT oh) {
    if (b->proc && b->iw == iw && b->ih == ih && b->ow == ow && b->oh == oh) return S_OK;
    win_blit_free(b);
    HRESULT hr = ID3D11Device_QueryInterface(dev, &IID_ID3D11VideoDevice, (void **)&b->dev);
    if (SUCCEEDED(hr)) hr = ID3D11DeviceContext_QueryInterface(ctx, &IID_ID3D11VideoContext, (void **)&b->ctx);
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC d = {
        .InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        .InputFrameRate = {60, 1}, .InputWidth = iw, .InputHeight = ih,
        .OutputFrameRate = {60, 1}, .OutputWidth = ow, .OutputHeight = oh,
        .Usage = D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    };
    if (SUCCEEDED(hr)) hr = ID3D11VideoDevice_CreateVideoProcessorEnumerator(b->dev, &d, &b->list);
    if (SUCCEEDED(hr)) hr = ID3D11VideoDevice_CreateVideoProcessor(b->dev, b->list, 0, &b->proc);
    if (FAILED(hr)) return win_blit_free(b), hr;
    b->iw = iw, b->ih = ih, b->ow = ow, b->oh = oh;
    return S_OK;
}

HRESULT win_blit_run(win_blit *b, ID3D11Texture2D *in, UINT slice, ID3D11Texture2D *out, const RECT *src, const RECT *dst, int to_yuv) {
    ID3D11VideoProcessorInputView *iv = NULL;
    ID3D11VideoProcessorOutputView *ov = NULL;
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC id = {.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D, .Texture2D = {0, slice}};
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC od = {.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D};
    HRESULT hr = ID3D11VideoDevice_CreateVideoProcessorInputView(b->dev, (ID3D11Resource *)in, b->list, &id, &iv);
    if (SUCCEEDED(hr)) hr = ID3D11VideoDevice_CreateVideoProcessorOutputView(b->dev, (ID3D11Resource *)out, b->list, &od, &ov);
    if (SUCCEEDED(hr)) {
        // BT.709 with limited range on the YUV side and full range on the RGB side.
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE yuv = {.YCbCr_Matrix = 1, .Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235};
        D3D11_VIDEO_PROCESSOR_COLOR_SPACE rgb = {.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255};
        ID3D11VideoContext_VideoProcessorSetStreamColorSpace(b->ctx, b->proc, 0, to_yuv ? &rgb : &yuv);
        ID3D11VideoContext_VideoProcessorSetOutputColorSpace(b->ctx, b->proc, to_yuv ? &yuv : &rgb);
        ID3D11VideoContext_VideoProcessorSetStreamFrameFormat(b->ctx, b->proc, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        ID3D11VideoContext_VideoProcessorSetStreamAutoProcessingMode(b->ctx, b->proc, 0, FALSE);
        ID3D11VideoContext_VideoProcessorSetStreamSourceRect(b->ctx, b->proc, 0, src != NULL, src);
        ID3D11VideoContext_VideoProcessorSetStreamDestRect(b->ctx, b->proc, 0, dst != NULL, dst);
        D3D11_VIDEO_PROCESSOR_STREAM s = {.Enable = TRUE, .pInputSurface = iv};
        hr = ID3D11VideoContext_VideoProcessorBlt(b->ctx, b->proc, ov, 0, 1, &s);
    }
    DROP(iv);
    DROP(ov);
    return hr;
}

void win_blit_free(win_blit *b) {
    DROP(b->proc);
    DROP(b->list);
    DROP(b->ctx);
    DROP(b->dev);
}

typedef struct {
    ID3D11Device *dev;
    ID3D11DeviceContext *ctx;
    IDXGIOutputDuplication *dup;
    ID3D11Texture2D *last, *staging;
    IMFDXGIDeviceManager *manager;
    win_blit blit;
    IMFTransform *enc;
    IMFMediaEventGenerator *events;
    ICodecAPI *codec;
    bc_scene *scene;
    uint8_t *bgra;
    UINT w, h, ew, eh, fps, kbps, want;
    int gpu, async, key, have, still, cursor, needs;
    int64_t next_us, pts;
    char name[96];
} video;

static void set_u32(ICodecAPI *c, const GUID *key, ULONG value) {
    VARIANT v = {.vt = VT_UI4, .ulVal = value};
    if (c) ICodecAPI_SetValue(c, key, &v);
}

static void set_bool(ICodecAPI *c, const GUID *key, int value) {
    VARIANT v = {.vt = VT_BOOL, .boolVal = value ? VARIANT_TRUE : VARIANT_FALSE};
    if (c) ICodecAPI_SetValue(c, key, &v);
}

static HRESULT set_types(video *v) {
    IMFMediaType *out = NULL, *in = NULL;
    HRESULT hr = MFCreateMediaType(&out);
    if (FAILED(hr)) return hr;
    IMFMediaType_SetGUID(out, &MF_MT_MAJOR_TYPE, &MFMediaType_Video);
    IMFMediaType_SetGUID(out, &MF_MT_SUBTYPE, &MFVideoFormat_H264);
    IMFMediaType_SetUINT32(out, &MF_MT_AVG_BITRATE, v->kbps * 1000);
    IMFMediaType_SetUINT32(out, &MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
    IMFMediaType_SetUINT32(out, &MF_MT_MPEG2_PROFILE, 100);
    IMFMediaType_SetUINT64(out, &MF_MT_FRAME_SIZE, PAIR(v->ew, v->eh));
    IMFMediaType_SetUINT64(out, &MF_MT_FRAME_RATE, PAIR(v->fps, 1));
    IMFMediaType_SetUINT64(out, &MF_MT_PIXEL_ASPECT_RATIO, PAIR(1, 1));
    hr = IMFTransform_SetOutputType(v->enc, 0, out, 0);
    if (SUCCEEDED(hr)) hr = MFCreateMediaType(&in);
    if (SUCCEEDED(hr)) {
        IMFMediaType_SetGUID(in, &MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        IMFMediaType_SetGUID(in, &MF_MT_SUBTYPE, &MFVideoFormat_NV12);
        IMFMediaType_SetUINT32(in, &MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        IMFMediaType_SetUINT64(in, &MF_MT_FRAME_SIZE, PAIR(v->ew, v->eh));
        IMFMediaType_SetUINT64(in, &MF_MT_FRAME_RATE, PAIR(v->fps, 1));
        IMFMediaType_SetUINT64(in, &MF_MT_PIXEL_ASPECT_RATIO, PAIR(1, 1));
        hr = IMFTransform_SetInputType(v->enc, 0, in, 0);
    }
    DROP(out);
    DROP(in);
    return hr;
}

static void drop_encoder(video *v) {
    DROP(v->codec);
    DROP(v->events);
    DROP(v->enc);
}

static HRESULT start_encoder(video *v) {
    v->async = v->needs = 0;
    IMFAttributes *a = NULL;
    if (SUCCEEDED(IMFTransform_GetAttributes(v->enc, &a))) {
        UINT32 on = 0;
        IMFAttributes_GetUINT32(a, &MF_TRANSFORM_ASYNC, &on);
        v->async = on != 0;
        if (on) IMFAttributes_SetUINT32(a, &MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
        IMFAttributes_SetUINT32(a, &K_LowLatency, TRUE);
        DROP(a);
    }
    HRESULT hr = S_OK;
    if (v->gpu) hr = IMFTransform_ProcessMessage(v->enc, MFT_MESSAGE_SET_D3D_MANAGER, (ULONG_PTR)v->manager);
    IMFTransform_QueryInterface(v->enc, &IID_ICodecAPI, (void **)&v->codec);
    set_u32(v->codec, &K_RateMode, 0); // constant bitrate
    set_u32(v->codec, &K_BitRate, v->kbps * 1000);
    set_u32(v->codec, &K_BFrames, 0);
    set_u32(v->codec, &K_GopSize, v->fps * 60);
    set_bool(v->codec, &K_LowLatency, 1);
    if (!v->gpu) {
        // Without a GPU, speed matters more than size.
        SYSTEM_INFO cpu;
        GetSystemInfo(&cpu);
        set_u32(v->codec, &K_Speed, 0);
        set_bool(v->codec, &K_Cabac, 0);
        set_u32(v->codec, &K_Threads, cpu.dwNumberOfProcessors < 8 ? cpu.dwNumberOfProcessors : 8);
    }
    if (SUCCEEDED(hr)) hr = set_types(v);
    if (SUCCEEDED(hr) && v->async) hr = IMFTransform_QueryInterface(v->enc, &IID_IMFMediaEventGenerator, (void **)&v->events);
    if (SUCCEEDED(hr)) hr = IMFTransform_ProcessMessage(v->enc, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    if (SUCCEEDED(hr)) hr = IMFTransform_ProcessMessage(v->enc, MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    return hr;
}

static HRESULT open_encoder(video *v) {
    HRESULT hr = E_FAIL;
    if (v->gpu) {
        MFT_REGISTER_TYPE_INFO in = {MFMediaType_Video, MFVideoFormat_NV12}, out = {MFMediaType_Video, MFVideoFormat_H264};
        IMFActivate **list = NULL;
        UINT32 count = 0;
        MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, &in, &out, &list, &count);
        int done = 0;
        for (UINT32 i = 0; i < count; i++) {
            if (!done && SUCCEEDED(IMFActivate_ActivateObject(list[i], &IID_IMFTransform, (void **)&v->enc))) {
                hr = start_encoder(v);
                done = SUCCEEDED(hr);
                if (done) {
                    WCHAR text[80] = L"";
                    IMFActivate_GetString(list[i], &MFT_FRIENDLY_NAME_Attribute, text, 80, NULL);
                    WideCharToMultiByte(CP_UTF8, 0, text, -1, v->name, sizeof v->name, NULL, NULL);
                } else drop_encoder(v);
            }
            DROP(list[i]);
        }
        CoTaskMemFree(list);
        if (done) return S_OK;
        v->gpu = 0;
    }
    hr = CoCreateInstance(&K_SoftEncoder, NULL, CLSCTX_INPROC_SERVER, &IID_IMFTransform, (void **)&v->enc);
    if (SUCCEEDED(hr)) hr = start_encoder(v);
    if (FAILED(hr)) drop_encoder(v);
    snprintf(v->name, sizeof v->name, "Microsoft software encoder");
    return hr;
}

static HRESULT open_screen(video *v, uint32_t display) {
    IDXGIFactory1 *factory = NULL;
    IDXGIAdapter1 *adapter = NULL;
    IDXGIOutput *output = NULL;
    HRESULT hr = CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory);
    uint32_t seen = 0;
    for (UINT i = 0; SUCCEEDED(hr) && !output && IDXGIFactory1_EnumAdapters1(factory, i, &adapter) == S_OK; i++) {
        for (UINT k = 0; !output && IDXGIAdapter1_EnumOutputs(adapter, k, &output) == S_OK; k++) {
            DXGI_OUTPUT_DESC d;
            IDXGIOutput_GetDesc(output, &d);
            if (d.AttachedToDesktop && seen++ == display) break;
            DROP(output);
        }
        // A test scene only needs a GPU, not a screen.
        if (v->scene) break;
        if (!output) DROP(adapter);
    }
    if (SUCCEEDED(hr) && !v->scene && !output) hr = DXGI_ERROR_NOT_FOUND;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
    if (SUCCEEDED(hr))
        hr = D3D11CreateDevice((IDXGIAdapter *)adapter, adapter ? D3D_DRIVER_TYPE_UNKNOWN : D3D_DRIVER_TYPE_HARDWARE, NULL,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, &level, 1, D3D11_SDK_VERSION, &v->dev, NULL, &v->ctx);
    if (FAILED(hr) && hr != DXGI_ERROR_NOT_FOUND)
        hr = D3D11CreateDevice((IDXGIAdapter *)adapter, adapter ? D3D_DRIVER_TYPE_UNKNOWN : D3D_DRIVER_TYPE_WARP, NULL,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, &level, 1, D3D11_SDK_VERSION, &v->dev, NULL, &v->ctx);
    if (SUCCEEDED(hr) && output && !v->scene) {
        IDXGIOutput1 *one = NULL;
        hr = IDXGIOutput_QueryInterface(output, &IID_IDXGIOutput1, (void **)&one);
        if (SUCCEEDED(hr)) hr = IDXGIOutput1_DuplicateOutput(one, (IUnknown *)v->dev, &v->dup);
        DROP(one);
        if (SUCCEEDED(hr)) {
            DXGI_OUTDUPL_DESC d;
            IDXGIOutputDuplication_GetDesc(v->dup, &d);
            v->w = d.ModeDesc.Width;
            v->h = d.ModeDesc.Height;
        }
    }
    DROP(output);
    DROP(adapter);
    DROP(factory);
    return hr;
}

void bc_video_close(uint64_t h) {
    video *v = (video *)(uintptr_t)h;
    if (!v) return;
    drop_encoder(v);
    win_blit_free(&v->blit);
    DROP(v->manager);
    DROP(v->last);
    DROP(v->staging);
    DROP(v->dup);
    DROP(v->ctx);
    DROP(v->dev);
    bc_scene_free(v->scene);
    free(v->bgra);
    free(v);
}

static ID3D11Texture2D *texture(video *v, UINT w, UINT h, DXGI_FORMAT format, UINT bind, int cpu) {
    D3D11_TEXTURE2D_DESC d = {
        .Width = w, .Height = h, .MipLevels = 1, .ArraySize = 1, .Format = format, .SampleDesc = {1, 0},
        .Usage = cpu ? D3D11_USAGE_STAGING : D3D11_USAGE_DEFAULT, .BindFlags = bind,
        .CPUAccessFlags = cpu ? D3D11_CPU_ACCESS_READ : 0,
    };
    ID3D11Texture2D *t = NULL;
    ID3D11Device_CreateTexture2D(v->dev, &d, NULL, &t);
    return t;
}

uint64_t bc_video_open(uint32_t display, uint32_t fps, uint32_t kbps, uint32_t scene, uint8_t *err, size_t cap) {
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    video *v = calloc(1, sizeof *v);
    v->fps = fps;
    v->kbps = v->want = kbps;
    v->key = v->cursor = 1;
    v->w = 1920, v->h = 1080;
    if (scene) v->scene = bc_scene_new(scene, v->w, v->h);
    HRESULT hr = open_screen(v, display);
    if (FAILED(hr)) {
        bc_fail(err, cap, "cannot capture the screen", hr);
        return bc_video_close((uint64_t)(uintptr_t)v), 0;
    }
    // H.264 decoders stop at 4096 pixels.
    v->ew = v->w, v->eh = v->h;
    if (v->ew > 3840) v->eh = v->eh * 3840 / v->ew, v->ew = 3840;
    v->ew &= ~1u, v->eh &= ~1u;
    ID3D11Multithread *lock = NULL;
    if (SUCCEEDED(ID3D11DeviceContext_QueryInterface(v->ctx, &IID_ID3D11Multithread, (void **)&lock))) {
        ID3D11Multithread_SetMultithreadProtected(lock, TRUE);
        DROP(lock);
    }
    UINT token;
    v->gpu = SUCCEEDED(win_blit_size(&v->blit, v->dev, v->ctx, v->w, v->h, v->ew, v->eh))
        && SUCCEEDED(MFCreateDXGIDeviceManager(&token, &v->manager))
        && SUCCEEDED(IMFDXGIDeviceManager_ResetDevice(v->manager, (IUnknown *)v->dev, token));
    if (!v->gpu && (v->ew != (v->w & ~1u))) v->ew = v->w & ~1u, v->eh = v->h & ~1u;
    hr = open_encoder(v);
    if (!v->gpu && SUCCEEDED(hr) && v->ew != (v->w & ~1u)) hr = E_INVALIDARG;
    v->last = texture(v, v->w, v->h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE, 0);
    if (!v->gpu && !v->scene) v->staging = texture(v, v->w, v->h, DXGI_FORMAT_B8G8R8A8_UNORM, 0, 1);
    if (v->scene) v->bgra = malloc((size_t)v->w * v->h * 4);
    if (FAILED(hr) || !v->last) {
        bc_fail(err, cap, "no H.264 encoder works on this computer", hr);
        return bc_video_close((uint64_t)(uintptr_t)v), 0;
    }
    v->next_us = win_us();
    return (uint64_t)(uintptr_t)v;
}

void bc_video_control(uint64_t h, uint32_t kbps, uint32_t key) {
    video *v = (video *)(uintptr_t)h;
    v->want = kbps;
    v->key |= key != 0;
}

int64_t bc_video_describe(uint64_t h, uint8_t *out, size_t cap) {
    video *v = (video *)(uintptr_t)h;
    return snprintf((char *)out, cap, "%s, %ux%u", v->name, v->ew, v->eh);
}

// 1 for a new picture, 0 for none, -1 when capture must restart.
static int grab(video *v, uint32_t timeout_ms) {
    if (v->scene) {
        int64_t wait = v->next_us - win_us();
        if (wait > 0) bc_sleep_us((uint32_t)wait);
        v->next_us += 1000000 / v->fps;
        if (v->next_us < win_us()) v->next_us = win_us();
        bc_scene_draw(v->scene, v->bgra, (size_t)v->w * 4);
        if (v->gpu) ID3D11DeviceContext_UpdateSubresource(v->ctx, (ID3D11Resource *)v->last, 0, NULL, v->bgra, v->w * 4, 0);
        return 1;
    }
    // Do not run faster than asked.
    int64_t early = v->next_us - win_us();
    if (early > 0) bc_sleep_us((uint32_t)early);
    DXGI_OUTDUPL_FRAME_INFO info;
    IDXGIResource *res = NULL;
    HRESULT hr = IDXGIOutputDuplication_AcquireNextFrame(v->dup, timeout_ms, &info, &res);
    if (hr == DXGI_ERROR_WAIT_TIMEOUT) return 0;
    if (FAILED(hr)) return -1;
    if (info.LastMouseUpdateTime.QuadPart) v->cursor = info.PointerPosition.Visible;
    int fresh = info.LastPresentTime.QuadPart != 0;
    if (fresh) {
        ID3D11Texture2D *t = NULL;
        if (SUCCEEDED(IDXGIResource_QueryInterface(res, &IID_ID3D11Texture2D, (void **)&t))) {
            ID3D11DeviceContext_CopyResource(v->ctx, (ID3D11Resource *)v->last, (ID3D11Resource *)t);
            DROP(t);
        }
        v->next_us = win_us() + 1000000 / v->fps - 1500;
    }
    DROP(res);
    IDXGIOutputDuplication_ReleaseFrame(v->dup);
    return fresh;
}

static HRESULT make_sample(video *v, IMFSample **sample) {
    IMFMediaBuffer *buffer = NULL;
    HRESULT hr;
    if (v->gpu) {
        // The encoder may still be reading the previous one, so use a new
        // texture each time. The driver recycles the memory.
        ID3D11Texture2D *nv12 = texture(v, v->ew, v->eh, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET, 0);
        hr = nv12 ? win_blit_run(&v->blit, v->last, 0, nv12, NULL, NULL, 1) : E_OUTOFMEMORY;
        if (SUCCEEDED(hr)) hr = MFCreateDXGISurfaceBuffer(&IID_ID3D11Texture2D, (IUnknown *)nv12, 0, FALSE, &buffer);
        if (SUCCEEDED(hr)) IMFMediaBuffer_SetCurrentLength(buffer, v->ew * v->eh * 3 / 2);
        DROP(nv12);
    } else {
        DWORD size = v->ew * v->eh * 3 / 2;
        BYTE *dst;
        hr = MFCreateMemoryBuffer(size, &buffer);
        if (SUCCEEDED(hr)) hr = IMFMediaBuffer_Lock(buffer, &dst, NULL, NULL);
        if (SUCCEEDED(hr)) {
            D3D11_MAPPED_SUBRESOURCE m = {v->bgra, v->w * 4, 0};
            if (!v->scene) {
                ID3D11DeviceContext_CopyResource(v->ctx, (ID3D11Resource *)v->staging, (ID3D11Resource *)v->last);
                hr = ID3D11DeviceContext_Map(v->ctx, (ID3D11Resource *)v->staging, 0, D3D11_MAP_READ, 0, &m);
            }
            if (SUCCEEDED(hr)) bc_nv12(m.pData, m.RowPitch, v->ew, v->eh, dst, dst + (size_t)v->ew * v->eh, v->ew);
            if (SUCCEEDED(hr) && !v->scene) ID3D11DeviceContext_Unmap(v->ctx, (ID3D11Resource *)v->staging, 0);
            IMFMediaBuffer_Unlock(buffer);
            IMFMediaBuffer_SetCurrentLength(buffer, size);
        }
    }
    if (SUCCEEDED(hr)) hr = MFCreateSample(sample);
    if (SUCCEEDED(hr)) {
        IMFSample_AddBuffer(*sample, buffer);
        IMFSample_SetSampleTime(*sample, v->pts);
        IMFSample_SetSampleDuration(*sample, 10000000 / v->fps);
        v->pts += 10000000 / v->fps;
    }
    DROP(buffer);
    return hr;
}

// Waits for the next event from a hardware encoder.
static HRESULT next_event(video *v, MediaEventType *type) {
    int64_t end = win_us() + 250000;
    for (;;) {
        IMFMediaEvent *e = NULL;
        HRESULT hr = IMFMediaEventGenerator_GetEvent(v->events, MF_EVENT_FLAG_NO_WAIT, &e);
        if (SUCCEEDED(hr)) {
            HRESULT status = S_OK;
            IMFMediaEvent_GetType(e, type);
            IMFMediaEvent_GetStatus(e, &status);
            DROP(e);
            return status;
        }
        if (hr != MF_E_NO_EVENTS_AVAILABLE) return hr;
        if (win_us() > end) return HRESULT_FROM_WIN32(WAIT_TIMEOUT);
        bc_sleep_us(100);
    }
}

static HRESULT take_output(video *v, IMFSample **sample) {
    MFT_OUTPUT_STREAM_INFO si = {0};
    IMFTransform_GetOutputStreamInfo(v->enc, 0, &si);
    MFT_OUTPUT_DATA_BUFFER o = {0};
    if (!(si.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
        IMFMediaBuffer *b = NULL;
        DWORD size = si.cbSize > v->ew * v->eh ? si.cbSize : v->ew * v->eh;
        HRESULT hr = MFCreateMemoryBuffer(size, &b);
        if (SUCCEEDED(hr)) hr = MFCreateSample(&o.pSample);
        if (SUCCEEDED(hr)) IMFSample_AddBuffer(o.pSample, b);
        DROP(b);
        if (FAILED(hr)) return hr;
    }
    DWORD status = 0;
    HRESULT hr = IMFTransform_ProcessOutput(v->enc, 0, 1, &o, &status);
    DROP(o.pEvents);
    if (FAILED(hr)) DROP(o.pSample);
    *sample = o.pSample;
    return hr;
}

static HRESULT encode(video *v, IMFSample *in, IMFSample **out) {
    HRESULT hr;
    if (!v->async) {
        hr = IMFTransform_ProcessInput(v->enc, 0, in, 0);
        if (SUCCEEDED(hr)) hr = take_output(v, out);
        return hr;
    }
    MediaEventType type = MEUnknown;
    while (!v->needs) {
        hr = next_event(v, &type);
        if (FAILED(hr)) return hr;
        if (type == METransformNeedInput) v->needs++;
    }
    v->needs--;
    hr = IMFTransform_ProcessInput(v->enc, 0, in, 0);
    while (SUCCEEDED(hr)) {
        hr = next_event(v, &type);
        if (SUCCEEDED(hr) && type == METransformNeedInput) v->needs++;
        if (SUCCEEDED(hr) && type == METransformHaveOutput) return take_output(v, out);
    }
    return hr;
}

// Finds which NAL units an Annex B frame has, as a bit mask.
static uint32_t nal_mask(const uint8_t *p, size_t n) {
    uint32_t mask = 0;
    for (size_t i = 0; i + 3 < n; i++)
        if (!p[i] && !p[i + 1] && p[i + 2] == 1) mask |= 1u << (p[i + 3] & 31);
    return mask;
}

int64_t bc_video_next(uint64_t h, uint32_t timeout_ms, uint8_t *out, size_t cap, uint32_t *info, size_t n) {
    video *v = (video *)(uintptr_t)h;
    int got = grab(v, timeout_ms);
    if (got < 0) return -1;
    if (got) v->have = 1, v->still = 0;
    // Sharpen a still picture for a moment, then stop.
    else if (!v->have || (!v->key && v->still++ >= 12)) return 0;
    int64_t begin = win_us();
    if (v->want != v->kbps) {
        v->kbps = v->want;
        set_u32(v->codec, &K_BitRate, v->kbps * 1000);
    }
    int asked = v->key;
    if (v->key) set_u32(v->codec, &K_ForceKey, 1);
    v->key = 0;
    IMFSample *in = NULL, *sample = NULL;
    HRESULT hr = make_sample(v, &in);
    if (SUCCEEDED(hr)) hr = encode(v, in, &sample);
    DROP(in);
    if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) return v->key |= asked, 0;
    if (FAILED(hr) || !sample) return -1;
    IMFMediaBuffer *b = NULL;
    BYTE *p = NULL;
    DWORD len = 0;
    int64_t size = -1;
    if (SUCCEEDED(IMFSample_ConvertToContiguousBuffer(sample, &b)) && SUCCEEDED(IMFMediaBuffer_Lock(b, &p, NULL, &len))) {
        uint32_t mask = nal_mask(p, len < 4096 ? len : 4096);
        int key = (mask >> 5 & 1) != 0;
        UINT32 head = 0;
        if (key && !(mask >> 7 & 1)) {
            IMFMediaType *type = NULL;
            if (SUCCEEDED(IMFTransform_GetOutputCurrentType(v->enc, 0, &type))) {
                if (FAILED(IMFMediaType_GetBlob(type, &MF_MT_MPEG_SEQUENCE_HEADER, out, (UINT32)cap, &head))) head = 0;
                DROP(type);
            }
        }
        if (len + head <= cap) {
            memcpy(out + head, p, len);
            size = (int64_t)len + head;
        }
        if (n >= 5) {
            info[0] = key;
            info[1] = v->ew;
            info[2] = v->eh;
            info[3] = (uint32_t)(win_us() - begin);
            info[4] = v->cursor;
        }
        IMFMediaBuffer_Unlock(b);
    }
    DROP(b);
    DROP(sample);
    return size;
}
