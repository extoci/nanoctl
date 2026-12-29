//! Read the monitor containing the viewer. Never change its display mode.
pub fn fps() -> Option<u32> {
    current().filter(|hz| *hz >= 15).map(|hz| hz.min(240))
}

#[cfg(target_os = "macos")]
fn current() -> Option<u32> {
    let app = objc2_app_kit::NSApplication::sharedApplication(objc2::MainThreadMarker::new()?);
    let screen = app.mainWindow().or_else(|| app.keyWindow())?.screen()?;
    // Use the display ceiling, not the current cadence of an idle ProMotion screen.
    screen.maximumFramesPerSecond().try_into().ok()
}

#[cfg(windows)]
fn current() -> Option<u32> {
    use windows_sys::Win32::{
        Graphics::Gdi::{
            DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
            MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
        },
        UI::Input::KeyboardAndMouse::GetActiveWindow,
    };
    // SAFETY: query this UI thread's active window. Both output buffers carry
    // their native size, and the monitor name lives through the mode query.
    unsafe {
        let window = GetActiveWindow();
        if window.is_null() {
            return None;
        }
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(monitor, &mut info.monitorInfo) == 0 {
            return None;
        }
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        (EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) != 0)
            .then_some(mode.dmDisplayFrequency)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn current() -> Option<u32> {
    None
}
