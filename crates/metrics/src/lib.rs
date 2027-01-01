/*
 * Process telemetry and metrics module root.
 * Owned by: crates/metrics
 * Key deps: std::sync::atomic, sysinfo, axum
 * Invariants: Uptime is monotonic and system stats only refresh the current process.
 * Last structural change: Split engine and system helpers into feature folders.
 */

pub mod engine;
pub mod middleware;
pub mod system;

pub use engine::{MetricsEngine, MetricsSnapshot};
pub use middleware::{metrics_middleware, normalize_path};
pub use system::{get_system_stats, get_uptime, init_health_timer};
