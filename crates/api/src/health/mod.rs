/*
 * Core telemetry, readiness probes, and root health check routes.
 * Owned by: crates/api (health)
 * Key deps: axum, sysinfo
 * Invariants: Liveness and readiness endpoints do not require authentication for orchestrator probes.
 * Last structural change: Moved health routes into health/ folder.
 */

pub mod handlers;

pub use handlers::{get_router, init_health_timer};
