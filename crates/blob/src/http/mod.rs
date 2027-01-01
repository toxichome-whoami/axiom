/*
 * HTTP transport layer for the blob storage domain.
 * Owned by: blob
 * Key deps: axum, crate::BlobEngine
 * Invariants: Endpoints are mounted by the API composition crate; handlers enforce policy checks.
 */

pub mod handlers;
pub mod router;

pub use router::{get_admin_router, get_router};
