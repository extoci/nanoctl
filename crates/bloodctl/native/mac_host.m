// Screen and sound capture, H.264 encoding, input and the clipboard on macOS.
#include <pthread.h>
#import <AppKit/AppKit.h>
#import <GameController/GameController.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#include <mach/mach_time.h>
#include <unistd.h>
#include "common.h"

static uint64_t now_ns(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW); }
uint32_t bc_stamp(void) { return (uint32_t)(now_ns() / 100000); }
void bc_sleep_us(uint32_t us) {
    // Threads without a priority class wake up milliseconds late.
    static _Thread_local int ready;
    if (!ready) ready = 1, pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    usleep(us);
}

void bc_init(void) {
    static id<NSObject> activity;
    activity = [[NSProcessInfo processInfo] beginActivityWithOptions:NSActivityUserInitiated | NSActivityLatencyCritical reason:@"streaming"];
    (void)activity;
}

static bc_ring sound;

@interface BCVideo : NSObject <SCStreamOutput, SCStreamDelegate> {
  @public
    SCStream *stream;
    dispatch_queue_t queue;
    dispatch_semaphore_t fresh, encoded;
    NSLock *lock;
    CVPixelBufferRef latest, last;
    CVPixelBufferPoolRef pool;
    VTCompressionSessionRef enc;
    CMSampleBufferRef result;
    bc_scene *scene;
    uint8_t *bgra;
    uint32_t w, h, fps, kbps, want;
    int key, still;
    _Atomic int dead;
    uint64_t next;
    int64_t pts;
}
@end

@implementation BCVideo
- (void)stream:(SCStream *)s didOutputSampleBuffer:(CMSampleBufferRef)b ofType:(SCStreamOutputType)type {
    if (type == SCStreamOutputTypeAudio) {
        AudioBufferList list[2];
        CMBlockBufferRef block = NULL;
        char room[sizeof(AudioBufferList) + sizeof(AudioBuffer)];
        AudioBufferList *l = (AudioBufferList *)room;
        (void)list;
        if (CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(b, NULL, l, sizeof room, NULL, NULL, 0, &block)) return;
        int planar = l->mNumberBuffers > 1;
        uint32_t channels = planar ? 1 : l->mBuffers[0].mNumberChannels;
        uint32_t n = l->mBuffers[0].mDataByteSize / 4 / (channels ? channels : 1);
        const float *left = l->mBuffers[0].mData, *right = planar ? l->mBuffers[1].mData : left + (channels > 1);
        int16_t pcm[2048];
        for (uint32_t at = 0; at < n;) {
            uint32_t k = 0;
            for (; k < 1024 && at < n; k++, at++) {
                float a = left[at * channels], c = right[at * channels];
                pcm[k * 2] = (int16_t)(fmaxf(-1, fminf(1, a)) * 32767);
                pcm[k * 2 + 1] = (int16_t)(fmaxf(-1, fminf(1, c)) * 32767);
            }
            bc_ring_put(&sound, pcm, k);
        }
        if (block) CFRelease(block);
        return;
    }
    CVPixelBufferRef p = CMSampleBufferGetImageBuffer(b);
    if (!p) return; // nothing changed on the screen
    CVPixelBufferRetain(p);
    [lock lock];
    CVPixelBufferRef old = latest;
    latest = p;
    [lock unlock];
    if (old) CVPixelBufferRelease(old);
    else dispatch_semaphore_signal(fresh);
}
- (void)stream:(SCStream *)s didStopWithError:(NSError *)error {
    atomic_store(&dead, 1);
    dispatch_semaphore_signal(fresh);
}
@end

static void on_encoded(void *self, void *frame, OSStatus status, VTEncodeInfoFlags flags, CMSampleBufferRef b) {
    BCVideo *v = (__bridge BCVideo *)self;
    if (!status && b && !(flags & kVTEncodeInfo_FrameDropped)) v->result = (CMSampleBufferRef)CFRetain(b);
    dispatch_semaphore_signal(v->encoded);
}

