/*
 * HTTP handlers for unauthenticated public blob retrieval and CORS.
 * Owned by: crates/blob
 */

use super::*;

/// Helper to attach namespace-specific or wildcard CORS headers for web embedding.
/// Follows W3C CORS standards by returning a single matched origin with `Vary: Origin`
/// instead of joining multiple origins with commas which browsers reject.
fn apply_cors_headers(
    resp: &mut Response,
    engine: &crate::BlobEngine,
    namespace: &str,
    req_headers: Option<&HeaderMap>,
) {
    if let Ok(origins) = engine.get_namespace_cors(namespace) {
        if origins.is_empty() || origins.iter().any(|o| o == "*") {
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                header::HeaderValue::from_static("*"),
            );
        } else if let Some(origin_val) = req_headers
            .and_then(|h| h.get(header::ORIGIN))
            .and_then(|h| h.to_str().ok())
        {
            if origins.iter().any(|o| o.eq_ignore_ascii_case(origin_val)) {
                if let Ok(hv) = header::HeaderValue::from_str(origin_val) {
                    resp.headers_mut()
                        .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
                    resp.headers_mut()
                        .insert(header::VARY, header::HeaderValue::from_static("Origin"));
                }
            }
        } else if origins.len() == 1 {
            if let Ok(hv) = header::HeaderValue::from_str(&origins[0]) {
                resp.headers_mut()
                    .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
            }
        }
    }
}

