/*
 * Axum application router assembly, CORS policy, security header layer, and middleware pipeline.
 * Owned by: crates/api
 * Key deps: axum, tower_http, crate::middleware, crate::config, crate::api::admin, crate::api::mcp
 * Invariants: Middleware order is strictly WAF -> Rate Limit -> Auth -> Handlers; security headers attached to all responses.
 * Last structural change: Phase 4 mounting /mcp/v1 Model Context Protocol router.
 */

use axiom_core::AxiomError;
use axiom_core::ConfigManager;
use axiom_metrics::metrics_middleware;
use axiom_security::{
    auth::auth_middleware, csrf::csrf_middleware, rate_limit::rate_limit_middleware,
    waf::waf_middleware,
};
use axum::http::header;
use axum::{http::StatusCode, middleware, response::IntoResponse, routing::get, Json, Router};
use serde_json::json;
use tower_http::{
    compression::predicate::{DefaultPredicate, NotForContentType, Predicate},
    compression::CompressionLayer,
    cors::{Any, CorsLayer},
    set_header::SetResponseHeaderLayer,
};

async fn fallback_handler() -> impl IntoResponse {
    AxiomError::new(
        "NOT_FOUND",
        "The requested resource was not found.",
        StatusCode::NOT_FOUND,
    )
}

async fn health_check() -> impl IntoResponse {
    Json(json!({"status": "ok"}))
}

async fn favicon() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/x-icon")],
        include_bytes!("../icon/favicon.ico"),
    )
}

#[derive(serde::Deserialize)]
pub struct MetricsQuery {
    pub format: Option<String>,
}

async fn prometheus_metrics(
    axum::extract::Query(query): axum::extract::Query<MetricsQuery>,
    headers: axum::http::HeaderMap,
    axum::extract::Extension(auth): axum::extract::Extension<axiom_core::AuthContext>,
) -> Result<axum::response::Response, AxiomError> {
    if !auth.is_session {
        return Err(AxiomError::new(
            "FORBIDDEN",
            "Admin privileges required to access metrics",
            StatusCode::FORBIDDEN,
        ));
    }

    let is_json = query.format.as_deref() == Some("json")
        || headers
            .get(header::ACCEPT)
            .and_then(|h| h.to_str().ok())
            .map(|a| a.contains("application/json"))
            .unwrap_or(false);

    if is_json {
        let snapshot = axiom_metrics::MetricsEngine::snapshot();
        let body = serde_json::to_string(&serde_json::json!({
            "success": true,
            "data": snapshot,
            "error": serde_json::Value::Null
        }))
        .unwrap_or_default();
        return Ok(axum::response::Response::builder()
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(axum::body::Body::from(body))
            .unwrap_or_else(|_| axum::response::Response::default()));
    }

    Ok(axum::response::Response::builder()
        .header(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )
        .body(axum::body::Body::from(
            axiom_metrics::MetricsEngine::render_prometheus(),
        ))
        .unwrap_or_else(|_| axum::response::Response::default()))
}

#[derive(Clone, Copy, Default)]
struct FastRequestId;

static REQ_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl tower_http::request_id::MakeRequestId for FastRequestId {
    fn make_request_id<B>(
        &mut self,
        _request: &axum::http::Request<B>,
    ) -> Option<tower_http::request_id::RequestId> {
        let id = REQ_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut buf = [0u8; 20];
        let mut n = id;
        let len = if n == 0 {
            buf[0] = b'0';
            1
        } else {
            let mut temp = [0u8; 20];
            let mut tlen = 0;
            while n > 0 {
                temp[tlen] = b'0' + (n % 10) as u8;
                n /= 10;
                tlen += 1;
            }
            for i in 0..tlen {
                buf[i] = temp[tlen - 1 - i];
            }
            tlen
        };
        axum::http::HeaderValue::from_bytes(&buf[..len])
            .ok()
            .map(tower_http::request_id::RequestId::new)
    }
}

