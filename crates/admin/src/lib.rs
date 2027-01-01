/*
 * Admin API module root for system configuration, identity management, and observability.
 * Owned by: crates/admin
 * Key deps: axum
 * Invariants: Endpoints restricted to administrative operators.
 */

pub mod api_keys;
pub mod auth;
pub mod cluster;
pub mod common;
pub mod databases;
pub mod permissions;
pub mod roles;
pub mod router;
pub mod system;
pub mod users;

pub use router::get_router;