static void set(BCVideo *v, CFStringRef key, id value) { VTSessionSetProperty(v->enc, key, (__bridge CFTypeRef)value); }

static OSStatus open_encoder(BCVideo *v) {
    NSDictionary *spec = @{(id)kVTVideoEncoderSpecification_EnableLowLatencyRateControl : @YES};
    OSStatus st = VTCompressionSessionCreate(NULL, (int32_t)v->w, (int32_t)v->h, kCMVideoCodecType_H264, (__bridge CFDictionaryRef)spec, NULL, NULL, on_encoded, (__bridge void *)v, &v->enc);
    if (st) st = VTCompressionSessionCreate(NULL, (int32_t)v->w, (int32_t)v->h, kCMVideoCodecType_H264, NULL, NULL, NULL, on_encoded, (__bridge void *)v, &v->enc);
    if (st) return st;
    set(v, kVTCompressionPropertyKey_RealTime, @YES);
    set(v, kVTCompressionPropertyKey_AllowFrameReordering, @NO);
    set(v, kVTCompressionPropertyKey_ProfileLevel, (__bridge id)kVTProfileLevel_H264_High_AutoLevel);
    set(v, kVTCompressionPropertyKey_ExpectedFrameRate, @(v->fps));
    set(v, kVTCompressionPropertyKey_MaxKeyFrameInterval, @(v->fps * 60));
    set(v, kVTCompressionPropertyKey_AverageBitRate, @(v->kbps * 1000));
    set(v, kVTCompressionPropertyKey_YCbCrMatrix, (__bridge id)kCVImageBufferYCbCrMatrix_ITU_R_709_2);
    set(v, kVTCompressionPropertyKey_ColorPrimaries, (__bridge id)kCVImageBufferColorPrimaries_ITU_R_709_2);
    set(v, kVTCompressionPropertyKey_TransferFunction, (__bridge id)kCVImageBufferTransferFunction_ITU_R_709_2);
    return VTCompressionSessionPrepareToEncodeFrames(v->enc);
}

static NSString *open_screen(BCVideo *v, uint32_t display) {
    __block SCShareableContent *content = nil;
    __block NSString *why = nil;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:YES completionHandler:^(SCShareableContent *c, NSError *e) {
        content = c;
        why = e.localizedDescription;
        dispatch_semaphore_signal(done);
    }];
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC))) return @"macOS did not answer the screen recording request";
    if (!content.displays.count) return why ?: @"no display is available";
    SCDisplay *d = display < content.displays.count ? content.displays[display] : content.displays[0];
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(d.displayID);
    v->w = mode ? (uint32_t)CGDisplayModeGetPixelWidth(mode) : (uint32_t)d.width;
    v->h = mode ? (uint32_t)CGDisplayModeGetPixelHeight(mode) : (uint32_t)d.height;
    if (mode) CGDisplayModeRelease(mode);
    // H.264 stops at 4096 pixels.
    if (v->w > 3840) v->h = v->h * 3840 / v->w, v->w = 3840;
    v->w &= ~1u, v->h &= ~1u;
    SCStreamConfiguration *c = [SCStreamConfiguration new];
    c.width = v->w;
    c.height = v->h;
    c.minimumFrameInterval = CMTimeMake(1, (int32_t)v->fps);
    c.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    c.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
    c.queueDepth = 5;
    c.showsCursor = NO;
    c.capturesAudio = YES;
    c.sampleRate = 48000;
    c.channelCount = 2;
    c.excludesCurrentProcessAudio = YES;
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:d excludingWindows:@[]];
    v->stream = [[SCStream alloc] initWithFilter:filter configuration:c delegate:v];
    NSError *e = nil;
    if (![v->stream addStreamOutput:v type:SCStreamOutputTypeScreen sampleHandlerQueue:v->queue error:&e]) return e.localizedDescription;
    [v->stream addStreamOutput:v type:SCStreamOutputTypeAudio sampleHandlerQueue:v->queue error:nil];
    [v->stream startCaptureWithCompletionHandler:^(NSError *error) {
        why = error.localizedDescription;
        dispatch_semaphore_signal(done);
    }];
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC))) return @"screen capture did not start";
    return why;
}