pub fn create_app() -> Router {
    let config = ConfigManager::get();

    // CORS Method Allowlist: PUT is essential for direct blob uploads and multipart uploads (SEC-3)
    let allowed_methods = [
        axum::http::Method::GET,
        axum::http::Method::POST,
        axum::http::Method::PUT,
        axum::http::Method::PATCH,
        axum::http::Method::DELETE,
        axum::http::Method::HEAD,
        axum::http::Method::OPTIONS,
    ];

    // CORS Request Headers: Support media streaming (Range, If-Range), cache validation (If-None-Match, If-Modified-Since),
    // and resumable blob uploads (x-upload-offset)
    let allowed_headers = [
        header::CONTENT_TYPE,
        header::AUTHORIZATION,
        header::ACCEPT,
        header::ORIGIN,
        header::RANGE,
        header::IF_RANGE,
        header::IF_NONE_MATCH,
        header::IF_MATCH,
        header::IF_MODIFIED_SINCE,
        header::HeaderName::from_static("x-axiom-key"),
        header::HeaderName::from_static("x-api-key"),
        header::HeaderName::from_static("idempotency-key"),
        header::HeaderName::from_static("x-request-id"),
        header::HeaderName::from_static("x-upload-offset"),
    ];

    // CORS Exposed Response Headers: Expose ETag, Cache-Control, Last-Modified, and Content-Range so browsers/players can handle media ranges and caching
    let exposed_headers = [
        header::ETAG,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
        header::CONTENT_LENGTH,
        header::CACHE_CONTROL,
        header::LAST_MODIFIED,
        header::HeaderName::from_static("x-request-id"),
        header::HeaderName::from_static("x-idempotency-hit"),
        header::HeaderName::from_static("x-ratelimit-limit"),
        header::HeaderName::from_static("x-ratelimit-remaining"),
        header::HeaderName::from_static("x-upload-offset"),
    ];

    let mut cors = CorsLayer::new()
        .allow_methods(allowed_methods)
        .allow_headers(allowed_headers)
        .expose_headers(exposed_headers);

    if config.server.cors_origins.iter().any(|o| o == "*") {
        tracing::warn!("SECURITY WARNING: cors_origins contains '*' — any website can read API responses. Pin explicit origins in production.");
        cors = cors.allow_origin(Any);
    } else {
        let mut configured_origins = config.server.cors_origins.clone();
        // In local development or if unspecified, allow standard local Vite frontend origins
        if configured_origins.is_empty() {
            configured_origins.push("http://localhost:5173".to_string());
            configured_origins.push("http://127.0.0.1:5173".to_string());
            configured_origins.push("http://localhost:3000".to_string());
            configured_origins.push("http://127.0.0.1:3000".to_string());
        }
        let origins: Vec<axum::http::HeaderValue> = configured_origins
            .iter()
            .filter_map(|o| o.parse().ok())
            .collect();
        cors = cors
            .allow_origin(tower_http::cors::AllowOrigin::list(origins))
            .allow_credentials(true);
    }
    // Core Routes
    let core_routes = crate::health::handlers::get_router();

    let query_timeout_secs = if config.server.request_timeout > 0 {
        config.server.request_timeout as u64
    } else {
        30
    };
    let query_timeout =
        tower_http::timeout::TimeoutLayer::new(std::time::Duration::from_secs(query_timeout_secs));

    // API versioning wrapper:
    // /db, /admin, and /mcp are bounded by the database query timeout.
    // /blobs is deliberately exempted from the short 30s query timeout so long streaming
    // video playback, audio, and multi-gigabyte downloads over slow networks do not abort mid-stream.
    let api_routes = Router::new()
        .route("/health", get(health_check))
        .nest(
            "/db",
            axiom_db::http::router::get_router().layer(query_timeout),
        )
        .nest(
            "/blobs",
            axiom_blob::get_router().layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .layer(middleware::from_fn(auth_middleware))
        .layer(middleware::from_fn(csrf_middleware))
        .layer(middleware::from_fn(rate_limit_middleware));

    // Admin API versioning wrapper (auth applied inside get_router for protected routes)
    let admin_routes = axiom_admin::get_router()
        .nest(
            "/blobs",
            axiom_blob::get_admin_router().layer(middleware::from_fn(auth_middleware)),
        )
        .layer(query_timeout)
        .layer(middleware::from_fn(csrf_middleware))
        .layer(middleware::from_fn(rate_limit_middleware));

    // Model Context Protocol (MCP) versioning wrapper
    let mcp_routes = axiom_mcp::get_router()
        .layer(query_timeout)
        .layer(middleware::from_fn(auth_middleware))
        .layer(middleware::from_fn(rate_limit_middleware));

    // Web UI router
    let ui_routes = axiom_ui::get_router();

    // High-performance selective compression predicate:
    // Compress text, JSON, HTML, CSS, JavaScript, and SVG for 70-85% bandwidth reduction.
    // Explicitly bypass pre-compressed media formats (video, audio, JPEG, PNG, WebP, AVIF)
    // to preserve 100% of server CPU resources without wasting cycles on uncompressible streams.
    let compression_predicate = DefaultPredicate::new()
        .and(NotForContentType::new("video/"))
        .and(NotForContentType::new("audio/"))
        .and(NotForContentType::new("image/jpeg"))
        .and(NotForContentType::new("image/png"))
        .and(NotForContentType::new("image/webp"))
        .and(NotForContentType::new("image/avif"));

    Router::new()
        .nest("/api/v1", api_routes)
        .nest("/admin/v1", admin_routes)
        .nest("/internal/v1/cluster", axiom_cluster::cluster_router())
        .nest("/mcp/v1", mcp_routes)
        .nest("/system", ui_routes)
        .route("/system/", get(axiom_ui::index_handler))
        .route("/preview", get(axiom_ui::index_handler))
        .route("/share", get(axiom_ui::index_handler))
        .route("/view", get(axiom_ui::index_handler))
        .layer(axum::extract::Extension(config.clone()))
        .merge(core_routes)
        .route("/favicon.ico", get(favicon))
        .route(
            "/metrics",
            get(prometheus_metrics).layer(middleware::from_fn(auth_middleware)),
        )
        .fallback(fallback_handler)
        .layer(middleware::from_fn(metrics_middleware))
        .layer(cors)
        .layer(CompressionLayer::new().compress_when(compression_predicate))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_FRAME_OPTIONS,
            header::HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::STRICT_TRANSPORT_SECURITY,
            header::HeaderValue::from_static("max-age=63072000; includeSubDomains; preload"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            header::HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::HeaderName::from_static("permissions-policy"),
            header::HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
        ))
        // If an inner handler (such as the embedded Web UI) already specified its own
        // tailored Content-Security-Policy, preserve it; otherwise apply strict default-src 'none'.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            header::HeaderValue::from_static("default-src 'none'; frame-ancestors 'none';"),
        ))
        .layer(tower_http::request_id::PropagateRequestIdLayer::x_request_id())
        .layer(tower_http::request_id::SetRequestIdLayer::x_request_id(
            FastRequestId,
        ))
        .layer(axum::extract::DefaultBodyLimit::max(
            axiom_core::parse_size(&config.server.body_limit).unwrap_or(10 * 1024 * 1024) as usize,
        ))
        .layer(middleware::from_fn(waf_middleware))
}
