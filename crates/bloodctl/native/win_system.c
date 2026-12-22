// Timing, sound, input, gamepads and the clipboard on Windows.
#define COBJMACROS
#include <winsock2.h>
#include "win.h"
#include <audioclient.h>
#include <avrt.h>
#include <mmdeviceapi.h>
#include <setupapi.h>
#include <timeapi.h>

DEFINE_GUID(K_MMDeviceEnumerator, 0xbcde0395, 0xe52f, 0x467c, 0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e);
DEFINE_GUID(K_IMMDeviceEnumerator, 0xa95664d2, 0x9614, 0x4f35, 0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6);
DEFINE_GUID(K_IAudioClient, 0x1cb9ad4c, 0xdbfa, 0x4c32, 0xb1, 0x78, 0xc2, 0xf5, 0x68, 0xa7, 0x03, 0xb2);
DEFINE_GUID(K_IAudioCaptureClient, 0xc8adbd64, 0xe71e, 0x48a0, 0xa4, 0xde, 0x18, 0x5c, 0x39, 0x5c, 0xd3, 0x17);
DEFINE_GUID(K_IAudioRenderClient, 0xf294acfc, 0x3146, 0x4483, 0xa7, 0xbf, 0xad, 0xdc, 0xa7, 0xc2, 0x60, 0xe2);
DEFINE_GUID(K_ViGEmBus, 0x96e42b22, 0xf5e9, 0x42f8, 0xb0, 0x43, 0xed, 0x0f, 0x93, 0x2f, 0x01, 0x4f);

void bc_init(void) {
    WSADATA w;
    WSAStartup(MAKEWORD(2, 2), &w);
    timeBeginPeriod(1);
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    MFStartup(MF_VERSION, MFSTARTUP_LITE);
}

void bc_sleep_us(uint32_t us) {
    static _Thread_local HANDLE timer;
    if (!timer) timer = CreateWaitableTimerExW(NULL, NULL, 2 /* high resolution */, TIMER_ALL_ACCESS);
    LARGE_INTEGER due = {.QuadPart = -(LONGLONG)us * 10};
    if (timer && SetWaitableTimer(timer, &due, 0, NULL, NULL, FALSE)) WaitForSingleObject(timer, INFINITE);
    else Sleep((us + 999) / 1000);
}

uint32_t bc_stamp(void) { return (uint32_t)(win_us() / 100); }

// Sound. The same code records what plays on the host and plays it on the viewer.

typedef struct {
    bc_ring ring;
    HANDLE thread;
    volatile LONG stop;
    int render;
} audio;