void bc_video_close(uint64_t h) {
    if (!h) return;
    BCVideo *v = (__bridge_transfer BCVideo *)(void *)(uintptr_t)h;
    if (v->stream) {
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        [v->stream stopCaptureWithCompletionHandler:^(NSError *e) { dispatch_semaphore_signal(done); }];
        dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
        dispatch_sync(v->queue, ^{});
    }
    if (v->enc) {
        VTCompressionSessionInvalidate(v->enc);
        CFRelease(v->enc);
    }
    if (v->result) CFRelease(v->result);
    if (v->latest) CVPixelBufferRelease(v->latest);
    if (v->last) CVPixelBufferRelease(v->last);
    if (v->pool) CVPixelBufferPoolRelease(v->pool);
    bc_scene_free(v->scene);
    free(v->bgra);
}

uint64_t bc_video_open(uint32_t display, uint32_t fps, uint32_t kbps, uint32_t scene, uint8_t *err, size_t cap) {
    @autoreleasepool {
        BCVideo *v = [BCVideo new];
        v->queue = dispatch_queue_create("bloodctl.capture", dispatch_queue_attr_make_with_qos_class(NULL, QOS_CLASS_USER_INTERACTIVE, 0));
        v->fresh = dispatch_semaphore_create(0);
        v->encoded = dispatch_semaphore_create(0);
        v->lock = [NSLock new];
        v->fps = fps;
        v->kbps = v->want = kbps;
        v->key = 1;
        v->w = 1920, v->h = 1080;
        uint64_t h = (uint64_t)(uintptr_t)(__bridge_retained void *)v;
        if (scene) {
            v->scene = bc_scene_new(scene, v->w, v->h);
            v->bgra = malloc((size_t)v->w * v->h * 4);
            NSDictionary *want = @{(id)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange), (id)kCVPixelBufferWidthKey : @(v->w), (id)kCVPixelBufferHeightKey : @(v->h), (id)kCVPixelBufferIOSurfacePropertiesKey : @{}};
            CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)want, &v->pool);
        } else {
            NSString *why = open_screen(v, display);
            if (why) return bc_fail(err, cap, why.UTF8String, 0), bc_video_close(h), 0;
        }
        OSStatus st = open_encoder(v);
        if (st) return bc_fail(err, cap, "no H.264 encoder works on this computer", st), bc_video_close(h), 0;
        v->next = now_ns();
        return h;
    }
}

void bc_video_control(uint64_t h, uint32_t kbps, uint32_t key) {
    BCVideo *v = (__bridge BCVideo *)(void *)(uintptr_t)h;
    v->want = kbps;
    v->key |= key != 0;
}

int64_t bc_video_describe(uint64_t h, uint8_t *out, size_t cap) {
    BCVideo *v = (__bridge BCVideo *)(void *)(uintptr_t)h;
    CFBooleanRef hw = NULL;
    VTSessionCopyProperty(v->enc, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder, NULL, &hw);
    int n = snprintf((char *)out, cap, "VideoToolbox (%s), %ux%u", hw == kCFBooleanTrue ? "hardware" : "software", v->w, v->h);
    if (hw) CFRelease(hw);
    return n;
}

