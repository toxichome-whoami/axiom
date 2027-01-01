/*
 * HTTP handlers for blob objects: put, get, head, delete, list, verify, copy, move, batch delete.
 * Owned by: crates/blob
 */

use super::*;

/// Stores or overwrites a blob in the designated namespace.
/// CONTRACT:
///  - Precondition: Caller must be authorized for `WRITE` on `namespace/key`.
///  - Side effects: Stores blob data, commits metadata, logs audit trail.
///  - Idempotent: Yes on identical payload.
pub async fn put_blob_handler(
    Path((namespace, key)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "WRITE")?;

    let engine = get_blob_engine()?;

    // Fast-path header pre-flight verification:
    // If client supplied Content-Length, validate against maximum object limit and namespace quota headroom
    // upfront to reject oversized requests immediately in 0 ms without consuming socket buffers or disk I/O.
    if let Some(content_length) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    {
        if content_length > engine.max_object_bytes() {
            return Err(AxiomError::new(
                "PAYLOAD_TOO_LARGE",
                &format!(
                    "Payload size {} exceeds allowed max of {} bytes",
                    content_length,
                    engine.max_object_bytes()
                ),
                StatusCode::PAYLOAD_TOO_LARGE,
            ));
        }

        if let Ok(Some(ns_info)) = engine.get_namespace(&namespace) {
            if let Some(max_quota) = ns_info.max_bytes {
                let existing_size = if engine
                    .is_versioning_enabled(&namespace)
                    .unwrap_or(false)
                {
                    0
                } else {
                    engine.head(&namespace, &key).map(|m| m.size).unwrap_or(0)
                };
                let net_bytes = ns_info.total_bytes.saturating_sub(existing_size);
                if net_bytes + content_length > max_quota {
                    return Err(AxiomError::new(
                        "QUOTA_EXCEEDED",
                        &format!(
                            "Namespace '{}' storage quota exceeded (current: {} B, requested: {} B, quota: {} B)",
                            namespace, net_bytes, content_length, max_quota
                        ),
                        StatusCode::INSUFFICIENT_STORAGE,
                    ));
                }
            }
        }
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("application/octet-stream");

    let ttl_seconds = headers
        .get("X-Axiom-TTL")
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    // Extract custom user metadata headers (X-Axiom-Meta-* or x-amz-meta-*)
    let mut custom_metadata = std::collections::HashMap::new();
    for (hdr_name, hdr_val) in headers.iter() {
        let name_lower = hdr_name.as_str().to_ascii_lowercase();
        if let Some(key_suffix) = name_lower
            .strip_prefix("x-axiom-meta-")
            .or_else(|| name_lower.strip_prefix("x-amz-meta-"))
        {
            if let Ok(val_str) = hdr_val.to_str() {
                custom_metadata.insert(key_suffix.to_string(), val_str.to_string());
            }
        }
    }
    let custom_opt = if custom_metadata.is_empty() {
        None
    } else {
        Some(custom_metadata)
    };

    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let mut reader = StreamReader::new(stream);

    let meta = engine
        .put_stream(
            &namespace,
            &key,
            Some(content_type),
            &mut reader,
            ttl_seconds,
            custom_opt,
        )
        .await
        .map_err(map_blob_error)?;

    // Audit logging for write mutation
    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let target = format!("{}/{}", namespace, key);
    let details = format!(
        "hash={}, size={}, inline={}",
        meta.hash, meta.size, meta.inline
    );
    let _ = MetadataStore::record_audit(actor, "blob.put", &target, Some(&details)).await;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "data": meta,
            "error": serde_json::Value::Null
        })),
    ))
}

/// Retrieves an existing blob payload from storage.
/// CONTRACT:
///  - Precondition: Caller must be authorized for `READ` on `namespace/key`.
///  - Supports: HTTP 206 Partial Content via `Range: bytes=start-end`.
///  - Enforces: `nosniff`, `attachment` disposition by default (or `inline` when requested via `inline=1`), ETag calculation.
#[derive(Debug, Default, Deserialize)]
pub struct ObjectVersionQuery {
    pub version_id: Option<String>,
}

