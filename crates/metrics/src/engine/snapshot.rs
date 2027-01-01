/*
 * Structured metrics snapshot model.
 * Owned by: crates/metrics (engine)
 * Key deps: serde
 * Invariants: Snapshot exposes only aggregate counters and process uptime.
 */

use serde::Serialize;
use std::sync::atomic::Ordering;

use super::counters::{
    AUTH_FAILURES_TOTAL, DB_QUERIES_TOTAL, HTTP_ERRORS_TOTAL, HTTP_REQUESTS_TOTAL,
    RATE_LIMIT_REJECTIONS_TOTAL,
};

#[derive(Debug, Clone, Serialize)]
pub struct MetricsSnapshot {
    pub http_requests_total: u64,
    pub http_errors_total: u64,
    pub queries_total: u64,
    pub auth_failures_total: u64,
    pub rate_limit_rejections_total: u64,
    pub process_uptime_seconds: f64,
}

impl crate::engine::MetricsEngine {
    /// Returns a structured metrics snapshot for JSON serialization.
    /// CONTRACT:
    ///  - Returns `MetricsSnapshot` containing clean, debloated counters.
    ///  - Idempotent: Yes.
    #[inline]
    pub fn snapshot() -> MetricsSnapshot {
        MetricsSnapshot {
            http_requests_total: HTTP_REQUESTS_TOTAL.load(Ordering::Relaxed),
            http_errors_total: HTTP_ERRORS_TOTAL.load(Ordering::Relaxed),
            queries_total: DB_QUERIES_TOTAL.load(Ordering::Relaxed),
            auth_failures_total: AUTH_FAILURES_TOTAL.load(Ordering::Relaxed),
            rate_limit_rejections_total: RATE_LIMIT_REJECTIONS_TOTAL.load(Ordering::Relaxed),
            process_uptime_seconds: crate::get_uptime(),
        }
    }
}