static int grab(BCVideo *v, uint32_t timeout_ms) {
    if (v->scene) {
        uint64_t t = now_ns();
        if (v->next > t) usleep((useconds_t)((v->next - t) / 1000));
        v->next += 1000000000ull / v->fps;
        if (v->next < now_ns()) v->next = now_ns();
        bc_scene_draw(v->scene, v->bgra, (size_t)v->w * 4);
        CVPixelBufferRef p = NULL;
        if (CVPixelBufferPoolCreatePixelBuffer(NULL, v->pool, &p)) return -1;
        CVPixelBufferLockBaseAddress(p, 0);
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(p, 0);
        for (int plane = 0; plane < 2; plane++) if (CVPixelBufferGetBytesPerRowOfPlane(p, (size_t)plane) != stride) return -1;
        bc_nv12(v->bgra, (size_t)v->w * 4, v->w, v->h, CVPixelBufferGetBaseAddressOfPlane(p, 0), CVPixelBufferGetBaseAddressOfPlane(p, 1), stride);
        CVPixelBufferUnlockBaseAddress(p, 0);
        if (v->last) CVPixelBufferRelease(v->last);
        v->last = p;
        return 1;
    }
    if (atomic_load(&v->dead)) return -1;
    if (dispatch_semaphore_wait(v->fresh, dispatch_time(DISPATCH_TIME_NOW, timeout_ms * NSEC_PER_MSEC))) return 0;
    [v->lock lock];
    CVPixelBufferRef p = v->latest;
    v->latest = NULL;
    [v->lock unlock];
    if (!p) return 0;
    if (v->last) CVPixelBufferRelease(v->last);
    v->last = p;
    return 1;
}

static size_t put(uint8_t *out, size_t cap, size_t at, const uint8_t *p, size_t n) {
    if (at + n + 4 > cap) return cap + 1;
    memcpy(out + at, "\0\0\0\1", 4);
    memcpy(out + at + 4, p, n);
    return at + n + 4;
}

int64_t bc_video_next(uint64_t h, uint32_t timeout_ms, uint8_t *out, size_t cap, uint32_t *info, size_t n) {
    @autoreleasepool {
        BCVideo *v = (__bridge BCVideo *)(void *)(uintptr_t)h;
        int got = grab(v, timeout_ms);
        if (got < 0) return -1;
        if (got) v->still = 0;
        // Sharpen a still picture for a moment, then stop.
        else if (!v->last || (!v->key && v->still++ >= 12)) return 0;
        uint64_t begin = now_ns();
        if (v->want != v->kbps) {
            v->kbps = v->want;
            set(v, kVTCompressionPropertyKey_AverageBitRate, @(v->kbps * 1000));
        }
        int asked = v->key;
        NSDictionary *options = asked ? @{(id)kVTEncodeFrameOptionKey_ForceKeyFrame : @YES} : nil;
        v->key = 0;
        CMTime at = CMTimeMake(v->pts++, (int32_t)v->fps);
        if (VTCompressionSessionEncodeFrame(v->enc, v->last, at, kCMTimeInvalid, (__bridge CFDictionaryRef)options, NULL, NULL)) return -1;
        if (dispatch_semaphore_wait(v->encoded, dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_MSEC))) {
            // Some encoders hold a frame back until they are told to finish.
            VTCompressionSessionCompleteFrames(v->enc, kCMTimeInvalid);
            if (dispatch_semaphore_wait(v->encoded, dispatch_time(DISPATCH_TIME_NOW, 250 * NSEC_PER_MSEC))) return -1;
        }
        CMSampleBufferRef s = v->result;
        v->result = NULL;
        if (!s) return v->key |= asked, 0;
        CFArrayRef notes = CMSampleBufferGetSampleAttachmentsArray(s, false);
        int key = 1;
        if (notes && CFArrayGetCount(notes)) key = !CFDictionaryContainsKey(CFArrayGetValueAtIndex(notes, 0), kCMSampleAttachmentKey_NotSync);
        size_t size = 0;
        if (key) {
            CMFormatDescriptionRef f = CMSampleBufferGetFormatDescription(s);
            for (size_t i = 0; i < 2; i++) {
                const uint8_t *p;
                size_t len;
                if (!CMVideoFormatDescriptionGetH264ParameterSetAtIndex(f, i, &p, &len, NULL, NULL)) size = put(out, cap, size, p, len);
            }
        }
        CMBlockBufferRef block = CMSampleBufferGetDataBuffer(s), flat = NULL;
        size_t total = 0;
        char *p = NULL;
        if (!CMBlockBufferCreateContiguous(NULL, block, NULL, NULL, 0, 0, 0, &flat) && !CMBlockBufferGetDataPointer(flat, 0, NULL, &total, &p)) {
            for (size_t i = 0; i + 4 <= total && size <= cap;) {
                const uint8_t *q = (const uint8_t *)p + i;
                size_t len = (size_t)q[0] << 24 | (size_t)q[1] << 16 | (size_t)q[2] << 8 | q[3];
                if (i + 4 + len > total) break;
                size = put(out, cap, size, q + 4, len);
                i += 4 + len;
            }
        }
        if (flat) CFRelease(flat);
        CFRelease(s);
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        uint32_t cursor = CGCursorIsVisible();
#pragma clang diagnostic pop
        if (n >= 5) info[0] = (uint32_t)key, info[1] = v->w, info[2] = v->h, info[3] = (uint32_t)((now_ns() - begin) / 1000), info[4] = cursor;
        return size > cap ? -1 : (int64_t)size;
    }
}