pub async fn get_blob_handler(
    Path((namespace, key)): Path<(String, String)>,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<ObjectVersionQuery>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
) -> Result<Response, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "READ")?;

    let engine = get_blob_engine()?;
    let requested_version = query.version_id.clone();

    // Capability tickets grant access to the current object only, not archived versions.
    if requested_version.is_some()
        && (auth.role.as_deref() == Some("ticket") || auth.api_key_name.starts_with("ticket:"))
    {
        return Err(AxiomError::new(
            "AUTH_FORBIDDEN",
            "Capability tickets cannot access object versions",
            StatusCode::FORBIDDEN,
        ));
    }

    // 1. Fetch metadata first to evaluate conditional caching and validators before reading body
    let meta = match requested_version.as_deref() {
        Some(vid) => engine.head_version(&namespace, &key, vid),
        None => engine.head(&namespace, &key),
    }
    .map_err(map_blob_error)?;
    let etag_val = format!("\"{}\"", meta.hash);
    let last_modified =
        chrono::DateTime::from_timestamp(meta.created_at, 0).map(|dt| dt.to_rfc2822());

    let is_ticket_auth = auth.role.as_deref() == Some("ticket")
        || auth.api_key_name.starts_with("ticket:")
        || raw_query
            .as_deref()
            .map(|q| q.contains("ticket_sig="))
            .unwrap_or(false);

    // 2. Conditional GET: check If-None-Match & If-Modified-Since
    if let Some(resp) = check_conditional_not_modified(
        &headers,
        &etag_val,
        &meta.hash,
        meta.created_at,
        last_modified.as_deref(),
        None,
        is_ticket_auth,
    )? {
        return Ok(resp);
    }

    // Check if inline disposition is explicitly requested (e.g. video/audio streaming or preview)
    let is_inline = raw_query
        .as_deref()
        .map(|q| q.contains("inline=1") || q.contains("inline=true"))
        .unwrap_or(false);

    // SECURITY (SEC-3.2 / XSS): Active or executable file formats (HTML, SVG, XML, scripts)
    // MUST NEVER be rendered inline in the browser origin to prevent stored XSS attacks.
    let is_dangerous_type = is_dangerous_content_type(&meta.content_type);
    let is_safe_media = is_safe_web_media_type(&meta.content_type);

    let is_media = is_safe_media || (is_inline && !is_dangerous_type);
    let disposition = build_content_disposition(&key, is_media);

    let cache_control = if is_ticket_auth {
        "private, no-cache, no-store, must-revalidate, max-age=0"
    } else {
        "private, no-cache, must-revalidate"
    };

    // 3. RFC 9110 Range & If-Range handling (version reads return the full body)
    let parsed_range = if requested_version.is_some() {
        None
    } else {
        parse_http_byte_range(
            &headers,
            &etag_val,
            &meta.hash,
            last_modified.as_deref(),
            meta.size,
            is_media,
        )?
    };

    if let Some((start, end)) = parsed_range {
        let (meta, byte_range, data) = engine
            .get_range(&namespace, &key, start, end)
            .await
            .map_err(map_blob_error)?;

        let range_len = byte_range.length();
        let content_range = format!(
            "bytes {}-{}/{}",
            byte_range.start, byte_range.end, byte_range.total
        );

        let mut response_builder = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, meta.content_type)
            .header(header::CONTENT_LENGTH, range_len.to_string())
            .header(header::CONTENT_RANGE, content_range)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, etag_val)
            .header(header::CACHE_CONTROL, cache_control)
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::CONTENT_DISPOSITION, disposition.clone())
            .header(header::CONTENT_SECURITY_POLICY, blob_csp_header(is_media));

        if is_ticket_auth {
            response_builder = response_builder
                .header(header::PRAGMA, "no-cache")
                .header(header::EXPIRES, "0");
        }

        if let Some(ref lm) = last_modified {
            response_builder = response_builder.header(header::LAST_MODIFIED, lm.as_str());
        }

        return response_builder.body(blob_data_to_body(data)).map_err(|e| {
            AxiomError::new(
                "RESPONSE_BUILD_FAILED",
                &e.to_string(),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        });
    }

    let data = engine
        .get_data_for_meta(&meta)
        .await
        .map_err(map_blob_error)?;

    let mut response_builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, meta.content_type)
        .header(header::CONTENT_LENGTH, meta.size.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, etag_val)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CONTENT_SECURITY_POLICY, blob_csp_header(is_media));

    if is_ticket_auth {
        response_builder = response_builder
            .header(header::PRAGMA, "no-cache")
            .header(header::EXPIRES, "0");
    }

    if let Some(ref lm) = last_modified {
        response_builder = response_builder.header(header::LAST_MODIFIED, lm.as_str());
    }

    response_builder.body(blob_data_to_body(data)).map_err(|e| {
        AxiomError::new(
            "RESPONSE_BUILD_FAILED",
            &e.to_string(),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })
}

