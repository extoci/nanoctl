//! Pointer confinement and event-based relative motion for game mouse mode.
//! Each platform owns its capture source until unlock or drop. Polling only
//! drains accumulated events; it never samples or re-centers the cursor.

#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

pub struct PointerLock {
    active: bool,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    capture: Option<platform::Capture>,
}

impl Default for PointerLock {
    fn default() -> Self {
        Self::new()
    }
}

impl PointerLock {
    pub fn new() -> Self {
        Self {
            active: false,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            capture: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Windows sends mouse buttons to `session` from its input thread. Hosts without
    /// `side_buttons` refuse the back and forward buttons.
    pub fn lock(&mut self, session: Option<&crate::session::SessionHandle>, side_buttons: bool) {
        if self.active {
            return;
        }
        #[cfg(not(target_os = "windows"))]
        let _ = (session, side_buttons);
        #[cfg(target_os = "macos")]
        {
            self.capture = platform::Capture::lock();
            self.active = self.capture.is_some();
        }
        #[cfg(target_os = "windows")]
        {
            self.capture = platform::Capture::lock(session.cloned(), side_buttons);
            self.active = self.capture.is_some();
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            self.active = true;
        }
    }

    /// Returns the buttons that the capture left down on the host. The UI must
    /// release those.
    pub fn unlock(&mut self) -> [bool; 5] {
        self.active = false;
        #[cfg(target_os = "windows")]
        if let Some(capture) = self.capture.take() {
            return capture.finish();
        }
        #[cfg(target_os = "macos")]
        {
            self.capture = None;
        }
        [false; 5]
    }

    /// Whether the capture sends mouse buttons itself. The toolkit's copies must then
    /// not be sent again.
    pub fn sends_buttons(&self) -> bool {
        cfg!(target_os = "windows") && self.active
    }

    /// The UI reached its own copy of a locked click.
    pub fn ui_reached_click(&self, button: u8, down: bool) {
        #[cfg(target_os = "windows")]
        if let Some(capture) = &self.capture {
            capture.ui_reached_click(button, down);
        }
        #[cfg(not(target_os = "windows"))]
        let _ = (button, down);
    }

    /// The UI has sent the key or wheel event it is handling.
    pub fn ui_handled_input(&self) {
        #[cfg(target_os = "windows")]
        if let Some(capture) = &self.capture {
            capture.ui_handled_input();
        }
    }

    /// Clears events that never reached a handler, such as swallowed keys.
    pub fn ui_frame(&self) {
        #[cfg(target_os = "windows")]
        if let Some(capture) = &self.capture {
            capture.ui_frame();
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(crate) fn shared_deltas(&self) -> Option<std::sync::Arc<DeltaAccumulator>> {
        self.capture.as_ref().map(|capture| capture.shared_deltas())
    }

    pub fn drain_deltas(&mut self) -> Vec<(i16, i16)> {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Some(capture) = &self.capture {
            let (dx, dy) = capture.drain();
            return split_i16_deltas(dx, dy);
        }
        Vec::new()
    }
}

impl Drop for PointerLock {
    fn drop(&mut self) {
        self.unlock();
    }
}

/// Pointer speed in percent. The host scales nothing itself.
#[cfg(any(target_os = "macos", target_os = "windows", test))]
pub(crate) static SPEED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);

// Keep both axes in one critical section so event dispatch and frame polling
// cannot consume half an event each. Preserve subpixel motion between polls.
// The condvar lets a dedicated input relay wake on the first raw event instead
// of waiting for the next animation frame.
#[cfg(any(target_os = "macos", target_os = "windows", test))]
#[derive(Default)]
pub(crate) struct DeltaAccumulator {
    delta: std::sync::Mutex<(f64, f64)>,
    wake: std::sync::Condvar,
    has_pending_delta: std::sync::atomic::AtomicBool,
    has_direct_udp: std::sync::atomic::AtomicBool,
    direct_udp: std::sync::RwLock<Option<crate::session::DirectUdpSlot>>,
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
impl DeltaAccumulator {
    pub(crate) fn set_direct_udp(&self, slot: Option<crate::session::DirectUdpSlot>) {
        let installed = slot.is_some();
        if let Ok(mut guard) = self.direct_udp.write() {
            *guard = slot;
        }
        self.has_direct_udp
            .store(installed, std::sync::atomic::Ordering::Release);
    }

    fn try_send_direct_udp(&self, sx: i16, sy: i16) -> bool {
        self.direct_udp
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|slot| slot.try_send_relative(sx, sy)))
            .unwrap_or(false)
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn add_int(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        if SPEED.load(std::sync::atomic::Ordering::Relaxed) != 100 {
            return self.add_scaled(f64::from(dx), f64::from(dy));
        }
        if self
            .has_direct_udp
            .load(std::sync::atomic::Ordering::Acquire)
            && !self
                .has_pending_delta
                .load(std::sync::atomic::Ordering::Acquire)
            && let (Ok(sx), Ok(sy)) = (i16::try_from(dx), i16::try_from(dy))
            && self.try_send_direct_udp(sx, sy)
        {
            return;
        }
        self.add(f64::from(dx), f64::from(dy));
    }

    /// Motion straight from the mouse, at the chosen speed.
    pub(crate) fn add_scaled(&self, dx: f64, dy: f64) {
        let speed = f64::from(SPEED.load(std::sync::atomic::Ordering::Relaxed)) / 100.0;
        self.add(dx * speed, dy * speed);
    }

    pub(crate) fn add(&self, dx: f64, dy: f64) {
        if (dx == 0.0 && dy == 0.0) || !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let fast_udp = self
            .has_direct_udp
            .load(std::sync::atomic::Ordering::Acquire);
        // Fast path for 1000Hz–8000Hz integer mouse deltas: when no subpixel
        // or queued remainder is pending in `self.delta`, send straight over
        // direct UDP without acquiring `self.delta.lock()`.
        if fast_udp
            && !self
                .has_pending_delta
                .load(std::sync::atomic::Ordering::Acquire)
            && dx.fract() == 0.0
            && dy.fract() == 0.0
            && dx >= f64::from(i16::MIN)
            && dx <= f64::from(i16::MAX)
            && dy >= f64::from(i16::MIN)
            && dy <= f64::from(i16::MAX)
            && self.try_send_direct_udp(dx as i16, dy as i16)
        {
            return;
        }
        let mut inline_delta: Option<(i16, i16)> = None;
        let should_wake = {
            let mut delta = self.delta.lock().unwrap_or_else(|e| e.into_inner());
            delta.0 += dx;
            delta.1 += dy;
            let ix = delta.0 as i32;
            let iy = delta.1 as i32;
            let wake = if ix != 0 || iy != 0 {
                if fast_udp && let (Ok(sx), Ok(sy)) = (i16::try_from(ix), i16::try_from(iy)) {
                    delta.0 -= f64::from(ix);
                    delta.1 -= f64::from(iy);
                    inline_delta = Some((sx, sy));
                    false
                } else {
                    true
                }
            } else {
                false
            };
            self.has_pending_delta.store(
                delta.0 != 0.0 || delta.1 != 0.0,
                std::sync::atomic::Ordering::Release,
            );
            wake
        };
        if let Some((sx, sy)) = inline_delta {
            if !self.try_send_direct_udp(sx, sy) {
                {
                    let mut delta = self.delta.lock().unwrap_or_else(|e| e.into_inner());
                    delta.0 += f64::from(sx);
                    delta.1 += f64::from(sy);
                    self.has_pending_delta
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                self.wake.notify_one();
            }
            return;
        }
        if should_wake {
            self.wake.notify_one();
        }
    }

    fn take(&self, delta: &mut (f64, f64)) -> (i32, i32) {
        let out = (delta.0 as i32, delta.1 as i32);
        delta.0 -= f64::from(out.0);
        delta.1 -= f64::from(out.1);
        self.has_pending_delta.store(
            delta.0 != 0.0 || delta.1 != 0.0,
            std::sync::atomic::Ordering::Release,
        );
        out
    }

    pub(crate) fn drain(&self) -> (i32, i32) {
        let mut delta = self.delta.lock().unwrap_or_else(|e| e.into_inner());
        self.take(&mut delta)
    }

    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    pub(crate) fn wait_and_drain(
        &self,
        timeout: std::time::Duration,
        stopped: impl Fn() -> bool,
    ) -> (i32, i32) {
        let mut delta = self.delta.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if stopped() {
                return (0, 0);
            }
            let out = self.take(&mut delta);
            if out != (0, 0) {
                return out;
            }
            let (guard, elapsed) = self
                .wake
                .wait_timeout(delta, timeout)
                .unwrap_or_else(|e| e.into_inner());
            delta = guard;
            if elapsed.timed_out() {
                return self.take(&mut delta);
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    pub(crate) fn wake_waiter(&self) {
        // Pair notification with the predicate check so shutdown cannot be
        // missed between checking the stop flag and entering the condvar wait.
        let _delta = self.delta.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.notify_one();
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
pub fn split_i16_deltas(mut dx: i32, mut dy: i32) -> Vec<(i16, i16)> {
    let mut out = Vec::new();
    while dx != 0 || dy != 0 {
        let sx = dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let sy = dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        dx -= i32::from(sx);
        dy -= i32::from(sy);
        out.push((sx, sy));
    }
    out
}

#[cfg(target_os = "macos")]
mod macos {
    use super::DeltaAccumulator;
    use block2::RcBlock;
    use objc2::{MainThreadMarker, rc::Retained, runtime::AnyObject};
    use objc2_app_kit::{NSEvent, NSEventMask};
    use std::{ptr::NonNull, sync::Arc};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
        fn CGMainDisplayID() -> u32;
        fn CGDisplayHideCursor(display: u32) -> i32;
        fn CGDisplayShowCursor(display: u32) -> i32;
    }

    pub struct Capture {
        monitor: Retained<AnyObject>,
        deltas: Arc<DeltaAccumulator>,
        display: u32,
        // AppKit monitors must be installed and removed on the main thread.
        _main_thread: MainThreadMarker,
    }

    impl Capture {
        pub fn lock() -> Option<Self> {
            let main_thread = MainThreadMarker::new()?;
            let deltas = Arc::new(DeltaAccumulator::default());
            let captured = deltas.clone();
            let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
                // AppKit supplies a live event for the duration of this call.
                let event_ref = unsafe { event.as_ref() };
                captured.add_scaled(event_ref.deltaX(), event_ref.deltaY());
                // Keep forwarding the original event to the toolkit for button/drag handling.
                event.as_ptr()
            });
            let mask = NSEventMask::MouseMoved
                | NSEventMask::LeftMouseDragged
                | NSEventMask::RightMouseDragged
                | NSEventMask::OtherMouseDragged;
            // AppKit copies the block, retaining its owned Arc until removal.
            let monitor =
                unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &handler) }?;
            let display = unsafe { CGMainDisplayID() };
            unsafe {
                if CGAssociateMouseAndMouseCursorPosition(0) != 0 {
                    NSEvent::removeMonitor(&monitor);
                    return None;
                }
                if CGDisplayHideCursor(display) != 0 {
                    let _ = CGAssociateMouseAndMouseCursorPosition(1);
                    NSEvent::removeMonitor(&monitor);
                    return None;
                }
            }
            Some(Self {
                monitor,
                deltas,
                display,
                _main_thread: main_thread,
            })
        }

        pub fn shared_deltas(&self) -> Arc<DeltaAccumulator> {
            self.deltas.clone()
        }

        pub fn drain(&self) -> (i32, i32) {
            self.deltas.drain()
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            unsafe {
                NSEvent::removeMonitor(&self.monitor);
                let _ = CGAssociateMouseAndMouseCursorPosition(1);
                let _ = CGDisplayShowCursor(self.display);
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::DeltaAccumulator;
    use crate::{
        game_mouse::{GameMouse, SessionSink},
        relative_mouse_relay::elevate_input_thread_priority,
        session::SessionHandle,
    };
    use std::{
        cell::RefCell, collections::HashSet, marker::PhantomData, mem::size_of, ptr, rc::Rc,
        sync::Arc, thread::JoinHandle,
    };
    use windows_sys::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            Graphics::Gdi::ClientToScreen,
            System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount},
            UI::{
                Input::{
                    GetRawInputData, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
                    RAWKEYBOARD, RAWMOUSE, RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE,
                    RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
                },
                WindowsAndMessaging::{
                    CREATESTRUCTW, ClipCursor, CreateWindowExW, DefWindowProcW, DestroyWindow,
                    DispatchMessageW, GWLP_USERDATA, GetClientRect, GetForegroundWindow,
                    GetMessageTime, GetMessageW, GetQueueStatus, GetSystemMetrics,
                    GetWindowLongPtrW, GetWindowThreadProcessId, HWND_MESSAGE, MSG, PostMessageW,
                    PostQuitMessage, QS_KEY, QS_MOUSEBUTTON, RI_KEY_BREAK, RI_KEY_E0, RI_KEY_E1,
                    RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN,
                    RI_MOUSE_BUTTON_5_UP, RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN,
                    RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN,
                    RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN,
                    RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, RegisterClassW, SM_SWAPBUTTON,
                    SetCursorPos, SetWindowLongPtrW, ShowCursor, UnregisterClassW, WM_APP,
                    WM_INPUT, WM_NCCREATE, WM_NCDESTROY, WNDCLASSW,
                },
            },
        },
        core::w,
    };

    const CLASS_NAME: *const u16 = w!("NanoctlGameMouseRawInput");
    const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
    const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
    const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;
    const WM_STOP: u32 = WM_APP;

    pub struct Capture {
        input: InputThread,
        // Shared with the relay, which sends motion when direct UDP is missing.
        deltas: Arc<DeltaAccumulator>,
        mouse: Arc<GameMouse>,
        confined: bool,
        hide_calls: u32,
        // Cursor visibility belongs to the UI thread that hid it.
        _ui_thread: PhantomData<Rc<()>>,
    }

    impl Capture {
        pub fn lock(session: Option<SessionHandle>, side_buttons: bool) -> Option<Self> {
            unsafe {
                let foreground = GetForegroundWindow();
                // A focus change can race the UI command that starts capture.
                let mut owner = 0;
                GetWindowThreadProcessId(foreground, &mut owner);
                let mut rect = RECT::default();
                if owner != std::process::id()
                    || foreground.is_null()
                    || GetClientRect(foreground, &mut rect) == 0
                    || rect.right <= rect.left
                    || rect.bottom <= rect.top
                {
                    return None;
                }
                let mut center = POINT {
                    x: rect.left + (rect.right - rect.left) / 2,
                    y: rect.top + (rect.bottom - rect.top) / 2,
                };
                if ClientToScreen(foreground, &mut center) == 0 {
                    return None;
                }
                let rect = RECT {
                    left: center.x,
                    top: center.y,
                    right: center.x + 1,
                    bottom: center.y + 1,
                };
                let deltas = Arc::<DeltaAccumulator>::default();
                let mouse = Arc::new(GameMouse::new(SessionSink {
                    deltas: deltas.clone(),
                    session,
                }));
                let mut capture = Self {
                    input: InputThread::start(foreground, mouse.clone(), side_buttons)?,
                    deltas,
                    mouse,
                    confined: false,
                    hide_calls: 0,
                    _ui_thread: PhantomData,
                };
                // Keep gameplay clicks away from the title bar and window controls.
                if GetForegroundWindow() != foreground
                    || SetCursorPos(center.x, center.y) == 0
                    || ClipCursor(&rect) == 0
                {
                    return None;
                }
                capture.confined = true;
                loop {
                    capture.hide_calls += 1;
                    if ShowCursor(0) < 0 {
                        break;
                    }
                }
                Some(capture)
            }
        }

        pub fn drain(&self) -> (i32, i32) {
            self.deltas.drain()
        }

        pub fn shared_deltas(&self) -> Arc<DeltaAccumulator> {
            self.deltas.clone()
        }

        /// Stops the input thread, then reports the buttons still down.
        pub fn finish(mut self) -> [bool; 5] {
            self.input.stop();
            self.mouse.down_on_host()
        }

        pub fn ui_reached_click(&self, button: u8, down: bool) {
            self.mouse.ui_reached_click(button, down);
            self.ui_handled_input();
        }

        pub fn ui_handled_input(&self) {
            if !self.ui_frame() {
                let time = unsafe { GetMessageTime() } as u32;
                self.mouse.ui_handled(time, false);
            }
        }

        /// Returns whether the UI thread had no key or button left to handle.
        pub fn ui_frame(&self) -> bool {
            self.mouse.ui_frame(|| unsafe {
                let now = GetTickCount();
                // The high word lists the message types that are in the queue.
                // The toolkit waits with GetMessage, which ignores the "new" flags
                // that this call resets.
                let drained = GetQueueStatus(QS_KEY | QS_MOUSEBUTTON) >> 16 == 0;
                drained.then_some(now)
            })
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            // Nothing may follow the releases that the UI sends after unlock.
            self.input.stop();
            unsafe {
                if self.confined {
                    let _ = ClipCursor(ptr::null());
                }
                // Balance only our own cursor visibility changes.
                for _ in 0..self.hide_calls {
                    let _ = ShowCursor(1);
                }
            }
        }
    }

    /// Owns the raw input window. Its message queue is separate from the UI's.
    struct InputThread {
        window: usize,
        worker: Option<JoinHandle<()>>,
    }

    impl InputThread {
        fn start(foreground: HWND, mouse: Arc<GameMouse>, side_buttons: bool) -> Option<Self> {
            let foreground = foreground as usize;
            let (ready, started) = std::sync::mpsc::sync_channel(1);
            let worker = std::thread::Builder::new()
                .name("nanoctl-game-mouse".into())
                .spawn(move || {
                    elevate_input_thread_priority();
                    let context = InputContext {
                        foreground: foreground as HWND,
                        mouse,
                        side_buttons,
                        pressed: RefCell::default(),
                    };
                    // The window keeps a pointer to `context`, which outlives it.
                    let Some(window) = InputWindow::open(&context) else {
                        return;
                    };
                    if ready.send(window.hwnd as usize).is_err() {
                        return;
                    }
                    unsafe {
                        let mut message = MSG::default();
                        while GetMessageW(&mut message, ptr::null_mut(), 0, 0) > 0 {
                            DispatchMessageW(&message);
                        }
                    }
                })
                .ok()?;
            // The sender is dropped without a value when setup fails.
            match started.recv() {
                Ok(window) => Some(Self {
                    window,
                    worker: Some(worker),
                }),
                Err(_) => {
                    let _ = worker.join();
                    None
                }
            }
        }

        fn stop(&mut self) {
            if let Some(worker) = self.worker.take() {
                // Posting can only fail for long when the window is already gone.
                while unsafe { PostMessageW(self.window as HWND, WM_STOP, 0, 0) } == 0
                    && !worker.is_finished()
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let _ = worker.join();
            }
        }
    }

    impl Drop for InputThread {
        fn drop(&mut self) {
            self.stop();
        }
    }

    struct InputContext {
        foreground: HWND,
        mouse: Arc<GameMouse>,
        side_buttons: bool,
        /// Tells a new press from a key repeat. Never leaves this thread.
        pressed: RefCell<HashSet<(u16, u32)>>,
    }

    struct InputWindow {
        hwnd: HWND,
        registered: bool,
    }

    impl InputWindow {
        fn open(context: &InputContext) -> Option<Self> {
            unsafe {
                let instance = GetModuleHandleW(ptr::null());
                if instance.is_null() {
                    return None;
                }
                let class = WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance,
                    lpszClassName: CLASS_NAME,
                    ..Default::default()
                };
                if RegisterClassW(&class) == 0 {
                    return None;
                }
                // Dropping this also unregisters the class.
                let mut window = Self {
                    hwnd: ptr::null_mut(),
                    registered: false,
                };
                window.hwnd = CreateWindowExW(
                    0,
                    CLASS_NAME,
                    w!(""),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    instance,
                    (context as *const InputContext).cast(),
                );
                if window.hwnd.is_null() {
                    return None;
                }
                window.registered = register_devices(false, window.hwnd);
                window.registered.then_some(window)
            }
        }
    }

    impl Drop for InputWindow {
        fn drop(&mut self) {
            unsafe {
                if self.registered {
                    register_devices(true, ptr::null_mut());
                }
                if !self.hwnd.is_null() {
                    let _ = DestroyWindow(self.hwnd);
                }
                let _ = UnregisterClassW(CLASS_NAME, GetModuleHandleW(ptr::null()));
            }
        }
    }

    /// The keyboard is only used to notice that a key is waiting for the UI.
    /// It has no INPUTSINK, so keys typed in other apps are never received.
    /// The mouse needs it to see the release of a button after focus loss.
    unsafe fn register_devices(remove: bool, target: HWND) -> bool {
        let device = |usage, flags| RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: usage,
            dwFlags: if remove { RIDEV_REMOVE } else { flags },
            hwndTarget: target,
        };
        let devices = [
            device(HID_USAGE_GENERIC_MOUSE, RIDEV_INPUTSINK),
            device(HID_USAGE_GENERIC_KEYBOARD, 0),
        ];
        unsafe {
            RegisterRawInputDevices(
                devices.as_ptr(),
                devices.len() as u32,
                size_of::<RAWINPUTDEVICE>() as u32,
            ) != 0
        }
    }

    impl InputContext {
        fn mouse_event(&self, mouse: &RAWMOUSE) {
            // INPUTSINK also reports input meant for other windows.
            let focused = unsafe { GetForegroundWindow() } == self.foreground;
            if !focused {
                // Key releases are not reported to us while another app has focus.
                self.pressed.borrow_mut().clear();
            }
            // Other flags can coexist with relative movement. Bit 0
            // selects absolute devices, which do not report deltas.
            if focused && mouse.usFlags & MOUSE_MOVE_ABSOLUTE == 0 {
                self.mouse.motion(mouse.lLastX, mouse.lLastY);
            }
            let flags = u32::from(unsafe { mouse.Anonymous.Anonymous.usButtonFlags });
            if flags == 0 {
                return;
            }
            // The toolkit sends the wheel, because touchpads scroll only through
            // window messages. Clicks after it must wait for it.
            if focused && flags & (RI_MOUSE_WHEEL | RI_MOUSE_HWHEEL) != 0 {
                self.mouse
                    .ui_event_queued(unsafe { GetMessageTime() } as u32);
            }
            // Raw input reports physical buttons. Window messages apply the
            // "switch primary and secondary buttons" setting.
            let (left, right) = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
                (2, 0)
            } else {
                (0, 2)
            };
            for (flag, button, down) in [
                (RI_MOUSE_LEFT_BUTTON_DOWN, left, true),
                (RI_MOUSE_LEFT_BUTTON_UP, left, false),
                (RI_MOUSE_RIGHT_BUTTON_DOWN, right, true),
                (RI_MOUSE_RIGHT_BUTTON_UP, right, false),
                (RI_MOUSE_MIDDLE_BUTTON_DOWN, 1, true),
                (RI_MOUSE_MIDDLE_BUTTON_UP, 1, false),
                (RI_MOUSE_BUTTON_4_DOWN, 3, true),
                (RI_MOUSE_BUTTON_4_UP, 3, false),
                (RI_MOUSE_BUTTON_5_DOWN, 4, true),
                (RI_MOUSE_BUTTON_5_UP, 4, false),
            ] {
                if flags & flag != 0 && (button <= 2 || self.side_buttons) {
                    self.mouse.button(button, down, focused);
                }
            }
        }

        fn key_event(&self, key: &RAWKEYBOARD) {
            let flags = u32::from(key.Flags);
            let id = (key.MakeCode, flags & (RI_KEY_E0 | RI_KEY_E1));
            let changed = if flags & RI_KEY_BREAK != 0 {
                self.pressed.borrow_mut().remove(&id);
                true
            } else {
                self.pressed.borrow_mut().insert(id)
            };
            if changed && unsafe { GetForegroundWindow() } == self.foreground {
                self.mouse
                    .ui_event_queued(unsafe { GetMessageTime() } as u32);
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // The window is created, dispatched and destroyed on the input thread.
        // Never unwind from this callback into Win32.
        unsafe {
            match message {
                WM_NCCREATE => {
                    let create = &*(lparam as *const CREATESTRUCTW);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
                }
                WM_INPUT => {
                    let context = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const InputContext;
                    if !context.is_null() {
                        let mut input = RAWINPUT::default();
                        let mut size = size_of::<RAWINPUT>() as u32;
                        let copied = GetRawInputData(
                            lparam as _,
                            RID_INPUT,
                            (&mut input as *mut RAWINPUT).cast(),
                            &mut size,
                            size_of::<RAWINPUTHEADER>() as u32,
                        );
                        if copied != u32::MAX {
                            let payload =
                                (copied as usize).saturating_sub(size_of::<RAWINPUTHEADER>());
                            match input.header.dwType {
                                RIM_TYPEMOUSE if payload >= size_of::<RAWMOUSE>() => {
                                    (*context).mouse_event(&input.data.mouse);
                                }
                                RIM_TYPEKEYBOARD if payload >= size_of::<RAWKEYBOARD>() => {
                                    (*context).key_event(&input.data.keyboard);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                WM_STOP => {
                    PostQuitMessage(0);
                    return 0;
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                _ => {}
            }
            // Foreground WM_INPUT requires DefWindowProc for system cleanup.
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_i16_deltas_handles_zero_small_and_overflow() {
        assert!(split_i16_deltas(0, 0).is_empty());
        assert_eq!(split_i16_deltas(12, -7), vec![(12, -7)]);
        assert_eq!(
            split_i16_deltas(40_000, -40_000),
            vec![(i16::MAX, i16::MIN), (7_233, -7_232)]
        );
    }

    #[test]
    fn event_deltas_are_consumed_once_across_dispatch_and_frame_polls() {
        let deltas = DeltaAccumulator::default();
        deltas.add(12.0, -7.0);
        deltas.add(4.0, -2.0);
        assert_eq!(deltas.drain(), (16, -9));
        assert_eq!(deltas.drain(), (0, 0));
        deltas.add(-3.0, 6.0);
        assert_eq!(deltas.drain(), (-3, 6));
        assert_eq!(deltas.drain(), (0, 0));
    }

    #[test]
    fn raw_delta_wait_wakes_on_input_instead_of_polling() {
        let deltas = std::sync::Arc::new(DeltaAccumulator::default());
        let producer = deltas.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            producer.add(7.0, -5.0);
        });
        let started = std::time::Instant::now();
        assert_eq!(
            deltas.wait_and_drain(std::time::Duration::from_secs(2), || false),
            (7, -5)
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "input wait did not wake promptly: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn fractional_event_motion_survives_polling() {
        let deltas = DeltaAccumulator::default();
        for _ in 0..3 {
            deltas.add(0.25, -0.25);
            assert_eq!(deltas.drain(), (0, 0));
        }
        deltas.add(0.25, -0.25);
        assert_eq!(deltas.drain(), (1, -1));
        assert_eq!(deltas.drain(), (0, 0));
    }

    #[test]
    fn zero_and_subpixel_deltas_do_not_spurious_wake_waiter() {
        let deltas = std::sync::Arc::new(DeltaAccumulator::default());
        let producer = deltas.clone();
        let handle = std::thread::spawn(move || {
            // Zero-delta WM_INPUT packets (clicks/wheels) and subpixel motion below 1px
            // must not wake the waiter until a full integer pixel accumulates.
            for _ in 0..10 {
                producer.add(0.0, 0.0);
            }
            producer.add(0.25, -0.25);
            producer.add(0.25, -0.25);
            std::thread::sleep(std::time::Duration::from_millis(25));
            producer.add(0.5, -0.5);
        });
        let started = std::time::Instant::now();
        assert_eq!(
            deltas.wait_and_drain(std::time::Duration::from_secs(2), || false),
            (1, -1)
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(15));
        handle.join().unwrap();
    }

    #[test]
    #[ignore = "timing benchmark: run with --release -- --ignored --nocapture"]
    fn benchmark_pointer_lock_zero_delta_and_subpixel_fast_path() {
        use std::hint::black_box;
        use std::time::Instant;

        let deltas = DeltaAccumulator::default();
        let iterations = 200_000usize;

        // Baseline: lock + notify_one on every event (including 0,0 WM_INPUT button/wheel events)
        let t0 = Instant::now();
        for i in 0..iterations {
            let (dx, dy) = if i % 4 == 0 {
                (0.0, 0.0)
            } else if i % 4 == 1 {
                (0.25, -0.25)
            } else {
                (1.0, -1.0)
            };
            {
                let mut d = deltas.delta.lock().unwrap();
                d.0 += dx;
                d.1 += dy;
            }
            deltas.wake.notify_one();
            if i % 4 == 3 {
                black_box(deltas.drain());
            }
        }
        let old_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let _ = deltas.drain();

        // New path: early-return on (0.0, 0.0) and only notify_one when integer pixel ready
        let t1 = Instant::now();
        for i in 0..iterations {
            let (dx, dy) = if i % 4 == 0 {
                (0.0, 0.0)
            } else if i % 4 == 1 {
                (0.25, -0.25)
            } else {
                (1.0, -1.0)
            };
            deltas.add(dx, dy);
            if i % 4 == 3 {
                black_box(deltas.drain());
            }
        }
        let new_ms = t1.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[pointer-lock-add] {iterations} mixed WM_INPUT events: old={old_ms:.2}ms new={new_ms:.2}ms speedup={:.2}x",
            old_ms / new_ms
        );
    }
}
