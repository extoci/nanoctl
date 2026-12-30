import Foundation

/// What the app costs the phone, for session samples. CPU time is a total, so
/// two samples give the use between them.
enum ProcessUsage {
    static func metrics() -> [String: Int] {
        var metrics = [
            "cpu_cores": ProcessInfo.processInfo.activeProcessorCount,
            // 0 is nominal and 3 is critical.
            "thermal_state": ProcessInfo.processInfo.thermalState.rawValue,
        ]
        var usage = rusage()
        if getrusage(RUSAGE_SELF, &usage) == 0 {
            func ms(_ time: timeval) -> Int { Int(time.tv_sec) * 1_000 + Int(time.tv_usec) / 1_000 }
            metrics["cpu_ms"] = ms(usage.ru_utime) + ms(usage.ru_stime)
        }
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.stride / MemoryLayout<integer_t>.stride)
        let result = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) { rebound in
                task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), rebound, &count)
            }
        }
        if result == KERN_SUCCESS { metrics["memory_mb"] = Int(info.phys_footprint >> 20) }
        return metrics
    }
}
