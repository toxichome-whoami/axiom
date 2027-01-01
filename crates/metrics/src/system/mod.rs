/*
 * Process system telemetry helpers.
 * Owned by: crates/metrics (system)
 * Key deps: sysinfo
 * Invariants: Uptime is monotonic and system stats only refresh the current process.
 */

pub mod health_timer;
pub mod stats;
pub mod uptime;

pub use health_timer::init_health_timer;
pub use stats::get_system_stats;
pub use uptime::get_uptime;
