/*
 * Lock-free atomic counter storage and recording helpers for metrics.
 * Owned by: crates/metrics (engine)
 * Key deps: std::sync::atomic::{AtomicU64, Ordering}
 * Invariants: Counters use fixed-size atomics with zero heap allocations on hot paths.
 */

use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) static HTTP_REQUESTS_TOTAL: AtomicU64 = AtomicU64::new(0);
pub(crate) static HTTP_ERRORS_TOTAL: AtomicU64 = AtomicU64::new(0);
pub(crate) static DB_QUERIES_TOTAL: AtomicU64 = AtomicU64::new(0);
pub(crate) static AUTH_FAILURES_TOTAL: AtomicU64 = AtomicU64::new(0);
pub(crate) static RATE_LIMIT_REJECTIONS_TOTAL: AtomicU64 = AtomicU64::new(0);

impl crate::engine::MetricsEngine {
    /// Increments the aggregate HTTP request and error counters.
    /// CONTRACT:
    ///  - Precondition: `status` is the HTTP response code.
    ///  - Side effects: Updates lock-free atomic counters (zero heap allocations).
    ///  - Idempotent: No (increments counters).
    #[inline]
    pub fn record_http_request(_method: &str, _path: &str, status: u16, _duration_secs: f64) {
        HTTP_REQUESTS_TOTAL.fetch_add(1, Ordering::Relaxed);
        if status >= 400 {
            HTTP_ERRORS_TOTAL.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records an executed database query counter.
    /// CONTRACT:
    ///  - Side effects: Increments atomic DB queries counter.
    ///  - Idempotent: No.
    #[inline]
    pub fn record_db_query(_alias: &str, _operation: &str, _duration_secs: f64) {
        DB_QUERIES_TOTAL.fetch_add(1, Ordering::Relaxed);
    }

    /// Records a failed authentication attempt.
    /// CONTRACT:
    ///  - Side effects: Increments atomic failure counter.
    ///  - Idempotent: No (increments counter).
    #[inline]
    pub fn record_auth_failure(_reason: &str) {
        AUTH_FAILURES_TOTAL.fetch_add(1, Ordering::Relaxed);
    }

    /// Records a rate-limit rejection event.
    /// CONTRACT:
    ///  - Side effects: Increments atomic rejection counter.
    ///  - Idempotent: No (increments counter).
    #[inline]
    pub fn record_rate_limit_rejection() {
        RATE_LIMIT_REJECTIONS_TOTAL.fetch_add(1, Ordering::Relaxed);
    }
}