static HRESULT audio_session(audio *a, IMMDeviceEnumerator *list) {
    IMMDevice *device = NULL;
    IAudioClient *client = NULL;
    IAudioCaptureClient *from = NULL;
    IAudioRenderClient *to = NULL;
    HANDLE ready = CreateEventW(NULL, FALSE, FALSE, NULL);
    WAVEFORMATEX f = {WAVE_FORMAT_PCM, 2, 48000, 192000, 4, 16, 0};
    DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | 0x80000000u /* convert */ | 0x08000000u /* good quality */;
    if (!a->render) flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    HRESULT hr = IMMDeviceEnumerator_GetDefaultAudioEndpoint(list, eRender, eConsole, &device);
    if (SUCCEEDED(hr)) hr = IMMDevice_Activate(device, &K_IAudioClient, CLSCTX_ALL, NULL, (void **)&client);
    if (SUCCEEDED(hr)) hr = IAudioClient_Initialize(client, AUDCLNT_SHAREMODE_SHARED, flags, 400000, 0, &f, NULL);
    if (SUCCEEDED(hr)) hr = IAudioClient_SetEventHandle(client, ready);
    UINT32 size = 0;
    if (SUCCEEDED(hr)) hr = IAudioClient_GetBufferSize(client, &size);
    if (SUCCEEDED(hr)) hr = a->render ? IAudioClient_GetService(client, &K_IAudioRenderClient, (void **)&to)
                                      : IAudioClient_GetService(client, &K_IAudioCaptureClient, (void **)&from);
    if (SUCCEEDED(hr)) hr = IAudioClient_Start(client);
    while (SUCCEEDED(hr) && !a->stop) {
        // Loopback has no events while the computer is silent.
        WaitForSingleObject(ready, 10);
        BYTE *p;
        if (a->render) {
            UINT32 queued = 0;
            hr = IAudioClient_GetCurrentPadding(client, &queued);
            UINT32 want = queued < 960 ? 960 - queued : 0;
            if (want > size - queued) want = size - queued;
            if (SUCCEEDED(hr) && want) hr = IAudioRenderClient_GetBuffer(to, want, &p);
            if (SUCCEEDED(hr) && want) {
                bc_ring_play(&a->ring, (int16_t *)p, want);
                hr = IAudioRenderClient_ReleaseBuffer(to, want, 0);
            }
            continue;
        }
        UINT32 count = 0;
        while (SUCCEEDED(hr = IAudioCaptureClient_GetNextPacketSize(from, &count)) && count) {
            DWORD got = 0;
            hr = IAudioCaptureClient_GetBuffer(from, &p, &count, &got, NULL, NULL);
            if (FAILED(hr)) break;
            bc_ring_put(&a->ring, got & AUDCLNT_BUFFERFLAGS_SILENT ? NULL : (int16_t *)p, count);
            IAudioCaptureClient_ReleaseBuffer(from, count);
        }
    }
    if (client) IAudioClient_Stop(client);
    DROP(from);
    DROP(to);
    DROP(client);
    DROP(device);
    CloseHandle(ready);
    return hr;
}

static DWORD WINAPI audio_main(void *arg) {
    audio *a = arg;
    DWORD task = 0;
    CoInitializeEx(NULL, COINIT_MULTITHREADED);
    AvSetMmThreadCharacteristicsW(L"Pro Audio", &task);
    IMMDeviceEnumerator *list = NULL;
    CoCreateInstance(&K_MMDeviceEnumerator, NULL, CLSCTX_ALL, &K_IMMDeviceEnumerator, (void **)&list);
    // Start again when the default device changes or disappears.
    while (list && !a->stop) {
        audio_session(a, list);
        for (int i = 0; i < 10 && !a->stop; i++) Sleep(50);
    }
    DROP(list);
    CoUninitialize();
    return 0;
}

static uint64_t audio_start(int render) {
    audio *a = calloc(1, sizeof *a);
    a->render = render;
    a->thread = CreateThread(NULL, 0, audio_main, a, 0, NULL);
    return (uint64_t)(uintptr_t)a;
}

uint64_t bc_audio_open(void) { return audio_start(0); }
uint64_t win_speaker_open(void) { return audio_start(1); }
void win_speaker_put(uint64_t h, const uint8_t *pcm, size_t len) { bc_ring_put(&((audio *)(uintptr_t)h)->ring, (const int16_t *)pcm, (uint32_t)(len / 4)); }

int64_t bc_audio_read(uint64_t h, uint8_t *out, size_t cap) {
    audio *a = (audio *)(uintptr_t)h;
    uint32_t want = (uint32_t)(cap / 4);
    return bc_ring_len(&a->ring) < want ? 0 : (int64_t)bc_ring_get(&a->ring, (int16_t *)out, want) * 4;
}

void bc_audio_close(uint64_t h) {
    audio *a = (audio *)(uintptr_t)h;
    if (!a) return;
    InterlockedExchange(&a->stop, 1);
    WaitForSingleObject(a->thread, INFINITE);
    CloseHandle(a->thread);
    free(a);
}

// Input.

static void inject(INPUT *in) {
    if (SendInput(1, in, sizeof *in)) return;
    // The secure desktop was open. Follow the desktop that has the input now.
    HDESK desk = OpenInputDesktop(0, FALSE, GENERIC_ALL);
    if (!desk) return;
    HDESK old = GetThreadDesktop(GetCurrentThreadId());
    if (SetThreadDesktop(desk) && old != desk) CloseDesktop(old);
    SendInput(1, in, sizeof *in);
}

