//! What the host does for the app it lives in when it starts: use its current name, and drop
//! permissions macOS keeps for a copy that was signed differently.
use crate::service_manager::app_bundle;
use std::{
    ffi::c_void,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const IDENTIFIER: &str = "dev.nanoctl.app";
const OLD_NAME: &str = "Nanoctl.app";
const NAME: &str = "nanoctl.app";

/// The app this program is part of.
pub(crate) fn bundle() -> Option<PathBuf> {
    app_bundle(&fs::canonicalize(std::env::current_exe().ok()?).ok()?)
}

/// Runs before anything asks macOS for access.
pub(crate) fn settle(remote_input: bool) {
    let Some(app) = bundle() else { return };
    use_current_name(&app);
    if forget_other_signature(&app) {
        request_access(remote_input);
    }
}

/// Updaters up to 3.1.0-alpha.5 always install `Nanoctl.app`.
fn use_current_name(app: &Path) {
    let Some(folder) = app.parent() else { return };
    // Asking for the path is no use: most Macs answer to either spelling.
    let has_old_name = fs::read_dir(folder)
        .is_ok_and(|mut entries| entries.any(|e| e.is_ok_and(|e| e.file_name() == OLD_NAME)));
    if has_old_name && let Err(error) = fs::rename(folder.join(OLD_NAME), folder.join(NAME)) {
        tracing::warn!(%error, "nanoctl could not rename its app");
    }
}

/// macOS keeps permissions for one signature. After a different one, System Settings still shows
/// them as allowed while every request fails. Start over then. Returns whether it did.
fn forget_other_signature(app: &Path) -> bool {
    let Some(record) = crate::update_progress::path().map(|path| path.with_file_name("signature"))
    else {
        return false;
    };
    let Ok(output) = Command::new("/usr/bin/codesign")
        .args(["--display", "--requirements", "-"])
        .arg(app)
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() || output.stdout.is_empty() {
        return false;
    }
    if fs::read(&record).is_ok_and(|known| known == output.stdout) {
        return false;
    }
    let saved = record
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(&record, &output.stdout));
    if let Err(error) = saved {
        // Without a record this would take away the access again at every start.
        tracing::warn!(%error, "nanoctl could not note its signature");
        return false;
    }
    let reset = Command::new("/usr/bin/tccutil")
        .args(["reset", "All", IDENTIFIER])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    tracing::info!(
        ?reset,
        "nanoctl has a new signature, so macOS asks for access again"
    );
    true
}

/// Ask now, while somebody is at this Mac, and not when they first connect from elsewhere.
fn request_access(remote_input: bool) {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: *const c_void;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            count: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn CFRelease(object: *const c_void);
    }
    // SAFETY: the constants live as long as the program, both arrays hold one entry, and the
    // dictionary is released once after its only use.
    unsafe {
        CGRequestScreenCaptureAccess();
        if remote_input {
            let options = CFDictionaryCreate(
                std::ptr::null(),
                &raw const kAXTrustedCheckOptionPrompt,
                &raw const kCFBooleanTrue,
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            );
            if !options.is_null() {
                AXIsProcessTrustedWithOptions(options);
                CFRelease(options);
            }
        }
    }
}
