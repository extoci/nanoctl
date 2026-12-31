//! Makes Windows put a game's frames through the desktop, where capture can see them.
//!
//! A full-screen game hands its frames straight to the monitor. Frame generation can then show
//! frames that never reach the desktop, so a stream only gets some of them. While another window
//! covers part of the screen, Windows has to draw the two together first. One pixel is enough.

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{COLORREF, LPARAM, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_TOPMOST, LWA_ALPHA,
            MSG, PostThreadMessageW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, WM_QUIT, WM_TIMER,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP,
        },
    },
    core::w,
};

/// A game that takes the screen goes above every window that was there before.
const RAISE_EVERY_MS: u32 = 500;

/// Covers one pixel of a monitor until dropped.
pub struct ComposedFlip {
    thread: Option<std::thread::JoinHandle<()>>,
    id: u32,
}

impl ComposedFlip {
    pub fn on(monitor: HMONITOR) -> Result<Self> {
        let monitor = monitor.0 as usize;
        let (ready, started) = std::sync::mpsc::channel();
        // Windows sends a window's messages to the thread that made it.
        let thread = std::thread::Builder::new()
            .name("nanoctl-composed-flip".to_owned())
            .spawn(move || {
                let window = cover(HMONITOR(monitor as *mut _));
                // SAFETY: takes no arguments and cannot fail.
                let id = unsafe { GetCurrentThreadId() };
                let made = window.is_ok();
                let _ = ready.send(window.as_ref().map(|_| id).map_err(ToString::to_string));
                let mut message = MSG::default();
                // SAFETY: `message` outlives every call and this thread owns the window.
                unsafe {
                    while made && GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        if let (WM_TIMER, Ok(window)) = (message.message, &window) {
                            let _ = SetWindowPos(
                                *window,
                                Some(HWND_TOPMOST),
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            );
                        }
                        DispatchMessageW(&message);
                    }
                    if let Ok(window) = window {
                        let _ = DestroyWindow(window);
                    }
                }
            })?;
        let id = started
            .recv()
            .context("the window thread ended")?
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            thread: Some(thread),
            id,
        })
    }
}

impl Drop for ComposedFlip {
    fn drop(&mut self) {
        // SAFETY: posts plain values. The thread has a queue, because it made a window.
        let asked = unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let (Ok(()), Some(thread)) = (asked, self.thread.take()) {
            let _ = thread.join();
        }
    }
}

fn cover(monitor: HMONITOR) -> Result<windows::Win32::Foundation::HWND> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` has its size set and outlives the call. The window belongs to this thread and
    // clicks pass through it.
    unsafe {
        GetMonitorInfoW(monitor, &mut info)
            .ok()
            .context("the display is gone")?;
        let window = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            w!("STATIC"),
            w!("nanoctl"),
            WS_POPUP,
            info.rcMonitor.left,
            info.rcMonitor.top,
            1,
            1,
            None,
            None,
            None,
            None,
        )?;
        // Windows can leave out a window that is fully transparent.
        if let Err(error) = SetLayeredWindowAttributes(window, COLORREF(0), 1, LWA_ALPHA) {
            let _ = DestroyWindow(window);
            return Err(error.into());
        }
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        SetTimer(Some(window), 1, RAISE_EVERY_MS, None);
        Ok(window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint},
        UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongW, WindowFromPoint},
    };

    #[test]
    fn it_stays_out_of_the_way_and_ends_when_dropped() {
        // SAFETY: plain values in, plain values out.
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let cover = ComposedFlip::on(monitor).unwrap();
        // SAFETY: as above.
        let below = unsafe { WindowFromPoint(POINT::default()) };
        let style = unsafe { GetWindowLongW(below, GWL_EXSTYLE) } as u32;
        assert_eq!(
            style & WS_EX_TRANSPARENT.0,
            0,
            "clicks must reach what is under it"
        );
        // Waits for its thread, so a window that never closes hangs here.
        drop(cover);
    }
}