// `native` is a set 1 scan code, plus 0x100 for extended keys.
void bc_input_key(uint32_t native, uint32_t down) {
    INPUT in = {.type = INPUT_KEYBOARD};
    in.ki.wScan = (WORD)(native & 0xff);
    in.ki.dwFlags = KEYEVENTF_SCANCODE | (native & 0x100 ? KEYEVENTF_EXTENDEDKEY : 0) | (down ? 0 : KEYEVENTF_KEYUP);
    if (native == 0x145) in.ki.wVk = VK_PAUSE, in.ki.dwFlags &= ~(DWORD)KEYEVENTF_SCANCODE; // Pause has no single scan code
    inject(&in);
}

void bc_input_move(int32_t dx, int32_t dy) {
    INPUT in = {.type = INPUT_MOUSE, .mi = {.dx = dx, .dy = dy, .dwFlags = MOUSEEVENTF_MOVE}};
    inject(&in);
}

typedef struct { uint32_t want, seen; RECT r; } finder;
static BOOL CALLBACK find_display(HMONITOR m, HDC dc, LPRECT r, LPARAM arg) {
    (void)m, (void)dc;
    finder *f = (finder *)arg;
    if (f->seen++ == f->want) f->r = *r;
    return TRUE;
}

void bc_input_point(uint32_t display, uint32_t x, uint32_t y) {
    finder f = {.want = display, .r = {0, 0, GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)}};
    if (display) EnumDisplayMonitors(NULL, NULL, find_display, (LPARAM)&f);
    int left = GetSystemMetrics(SM_XVIRTUALSCREEN), top = GetSystemMetrics(SM_YVIRTUALSCREEN);
    int w = GetSystemMetrics(SM_CXVIRTUALSCREEN), h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    double px = f.r.left + (double)(f.r.right - f.r.left - 1) * x / 65535 - left;
    double py = f.r.top + (double)(f.r.bottom - f.r.top - 1) * y / 65535 - top;
    INPUT in = {.type = INPUT_MOUSE};
    in.mi.dx = (LONG)((px + .5) * 65536 / w);
    in.mi.dy = (LONG)((py + .5) * 65536 / h);
    in.mi.dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    inject(&in);
}

void bc_input_button(uint32_t button, uint32_t down) {
    static const DWORD on[] = {MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XDOWN};
    static const DWORD off[] = {MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_XUP, MOUSEEVENTF_XUP};
    if (button > 4) return;
    INPUT in = {.type = INPUT_MOUSE, .mi = {.dwFlags = down ? on[button] : off[button], .mouseData = button > 2 ? button - 2 : 0}};
    inject(&in);
}

void bc_input_wheel(int32_t dx, int32_t dy) {
    INPUT in = {.type = INPUT_MOUSE};
    if (dy) in.mi.mouseData = (DWORD)dy, in.mi.dwFlags = MOUSEEVENTF_WHEEL, inject(&in);
    if (dx) in.mi.mouseData = (DWORD)dx, in.mi.dwFlags = MOUSEEVENTF_HWHEEL, inject(&in);
}

// Virtual Xbox 360 gamepads through the ViGEmBus driver.

static HANDLE bus;
static uint32_t plugged;

static int bus_call(DWORD code, void *data, DWORD size) {
    DWORD got;
    OVERLAPPED o = {.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL)};
    DeviceIoControl(bus, code, data, size, NULL, 0, &got, &o);
    int ok = GetOverlappedResult(bus, &o, &got, TRUE);
    CloseHandle(o.hEvent);
    return ok;
}

