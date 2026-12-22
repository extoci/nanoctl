// The viewer window on macOS: decode, draw, play sound and read input.
#import <AVFoundation/AVFoundation.h>
#import <AppKit/AppKit.h>
#import <AudioToolbox/AudioToolbox.h>
#import <GameController/GameController.h>
#import <VideoToolbox/VideoToolbox.h>
#include "common.h"

#define EVENTS 512

@interface BCSurface : NSView
@property(nonatomic) AVSampleBufferDisplayLayer *layerOut;
@end

@interface BCView : NSObject <NSWindowDelegate> {
  @public
    NSWindow *window;
    BCSurface *surface;
    AVSampleBufferDisplayLayer *layer;
    VTDecompressionSessionRef dec;
    CMVideoFormatDescriptionRef format;
    CVPixelBufferRef picture;
    AudioComponentInstance speaker;
    bc_ring ring;
    int32_t events[EVENTS][4];
    int count;
    uint32_t frames, w, h;
    int headless, relative;
    _Atomic int cursor;
    int seen_cursor;
    int32_t pad[4][3];
}
@end

static void add(BCView *v, int32_t kind, int32_t a, int32_t b, int32_t c) {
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

static void capture_mouse(BCView *v, int on) {
    if (v->relative == on) return;
    v->relative = on;
    CGAssociateMouseAndMouseCursorPosition(!on);
    if (on) [NSCursor hide];
    else [NSCursor unhide];
}

@implementation BCSurface
- (BOOL)acceptsFirstResponder { return YES; }
- (void)layout {
    [super layout];
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    self.layerOut.frame = self.bounds;
    [CATransaction commit];
}
@end

@implementation BCView
- (BOOL)windowShouldClose:(NSWindow *)w {
    add(self, EV_CLOSE, 0, 0, 0);
    return NO;
}
- (void)windowDidResignKey:(NSNotification *)n {
    capture_mouse(self, 0);
    add(self, EV_BLUR, 0, 0, 0);
}
@end

static OSStatus render(void *self, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *at, UInt32 bus, UInt32 n, AudioBufferList *data) {
    BCView *v = (__bridge BCView *)self;
    bc_ring_play(&v->ring, data->mBuffers[0].mData, n);
    return noErr;
}

static void open_speaker(BCView *v) {
    AudioComponentDescription d = {kAudioUnitType_Output, kAudioUnitSubType_DefaultOutput, kAudioUnitManufacturer_Apple, 0, 0};
    AudioComponent c = AudioComponentFindNext(NULL, &d);
    if (!c || AudioComponentInstanceNew(c, &v->speaker)) return;
    AudioStreamBasicDescription f = {48000, kAudioFormatLinearPCM, kLinearPCMFormatFlagIsSignedInteger | kLinearPCMFormatFlagIsPacked, 4, 1, 4, 2, 16, 0};
    AURenderCallbackStruct cb = {render, (__bridge void *)v};
    AudioUnitSetProperty(v->speaker, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0, &f, sizeof f);
    AudioUnitSetProperty(v->speaker, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0, &cb, sizeof cb);
    if (!AudioUnitInitialize(v->speaker)) AudioOutputUnitStart(v->speaker);
}

uint64_t bc_view_open(uint32_t headless, uint8_t *err, size_t cap) {
    @autoreleasepool {
        (void)err, (void)cap;
        BCView *v = [BCView new];
        v->headless = (int)headless;
        atomic_store(&v->cursor, 1);
        v->seen_cursor = 1;
        if (!headless) {
            [NSApplication sharedApplication];
            [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
            [NSApp finishLaunching];
            v->window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 1280, 720)
                styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable | NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable
                backing:NSBackingStoreBuffered defer:NO];
            v->window.releasedWhenClosed = NO;
            v->window.title = @"bloodctl";
            v->window.delegate = v;
            v->window.acceptsMouseMovedEvents = YES;
            v->window.collectionBehavior = NSWindowCollectionBehaviorFullScreenPrimary;
            v->window.backgroundColor = NSColor.blackColor;
            v->surface = [BCSurface new];
            v->surface.wantsLayer = YES;
            v->layer = [AVSampleBufferDisplayLayer new];
            v->layer.videoGravity = AVLayerVideoGravityResizeAspect;
            v->surface.layerOut = v->layer;
            [v->surface.layer addSublayer:v->layer];
            v->window.contentView = v->surface;
            [v->window center];
            [v->window makeKeyAndOrderFront:nil];
            [v->window makeFirstResponder:v->surface];
            [NSApp activateIgnoringOtherApps:YES];
            open_speaker(v);
        }
        return (uint64_t)(uintptr_t)(__bridge_retained void *)v;
    }
}