/// Retrieves metadata only for a blob.
pub async fn head_blob_handler(
    Path((namespace, key)): Path<(String, String)>,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<ObjectVersionQuery>,
    headers: HeaderMap,
    Extension(auth): Extension<AuthContext>,
) -> Result<Response, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "READ")?;

    let engine = get_blob_engine()?;

    // Capability tickets grant access to the current object only, not archived versions.
    if query.version_id.is_some()
        && (auth.role.as_deref() == Some("ticket") || auth.api_key_name.starts_with("ticket:"))
    {
        return Err(AxiomError::new(
            "AUTH_FORBIDDEN",
            "Capability tickets cannot access object versions",
            StatusCode::FORBIDDEN,
        ));
    }

    let meta = match query.version_id.as_deref() {
        Some(vid) => engine.head_version(&namespace, &key, vid),
        None => engine.head(&namespace, &key),
    }
    .map_err(map_blob_error)?;

    let is_ticket_auth = auth.role.as_deref() == Some("ticket")
        || auth.api_key_name.starts_with("ticket:")
        || raw_query
            .as_deref()
            .map(|q| q.contains("ticket_sig="))
            .unwrap_or(false);

    let etag_val = format!("\"{}\"", meta.hash);
    let last_modified =
        chrono::DateTime::from_timestamp(meta.created_at, 0).map(|dt| dt.to_rfc2822());
    let disposition = build_content_disposition(&key, false);

    let cache_control = if is_ticket_auth {
        "private, no-cache, no-store, must-revalidate, max-age=0"
    } else {
        "private, no-cache, must-revalidate"
    };

    if let Some(resp) = check_conditional_not_modified(
        &headers,
        &etag_val,
        &meta.hash,
        meta.created_at,
        last_modified.as_deref(),
        Some(cache_control),
        is_ticket_auth,
    )? {
        return Ok(resp);
    }

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, meta.content_type)
        .header(header::CONTENT_LENGTH, meta.size.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, etag_val)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_DISPOSITION, disposition);

    if let Some(ref lm) = last_modified {
        builder = builder.header(header::LAST_MODIFIED, lm.as_str());
    }

    if is_ticket_auth {
        builder = builder
            .header(header::PRAGMA, "no-cache")
            .header(header::EXPIRES, "0");
    }

    builder.body(Body::empty()).map_err(|e| {
        AxiomError::new(
            "RESPONSE_BUILD_FAILED",
            &e.to_string(),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })
}

