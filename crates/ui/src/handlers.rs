/*
 * HTTP handlers serving embedded Web UI assets with SPA fallback.
 * Owned by: crates/ui (handlers)
 * Key deps: axum, crate::assets, crate::mime
 * Invariants: Unknown paths fall back to index.html for client-side routing.
 */

use axum::{
    body::Body,
    http::{header, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use crate::assets::Assets;
use crate::mime::get_mime;
use crate::UI_CSP;

pub async fn index_handler() -> impl IntoResponse {
    serve_asset("index.html")
}

pub async fn static_handler(uri: Uri) -> impl IntoResponse {
    let raw_path = uri.path();
    let path = raw_path
        .trim_start_matches("/system")
        .trim_start_matches('/');

    if path.is_empty() {
        return serve_asset("index.html");
    }

    // 1. Try exact asset path (e.g. assets/style.css, favicon.ico)
    if let Some(content) = Assets::get(path) {
        let mime = get_mime(path);
        let cache_control = if path.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        return Response::builder()
            .header(header::CONTENT_TYPE, HeaderValue::from_static(mime))
            .header(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(UI_CSP),
            )
            .header(
                header::CACHE_CONTROL,
                HeaderValue::from_static(cache_control),
            )
            .body(Body::from(content.data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // 2. Try nested index.html (e.g. databases/index.html)
    let clean_path = path.trim_end_matches('/');
    let index_subpath = format!("{clean_path}/index.html");
    if let Some(content) = Assets::get(&index_subpath) {
        return Response::builder()
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            )
            .header(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(UI_CSP),
            )
            .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
            .body(Body::from(content.data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // 3. Try clean URL .html file (e.g. databases.html)
    let html_subpath = format!("{clean_path}.html");
    if let Some(content) = Assets::get(&html_subpath) {
        return Response::builder()
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            )
            .header(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(UI_CSP),
            )
            .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
            .body(Body::from(content.data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // 4. SPA client-side routing fallback: serve index.html
    serve_asset("index.html")
}

pub fn serve_asset(path: &str) -> Response {
    match Assets::get(path) {
        Some(content) => {
            let mime = get_mime(path);
            let cache_control = if path.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            Response::builder()
                .header(header::CONTENT_TYPE, HeaderValue::from_static(mime))
                .header(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static(UI_CSP),
                )
                .header(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(cache_control),
                )
                .body(Body::from(content.data))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )
            .header(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(UI_CSP),
            )
            .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))
            .body(Body::from("Axiom Web UI asset not found."))
            .unwrap_or_else(|_| StatusCode::NOT_FOUND.into_response()),
    }
}
