// The viewer window on Windows: decode, draw, play sound and read input.
#include "win.h"
#include <windowsx.h>
#include <xinput.h>

DEFINE_GUID(K_Decoder, 0x62ce7e72, 0x4c71, 0x4d20, 0xb1, 0x5d, 0x45, 0x28, 0x31, 0xa8, 0x7d, 0x9d);
DEFINE_GUID(K_LowLatency, 0x9c27891a, 0xed7a, 0x40e1, 0x88, 0xe8, 0xb2, 0x27, 0x27, 0xa0, 0x24, 0xee);

uint64_t win_speaker_open(void);
void win_speaker_put(uint64_t h, const uint8_t *pcm, size_t len);

#define EVENTS 512
typedef struct {
    HWND wnd;
    ID3D11Device *dev;
    ID3D11DeviceContext *ctx;
    IDXGISwapChain1 *chain;
    IMFDXGIDeviceManager *manager;
    win_blit blit;
    CRITICAL_SECTION lock; // guards drawing
    ID3D11Texture2D *shown;
    UINT slice, cw, ch;
    IMFTransform *dec;
    RECT crop;
    UINT tw, th; // decoded surface size
    LONG stride;
    UINT32 frames;
    int headless, gpu, synced;
    int64_t pts;
    uint64_t speaker;
    int32_t events[EVENTS][4];
    int count;
    int relative, focused, full, buttons;
    LONG style;
    WINDOWPLACEMENT place;
    volatile LONG host_cursor;
    DWORD(WINAPI *pad_state)(DWORD, XINPUT_STATE *);
    DWORD pad_packet[4], pad_retry[4];
} view;

static void add(view *v, int32_t kind, int32_t a, int32_t b, int32_t c) {
    // Join mouse moves so that a fast mouse does not fill the queue.
    if (v->count && kind == EV_MOVE && v->events[v->count - 1][0] == EV_MOVE) {
        v->events[v->count - 1][1] += a;
        v->events[v->count - 1][2] += b;
        return;
    }
    if (v->count && kind == EV_POINT && v->events[v->count - 1][0] == EV_POINT) v->count--;
    if (v->count == EVENTS) return;
    int32_t *e = v->events[v->count++];
    e[0] = kind, e[1] = a, e[2] = b, e[3] = c;
}

static RECT picture(view *v, UINT w, UINT h) {
    double sw = v->crop.right - v->crop.left, sh = v->crop.bottom - v->crop.top;
    if (sw < 1 || sh < 1) return (RECT){0, 0, (LONG)w, (LONG)h};
    double scale = w / sw < h / sh ? w / sw : h / sh;
    LONG dw = (LONG)(sw * scale + .5), dh = (LONG)(sh * scale + .5), x = ((LONG)w - dw) / 2, y = ((LONG)h - dh) / 2;
    return (RECT){x, y, x + dw, y + dh};
}

static void capture_mouse(view *v, int on) {
    if (v->relative == on) return;
    v->relative = on;
    RAWINPUTDEVICE d = {1, 2, on ? 0 : RIDEV_REMOVE, on ? v->wnd : NULL};
    RegisterRawInputDevices(&d, 1, sizeof d);
    if (on) {
        RECT r;
        GetClientRect(v->wnd, &r);
        MapWindowPoints(v->wnd, NULL, (POINT *)&r, 2);
        ClipCursor(&r);
        while (ShowCursor(FALSE) >= 0) {}
    } else {
        ClipCursor(NULL);
        while (ShowCursor(TRUE) < 0) {}
    }
}

