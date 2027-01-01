/*
 * Axiom API — Thin HTTP composition layer wiring domain routers and lifecycle hooks.
 * Owned by: api
 * Key deps: axum, tower, domain crates (admin, blob, cluster, db, mcp, metrics, security, ui)
 * Invariants: Middleware runs in strict pipeline order; zero direct DB calls on hot path.
 * Last structural change: Moved health routes into health/ folder.
 */

pub mod health;
pub mod middleware;
pub mod server;

pub use server::app::create_app;
pub use server::lifespan;
