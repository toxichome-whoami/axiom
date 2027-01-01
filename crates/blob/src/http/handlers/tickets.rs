/*
 * HTTP handlers for capability tickets and signed upload links.
 * Owned by: crates/blob
 */

use super::*;

#[derive(Debug, Deserialize)]
pub struct CreateTicketRequest {
    pub key: String,
    pub operation: Option<String>,
    pub ttl_seconds: Option<u64>,
}

/// Generates a pre-signed cryptographic capability ticket URL for browser or client use.
pub async fn create_ticket_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<CreateTicketRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    let op_raw = payload.operation.as_deref().unwrap_or("READ");
    let op = crate::tickets::normalize_ticket_operation(op_raw)
        .map_err(|e| AxiomError::new("BAD_TICKET_OP", &e.to_string(), StatusCode::BAD_REQUEST))?;
    PolicyEngine::evaluate_blob(&auth, &namespace, &payload.key, &op)?;

    // Public namespaces do not support/require capability tickets for reading; public CDN URLs must be used.
    let engine = get_blob_engine()?;
    if engine
        .is_namespace_public(&namespace)
        .map_err(map_blob_error)?
        && op == "READ"
    {
        return Err(AxiomError::new(
            "PUBLIC_NAMESPACE_TICKET_DISABLED",
            &format!(
                "Namespace '{}' is public. Capability tickets are disabled for public namespaces; access objects directly via the public CDN endpoint (/api/v1/blobs/public/{}/...).",
                namespace, namespace
            ),
            StatusCode::BAD_REQUEST,
        ));
    }

    let secret = crate::tickets::get_ticket_secret();

    let ttl = payload
        .ttl_seconds
        .unwrap_or(crate::tickets::DEFAULT_TICKET_TTL_SECS)
        .clamp(
            crate::tickets::MIN_TICKET_TTL_SECS,
            crate::tickets::MAX_TICKET_TTL_SECS,
        );
    let ticket = crate::generate_ticket(secret, &namespace, &payload.key, &op, ttl);

    let ticket_id = axiom_core::uuid7();
    let creator = if auth.is_session {
        if !auth.api_key_name.is_empty() {
            &auth.api_key_name
        } else {
            "admin"
        }
    } else {
        &auth.api_key_name
    };
    if let Err(e) = MetadataStore::record_blob_ticket(
        &ticket_id,
        &namespace,
        &payload.key,
        &op,
        ticket.expires_at,
        &ticket.signature,
        creator,
    )
    .await
    {
        tracing::error!("Failed to record blob ticket in database: {}", e);
        return Err(AxiomError::new(
            "TICKET_RECORD_FAILED",
            &format!("Failed to record capability ticket: {}", e),
            StatusCode::INTERNAL_SERVER_ERROR,
        ));
    }

    let _ = MetadataStore::record_audit(
        creator,
        "blob.ticket_created",
        &format!("{}/{}", namespace, payload.key),
        Some(&format!("op={}, expires_at={}", op, ticket.expires_at)),
    )
    .await;

    let url = format!(
        "/api/v1/blobs/objects/{}/{}?ticket_sig={}&ticket_exp={}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&payload.key),
        ticket.signature,
        ticket.expires_at
    );

    let sig = ticket.signature.clone();
    let op_str = ticket.operation.clone();
    let exp = ticket.expires_at;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "data": {
                "ticket": ticket,
                "signature": sig,
                "operation": op_str,
                "expires_at": exp,
                "url": url,
            },
            "error": serde_json::Value::Null
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct CreateUploadLinkRequest {
    pub key: String,
    pub content_type: Option<String>,
    pub ttl_seconds: Option<u64>,
}

