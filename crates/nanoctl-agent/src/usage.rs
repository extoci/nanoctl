//! What this process and the whole computer cost, for session samples.
//! Shared by the host and the native desktop viewer.
//! Times are totals. Two samples give the use between them.

#[cfg_attr(not(any(windows, target_os = "macos")), derive(Default))]
pub struct Usage {
    /// CPU time of every thread in this process.
    pub cpu_ms: Option<u64>,
    /// Busy time of all cores together, games and other apps included.
    pub computer_cpu_ms: Option<u64>,
    pub memory_mb: Option<u64>,
}

pub fn cores() -> Option<u64> {
    std::thread::available_parallelism()
        .ok()
        .map(|cores| cores.get() as u64)
}

#[cfg(windows)]
pub fn sample() -> Usage {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes},
        },
    };
    // Windows counts these in 100 ns steps.
    let ms = |time: FILETIME| {
        ((u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)) / 10_000
    };
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the pseudo handle needs no closing and every pointer outlives its call.
    let cpu_ms = (unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } != 0)
        .then(|| ms(kernel) + ms(user));
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // Kernel time includes idle time here.
    // SAFETY: as above.
    let computer_cpu_ms = (unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0)
        .then(|| (ms(kernel) + ms(user)).saturating_sub(ms(idle)));
    // SAFETY: all zeroes is a valid value for this plain struct of integers.
    let mut memory: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    memory.cb = size;
    // SAFETY: as above, and `size` is the size of `memory`.
    let memory_mb = (unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, size) }
        != 0)
        .then_some(memory.WorkingSetSize as u64 >> 20);
    Usage {
        cpu_ms,
        computer_cpu_ms,
        memory_mb,
    }
}

#[cfg(target_os = "macos")]
pub fn sample() -> Usage {
    // SAFETY: all zeroes is a valid value for this plain struct of integers.
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    // SAFETY: `usage` is valid for writes during the call.
    let read = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } == 0;
    let ms = |time: libc::timeval| time.tv_sec as u64 * 1_000 + time.tv_usec as u64 / 1_000;
    // SAFETY: as above.
    let mut memory = unsafe { std::mem::zeroed::<libc::rusage_info_v4>() };
    // SAFETY: the flavor matches the struct, which is valid for writes during the call.
    let measured = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            (&raw mut memory).cast(),
        )
    } == 0;
    Usage {
        cpu_ms: read.then(|| ms(usage.ru_utime) + ms(usage.ru_stime)),
        computer_cpu_ms: None,
        // What Activity Monitor shows.
        memory_mb: measured.then_some(memory.ri_phys_footprint >> 20),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn sample() -> Usage {
    Usage::default()
}
