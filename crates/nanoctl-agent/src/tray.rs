//! The host owns the notification icon, including when started at sign-in.
mod art;
mod toast;
use std::{
    os::windows::ffi::OsStrExt,
    process::Command,
    ptr::null_mut,
    sync::{
        OnceLock,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
};
use toast::Toast;
use windows_sys::Win32::{
    Foundation::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
};

const CALLBACK: u32 = WM_APP + 5;
const ICON: u32 = WM_APP + 1;
const RESTORE: u32 = WM_APP + 2;
const FRAME: u32 = WM_APP + 6;
const CHANGE: u32 = WM_APP + 4;
static EVENTS: OnceLock<(isize, mpsc::Sender<Event>)> = OnceLock::new();
enum Event {
    Connected(Viewer),
    Ended(u64),
}

fn notify(event: Event) {
    if let Some((hwnd, tx)) = EVENTS.get()
        && tx.send(event).is_ok()
    {
        unsafe {
            PostMessageW(*hwnd as HWND, CHANGE, 0, 0);
        }
    }
}

pub struct Viewer {
    id: u64,
    name: String,
    os: String,
    control: bool,
    stop: tokio::sync::watch::Sender<String>,
}

impl Viewer {
    pub fn new(
        peer: &crate::tailnet::Identity,
        control: bool,
        stop: tokio::sync::watch::Sender<String>,
    ) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let name = peer
            .device_name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(63)
            .collect::<String>();
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            name: if name.is_empty() {
                "A device".into()
            } else {
                name
            },
            os: peer.device_os.to_ascii_lowercase(),
            control,
            stop,
        }
    }
    pub fn connected(self) -> Presence {
        let guard = Presence(self.id);
        notify(Event::Connected(self));
        guard
    }
    fn disconnect(&self) {
        // iOS retries network failures. This is an intentional end.
        let _ = self.stop.send("viewer-ended".into());
    }
}

pub struct Presence(u64);
impl Drop for Presence {
    fn drop(&mut self) {
        notify(Event::Ended(self.0));
    }
}

const EXIT: u32 = WM_APP + 3;
static TASKBAR: AtomicU32 = AtomicU32::new(0);

pub struct Tray(isize, Option<thread::JoinHandle<()>>);

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            SendNotifyMessageW(self.0 as HWND, WM_CANCELMODE, 0, 0);
            PostMessageW(self.0 as HWND, EXIT, 0, 0);
        }
        if let Some(worker) = self.1.take() {
            let _ = worker.join();
        }
    }
}

pub fn start() -> Option<Tray> {
    let (send, ready) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("nanoctl-tray".into())
        .spawn(move || {
            // All HWNDs and GDI resources stay on this thread.
            unsafe { run(send) }
        })
        .ok()?;
    Some(Tray(ready.recv().ok()?, Some(worker)))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if msg != 0 && msg == TASKBAR.load(Ordering::Relaxed) {
            PostMessageW(hwnd, RESTORE, 0, 0);
            return 0;
        }
        if msg == CALLBACK {
            PostMessageW(hwnd, ICON, w, l);
            return 0;
        }
        if msg == WM_CLOSE {
            return 0;
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}

/// The host runs with administrator rights. The window must not, so Explorer starts it.
fn open() {
    unsafe {
        let window = FindWindowW(wide("RuneWindow").as_ptr(), wide("nanoctl").as_ptr());
        if !window.is_null() {
            if IsIconic(window) != 0 {
                ShowWindowAsync(window, SW_RESTORE);
            }
            SetForegroundWindow(window);
            return;
        }
    }
    if let Err(error) = crate::open_app() {
        tracing::warn!(%error, "Could not open nanoctl");
    }
}

unsafe fn menu(hwnd: HWND, viewer: Option<&Viewer>) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        AppendMenuW(menu, MF_STRING, 1, wide("Open nanoctl").as_ptr());
        if let Some(v) = viewer {
            AppendMenuW(
                menu,
                MF_STRING,
                3,
                wide(&format!("Disconnect {}", v.name)).as_ptr(),
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null_mut());
        AppendMenuW(menu, MF_STRING, 2, wide("Stop hosting").as_ptr());
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let choice = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            null_mut(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        match choice {
            1 => open(),
            3 => {
                if let Some(v) = viewer {
                    v.disconnect();
                }
            }
            2 => {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = Command::new(exe).arg("stop").spawn();
                }
            }
            _ => {}
        }
    }
}