static void point(BCView *v, NSEvent *e) {
    NSRect b = v->surface.bounds;
    NSPoint p = [v->surface convertPoint:e.locationInWindow fromView:nil];
    double sw = v->w ? v->w : b.size.width, sh = v->h ? v->h : b.size.height;
    double scale = fmin(b.size.width / sw, b.size.height / sh);
    double x = (p.x - (b.size.width - sw * scale) / 2) / (sw * scale), y = 1 - (p.y - (b.size.height - sh * scale) / 2) / (sh * scale);
    add(v, EV_POINT, (int32_t)(fmin(fmax(x, 0), 1) * 65535), (int32_t)(fmin(fmax(y, 0), 1) * 65535), 0);
}

// True when the event is for the host and AppKit should not see it.
static int handle(BCView *v, NSEvent *e) {
    if (e.window != v->window || !v->window.isKeyWindow) return 0;
    NSEventModifierFlags all = NSEventModifierFlagControl | NSEventModifierFlagOption | NSEventModifierFlagShift;
    NSPoint at = e.locationInWindow;
    int inside = NSPointInRect(at, v->surface.frame);
    switch (e.type) {
    case NSEventTypeKeyDown:
    case NSEventTypeKeyUp: {
        int down = e.type == NSEventTypeKeyDown;
        if (down && e.isARepeat) return 1;
        if (down && e.keyCode == 103) return [v->window toggleFullScreen:nil], 1; // F11
        if (down && (e.modifierFlags & all) == all && e.keyCode == 12) return add(v, EV_CLOSE, 0, 0, 0), 1;
        if (down && (e.modifierFlags & all) == all && e.keyCode == 46) return capture_mouse(v, !v->relative), 1;
        add(v, EV_KEY, e.keyCode, down, 0);
        return 1;
    }
    case NSEventTypeFlagsChanged: {
        // The low bits say which of the two keys changed.
        static const struct { uint16_t code; uint32_t bit; } keys[] = {{56, 2}, {60, 4}, {59, 1}, {62, 0x2000}, {58, 0x20}, {61, 0x40}, {55, 8}, {54, 0x10}};
        if (e.keyCode == 57) add(v, EV_KEY, 57, 1, 0), add(v, EV_KEY, 57, 0, 0);
        for (int i = 0; i < 8; i++)
            if (keys[i].code == e.keyCode) add(v, EV_KEY, e.keyCode, (e.modifierFlags & keys[i].bit) != 0, 0);
        return 1;
    }
    case NSEventTypeMouseMoved:
    case NSEventTypeLeftMouseDragged:
    case NSEventTypeRightMouseDragged:
    case NSEventTypeOtherMouseDragged:
        if (v->relative) add(v, EV_MOVE, (int32_t)e.deltaX, (int32_t)e.deltaY, 0);
        else if (inside) point(v, e);
        return 0;
    case NSEventTypeLeftMouseDown:
    case NSEventTypeRightMouseDown:
    case NSEventTypeOtherMouseDown:
        if (inside) add(v, EV_BUTTON, (int32_t)e.buttonNumber, 1, 0);
        return 0;
    case NSEventTypeLeftMouseUp:
    case NSEventTypeRightMouseUp:
    case NSEventTypeOtherMouseUp: return add(v, EV_BUTTON, (int32_t)e.buttonNumber, 0, 0), 0;
    case NSEventTypeScrollWheel: {
        double k = e.hasPreciseScrollingDeltas ? 3 : 120;
        int32_t dx = (int32_t)(-e.scrollingDeltaX * k), dy = (int32_t)(e.scrollingDeltaY * k);
        if (dx || dy) add(v, EV_WHEEL, dx, dy, 0);
        return 1;
    }
    default: return 0;
    }
}

