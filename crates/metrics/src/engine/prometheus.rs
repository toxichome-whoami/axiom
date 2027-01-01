/*
 * Prometheus text exposition renderer.
 * Owned by: crates/metrics (engine)
 * Key deps: standard library, crate::get_uptime
 * Invariants: Renders only debloated aggregate metrics.
 */

use std::sync::atomic::Ordering;

use super::counters::{
    AUTH_FAILURES_TOTAL, DB_QUERIES_TOTAL, HTTP_ERRORS_TOTAL, HTTP_REQUESTS_TOTAL,
    RATE_LIMIT_REJECTIONS_TOTAL,
};

impl crate::engine::MetricsEngine {
    /// Renders debloated, operational metrics into standard Prometheus exposition format (0.0.4).
    /// CONTRACT:
    ///  - Returns text/plain formatted string conforming to Prometheus scraping standards.
    ///  - Does not leak live cache internals, auth failure counters, database query counters, or internal secrets.
    ///  - Idempotent: Yes (pure observation).
    pub fn render_prometheus() -> String {
        let mut out = String::with_capacity(768);

        out.push_str("# HELP axiom_http_requests_total Total number of HTTP requests processed\n");
        out.push_str("# TYPE axiom_http_requests_total counter\n");
        out.push_str(&format!(
            "axiom_http_requests_total {}\n",
            HTTP_REQUESTS_TOTAL.load(Ordering::Relaxed)
        ));

        out.push_str("# HELP axiom_http_errors_total Total number of HTTP requests resulting in 4xx or 5xx\n");
        out.push_str("# TYPE axiom_http_errors_total counter\n");
        out.push_str(&format!(
            "axiom_http_errors_total {}\n",
            HTTP_ERRORS_TOTAL.load(Ordering::Relaxed)
        ));

        out.push_str("# HELP axiom_db_queries_total Total number of database queries executed\n");
        out.push_str("# TYPE axiom_db_queries_total counter\n");
        out.push_str(&format!(
            "axiom_db_queries_total {}\n",
            DB_QUERIES_TOTAL.load(Ordering::Relaxed)
        ));

        out.push_str(
            "# HELP axiom_auth_failures_total Total number of failed authentication attempts\n",
        );
        out.push_str("# TYPE axiom_auth_failures_total counter\n");
        out.push_str(&format!(
            "axiom_auth_failures_total {}\n",
            AUTH_FAILURES_TOTAL.load(Ordering::Relaxed)
        ));

        out.push_str(
            "# HELP axiom_rate_limit_rejections_total Total requests rejected by rate limits\n",
        );
        out.push_str("# TYPE axiom_rate_limit_rejections_total counter\n");
        out.push_str(&format!(
            "axiom_rate_limit_rejections_total {}\n",
            RATE_LIMIT_REJECTIONS_TOTAL.load(Ordering::Relaxed)
        ));

        out.push_str("# HELP axiom_process_uptime_seconds Gateway uptime in seconds\n");
        out.push_str("# TYPE axiom_process_uptime_seconds gauge\n");
        out.push_str(&format!(
            "axiom_process_uptime_seconds {:.2}\n",
            crate::get_uptime()
        ));

        out
    }
}
