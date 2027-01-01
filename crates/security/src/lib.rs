/*
 * Security domain root: authentication, CSRF, WAF, rate limiting, and ban registry.
 * Owned by: crates/security
 * Key deps: axiom-core, axiom-metadata, axiom-cache, axiom-metrics, axum
 * Invariants: Middleware evaluation order is preserved by the API composition crate.
 * Last structural change: Extracted security domain into dedicated crate.
 */

pub mod auth;
pub mod ban_events;
pub mod ban_list;
pub mod csrf;
pub mod rate_limit;
pub mod waf;

pub use auth::{auth_middleware, validate_api_key, validate_api_key_with_client_ip};
pub use ban_events::{emit_ban_event, set_ban_event_sink, BanEvent, BanEventSink};
pub use ban_list::BanList;
pub use csrf::csrf_middleware;
pub use rate_limit::rate_limit_middleware;
pub use waf::waf_middleware;