static void read_pads(BCView *v) {
    int slot = 0;
    for (GCController *c in GCController.controllers) {
        GCExtendedGamepad *g = c.extendedGamepad;
        if (!g || slot > 3) continue;
        // The same layout as XINPUT_GAMEPAD.
        struct { uint16_t buttons; uint8_t lt, rt; int16_t lx, ly, rx, ry; } r = {0};
        GCControllerButtonInput *order[16] = {g.dpad.up, g.dpad.down, g.dpad.left, g.dpad.right, g.buttonMenu, g.buttonOptions, g.leftThumbstickButton,
            g.rightThumbstickButton, g.leftShoulder, g.rightShoulder, g.buttonHome, nil, g.buttonA, g.buttonB, g.buttonX, g.buttonY};
        for (int i = 0; i < 16; i++) if (order[i].isPressed) r.buttons |= (uint16_t)(1u << i);
        r.lt = (uint8_t)(g.leftTrigger.value * 255), r.rt = (uint8_t)(g.rightTrigger.value * 255);
        r.lx = (int16_t)(g.leftThumbstick.xAxis.value * 32767), r.ly = (int16_t)(g.leftThumbstick.yAxis.value * 32767);
        r.rx = (int16_t)(g.rightThumbstick.xAxis.value * 32767), r.ry = (int16_t)(g.rightThumbstick.yAxis.value * 32767);
        if (memcmp(v->pad[slot], &r, 12)) {
            memcpy(v->pad[slot], &r, 12);
            add(v, EV_PAD | slot << 8, v->pad[slot][0], v->pad[slot][1], v->pad[slot][2]);
        }
        slot++;
    }
}

int64_t bc_view_pump(uint64_t h, uint32_t timeout_ms, int32_t *events, size_t n) {
    BCView *v = (__bridge BCView *)(void *)(uintptr_t)h;
    if (v->headless) return bc_sleep_us(timeout_ms * 1000), 0;
    @autoreleasepool {
        NSDate *until = v->count ? NSDate.distantPast : [NSDate dateWithTimeIntervalSinceNow:timeout_ms / 1000.0];
        NSEvent *e;
        while (v->count < EVENTS - 8 && (e = [NSApp nextEventMatchingMask:NSEventMaskAny untilDate:until inMode:NSDefaultRunLoopMode dequeue:YES])) {
            if (!handle(v, e)) [NSApp sendEvent:e];
            until = NSDate.distantPast;
        }
        // A game on the host hides its pointer, so hand it raw mouse movement.
        int visible = atomic_load(&v->cursor);
        if (visible != v->seen_cursor && v->window.isKeyWindow) capture_mouse(v, !visible), v->seen_cursor = visible;
        if (v->window.isKeyWindow) read_pads(v);
    }
    int count = v->count < (int)(n / 4) ? v->count : (int)(n / 4);
    memcpy(events, v->events, (size_t)count * 16);
    memmove(v->events, v->events + count, (size_t)(v->count - count) * 16);
    v->count -= count;
    return count;
}

static void on_decoded(void *self, void *frame, OSStatus status, VTDecodeInfoFlags flags, CVImageBufferRef image, CMTime at, CMTime duration) {
    BCView *v = (__bridge BCView *)self;
    if (!status && image) v->picture = CVPixelBufferRetain(image);
}

static int open_decoder(BCView *v, CMVideoFormatDescriptionRef f) {
    if (v->dec && VTDecompressionSessionCanAcceptFormatDescription(v->dec, f)) {
        CFRelease(v->format);
        v->format = f;
        return 1;
    }
    if (v->dec) VTDecompressionSessionInvalidate(v->dec), CFRelease(v->dec), v->dec = NULL;
    if (v->format) CFRelease(v->format);
    v->format = f;
    NSDictionary *want = @{(id)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange), (id)kCVPixelBufferIOSurfacePropertiesKey : @{}};
    VTDecompressionOutputCallbackRecord cb = {on_decoded, (__bridge void *)v};
    if (VTDecompressionSessionCreate(NULL, f, NULL, (__bridge CFDictionaryRef)want, &cb, &v->dec)) return 0;
    VTSessionSetProperty(v->dec, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    CMVideoDimensions d = CMVideoFormatDescriptionGetDimensions(f);
    v->w = (uint32_t)d.width, v->h = (uint32_t)d.height;
    return 1;
}

static void display(BCView *v, CVPixelBufferRef p) {
    CMVideoFormatDescriptionRef f = NULL;
    CMSampleBufferRef s = NULL;
    CMSampleTimingInfo t = {kCMTimeInvalid, kCMTimeInvalid, kCMTimeInvalid};
    if (!CMVideoFormatDescriptionCreateForImageBuffer(NULL, p, &f) && !CMSampleBufferCreateReadyWithImageBuffer(NULL, p, f, &t, &s)) {
        CFMutableDictionaryRef note = (CFMutableDictionaryRef)CFArrayGetValueAtIndex(CMSampleBufferGetSampleAttachmentsArray(s, true), 0);
        CFDictionarySetValue(note, kCMSampleAttachmentKey_DisplayImmediately, kCFBooleanTrue);
        AVSampleBufferVideoRenderer *r = v->layer.sampleBufferRenderer;
        if (r.status == AVQueuedSampleBufferRenderingStatusFailed) [r flush];
        [r enqueueSampleBuffer:s];
    }
    if (s) CFRelease(s);
    if (f) CFRelease(f);
}

