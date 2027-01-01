/*
 * Process telemetry and metrics module root.
 * Owned by: crates/metrics
 * Key deps: std::sync::atomic, sysinfo, axum
 * Invariants: Uptime is monotonic and system stats only refresh the current process.
 * Last structural change: Extracted metrics and telemetry into dedicated crate.
 */

pub mod engine;
pub mod middleware;

pub use engine::{MetricsEngine, MetricsSnapshot};
pub use middleware::{metrics_middleware, normalize_path};

use once_cell::sync::Lazy;
use std::sync::Mutex;
use sysinfo::System;

static START_TIME: Lazy<std::time::Instant> = Lazy::new(std::time::Instant::now);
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

/// Returns elapsed seconds since server initialization.
pub fn get_uptime() -> f64 {
    START_TIME.elapsed().as_secs_f64()
}

/// Initializes the server start time monotonic instant.
pub fn init_health_timer() {
    let _ = *START_TIME;
}