// The capture stream delivers sound too, so this only empties what is stale.
uint64_t bc_audio_open(void) {
    atomic_store(&sound.tail, atomic_load(&sound.head));
    return 1;
}
int64_t bc_audio_read(uint64_t h, uint8_t *out, size_t cap) {
    (void)h;
    uint32_t want = (uint32_t)(cap / 4);
    return bc_ring_len(&sound) < want ? 0 : (int64_t)bc_ring_get(&sound, (int16_t *)out, want) * 4;
}
void bc_audio_close(uint64_t h) { (void)h; }

// Input.

static CGEventFlags modifiers;
static uint32_t buttons;
static CGPoint pointer;

static void post(CGEventRef e) {
    if (!e) return;
    CGEventSetFlags(e, modifiers);
    CGEventPost(kCGHIDEventTap, e);
    CFRelease(e);
}

void bc_input_key(uint32_t native, uint32_t down) {
    static const struct { uint8_t code; CGEventFlags flag; } mods[] = {
        {56, kCGEventFlagMaskShift}, {60, kCGEventFlagMaskShift}, {59, kCGEventFlagMaskControl}, {62, kCGEventFlagMaskControl},
        {58, kCGEventFlagMaskAlternate}, {61, kCGEventFlagMaskAlternate}, {55, kCGEventFlagMaskCommand}, {54, kCGEventFlagMaskCommand},
    };
    if (native == 57 && down) modifiers ^= kCGEventFlagMaskAlphaShift;
    for (size_t i = 0; i < 8; i++)
        if (mods[i].code == native) modifiers = down ? modifiers | mods[i].flag : modifiers & ~mods[i].flag;
    post(CGEventCreateKeyboardEvent(NULL, (CGKeyCode)native, down));
}

static void mouse(CGEventType type, CGMouseButton b, int32_t dx, int32_t dy, int clicks) {
    CGEventRef e = CGEventCreateMouseEvent(NULL, type, pointer, b);
    if (!e) return;
    CGEventSetIntegerValueField(e, kCGMouseEventDeltaX, dx);
    CGEventSetIntegerValueField(e, kCGMouseEventDeltaY, dy);
    if (clicks) CGEventSetIntegerValueField(e, kCGMouseEventClickState, clicks);
    post(e);
}

static void moved(int32_t dx, int32_t dy) {
    if (buttons & 1) mouse(kCGEventLeftMouseDragged, kCGMouseButtonLeft, dx, dy, 0);
    else if (buttons & 2) mouse(kCGEventRightMouseDragged, kCGMouseButtonRight, dx, dy, 0);
    else if (buttons) mouse(kCGEventOtherMouseDragged, kCGMouseButtonCenter, dx, dy, 0);
    else mouse(kCGEventMouseMoved, kCGMouseButtonLeft, dx, dy, 0);
}

void bc_input_move(int32_t dx, int32_t dy) {
    CGEventRef e = CGEventCreate(NULL);
    pointer = CGEventGetLocation(e);
    CFRelease(e);
    CGRect all = CGRectNull;
    CGDirectDisplayID ids[16];
    uint32_t n = 0;
    CGGetActiveDisplayList(16, ids, &n);
    for (uint32_t i = 0; i < n; i++) all = CGRectUnion(all, CGDisplayBounds(ids[i]));
    pointer.x = fmin(fmax(pointer.x + dx, CGRectGetMinX(all)), CGRectGetMaxX(all) - 1);
    pointer.y = fmin(fmax(pointer.y + dy, CGRectGetMinY(all)), CGRectGetMaxY(all) - 1);
    moved(dx, dy);
}

