/*
 * Process uptime accessor.
 * Owned by: crates/metrics (system)
 * Key deps: std::time::Instant
 * Invariants: Uptime is monotonic and reads the shared start instant.
 */

use super::health_timer::START_TIME;

/// Returns elapsed seconds since server initialization.
pub fn get_uptime() -> f64 {
    START_TIME.elapsed().as_secs_f64()
}
