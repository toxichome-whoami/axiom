/*
 * Monotonic process start-time tracker.
 * Owned by: crates/metrics (system)
 * Key deps: once_cell, std::time::Instant
 * Invariants: Start time is initialized once and never reset.
 */

use once_cell::sync::Lazy;
use std::time::Instant;

pub(crate) static START_TIME: Lazy<Instant> = Lazy::new(Instant::now);

/// Initializes the server start time monotonic instant.
pub fn init_health_timer() {
    let _ = *START_TIME;
}
