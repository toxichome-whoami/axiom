/*
 * Prometheus metrics collection engine and text exposition generator.
 * Owned by: crates/metrics
 * Key deps: std::sync::atomic::{AtomicU64, Ordering}, axiom_cache
 * Invariants:
 *  - Metric recording on the request/query hot path is 100% lock-free and allocation-free.
 *  - Does not leak internal database aliases, query syntax, or private paths to public metrics scrapers.
 * Last structural change: Split counters, snapshot, and Prometheus rendering into submodules.
 */

pub mod counters;
pub mod prometheus;
pub mod snapshot;

pub use snapshot::MetricsSnapshot;

pub struct MetricsEngine;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_record_http_request_and_render_prometheus() {
        MetricsEngine::record_http_request("GET", "/health", 200, 0.015);
        let rendered = MetricsEngine::render_prometheus();
        assert!(rendered.contains("axiom_http_requests_total"));
        assert!(rendered.contains("axiom_process_uptime_seconds"));
    }

    #[test]
    fn test_snapshot_json() {
        MetricsEngine::record_http_request("POST", "/api/v1/query", 500, 0.02);
        let snap = MetricsEngine::snapshot();
        assert!(snap.http_requests_total > 0);
        assert!(snap.http_errors_total > 0);
        let json_str = serde_json::to_string(&snap).unwrap();
        assert!(json_str.contains("http_requests_total"));
        assert!(json_str.contains("http_errors_total"));
    }
}