/// Generates a pre-signed capability upload URL for direct browser or client upload.
pub async fn create_upload_link_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<CreateUploadLinkRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, &payload.key, "WRITE")?;

    let secret = crate::tickets::get_ticket_secret();
    let ttl = payload
        .ttl_seconds
        .unwrap_or(crate::tickets::DEFAULT_TICKET_TTL_SECS)
        .clamp(
            crate::tickets::MIN_TICKET_TTL_SECS,
            crate::tickets::MAX_TICKET_TTL_SECS,
        );

    let ticket = crate::generate_ticket(secret, &namespace, &payload.key, "WRITE", ttl);
    let ticket_id = axiom_core::uuid7();
    let creator = if auth.is_session {
        if !auth.api_key_name.is_empty() {
            &auth.api_key_name
        } else {
            "admin"
        }
    } else {
        &auth.api_key_name
    };

    if let Err(e) = MetadataStore::record_blob_ticket(
        &ticket_id,
        &namespace,
        &payload.key,
        "WRITE",
        ticket.expires_at,
        &ticket.signature,
        creator,
    )
    .await
    {
        tracing::error!(
            "Failed to record upload capability ticket in database: {}",
            e
        );
        return Err(AxiomError::new(
            "TICKET_RECORD_FAILED",
            &format!("Failed to record capability ticket: {}", e),
            StatusCode::INTERNAL_SERVER_ERROR,
        ));
    }

    let _ = MetadataStore::record_audit(
        creator,
        "blob.upload_link_created",
        &format!("{}/{}", namespace, payload.key),
        Some(&format!("expires_at={}", ticket.expires_at)),
    )
    .await;

    let url = format!(
        "/api/v1/blobs/objects/{}/{}?ticket_sig={}&ticket_exp={}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&payload.key),
        ticket.signature,
        ticket.expires_at
    );

    let mut headers = serde_json::Map::new();
    if let Some(ct) = payload.content_type {
        headers.insert("Content-Type".to_string(), serde_json::Value::String(ct));
    }

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "data": {
                "url": url,
                "method": "PUT",
                "headers": headers,
                "expires_at": ticket.expires_at,
                "signature": ticket.signature
            },
            "error": serde_json::Value::Null
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct ListTicketsQuery {
    pub namespace: Option<String>,
    pub key: Option<String>,
    pub all: Option<bool>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

/// Administrative handler listing active or all capability tickets across the cluster with keyset pagination.
pub async fn list_tickets_handler(
    Extension(auth): Extension<AuthContext>,
    Query(query): Query<ListTicketsQuery>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.manage").await?;

    let ns = query.namespace.as_deref().unwrap_or("*");
    let key = query.key.as_deref();
    // Default to true so active, revoked, and recently expired tickets are all returned to the dashboard
    let include_expired = query.all.unwrap_or(true);
    let cursor = query.cursor.as_deref();
    let limit = query.limit;

    let (tickets, next_cursor) =
        MetadataStore::list_blob_tickets(ns, key, include_expired, cursor, limit)
            .await
            .map_err(|e| {
                AxiomError::new("TICKET_LIST_FAILED", &e, StatusCode::INTERNAL_SERVER_ERROR)
            })?;

    let formatted: Vec<_> = tickets
        .into_iter()
        .map(|t| {
            let url = format!(
                "/api/v1/blobs/objects/{}/{}?ticket_sig={}&ticket_exp={}",
                urlencoding::encode(&t.namespace),
                urlencoding::encode(&t.key),
                t.signature,
                t.expires_at
            );
            json!({
                "id": t.id,
                "namespace": t.namespace,
                "key": t.key,
                "operation": t.operation,
                "expires_at": t.expires_at,
                "signature": t.signature,
                "created_by": t.created_by,
                "created_at": t.created_at,
                "revoked": t.revoked,
                "url": url,
            })
        })
        .collect();

    Ok(Json(json!({
        "success": true,
        "data": {
            "items": formatted,
            "next_cursor": next_cursor
        },
        "error": serde_json::Value::Null
    })))
}

/// Handler listing capability tickets scoped to a specific namespace with keyset pagination.
pub async fn list_namespace_tickets_handler(
    Path(namespace): Path<String>,
    Query(query): Query<ListTicketsQuery>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    // Ticket URLs contain bearer secrets. Only callers that can write to the namespace
    // (or manage it) may list them; READ-only access must not reveal WRITE ticket links.
    PolicyEngine::evaluate_blob(&auth, &namespace, "*", "WRITE")?;

    let key = query.key.as_deref();
    let include_expired = query.all.unwrap_or(true);
    let cursor = query.cursor.as_deref();
    let limit = query.limit;

    let (tickets, next_cursor) =
        MetadataStore::list_blob_tickets(&namespace, key, include_expired, cursor, limit)
            .await
            .map_err(|e| {
                AxiomError::new("TICKET_LIST_FAILED", &e, StatusCode::INTERNAL_SERVER_ERROR)
            })?;

    let formatted: Vec<_> = tickets
        .into_iter()
        .map(|t| {
            let url = format!(
                "/api/v1/blobs/objects/{}/{}?ticket_sig={}&ticket_exp={}",
                urlencoding::encode(&t.namespace),
                urlencoding::encode(&t.key),
                t.signature,
                t.expires_at
            );
            json!({
                "id": t.id,
                "namespace": t.namespace,
                "key": t.key,
                "operation": t.operation,
                "expires_at": t.expires_at,
                "signature": t.signature,
                "created_by": t.created_by,
                "created_at": t.created_at,
                "revoked": t.revoked,
                "url": url,
            })
        })
        .collect();

    Ok(Json(json!({
        "success": true,
        "data": {
            "items": formatted,
            "next_cursor": next_cursor
        },
        "error": serde_json::Value::Null
    })))
}

/// Administrative handler revoking a capability ticket immediately.
pub async fn revoke_ticket_handler(
    Path(signature_or_id): Path<String>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.manage").await?;

    // Find the exact ticket signature before revoking in SQLite
    let ticket_sig = MetadataStore::find_blob_ticket_signature(&signature_or_id)
        .await
        .unwrap_or(None);

    let found = MetadataStore::revoke_blob_ticket(&signature_or_id)
        .await
        .map_err(|e| {
            AxiomError::new(
                "TICKET_REVOCATION_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    if !found {
        return Err(AxiomError::new(
            "NOT_FOUND",
            "Capability ticket not found or already revoked",
            StatusCode::NOT_FOUND,
        ));
    }

    // Write instant revocation key to CacheEngine L1 RAM for both ID and cryptographic signature
    let mut sigs_to_invalidate = vec![signature_or_id.clone()];
    if let Some(ref s) = ticket_sig {
        if s != &signature_or_id {
            sigs_to_invalidate.push(s.clone());
        }
    }
    for s in &sigs_to_invalidate {
        axiom_cache::CacheEngine::delete(&format!("ticket:valid:{}", s)).await;
        axiom_cache::CacheEngine::set(
            &format!("ticket:revoked:{}", s),
            bytes::Bytes::from_static(b"1"),
            86_400,
            axiom_cache::Durability::MemoryOnly,
        )
        .await;
    }

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let _ = MetadataStore::record_audit(
        actor,
        "blob.ticket_revoked",
        &signature_or_id,
        Some("Capability ticket revoked"),
    )
    .await;

    Ok(Json(json!({
        "success": true,
        "data": { "revoked": true },
        "error": serde_json::Value::Null
    })))
}

/// Administrative handler re-enabling a revoked capability ticket.
pub async fn enable_ticket_handler(
    Path(signature_or_id): Path<String>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.manage").await?;

    // Find the exact ticket signature before enabling in SQLite
    let ticket_sig = MetadataStore::find_blob_ticket_signature(&signature_or_id)
        .await
        .unwrap_or(None);

    let found = MetadataStore::enable_blob_ticket(&signature_or_id)
        .await
        .map_err(|e| {
            AxiomError::new(
                "TICKET_ENABLE_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    if !found {
        return Err(AxiomError::new(
            "NOT_FOUND",
            "Capability ticket not found or already active",
            StatusCode::NOT_FOUND,
        ));
    }

    // Clear revocation tombstone from CacheEngine L1 RAM for both ID and cryptographic signature
    let mut sigs_to_clear = vec![signature_or_id.clone()];
    if let Some(ref s) = ticket_sig {
        if s != &signature_or_id {
            sigs_to_clear.push(s.clone());
        }
    }
    for s in &sigs_to_clear {
        axiom_cache::CacheEngine::delete(&format!("ticket:revoked:{}", s)).await;
        axiom_cache::CacheEngine::delete(&format!("ticket:valid:{}", s)).await;
    }

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let _ = MetadataStore::record_audit(
        actor,
        "blob.ticket_enabled",
        &signature_or_id,
        Some("Capability ticket re-enabled"),
    )
    .await;

    Ok(Json(json!({
        "success": true,
        "data": { "revoked": false },
        "error": serde_json::Value::Null
    })))
}

/// Administrative handler permanently deleting a capability ticket.
pub async fn delete_ticket_handler(
    Path(signature_or_id): Path<String>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.manage").await?;

    // Find the exact ticket signature before deleting from SQLite
    let ticket_sig = MetadataStore::find_blob_ticket_signature(&signature_or_id)
        .await
        .unwrap_or(None);

    // Invalidate in CacheEngine L1 RAM for both ID and cryptographic signature
    let mut sigs_to_invalidate = vec![signature_or_id.clone()];
    if let Some(ref s) = ticket_sig {
        if s != &signature_or_id {
            sigs_to_invalidate.push(s.clone());
        }
    }
    for s in &sigs_to_invalidate {
        axiom_cache::CacheEngine::delete(&format!("ticket:valid:{}", s)).await;
        axiom_cache::CacheEngine::set(
            &format!("ticket:revoked:{}", s),
            bytes::Bytes::from_static(b"1"),
            86_400,
            axiom_cache::Durability::MemoryOnly,
        )
        .await;
    }

    let found = MetadataStore::delete_blob_ticket(&signature_or_id)
        .await
        .map_err(|e| {
            AxiomError::new(
                "TICKET_DELETE_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    if !found {
        return Err(AxiomError::new(
            "NOT_FOUND",
            "Capability ticket not found",
            StatusCode::NOT_FOUND,
        ));
    }

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let _ = MetadataStore::record_audit(
        actor,
        "blob.ticket_deleted",
        &signature_or_id,
        Some("Capability ticket deleted and revoked"),
    )
    .await;

    Ok(Json(json!({
        "success": true,
        "data": { "deleted": true },
        "error": serde_json::Value::Null
    })))
}

/// Scoped handler for revoking a capability ticket within a specific namespace via /tickets/:namespace/:signature/revoke.
pub async fn revoke_ticket_scoped_handler(
    Path((namespace, signature_or_id)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, "*", "WRITE")?;

    let ticket_sig = MetadataStore::find_blob_ticket_signature_scoped(&namespace, &signature_or_id)
        .await
        .unwrap_or(None);

    let found = MetadataStore::revoke_blob_ticket_scoped(&namespace, &signature_or_id)
        .await
        .map_err(|e| {
            AxiomError::new(
                "TICKET_REVOCATION_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    if !found {
        return Err(AxiomError::new(
            "NOT_FOUND",
            "Capability ticket not found or already revoked in this namespace",
            StatusCode::NOT_FOUND,
        ));
    }

    let mut sigs_to_invalidate = vec![signature_or_id.clone()];
    if let Some(ref s) = ticket_sig {
        if s != &signature_or_id {
            sigs_to_invalidate.push(s.clone());
        }
    }
    for s in &sigs_to_invalidate {
        axiom_cache::CacheEngine::delete(&format!("ticket:valid:{}", s)).await;
        axiom_cache::CacheEngine::set(
            &format!("ticket:revoked:{}", s),
            bytes::Bytes::from_static(b"1"),
            86_400,
            axiom_cache::Durability::MemoryOnly,
        )
        .await;
    }

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let _ = MetadataStore::record_audit(
        actor,
        "blob.ticket_revoked",
        &format!("{}/{}", namespace, signature_or_id),
        Some("Capability ticket revoked in namespace"),
    )
    .await;

    Ok(Json(json!({
        "success": true,
        "data": { "revoked": true, "namespace": namespace },
        "error": serde_json::Value::Null
    })))
}

/// Scoped handler for re-enabling a revoked capability ticket within a specific namespace via /tickets/:namespace/:signature/enable.
pub async fn enable_ticket_scoped_handler(
    Path((namespace, signature_or_id)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, "*", "WRITE")?;

    let ticket_sig = MetadataStore::find_blob_ticket_signature_scoped(&namespace, &signature_or_id)
        .await
        .unwrap_or(None);

    let found = MetadataStore::enable_blob_ticket_scoped(&namespace, &signature_or_id)
        .await
        .map_err(|e| {
            AxiomError::new(
                "TICKET_ENABLE_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    if !found {
        return Err(AxiomError::new(
            "NOT_FOUND",
            "Capability ticket not found or already active in this namespace",
            StatusCode::NOT_FOUND,
        ));
    }

    let mut sigs_to_clear = vec![signature_or_id.clone()];
    if let Some(ref s) = ticket_sig {
        if s != &signature_or_id {
            sigs_to_clear.push(s.clone());
        }
    }
    for s in &sigs_to_clear {
        axiom_cache::CacheEngine::delete(&format!("ticket:revoked:{}", s)).await;
        axiom_cache::CacheEngine::delete(&format!("ticket:valid:{}", s)).await;
    }

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let _ = MetadataStore::record_audit(
        actor,
        "blob.ticket_enabled",
        &format!("{}/{}", namespace, signature_or_id),
        Some("Capability ticket re-enabled in namespace"),
    )
    .await;

    Ok(Json(json!({
        "success": true,
        "data": { "revoked": false, "namespace": namespace },
        "error": serde_json::Value::Null
    })))
}

/// Scoped handler for permanently deleting a capability ticket within a specific namespace via DELETE /tickets/:namespace/:signature.
pub async fn delete_ticket_scoped_handler(
    Path((namespace, signature_or_id)): Path<(String, String)>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    PolicyEngine::evaluate_blob(&auth, &namespace, "*", "DELETE")?;

    let ticket_sig = MetadataStore::find_blob_ticket_signature_scoped(&namespace, &signature_or_id)
        .await
        .unwrap_or(None);

    let mut sigs_to_invalidate = vec![signature_or_id.clone()];
    if let Some(ref s) = ticket_sig {
        if s != &signature_or_id {
            sigs_to_invalidate.push(s.clone());
        }
    }
    for s in &sigs_to_invalidate {
        axiom_cache::CacheEngine::delete(&format!("ticket:valid:{}", s)).await;
        axiom_cache::CacheEngine::set(
            &format!("ticket:revoked:{}", s),
            bytes::Bytes::from_static(b"1"),
            86_400,
            axiom_cache::Durability::MemoryOnly,
        )
        .await;
    }

    let found = MetadataStore::delete_blob_ticket_scoped(&namespace, &signature_or_id)
        .await
        .map_err(|e| {
            AxiomError::new(
                "TICKET_DELETE_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    if !found {
        return Err(AxiomError::new(
            "NOT_FOUND",
            "Capability ticket not found in this namespace",
            StatusCode::NOT_FOUND,
        ));
    }

    let actor = if auth.is_session {
        "admin"
    } else {
        &auth.api_key_name
    };
    let _ = MetadataStore::record_audit(
        actor,
        "blob.ticket_deleted",
        &format!("{}/{}", namespace, signature_or_id),
        Some("Capability ticket deleted from namespace"),
    )
    .await;

    Ok(Json(json!({
        "success": true,
        "data": { "deleted": true, "namespace": namespace },
        "error": serde_json::Value::Null
    })))
}
