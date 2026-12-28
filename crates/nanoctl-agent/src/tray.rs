//! The host owns the notification icon, including when started at sign-in.
use std::{
    os::windows::ffi::OsStrExt,
    path::PathBuf,
    process::Command,
    ptr::null_mut,
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
};
use windows_sys::Win32::{
    Foundation::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{Shell::*, WindowsAndMessaging::*},
};

const ICON: u32 = WM_APP + 1;
const RESTORE: u32 = WM_APP + 2;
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
        if msg == ICON {
            PostMessageW(hwnd, ICON, w, l);
            return 0;
        }
        if msg == WM_CLOSE {
            return 0;
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}

fn app() -> PathBuf {
    crate::prealpha::root()
        .with_file_name("Programs")
        .join("nanoctl Pre-alpha")
        .join("nanoctl.exe")
}

fn open() {
    if let Err(error) = Command::new(app()).spawn() {
        tracing::warn!(%error, "Could not open nanoctl");
    }
}

unsafe fn menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        AppendMenuW(menu, MF_STRING, 1, wide("Open nanoctl").as_ptr());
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
        let name = wide("nanoctl.prealpha.tray");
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
            WS_EX_TOOLWINDOW,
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
        TASKBAR.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            Ordering::Relaxed,
        );
        let path: Vec<_> = app().as_os_str().encode_wide().chain([0]).collect();
        let mut icon = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: ICON,
            ..Default::default()
        };
        ExtractIconExW(path.as_ptr(), 0, null_mut(), &mut icon.hIcon, 1);
        let owned = !icon.hIcon.is_null();
        if !owned {
            icon.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
        let tip = wide("nanoctl Pre-alpha");
        icon.szTip[..tip.len()].copy_from_slice(&tip);
        Shell_NotifyIconW(NIM_ADD, &icon);
        let _ = ready.send(hwnd as isize);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            match msg.message {
                EXIT => break,
                RESTORE => {
                    Shell_NotifyIconW(NIM_ADD, &icon);
                }
                ICON => match msg.lParam as u32 {
                    WM_LBUTTONUP => open(),
                    WM_RBUTTONUP => menu(hwnd),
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