static void fullscreen(view *v) {
    v->full = !v->full;
    if (v->full) {
        MONITORINFO m = {.cbSize = sizeof m};
        v->place.length = sizeof v->place;
        GetWindowPlacement(v->wnd, &v->place);
        GetMonitorInfoW(MonitorFromWindow(v->wnd, MONITOR_DEFAULTTONEAREST), &m);
        SetWindowLongW(v->wnd, GWL_STYLE, (LONG)(WS_POPUP | WS_VISIBLE));
        SetWindowPos(v->wnd, HWND_TOP, m.rcMonitor.left, m.rcMonitor.top, m.rcMonitor.right - m.rcMonitor.left,
            m.rcMonitor.bottom - m.rcMonitor.top, SWP_FRAMECHANGED);
    } else {
        SetWindowLongW(v->wnd, GWL_STYLE, v->style);
        SetWindowPlacement(v->wnd, &v->place);
        SetWindowPos(v->wnd, NULL, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
    }
}

static void draw(view *v) {
    RECT r;
    GetClientRect(v->wnd, &r);
    UINT w = (UINT)r.right, h = (UINT)r.bottom;
    if (!w || !h || !v->shown) return;
    if (w != v->cw || h != v->ch) {
        win_blit_free(&v->blit);
        if (FAILED(IDXGISwapChain1_ResizeBuffers(v->chain, 0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING))) return;
        v->cw = w, v->ch = h;
    }
    ID3D11Texture2D *back = NULL;
    if (FAILED(IDXGISwapChain1_GetBuffer(v->chain, 0, &IID_ID3D11Texture2D, (void **)&back))) return;
    RECT dst = picture(v, w, h);
    if (SUCCEEDED(win_blit_size(&v->blit, v->dev, v->ctx, v->tw, v->th, w, h))
        && SUCCEEDED(win_blit_run(&v->blit, v->shown, v->slice, back, &v->crop, &dst, 0)))
        IDXGISwapChain1_Present(v->chain, 0, DXGI_PRESENT_ALLOW_TEARING);
    DROP(back);
}

static LRESULT CALLBACK proc(HWND wnd, UINT msg, WPARAM wp, LPARAM lp) {
    view *v = (view *)GetWindowLongPtrW(wnd, GWLP_USERDATA);
    if (!v) return DefWindowProcW(wnd, msg, wp, lp);
    switch (msg) {
    case WM_KEYDOWN: case WM_SYSKEYDOWN: case WM_KEYUP: case WM_SYSKEYUP: {
        int down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        if (down && lp >> 30 & 1) return 0; // the host repeats held keys itself
        if (wp == VK_F11 && down) return fullscreen(v), 0;
        int combo = GetKeyState(VK_CONTROL) < 0 && GetKeyState(VK_MENU) < 0 && GetKeyState(VK_SHIFT) < 0;
        if (down && combo && wp == 'Q') return add(v, EV_CLOSE, 0, 0, 0), 0;
        if (down && combo && wp == 'M') return capture_mouse(v, !v->relative), 0;
        int code = (int)(lp >> 16 & 0x1ff);
        if (wp == VK_PAUSE) code = 0x145;
        if (wp == VK_NUMLOCK) code = 0x45;
        if (code & 0xff) add(v, EV_KEY, code, down, 0);
        return 0;
    }
    case WM_SYSCHAR: case WM_CHAR: return 0;
    case WM_INPUT: {
        RAWINPUT in;
        UINT size = sizeof in;
        if (v->relative && GetRawInputData((HRAWINPUT)lp, RID_INPUT, &in, &size, sizeof in.header) != (UINT)-1
            && in.header.dwType == RIM_TYPEMOUSE && !(in.data.mouse.usFlags & MOUSE_MOVE_ABSOLUTE))
            add(v, EV_MOVE, in.data.mouse.lLastX, in.data.mouse.lLastY, 0);
        break;
    }
    case WM_MOUSEMOVE:
        if (!v->relative) {
            RECT r;
            GetClientRect(wnd, &r);
            RECT p = picture(v, (UINT)r.right, (UINT)r.bottom);
            double x = (GET_X_LPARAM(lp) - p.left) * 65535.0 / (p.right - p.left), y = (GET_Y_LPARAM(lp) - p.top) * 65535.0 / (p.bottom - p.top);
            add(v, EV_POINT, x < 0 ? 0 : x > 65535 ? 65535 : (int)x, y < 0 ? 0 : y > 65535 ? 65535 : (int)y, 0);
        }
        return 0;
    case WM_LBUTTONDOWN: case WM_RBUTTONDOWN: case WM_MBUTTONDOWN: case WM_XBUTTONDOWN:
    case WM_LBUTTONUP: case WM_RBUTTONUP: case WM_MBUTTONUP: case WM_XBUTTONUP: {
        int down = msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN || msg == WM_MBUTTONDOWN || msg == WM_XBUTTONDOWN;
        int b = msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP ? 0 : msg == WM_RBUTTONDOWN || msg == WM_RBUTTONUP ? 1
            : msg == WM_MBUTTONDOWN || msg == WM_MBUTTONUP ? 2 : HIWORD(wp) == XBUTTON1 ? 3 : 4;
        v->buttons = down ? v->buttons | 1 << b : v->buttons & ~(1 << b);
        if (v->buttons) SetCapture(wnd);
        else ReleaseCapture();
        add(v, EV_BUTTON, b, down, 0);
        return 0;
    }
    case WM_MOUSEWHEEL: return add(v, EV_WHEEL, 0, GET_WHEEL_DELTA_WPARAM(wp), 0), 0;
    case WM_MOUSEHWHEEL: return add(v, EV_WHEEL, GET_WHEEL_DELTA_WPARAM(wp), 0, 0), 0;
    case WM_SETFOCUS: v->focused = 1; return 0;
    case WM_KILLFOCUS:
        v->focused = 0;
        capture_mouse(v, 0);
        add(v, EV_BLUR, 0, 0, 0);
        return 0;
    case WM_CLOSE: return add(v, EV_CLOSE, 0, 0, 0), 0;
    case WM_ERASEBKGND: return 1;
    case WM_SIZE: case WM_PAINT:
        EnterCriticalSection(&v->lock);
        draw(v);
        LeaveCriticalSection(&v->lock);
        break;
    }
    return DefWindowProcW(wnd, msg, wp, lp);
}

static HRESULT open_window(view *v) {
    HINSTANCE self = GetModuleHandleW(NULL);
    WNDCLASSEXW c = {.cbSize = sizeof c, .style = CS_OWNDC, .lpfnWndProc = proc, .hInstance = self,
        .hCursor = LoadCursorW(NULL, (LPCWSTR)IDC_ARROW), .hbrBackground = GetStockObject(BLACK_BRUSH), .lpszClassName = L"bloodctl"};
    RegisterClassExW(&c);
    v->wnd = CreateWindowExW(0, L"bloodctl", L"bloodctl", WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1280, 760, NULL, NULL, self, NULL);
    if (!v->wnd) return HRESULT_FROM_WIN32(GetLastError());
    v->style = GetWindowLongW(v->wnd, GWL_STYLE) | WS_VISIBLE;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0;
    HRESULT hr = D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        &level, 1, D3D11_SDK_VERSION, &v->dev, NULL, &v->ctx);
    if (FAILED(hr)) return hr;
    ID3D11Multithread *lock = NULL;
    if (SUCCEEDED(ID3D11DeviceContext_QueryInterface(v->ctx, &IID_ID3D11Multithread, (void **)&lock))) {
        ID3D11Multithread_SetMultithreadProtected(lock, TRUE);
        DROP(lock);
    }
    IDXGIFactory2 *factory = NULL;
    hr = CreateDXGIFactory1(&IID_IDXGIFactory2, (void **)&factory);
    DXGI_SWAP_CHAIN_DESC1 d = {.Format = DXGI_FORMAT_B8G8R8A8_UNORM, .SampleDesc = {1, 0}, .BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT,
        .BufferCount = 2, .SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD, .Flags = DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING};
    if (SUCCEEDED(hr)) hr = IDXGIFactory2_CreateSwapChainForHwnd(factory, (IUnknown *)v->dev, v->wnd, &d, NULL, NULL, &v->chain);
    if (SUCCEEDED(hr)) IDXGIFactory2_MakeWindowAssociation(factory, v->wnd, DXGI_MWA_NO_ALT_ENTER);
    DROP(factory);
    UINT token;
    if (SUCCEEDED(hr)) hr = MFCreateDXGIDeviceManager(&token, &v->manager);
    if (SUCCEEDED(hr)) hr = IMFDXGIDeviceManager_ResetDevice(v->manager, (IUnknown *)v->dev, token);
    return hr;
}