/// Unauthenticated public blob retrieval handler for static website media.
/// CONTRACT:
///  - Precondition: Namespace must have `is_public == true`. If not, returns 403 Forbidden.
///  - Supports: HTTP 304 Not Modified via `If-None-Match`.
///  - Supports: HTTP 206 Partial Content via `Range: bytes=start-end`.
///  - Emits: `Cache-Control: public, max-age=31536000, immutable`, `ETag: "<hash>"`.
///  - Enforces: `inline` Content-Disposition for web images/media to allow browser display.
pub async fn get_public_blob_handler(
    Path((namespace, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, AxiomError> {
    let engine = get_blob_engine()?;

    // 1. Verify that the namespace is configured as public
    if !engine
        .is_namespace_public(&namespace)
        .map_err(map_blob_error)?
    {
        return Err(AxiomError::new(
            "FORBIDDEN",
            &format!("Namespace '{}' is not public", namespace),
            StatusCode::FORBIDDEN,
        ));
    }

    // 2. Fetch metadata to evaluate conditional caching (If-None-Match & If-Modified-Since)
    let meta = engine.head(&namespace, &key).map_err(map_blob_error)?;
    let etag_val = format!("\"{}\"", meta.hash);
    let last_modified =
        chrono::DateTime::from_timestamp(meta.created_at, 0).map(|dt| dt.to_rfc2822());

    if let Some(mut resp) = check_conditional_not_modified(
        &headers,
        &etag_val,
        &meta.hash,
        meta.created_at,
        last_modified.as_deref(),
        Some("public, max-age=0, must-revalidate"),
        false,
    )? {
        apply_cors_headers(&mut resp, &engine, &namespace, Some(&headers));
        return Ok(resp);
    }

    let is_web_media = is_safe_web_media_type(&meta.content_type);
    let disposition = build_content_disposition(&key, is_web_media);

    // Range handling & RFC 9110 Â§13.1.2 If-Range validator check
    let parsed_range = parse_http_byte_range(
        &headers,
        &etag_val,
        &meta.hash,
        last_modified.as_deref(),
        meta.size,
        is_web_media,
    )?;

    let response_builder = if let Some((start, end)) = parsed_range {
        let (meta, byte_range, data) = engine
            .get_range(&namespace, &key, start, end)
            .await
            .map_err(map_blob_error)?;

        let range_len = byte_range.length();
        let content_range = format!(
            "bytes {}-{}/{}",
            byte_range.start, byte_range.end, byte_range.total
        );

        let mut builder = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, meta.content_type)
            .header(header::CONTENT_LENGTH, range_len.to_string())
            .header(header::CONTENT_RANGE, content_range)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, &etag_val)
            .header(header::CACHE_CONTROL, "public, max-age=0, must-revalidate")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::CONTENT_DISPOSITION, disposition.clone())
            .header(
                header::CONTENT_SECURITY_POLICY,
                blob_csp_header(is_web_media),
            );

        if let Some(ref lm) = last_modified {
            builder = builder.header(header::LAST_MODIFIED, lm.as_str());
        }

        let mut resp = builder.body(blob_data_to_body(data)).map_err(|e| {
            tracing::error!("Response build error: {}", e);
            AxiomError::new(
                "INTERNAL_ERROR",
                "Failed to build response",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

        for (k, v) in &meta.metadata {
            if let (Ok(name), Ok(val)) = (
                header::HeaderName::from_bytes(
                    format!("x-axiom-meta-{}", k.to_ascii_lowercase()).as_bytes(),
                ),
                header::HeaderValue::from_str(v),
            ) {
                resp.headers_mut().insert(name, val);
            }
        }
        apply_cors_headers(&mut resp, &engine, &namespace, Some(&headers));
        return Ok(resp);
    } else {
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, meta.content_type.clone())
            .header(header::CONTENT_LENGTH, meta.size.to_string())
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, &etag_val)
            .header(header::CACHE_CONTROL, "public, max-age=0, must-revalidate")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::CONTENT_DISPOSITION, disposition)
            .header(
                header::CONTENT_SECURITY_POLICY,
                blob_csp_header(is_web_media),
            );

        if let Some(ref lm) = last_modified {
            builder = builder.header(header::LAST_MODIFIED, lm.as_str());
        }
        builder
    };

    let data = engine
        .get_data_for_meta(&meta)
        .await
        .map_err(map_blob_error)?;
    let mut resp = response_builder
        .body(blob_data_to_body(data))
        .map_err(|e| {
            tracing::error!("Response build error: {}", e);
            AxiomError::new(
                "INTERNAL_ERROR",
                "Failed to build response",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    for (k, v) in &meta.metadata {
        if let (Ok(name), Ok(val)) = (
            header::HeaderName::from_bytes(
                format!("x-axiom-meta-{}", k.to_ascii_lowercase()).as_bytes(),
            ),
            header::HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(name, val);
        }
    }
    apply_cors_headers(&mut resp, &engine, &namespace, Some(&headers));
    Ok(resp)
}

/// Head request for public unauthenticated blob metadata.
pub async fn head_public_blob_handler(
    Path((namespace, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, AxiomError> {
    let engine = get_blob_engine()?;

    if !engine
        .is_namespace_public(&namespace)
        .map_err(map_blob_error)?
    {
        return Err(AxiomError::new(
            "FORBIDDEN",
            &format!("Namespace '{}' is not public", namespace),
            StatusCode::FORBIDDEN,
        ));
    }

    let meta = engine.head(&namespace, &key).map_err(map_blob_error)?;
    let is_web_media = is_safe_web_media_type(&meta.content_type);
    let disposition = build_content_disposition(&key, is_web_media);

    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, meta.content_type)
        .header(header::CONTENT_LENGTH, meta.size.to_string())
        .header(header::ETAG, format!("\"{}\"", meta.hash))
        .header(header::CACHE_CONTROL, "public, max-age=0, must-revalidate")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::empty())
        .map_err(|e| {
            AxiomError::new(
                "RESPONSE_BUILD_FAILED",
                &e.to_string(),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    for (k, v) in &meta.metadata {
        if let (Ok(name), Ok(val)) = (
            header::HeaderName::from_bytes(
                format!("x-axiom-meta-{}", k.to_ascii_lowercase()).as_bytes(),
            ),
            header::HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(name, val);
        }
    }
    apply_cors_headers(&mut resp, &engine, &namespace, Some(&headers));
    Ok(resp)
}