unsafe fn run(ready: mpsc::SyncSender<isize>) {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let name = wide("nanoctl.tray");
        let class = WNDCLASSW {
            hInstance: GetModuleHandleW(null_mut()),
            lpfnWndProc: Some(procedure),
            lpszClassName: name.as_ptr(),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return;
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_LAYERED,
            name.as_ptr(),
            name.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            class.hInstance,
            null_mut(),
        );
        if hwnd.is_null() {
            return;
        }
        // Keep the notification local on Windows versions that support it.
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        TASKBAR.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            Ordering::Relaxed,
        );
        let path: Vec<_> = std::env::current_exe()
            .unwrap_or_default()
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let mut icon = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: CALLBACK,
            ..Default::default()
        };
        ExtractIconExW(path.as_ptr(), 0, null_mut(), &mut icon.hIcon, 1);
        let owned = !icon.hIcon.is_null();
        if !owned {
            icon.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
        let tip = wide("nanoctl");
        icon.szTip[..tip.len()].copy_from_slice(&tip);
        Shell_NotifyIconW(NIM_ADD, &icon);
        let (tx, rx) = mpsc::channel();
        let _ = EVENTS.set((hwnd as isize, tx));
        let mut current: Option<Viewer> = None;
        let mut latest = 0;
        let mut toast: Option<Toast> = None;
        let _ = ready.send(hwnd as isize);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            match msg.message {
                EXIT => break,
                WM_TIMER | FRAME => {
                    KillTimer(hwnd, 1);
                    if !toast.as_mut().is_some_and(|t| t.show(hwnd)) {
                        ShowWindow(hwnd, SW_HIDE);
                        toast = None;
                    } else if let Some(t) = toast.as_ref().filter(|t| t.moving()) {
                        t.wait_for_frame();
                        PostMessageW(hwnd, FRAME, 0, 0);
                    } else {
                        SetTimer(hwnd, 1, 16, None);
                    }
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP => {
                    if let (Some(t), Some(v)) = (&mut toast, &current)
                        && t.click(msg.message == WM_LBUTTONDOWN)
                    {
                        v.disconnect();
                    }
                }
                CHANGE => {
                    for event in rx.try_iter() {
                        match event {
                            Event::Connected(v) if v.id > latest => {
                                ShowWindow(hwnd, SW_HIDE);
                                toast = Some(Toast::new(&v, false));
                                latest = v.id;
                                current = Some(v);
                            }
                            Event::Ended(id) if id == latest => {
                                toast = current.as_ref().map(|v| Toast::ended(v, toast.as_ref()));
                                if !toast.as_ref().is_some_and(Toast::swaps) {
                                    ShowWindow(hwnd, SW_HIDE);
                                }
                                current = None;
                            }
                            _ => continue,
                        }
                        SetTimer(hwnd, 1, 10, None);
                        let title = current
                            .as_ref()
                            .map(|v| format!("nanoctl · {} connected", v.name))
                            .unwrap_or_else(|| "nanoctl".into());
                        let tip = wide(&title);
                        icon.szTip[..tip.len()].copy_from_slice(&tip);
                        Shell_NotifyIconW(NIM_MODIFY, &icon);
                    }
                }
                RESTORE => {
                    Shell_NotifyIconW(NIM_ADD, &icon);
                }
                CALLBACK | ICON => match msg.lParam as u32 {
                    WM_LBUTTONUP => open(),
                    WM_RBUTTONUP => menu(hwnd, current.as_ref()),
                    _ => {}
                },
                _ => {
                    DispatchMessageW(&msg);
                }
            }
        }
        Shell_NotifyIconW(NIM_DELETE, &icon);
        if owned {
            DestroyIcon(icon.hIcon);
        }
        DestroyWindow(hwnd);
    }
}
