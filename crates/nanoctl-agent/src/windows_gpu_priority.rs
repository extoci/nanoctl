//! Process-wide GPU scheduling priority while streaming.
//!
//! `SetGPUThreadPriority` only orders work relative to the process scheduling
//! class. Without raising that class, a game that fills the GPU can still make
//! capture copies, color conversion and NVENC input wait behind its frames.

use std::sync::Mutex;

use windows::Wdk::Graphics::Direct3D::{
    D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
    D3DKMTGetProcessSchedulingPriorityClass, D3DKMTSetProcessSchedulingPriorityClass,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_INC_BASE_PRIORITY_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

struct State {
    users: usize,
    previous: Option<D3DKMT_SCHEDULINGPRIORITYCLASS>,
}

static STATE: Mutex<State> = Mutex::new(State {
    users: 0,
    previous: None,
});

/// Keeps the raised class until the last concurrent stream ends.
pub(crate) struct GpuPriorityGuard;

impl GpuPriorityGuard {
    /// Create this before any D3D11 device. The privilege it enables also lets
    /// `SetGPUThreadPriority` accept its highest value.
    pub(crate) fn acquire() -> Option<Self> {
        if !crate::labs::active().contains(crate::labs::GPU_PRIORITY) {
            return None;
        }
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if state.users == 0 {
            if let Err(error) = enable_privilege() {
                tracing::debug!(%error, "GPU priority privilege unavailable");
            }
            let previous = current_class();
            // Never use REALTIME. NVIDIA drivers can hang NVENC with it when
            // video memory is nearly full. Sunshine and OBS document this.
            let status = unsafe {
                D3DKMTSetProcessSchedulingPriorityClass(
                    GetCurrentProcess(),
                    D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
                )
            };
            if status.is_ok() {
                state.previous = previous;
                tracing::info!("GPU scheduling priority raised for streaming");
            } else {
                tracing::warn!(
                    status = format_args!("{:#010x}", status.0),
                    "Windows refused high GPU priority. Run the agent as administrator to use gpu-priority"
                );
            }
        }
        state.users += 1;
        Some(Self)
    }
}

impl Drop for GpuPriorityGuard {
    fn drop(&mut self) {
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        state.users -= 1;
        if state.users == 0
            && let Some(previous) = state.previous.take()
        {
            let status =
                unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), previous) };
            if status.is_err() {
                tracing::warn!(
                    status = format_args!("{:#010x}", status.0),
                    "GPU scheduling priority restore failed"
                );
            }
        }
    }
}

fn current_class() -> Option<D3DKMT_SCHEDULINGPRIORITYCLASS> {
    let mut class = D3DKMT_SCHEDULINGPRIORITYCLASS::default();
    unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut class) }
        .is_ok()
        .then_some(class)
}

/// The class Windows reports now, so tests can show whether the request worked.
pub(crate) fn class_name() -> &'static str {
    match current_class().map(|class| class.0) {
        Some(0) => "idle",
        Some(1) => "below-normal",
        Some(2) => "normal",
        Some(3) => "above-normal",
        Some(4) => "high",
        Some(5) => "realtime",
        _ => "unknown",
    }
}

fn enable_privilege() -> windows::core::Result<()> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )?;
        let mut privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Attributes: SE_PRIVILEGE_ENABLED,
                ..Default::default()
            }],
        };
        // A token without the privilege still reports success here. The
        // scheduling call decides whether the process is allowed.
        let result = LookupPrivilegeValueW(
            None,
            SE_INC_BASE_PRIORITY_NAME,
            &mut privileges.Privileges[0].Luid,
        )
        .and_then(|()| AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None));
        let _ = CloseHandle(token);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduling_class_is_readable_and_setting_the_same_class_is_allowed() {
        let Some(class) = current_class() else {
            return; // No WDDM scheduler on this host.
        };
        assert_ne!(class_name(), "unknown");
        let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class) };
        eprintln!("GPU class {} set status {:#010x}", class_name(), status.0);
        assert_eq!(current_class(), Some(class));
    }

    #[test]
    fn guard_is_inert_when_the_element_is_off() {
        assert!(GpuPriorityGuard::acquire().is_none());
        assert_eq!(STATE.lock().unwrap().users, 0);
    }
}
