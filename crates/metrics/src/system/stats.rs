/*
 * Current-process CPU and resident memory statistics.
 * Owned by: crates/metrics (system)
 * Key deps: sysinfo, once_cell
 * Invariants: Only refreshes the current process and system memory.
 */

use once_cell::sync::Lazy;
use std::sync::Mutex;
use sysinfo::System;

static SYSTEM: Lazy<Mutex<System>> = Lazy::new(|| {
    let mut sys = System::new_all();
    sys.refresh_all();
    Mutex::new(sys)
});

/// Collects current process CPU utilization and resident memory consumption.
pub fn get_system_stats() -> (f32, u64) {
    if let Ok(mut sys) = SYSTEM.lock() {
        let pid = sysinfo::Pid::from_u32(std::process::id());
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
        sys.refresh_memory();
        if let Some(process) = sys.process(pid) {
            (process.cpu_usage(), process.memory() / 1024 / 1024)
        } else {
            (0.0, 0)
        }
    } else {
        (0.0, 0)
    }
}
