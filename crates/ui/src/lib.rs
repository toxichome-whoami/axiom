/*
 * Web UI asset serving layer embedding the Vite+TS+Tailwind SPA bundle.
 * Owned by: crates/ui
 * Key deps: axum, libloading
 * Invariants: Serves single-page application bundle with index.html fallback for client-side routing.
 * Last structural change: Split assets, handlers, router, and MIME helpers into modules.
 */

mod assets;
mod handlers;
mod mime;
mod router;

pub use handlers::index_handler;
pub use router::get_router;

/// Content-Security-Policy header configured specifically for the embedded Web UI.
/// Relaxes default-src to 'self' and permits Google Fonts stylesheets/webfonts and inline scripts/styles
/// required for SPA hash routing and reactive DOM updates, while forbidding embedding (clickjacking defense).
pub const UI_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com data:; img-src 'self' data: https:; connect-src 'self'; frame-ancestors 'none';";