/// Deletes a blob from storage.
pub async fn delete_blob_handler(
    Path((namespace, key)): Path<(String, String)>,
    Query(query): Query<ObjectVersionQuery>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "DELETE")?;

    let engine = get_blob_engine()?;
    let deleted = match query.version_id.as_deref() {
        Some(vid) => engine
            .delete_version(&namespace, &key, vid)
            .await
            .map_err(map_blob_error)?,
        None => engine
            .delete(&namespace, &key)
            .await
            .map_err(map_blob_error)?,
    };

    if !deleted {
        return Err(AxiomError::new(
            "BLOB_NOT_FOUND",
            &format!("Object '{}/{}' not found", namespace, key),
            StatusCode::NOT_FOUND,
        ));
    }

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let target = format!("{}/{}", namespace, key);
    let _ = MetadataStore::record_audit(actor, "blob.delete", &target, None).await;

    Ok(Json(json!({
        "success": true,
        "data": {
            "deleted": true,
            "namespace": namespace,
            "key": key,
            "version_id": query.version_id,
        },
        "error": serde_json::Value::Null
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct DeletedBlobsQuery {
    pub q: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

/// Lists keys in a namespace that have no current object but still have archived versions.
pub async fn list_deleted_blobs_handler(
    Path(namespace): Path<String>,
    Query(query): Query<DeletedBlobsQuery>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, "*", "READ")?;
    let engine = get_blob_engine()?;
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let (keys, next_cursor, total) = engine
        .list_deleted_keys(
            &namespace,
            query.q.as_deref(),
            query.cursor.as_deref(),
            limit,
        )
        .map_err(map_blob_error)?;
    Ok(Json(json!({
        "success": true,
        "data": {
            "namespace": namespace,
            "keys": keys,
            "next_cursor": next_cursor,
            "total": total
        },
        "error": serde_json::Value::Null
    })))
}

/// Permanently deletes all archived versions in a namespace, keeping current objects.
pub async fn purge_deleted_versions_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, "*", "DELETE")?;
    let engine = get_blob_engine()?;
    let (purged_versions, freed_bytes) = engine
        .purge_versions(&namespace)
        .await
        .map_err(map_blob_error)?;
    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let target = format!("{}/*", namespace);
    let details = format!("purged_versions={}, freed_bytes={}", purged_versions, freed_bytes);
    let _ = MetadataStore::record_audit(actor, "blob.purge_versions", &target, Some(&details)).await;
    Ok(Json(json!({
        "success": true,
        "data": {
            "namespace": namespace,
            "purged_versions": purged_versions,
            "freed_bytes": freed_bytes
        },
        "error": serde_json::Value::Null
    })))
}

#[derive(Debug, Deserialize)]
pub struct RestoreVersionRequest {
    pub version_id: String,
}

/// Restores an old version as a new current revision.
pub async fn restore_version_handler(
    Path((namespace, key)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<RestoreVersionRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "WRITE")?;
    let engine = get_blob_engine()?;
    let meta = engine
        .restore_version(&namespace, &key, &payload.version_id)
        .await
        .map_err(map_blob_error)?;
    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let target = format!("{}/{}", namespace, key);
    let details = format!("restored_version={}", payload.version_id);
    let _ = MetadataStore::record_audit(actor, "blob.restore", &target, Some(&details)).await;
    Ok(Json(json!({
        "success": true,
        "data": meta,
        "error": serde_json::Value::Null
    })))
}

/// Lists all versions of an object, newest first.
pub async fn list_versions_handler(
    Path((namespace, key)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "READ")?;
    let engine = get_blob_engine()?;
    let versions = engine
        .list_versions(&namespace, &key)
        .map_err(map_blob_error)?;
    Ok(Json(json!({
        "success": true,
        "data": { "namespace": namespace, "key": key, "versions": versions },
        "error": serde_json::Value::Null
    })))
}

#[derive(Debug, Deserialize)]
pub struct BlobTagsPayload {
    pub tags: std::collections::HashMap<String, String>,
}

/// Returns the tags of the current object head.
pub async fn get_tags_handler(
    Path((namespace, key)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "READ")?;
    let engine = get_blob_engine()?;
    let tags = engine.get_tags(&namespace, &key).map_err(map_blob_error)?;
    Ok(Json(json!({
        "success": true,
        "data": { "namespace": namespace, "key": key, "tags": tags },
        "error": serde_json::Value::Null
    })))
}

/// Replaces the tags of the current object head without creating a new version.
pub async fn set_tags_handler(
    Path((namespace, key)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<BlobTagsPayload>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "WRITE")?;
    let engine = get_blob_engine()?;
    let meta = engine
        .set_tags(&namespace, &key, payload.tags)
        .map_err(map_blob_error)?;
    Ok(Json(json!({
        "success": true,
        "data": meta,
        "error": serde_json::Value::Null
    })))
}

/// Removes all tags from the current object head.
pub async fn delete_tags_handler(
    Path((namespace, key)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "WRITE")?;
    let engine = get_blob_engine()?;
    let meta = engine
        .set_tags(&namespace, &key, std::collections::HashMap::new())
        .map_err(map_blob_error)?;
    Ok(Json(json!({
        "success": true,
        "data": meta,
        "error": serde_json::Value::Null
    })))
}

#[derive(Debug, Deserialize)]
pub struct ListBlobsQuery {
    pub prefix: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

/// Lists objects within a namespace.
pub async fn list_blobs_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
    Query(query): Query<ListBlobsQuery>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, "*", "READ")?;

    let engine = get_blob_engine()?;
    let list_res = engine
        .list(
            &namespace,
            query.prefix.as_deref(),
            query.cursor.as_deref(),
            query.limit.unwrap_or(100),
        )
        .map_err(map_blob_error)?;

    Ok(Json(json!({
        "success": true,
        "data": list_res,
        "error": serde_json::Value::Null
    })))
}

/// Administrative storage telemetry handler.
pub async fn blob_stats_handler(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.view").await?;

    let engine = get_blob_engine()?;
    let stats = engine.stats().map_err(map_blob_error)?;

    Ok(Json(json!({
        "success": true,
        "data": stats,
        "error": serde_json::Value::Null
    })))
}

/// Administrative handler verifying cryptographic integrity of a blob against recorded BLAKE3 hash.
pub async fn verify_blob_handler(
    Path((namespace, key)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &key, "READ")?;

    let engine = get_blob_engine()?;
    let valid = engine
        .verify_integrity(&namespace, &key)
        .await
        .map_err(map_blob_error)?;

    Ok(Json(json!({
        "success": true,
        "data": { "valid": valid },
        "error": serde_json::Value::Null
    })))
}

#[derive(Debug, Deserialize)]
pub struct CopyBlobRequest {
    pub src_namespace: Option<String>,
    pub src_key: String,
    pub dest_namespace: Option<String>,
    pub dest_key: String,
    pub is_prefix: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct MoveBlobRequest {
    pub src_namespace: Option<String>,
    pub src_key: String,
    pub dest_namespace: Option<String>,
    pub dest_key: String,
    pub is_prefix: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct DeletePrefixRequest {
    pub namespace: Option<String>,
    pub prefix: String,
}

/// Handler copying an object or folder prefix.
pub async fn copy_blob_handler(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<CopyBlobRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    let src_ns = payload.src_namespace.as_deref().ok_or_else(|| {
        AxiomError::new(
            "MISSING_NAMESPACE",
            "src_namespace must be provided in request payload or route path",
            StatusCode::BAD_REQUEST,
        )
    })?;
    let dest_ns = payload.dest_namespace.as_deref().unwrap_or(src_ns);

    PolicyEngine::evaluate_blob(&auth, src_ns, &payload.src_key, "READ")?;
    PolicyEngine::evaluate_blob(&auth, dest_ns, &payload.dest_key, "WRITE")?;

    let engine = get_blob_engine()?;

    if payload.is_prefix.unwrap_or(false) {
        let count = engine
            .copy_prefix(src_ns, &payload.src_key, dest_ns, &payload.dest_key)
            .await
            .map_err(map_blob_error)?;

        let actor = if auth.is_session {
            "admin"
        } else {
            &auth.api_key_name
        };
        let _ = MetadataStore::record_audit(
            actor,
            "blob.copy_prefix",
            &format!(
                "{}/{} -> {}/{}",
                src_ns, payload.src_key, dest_ns, payload.dest_key
            ),
            Some(&format!("copied_count={}", count)),
        )
        .await;

        Ok((
            StatusCode::OK,
            Json(json!({
                "success": true,
                "data": { "copied_count": count },
                "error": serde_json::Value::Null
            })),
        ))
    } else {
        let meta = engine
            .copy_blob(src_ns, &payload.src_key, dest_ns, &payload.dest_key)
            .await
            .map_err(map_blob_error)?;

        let actor = if auth.is_session {
            "admin"
        } else {
            &auth.api_key_name
        };
        let _ = MetadataStore::record_audit(
            actor,
            "blob.copy",
            &format!(
                "{}/{} -> {}/{}",
                src_ns, payload.src_key, dest_ns, payload.dest_key
            ),
            Some(&format!("hash={}, size={}", meta.hash, meta.size)),
        )
        .await;

        Ok((
            StatusCode::OK,
            Json(json!({
                "success": true,
                "data": meta,
                "error": serde_json::Value::Null
            })),
        ))
    }
}

pub async fn move_blob_handler(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<MoveBlobRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    let src_ns = payload.src_namespace.as_deref().ok_or_else(|| {
        AxiomError::new(
            "MISSING_NAMESPACE",
            "src_namespace must be provided in request payload or route path",
            StatusCode::BAD_REQUEST,
        )
    })?;
    let dest_ns = payload.dest_namespace.as_deref().unwrap_or(src_ns);

    PolicyEngine::evaluate_blob(&auth, src_ns, &payload.src_key, "DELETE")?;
    PolicyEngine::evaluate_blob(&auth, dest_ns, &payload.dest_key, "WRITE")?;

    let engine = get_blob_engine()?;

    if payload.is_prefix.unwrap_or(false) {
        let count = engine
            .move_prefix(src_ns, &payload.src_key, dest_ns, &payload.dest_key)
            .await
            .map_err(map_blob_error)?;

        let actor = if auth.is_session {
            "admin"
        } else {
            &auth.api_key_name
        };
        let _ = MetadataStore::record_audit(
            actor,
            "blob.move_prefix",
            &format!(
                "{}/{} -> {}/{}",
                src_ns, payload.src_key, dest_ns, payload.dest_key
            ),
            Some(&format!("moved_count={}", count)),
        )
        .await;

        Ok((
            StatusCode::OK,
            Json(json!({
                "success": true,
                "data": { "moved_count": count },
                "error": serde_json::Value::Null
            })),
        ))
    } else {
        let meta = engine
            .move_blob(src_ns, &payload.src_key, dest_ns, &payload.dest_key)
            .await
            .map_err(map_blob_error)?;

        let actor = if auth.is_session {
            "admin"
        } else {
            &auth.api_key_name
        };
        let _ = MetadataStore::record_audit(
            actor,
            "blob.move",
            &format!(
                "{}/{} -> {}/{}",
                src_ns, payload.src_key, dest_ns, payload.dest_key
            ),
            Some(&format!("hash={}, size={}", meta.hash, meta.size)),
        )
        .await;

        Ok((
            StatusCode::OK,
            Json(json!({
                "success": true,
                "data": meta,
                "error": serde_json::Value::Null
            })),
        ))
    }
}

/// Scoped handler for copying an object or prefix via /objects/:namespace/copy.
pub async fn copy_blob_scoped_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
    Json(mut payload): Json<CopyBlobRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    if payload.src_namespace.is_none() {
        payload.src_namespace = Some(namespace);
    }
    copy_blob_handler(Extension(auth), Json(payload)).await
}

/// Scoped handler for moving or renaming an object or prefix via /objects/:namespace/move.
pub async fn move_blob_scoped_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
    Json(mut payload): Json<MoveBlobRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    if payload.src_namespace.is_none() {
        payload.src_namespace = Some(namespace);
    }
    move_blob_handler(Extension(auth), Json(payload)).await
}

/// Handler deleting an entire directory/prefix.
pub async fn delete_prefix_handler(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<DeletePrefixRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    let ns = payload.namespace.as_deref().ok_or_else(|| {
        AxiomError::new(
            "MISSING_NAMESPACE",
            "namespace must be provided in request payload or route path",
            StatusCode::BAD_REQUEST,
        )
    })?;

    PolicyEngine::evaluate_blob(&auth, ns, &payload.prefix, "DELETE")?;

    let engine = get_blob_engine()?;
    let count = engine
        .delete_prefix(ns, &payload.prefix)
        .await
        .map_err(map_blob_error)?;

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let _ = MetadataStore::record_audit(
        actor,
        "blob.delete_prefix",
        &format!("{}/{}", ns, payload.prefix),
        Some(&format!("deleted_count={}", count)),
    )
    .await;

    Ok(Json(json!({
        "success": true,
        "data": { "deleted_objects": count },
        "error": serde_json::Value::Null
    })))
}

#[derive(Debug, Deserialize)]
pub struct BatchDeleteBlobsPayload {
    #[serde(default)]
    pub keys: Vec<String>,
    pub prefix: Option<String>,
}

/// Batch multi-object deletion handler supporting explicit keys or recursive prefix deletion.
pub async fn batch_delete_blobs_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<BatchDeleteBlobsPayload>,
) -> Result<impl IntoResponse, AxiomError> {
    // S3 semantics: evaluate permissions per key. If user has wildcard '*' permission or super-admin session,
    // all keys can be deleted immediately. Otherwise, partition into permitted vs unauthorized keys.
    let is_super_admin = auth.is_session && auth.role.as_deref() != Some("custom");
    let (keys_to_delete, denied_errors) = if is_super_admin
        || PolicyEngine::evaluate_blob(&auth, &namespace, "*", "DELETE").is_ok()
    {
        (payload.keys, Vec::new())
    } else {
        let mut allowed = Vec::new();
        let mut denied = Vec::new();
        for key in payload.keys {
            if PolicyEngine::evaluate_blob(&auth, &namespace, &key, "DELETE").is_ok() {
                allowed.push(key);
            } else {
                denied.push((
                    key,
                    "AccessDenied: Insufficient permissions to delete key".to_string(),
                ));
            }
        }
        (allowed, denied)
    };

    let engine = get_blob_engine()?;
    let mut result = if !keys_to_delete.is_empty() {
        engine
            .delete_objects(&namespace, &keys_to_delete)
            .await
            .map_err(map_blob_error)?
    } else {
        crate::DeleteObjectsResult::default()
    };

    result.errors.extend(denied_errors);

    let mut prefix_deleted_count = 0;
    if let Some(ref pfx) = payload.prefix {
        if !pfx.is_empty() {
            let can_delete_prefix = is_super_admin
                || PolicyEngine::evaluate_blob(&auth, &namespace, "*", "DELETE").is_ok()
                || PolicyEngine::evaluate_blob(&auth, &namespace, pfx, "DELETE").is_ok();

            if can_delete_prefix {
                match engine.delete_prefix(&namespace, pfx).await {
                    Ok(cnt) => {
                        prefix_deleted_count = cnt;
                    }
                    Err(e) => {
                        result
                            .errors
                            .push((pfx.clone(), format!("Prefix deletion error: {}", e)));
                    }
                }
            } else {
                result.errors.push((
                    pfx.clone(),
                    "AccessDenied: Insufficient permissions to delete prefix".to_string(),
                ));
            }
        }
    }

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let details = format!(
        "deleted={}, prefix_deleted={}, errors={}",
        result.deleted.len(),
        prefix_deleted_count,
        result.errors.len()
    );
    let _ =
        MetadataStore::record_audit(actor, "blob.batch_delete", &namespace, Some(&details)).await;

    Ok(Json(json!({
        "success": true,
        "data": {
            "deleted": result.deleted,
            "prefix_deleted": prefix_deleted_count,
            "errors": result.errors
        },
        "error": serde_json::Value::Null
    })))
}