int64_t bc_view_video(uint64_t h, const uint8_t *data, size_t len, uint32_t *info, size_t n) {
    @autoreleasepool {
        BCView *v = (__bridge BCView *)(void *)(uintptr_t)h;
        if (n < 5) return -1;
        memset(info, 0, 20);
        // Split the Annex B stream and give VideoToolbox lengths instead.
        const uint8_t *sets[2] = {NULL, NULL};
        size_t sizes[2] = {0, 0};
        NSMutableData *body = [NSMutableData dataWithCapacity:len + 64];
        size_t i = 0;
        while (i + 3 < len && !(data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1)) i++;
        while (i + 3 < len) {
            size_t start = i + 3, end = start;
            while (end + 2 < len && !(data[end] == 0 && data[end + 1] == 0 && data[end + 2] <= 1)) end++;
            size_t next = end;
            if (end + 2 >= len) end = next = len;
            else while (next + 2 < len && !(data[next] == 0 && data[next + 1] == 0 && data[next + 2] == 1)) next++;
            int type = data[start] & 31;
            if (type == 7 || type == 8) sets[type - 7] = data + start, sizes[type - 7] = end - start;
            else if (type != 9) {
                uint32_t size = CFSwapInt32HostToBig((uint32_t)(end - start));
                [body appendBytes:&size length:4];
                [body appendBytes:data + start length:end - start];
            }
            i = next;
        }
        if (sets[0] && sets[1]) {
            CMVideoFormatDescriptionRef f = NULL;
            if (CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL, 2, sets, sizes, 4, &f) || !open_decoder(v, f)) return -1;
        }
        if (!v->dec || !body.length) return -1;
        CMBlockBufferRef block = NULL;
        CMSampleBufferRef s = NULL;
        size_t size = body.length;
        OSStatus st = CMBlockBufferCreateWithMemoryBlock(NULL, body.mutableBytes, size, kCFAllocatorNull, NULL, 0, size, 0, &block);
        if (!st) st = CMSampleBufferCreateReady(NULL, block, v->format, 1, 0, NULL, 1, &size, &s);
        if (!st) st = VTDecompressionSessionDecodeFrame(v->dec, s, kVTDecodeFrame_1xRealTimePlayback, NULL, NULL);
        if (s) CFRelease(s);
        if (block) CFRelease(block);
        CVPixelBufferRef p = v->picture;
        v->picture = NULL;
        if (st || !p) return p ? CVPixelBufferRelease(p), -1 : -1;
        info[0] = v->w, info[1] = v->h, info[2] = ++v->frames;
        if (v->headless) {
            CVPixelBufferLockBaseAddress(p, kCVPixelBufferLock_ReadOnly);
            info[4] = (uint32_t)bc_scene_read(CVPixelBufferGetBaseAddressOfPlane(p, 0), CVPixelBufferGetBytesPerRowOfPlane(p, 0), v->w, v->h, &info[3]);
            CVPixelBufferUnlockBaseAddress(p, kCVPixelBufferLock_ReadOnly);
        } else display(v, p);
        CVPixelBufferRelease(p);
        return 0;
    }
}

void bc_view_audio(uint64_t h, const uint8_t *pcm, size_t len) {
    BCView *v = (__bridge BCView *)(void *)(uintptr_t)h;
    if (v->speaker) bc_ring_put(&v->ring, (const int16_t *)pcm, (uint32_t)(len / 4));
}

void bc_view_cursor(uint64_t h, uint32_t visible) { atomic_store(&((__bridge BCView *)(void *)(uintptr_t)h)->cursor, (int)visible); }

void bc_view_close(uint64_t h) {
    if (!h) return;
    BCView *v = (__bridge_transfer BCView *)(void *)(uintptr_t)h;
    if (v->window) capture_mouse(v, 0);
    if (v->speaker) AudioOutputUnitStop(v->speaker), AudioComponentInstanceDispose(v->speaker);
    if (v->dec) VTDecompressionSessionInvalidate(v->dec), CFRelease(v->dec);
    if (v->format) CFRelease(v->format);
    [v->window close];
}
