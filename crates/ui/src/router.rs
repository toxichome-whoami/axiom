/*
 * Router registration for embedded Web UI routes.
 * Owned by: crates/ui (router)
 * Key deps: axum, crate::handlers
 * Invariants: Mounted under /system; SPA fallback covers unmatched paths.
 */

use axum::{routing::get, Router};

use crate::handlers::{index_handler, static_handler};

/// Constructs the Web UI sub-router mounted under `/system`.
/// CONTRACT:
///  - Returns Router serving embedded HTML/CSS/JS assets.
///  - Falls back to `index.html` on unmatched paths for client-side SPA routing.
pub fn get_router() -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/*path", get(static_handler))
}
