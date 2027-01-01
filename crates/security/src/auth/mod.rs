/*
 * Authentication module: middleware, API key validation, and session resolution.
 * Owned by: crates/security (auth)
 * Key deps: axum, base64, blake3, axiom_core, axiom_metadata
 * Invariants: Secrets verified using constant-time comparison; hot path reads ArcSwap snapshot.
 */

pub mod api_key;
pub mod middleware;
pub mod session;

pub use api_key::{validate_api_key, validate_api_key_with_client_ip};
pub use middleware::auth_middleware;