void bc_input_point(uint32_t display, uint32_t x, uint32_t y) {
    CGDirectDisplayID ids[16];
    uint32_t n = 0;
    CGGetActiveDisplayList(16, ids, &n);
    CGRect r = CGDisplayBounds(display < n ? ids[display] : CGMainDisplayID());
    pointer = CGPointMake(r.origin.x + (r.size.width - 1) * x / 65535, r.origin.y + (r.size.height - 1) * y / 65535);
    moved(0, 0);
}

void bc_input_button(uint32_t button, uint32_t down) {
    static const CGMouseButton order[] = {kCGMouseButtonLeft, kCGMouseButtonRight, kCGMouseButtonCenter, 3, 4};
    static uint64_t last_ns;
    static CGPoint last;
    static uint32_t last_button;
    static int clicks;
    if (button > 4) return;
    buttons = down ? buttons | 1u << button : buttons & ~(1u << button);
    if (down) {
        // Posted events need their own double click count.
        int again = button == last_button && now_ns() - last_ns < (uint64_t)([NSEvent doubleClickInterval] * 1e9) && fabs(pointer.x - last.x) < 5 && fabs(pointer.y - last.y) < 5;
        clicks = again ? clicks + 1 : 1;
        last_ns = now_ns(), last = pointer, last_button = button;
    }
    CGEventType type = button == 0 ? (down ? kCGEventLeftMouseDown : kCGEventLeftMouseUp)
        : button == 1 ? (down ? kCGEventRightMouseDown : kCGEventRightMouseUp) : (down ? kCGEventOtherMouseDown : kCGEventOtherMouseUp);
    mouse(type, order[button], 0, 0, clicks);
}

// 120 units are one wheel step, which is about 40 pixels.
void bc_input_wheel(int32_t dx, int32_t dy) { post(CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 2, dy / 3, -dx / 3)); }

// macOS has no supported way to add a virtual gamepad.
void bc_input_pad(uint32_t slot, const uint8_t *r, size_t len) { (void)slot, (void)r, (void)len; }
void bc_input_unplug(void) {}

int64_t bc_clip_get(uint32_t *seen, size_t n, uint8_t *out, size_t cap) {
    @autoreleasepool {
        NSPasteboard *p = [NSPasteboard generalPasteboard];
        uint32_t now = (uint32_t)p.changeCount;
        if (!n || now == seen[0]) return -1;
        seen[0] = now;
        // Password managers mark what must not be shared.
        if ([p.types containsObject:@"org.nspasteboard.ConcealedType"]) return -1;
        NSData *d = [[p stringForType:NSPasteboardTypeString] dataUsingEncoding:NSUTF8StringEncoding];
        if (!d || d.length > cap) return -1;
        memcpy(out, d.bytes, d.length);
        return (int64_t)d.length;
    }
}

void bc_clip_set(const uint8_t *text, size_t len) {
    @autoreleasepool {
        NSString *s = [[NSString alloc] initWithBytes:text length:len encoding:NSUTF8StringEncoding];
        if (!s) return;
        [[NSPasteboard generalPasteboard] clearContents];
        [[NSPasteboard generalPasteboard] setString:s forType:NSPasteboardTypeString];
    }
}

uint32_t bc_ready(uint8_t *why, size_t cap) {
    if (!CGPreflightScreenCaptureAccess()) {
        CGRequestScreenCaptureAccess();
        return bc_fail(why, cap, "allow Screen Recording for bloodctl in System Settings", 0), 0;
    }
    NSDictionary *ask = @{(__bridge id)kAXTrustedCheckOptionPrompt : @YES};
    if (!AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)ask)) return bc_fail(why, cap, "allow Accessibility for bloodctl in System Settings", 0), 0;
    return 1;
}