uint64_t bc_view_open(uint32_t headless, uint8_t *err, size_t cap) {
    view *v = calloc(1, sizeof *v);
    InitializeCriticalSection(&v->lock);
    v->headless = (int)headless;
    v->host_cursor = 1;
    if (headless) return (uint64_t)(uintptr_t)v;
    HRESULT hr = open_window(v);
    if (FAILED(hr)) return bc_fail(err, cap, "cannot open the viewer window", hr), bc_view_close((uint64_t)(uintptr_t)v), 0;
    HMODULE x = LoadLibraryExW(L"xinput1_4.dll", NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (x) v->pad_state = (DWORD(WINAPI *)(DWORD, XINPUT_STATE *))(void *)GetProcAddress(x, "XInputGetState");
    v->speaker = win_speaker_open();
    SetWindowLongPtrW(v->wnd, GWLP_USERDATA, (LONG_PTR)v);
    ShowWindow(v->wnd, SW_SHOW);
    SetForegroundWindow(v->wnd);
    return (uint64_t)(uintptr_t)v;
}

static void read_pads(view *v) {
    DWORD now = GetTickCount();
    for (DWORD i = 0; v->pad_state && v->focused && i < 4; i++) {
        XINPUT_STATE s;
        // Asking for a missing gamepad is slow, so do it once a second.
        if (v->pad_retry[i] && (int)(now - v->pad_retry[i]) < 0) continue;
        v->pad_retry[i] = 0;
        if (v->pad_state(i, &s)) { v->pad_retry[i] = (now + 1000) | 1; continue; }
        if (s.dwPacketNumber == v->pad_packet[i]) continue;
        v->pad_packet[i] = s.dwPacketNumber;
        int32_t raw[3];
        memcpy(raw, &s.Gamepad, 12);
        add(v, EV_PAD | (int32_t)i << 8, raw[0], raw[1], raw[2]);
    }
}

int64_t bc_view_pump(uint64_t h, uint32_t timeout_ms, int32_t *events, size_t n) {
    view *v = (view *)(uintptr_t)h;
    if (v->headless) return bc_sleep_us(timeout_ms * 1000), 0;
    MSG m;
    if (!v->count) MsgWaitForMultipleObjectsEx(0, NULL, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    while (v->count < EVENTS - 8 && PeekMessageW(&m, NULL, 0, 0, PM_REMOVE)) {
        TranslateMessage(&m);
        DispatchMessageW(&m);
    }
    // A game on the host hides its pointer, so hand it raw mouse movement.
    static LONG last = 1;
    LONG visible = v->host_cursor;
    if (visible != last && v->focused) capture_mouse(v, !visible), last = visible;
    read_pads(v);
    int count = v->count < (int)(n / 4) ? v->count : (int)(n / 4);
    memcpy(events, v->events, (size_t)count * 16);
    memmove(v->events, v->events + count, (size_t)(v->count - count) * 16);
    v->count -= count;
    return count;
}

static HRESULT choose_output(view *v) {
    IMFMediaType *t = NULL;
    for (DWORD i = 0;; i++) {
        HRESULT hr = IMFTransform_GetOutputAvailableType(v->dec, 0, i, &t);
        if (FAILED(hr)) return hr;
        GUID sub;
        IMFMediaType_GetGUID(t, &MF_MT_SUBTYPE, &sub);
        if (IsEqualGUID(&sub, &MFVideoFormat_NV12)) break;
        DROP(t);
    }
    HRESULT hr = IMFTransform_SetOutputType(v->dec, 0, t, 0);
    UINT64 size = 0;
    IMFMediaType_GetUINT64(t, &MF_MT_FRAME_SIZE, &size);
    v->tw = (UINT)(size >> 32), v->th = (UINT)size;
    UINT32 stride = 0;
    v->stride = SUCCEEDED(IMFMediaType_GetUINT32(t, &MF_MT_DEFAULT_STRIDE, &stride)) && stride ? (LONG)stride : (LONG)v->tw;
    MFVideoArea area;
    v->crop = (RECT){0, 0, (LONG)v->tw, (LONG)v->th};
    if (SUCCEEDED(IMFMediaType_GetBlob(t, &MF_MT_MINIMUM_DISPLAY_APERTURE, (UINT8 *)&area, sizeof area, NULL)))
        v->crop = (RECT){area.OffsetX.value, area.OffsetY.value, area.OffsetX.value + area.Area.cx, area.OffsetY.value + area.Area.cy};
    DROP(t);
    return hr;
}

static HRESULT open_decoder(view *v) {
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    HRESULT hr = CoCreateInstance(&K_Decoder, NULL, CLSCTX_INPROC_SERVER, &IID_IMFTransform, (void **)&v->dec);
    if (FAILED(hr)) return hr;
    IMFAttributes *a = NULL;
    if (SUCCEEDED(IMFTransform_GetAttributes(v->dec, &a))) {
        IMFAttributes_SetUINT32(a, &K_LowLatency, TRUE);
        DROP(a);
    }
    v->gpu = v->manager && SUCCEEDED(IMFTransform_ProcessMessage(v->dec, MFT_MESSAGE_SET_D3D_MANAGER, (ULONG_PTR)v->manager));
    IMFMediaType *t = NULL;
    hr = MFCreateMediaType(&t);
    if (SUCCEEDED(hr)) {
        IMFMediaType_SetGUID(t, &MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        IMFMediaType_SetGUID(t, &MF_MT_SUBTYPE, &MFVideoFormat_H264);
        IMFMediaType_SetUINT32(t, &MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        hr = IMFTransform_SetInputType(v->dec, 0, t, 0);
        DROP(t);
    }
    if (SUCCEEDED(hr)) hr = choose_output(v);
    if (SUCCEEDED(hr)) IMFTransform_ProcessMessage(v->dec, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    return hr;
}

static void show(view *v, IMFSample *s, uint32_t *info) {
    IMFMediaBuffer *b = NULL;
    if (FAILED(IMFSample_GetBufferByIndex(s, 0, &b))) return;
    v->frames++;
    info[0] = (uint32_t)(v->crop.right - v->crop.left);
    info[1] = (uint32_t)(v->crop.bottom - v->crop.top);
    info[2] = v->frames;
    IMFDXGIBuffer *d = NULL;
    BYTE *p;
    if (v->wnd && SUCCEEDED(IMFMediaBuffer_QueryInterface(b, &IID_IMFDXGIBuffer, (void **)&d))) {
        ID3D11Texture2D *t = NULL;
        EnterCriticalSection(&v->lock);
        if (SUCCEEDED(IMFDXGIBuffer_GetResource(d, &IID_ID3D11Texture2D, (void **)&t))) {
            IMFDXGIBuffer_GetSubresourceIndex(d, &v->slice);
            D3D11_TEXTURE2D_DESC desc;
            ID3D11Texture2D_GetDesc(t, &desc);
            v->tw = desc.Width, v->th = desc.Height;
            DROP(v->shown);
            v->shown = t;
            draw(v);
        }
        LeaveCriticalSection(&v->lock);
    } else if (!v->wnd && SUCCEEDED(IMFMediaBuffer_Lock(b, &p, NULL, NULL))) {
        info[4] = (uint32_t)bc_scene_read(p, (size_t)v->stride, info[0], info[1], &info[3]);
        IMFMediaBuffer_Unlock(b);
    }
    DROP(d);
    DROP(b);
}

int64_t bc_view_video(uint64_t h, const uint8_t *data, size_t len, uint32_t *info, size_t n) {
    view *v = (view *)(uintptr_t)h;
    if (n < 5) return -1;
    memset(info, 0, 20);
    if (!v->dec && FAILED(open_decoder(v))) {
        DROP(v->dec);
        return -1;
    }
    IMFMediaBuffer *b = NULL;
    IMFSample *s = NULL;
    BYTE *p;
    HRESULT hr = MFCreateMemoryBuffer((DWORD)len, &b);
    if (SUCCEEDED(hr)) hr = IMFMediaBuffer_Lock(b, &p, NULL, NULL);
    if (SUCCEEDED(hr)) {
        memcpy(p, data, len);
        IMFMediaBuffer_Unlock(b);
        IMFMediaBuffer_SetCurrentLength(b, (DWORD)len);
        hr = MFCreateSample(&s);
    }
    if (SUCCEEDED(hr)) {
        IMFSample_AddBuffer(s, b);
        IMFSample_SetSampleTime(s, v->pts += 166667);
        hr = IMFTransform_ProcessInput(v->dec, 0, s, 0);
    }
    DROP(s);
    DROP(b);
    while (SUCCEEDED(hr)) {
        MFT_OUTPUT_STREAM_INFO si = {0};
        IMFTransform_GetOutputStreamInfo(v->dec, 0, &si);
        MFT_OUTPUT_DATA_BUFFER o = {0};
        if (!(si.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES)) {
            IMFMediaBuffer *room = NULL;
            if (FAILED(MFCreateMemoryBuffer(si.cbSize, &room))) return -1;
            MFCreateSample(&o.pSample);
            IMFSample_AddBuffer(o.pSample, room);
            DROP(room);
        }
        DWORD status = 0;
        hr = IMFTransform_ProcessOutput(v->dec, 0, 1, &o, &status);
        DROP(o.pEvents);
        if (hr == MF_E_TRANSFORM_STREAM_CHANGE) hr = choose_output(v);
        else if (SUCCEEDED(hr)) show(v, o.pSample, info);
        DROP(o.pSample);
    }
    return hr == MF_E_TRANSFORM_NEED_MORE_INPUT ? 0 : -1;
}

void bc_view_audio(uint64_t h, const uint8_t *pcm, size_t len) {
    view *v = (view *)(uintptr_t)h;
    if (v->speaker) win_speaker_put(v->speaker, pcm, len);
}

void bc_view_cursor(uint64_t h, uint32_t visible) { InterlockedExchange(&((view *)(uintptr_t)h)->host_cursor, (LONG)visible); }

void bc_view_close(uint64_t h) {
    view *v = (view *)(uintptr_t)h;
    if (!v) return;
    if (v->wnd) capture_mouse(v, 0);
    if (v->speaker) bc_audio_close(v->speaker);
    DROP(v->shown);
    DROP(v->dec);
    win_blit_free(&v->blit);
    DROP(v->manager);
    DROP(v->chain);
    DROP(v->ctx);
    DROP(v->dev);
    if (v->wnd) {
        SetWindowLongPtrW(v->wnd, GWLP_USERDATA, 0);
        DestroyWindow(v->wnd);
    }
    DeleteCriticalSection(&v->lock);
    free(v);
}
