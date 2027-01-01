/*
 * HTTP response formatting middleware.
 * Owned by: api
 * Key deps: axum, serde_json
 * Invariants: Security, rate limiting, and metrics middleware live in their domain crates.
 */

pub mod response;
