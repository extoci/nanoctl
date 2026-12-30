//! Opened from its disk image, the app can neither update itself nor keep a host running. Offer to
//! install it first. macOS also runs a fresh download from a read-only copy, which counts too.
use crate::{helper, update_progress};
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSApplication};
use objc2_foundation::NSString;
use std::{ffi::CString, os::unix::ffi::OsStrExt, path::Path, process::Command};

fn read_only(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: all zeroes is a valid value for this plain struct, and both pointers outlive the call.
    unsafe {
        let mut volume: libc::statfs = std::mem::zeroed();
        libc::statfs(path.as_ptr(), &mut volume) == 0
            && volume.f_flags & libc::MNT_RDONLY as u32 != 0
    }
}

fn alert(main: MainThreadMarker, title: &str, text: &str, buttons: &[&str]) -> bool {
    let alert: Retained<NSAlert> = NSAlert::new(main);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(text));
    for button in buttons {
        alert.addButtonWithTitle(&NSString::from_str(button));
    }
    #[allow(deprecated)] // The replacement needs macOS 14 and does not bring the alert forward.
    NSApplication::sharedApplication(main).activateIgnoringOtherApps(true);
    alert.runModal() == NSAlertFirstButtonReturn
}

/// Returns whether this copy should go on and open its window.
pub fn settled() -> bool {
    let here = std::env::current_exe().map_or(true, |exe| !read_only(&exe));
    let Some(main) = MainThreadMarker::new().filter(|_| !here) else {
        return true;
    };
    let text = "nanoctl will move to your Applications folder and open from there.";
    if !alert(main, "Install nanoctl?", text, &["Install", "Quit"]) {
        return false;
    }
    let installed = helper::ask(&["install"], &[]);
    let opened = installed.as_ref().is_some_and(|app| {
        Command::new("/usr/bin/open")
            .args(["-n", app.trim()])
            .status()
            .is_ok_and(|status| status.success())
    });
    if !opened {
        let reason = match update_progress::read() {
            Some(update_progress::Step::Failed { error }) => error,
            _ => "Drag nanoctl to the Applications folder instead.".into(),
        };
        alert(main, "nanoctl could not be installed", &reason, &["Quit"]);
    }
    false
}