static int open_bus(void) {
    if (bus) return bus != INVALID_HANDLE_VALUE;
    bus = INVALID_HANDLE_VALUE;
    HDEVINFO set = SetupDiGetClassDevsW(&K_ViGEmBus, NULL, NULL, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
    if (set == INVALID_HANDLE_VALUE) return 0;
    SP_DEVICE_INTERFACE_DATA d = {.cbSize = sizeof d};
    for (DWORD i = 0; bus == INVALID_HANDLE_VALUE && SetupDiEnumDeviceInterfaces(set, NULL, &K_ViGEmBus, i, &d); i++) {
        union { SP_DEVICE_INTERFACE_DETAIL_DATA_W d; BYTE room[3072]; } detail;
        detail.d.cbSize = sizeof detail.d;
        if (!SetupDiGetDeviceInterfaceDetailW(set, &d, &detail.d, sizeof detail, NULL, NULL)) continue;
        bus = CreateFileW(detail.d.DevicePath, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
            OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OVERLAPPED, NULL);
        DWORD version[2] = {8, 1};
        if (bus != INVALID_HANDLE_VALUE && !bus_call(0x2aa00c, version, 8)) CloseHandle(bus), bus = INVALID_HANDLE_VALUE;
    }
    SetupDiDestroyDeviceInfoList(set);
    return bus != INVALID_HANDLE_VALUE;
}

// Serial numbers start here so another program's gamepads keep working.
#define SERIAL 71u

void bc_input_pad(uint32_t slot, const uint8_t *report, size_t len) {
    if (slot > 3 || len < 12 || !open_bus()) return;
    if (!(plugged >> slot & 1)) {
        struct { DWORD size, serial; int type; WORD vendor, product; } plug = {16, SERIAL + slot, 0, 0x045e, 0x028e};
        DWORD ready[2] = {8, SERIAL + slot};
        if (!bus_call(0x2aa004, &plug, sizeof plug)) return;
        bus_call(0x2aa010, ready, sizeof ready);
        plugged |= 1u << slot;
    }
    struct { DWORD size, serial; BYTE report[12]; } submit = {20, SERIAL + slot, {0}};
    memcpy(submit.report, report, 12);
    bus_call(0x2aa808, &submit, sizeof submit);
}

void bc_input_unplug(void) {
    for (uint32_t i = 0; i < 4; i++) {
        DWORD target[2] = {8, SERIAL + i};
        if (plugged >> i & 1) bus_call(0x2aa008, target, sizeof target);
    }
    plugged = 0;
}

// Clipboard, as UTF-8 text.

int64_t bc_clip_get(uint32_t *seen, size_t n, uint8_t *out, size_t cap) {
    DWORD now = GetClipboardSequenceNumber();
    if (!n || now == seen[0] || !OpenClipboard(NULL)) return -1;
    seen[0] = now;
    int64_t len = -1;
    HANDLE data = GetClipboardData(CF_UNICODETEXT);
    const WCHAR *text = data ? GlobalLock(data) : NULL;
    if (text) {
        int size = WideCharToMultiByte(CP_UTF8, 0, text, -1, (char *)out, (int)cap, NULL, NULL);
        if (size > 0) len = size - 1;
        GlobalUnlock(data);
    }
    CloseClipboard();
    return len;
}

void bc_clip_set(const uint8_t *text, size_t len) {
    int size = MultiByteToWideChar(CP_UTF8, 0, (const char *)text, (int)len, NULL, 0);
    HGLOBAL mem = GlobalAlloc(GMEM_MOVEABLE, ((size_t)size + 1) * 2);
    if (!mem) return;
    WCHAR *w = GlobalLock(mem);
    MultiByteToWideChar(CP_UTF8, 0, (const char *)text, (int)len, w, size);
    w[size] = 0;
    GlobalUnlock(mem);
    if (OpenClipboard(NULL)) {
        EmptyClipboard();
        if (SetClipboardData(CF_UNICODETEXT, mem)) mem = NULL;
        CloseClipboard();
    }
    if (mem) GlobalFree(mem);
}

uint32_t bc_ready(uint8_t *why, size_t cap) {
    BOOL admin = FALSE;
    SID_IDENTIFIER_AUTHORITY nt = {SECURITY_NT_AUTHORITY};
    PSID group = NULL;
    if (AllocateAndInitializeSid(&nt, 2, SECURITY_BUILTIN_DOMAIN_RID, DOMAIN_ALIAS_RID_ADMINS, 0, 0, 0, 0, 0, 0, &group)) {
        CheckTokenMembership(NULL, group, &admin);
        FreeSid(group);
    }
    if (!admin) bc_fail(why, cap, "not running as administrator, so it cannot control administrator windows", 0);
    return admin != 0;
}
