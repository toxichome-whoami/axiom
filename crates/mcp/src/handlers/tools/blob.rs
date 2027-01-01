/*
 * MCP native blob storage tool implementations.
 * Owned by: crates/mcp
 */

use super::*;

// â”€â”€â”€ Native Blob Storage MCP Tool Implementations â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Discovers all blob storage namespaces authorized for the caller under active RBAC.
/// CONTRACT:
///  - Precondition: Caller authenticated with valid `AuthContext`.
///  - Postcondition: Returns JSON array of authorized namespace names.
///  - Invariants: Namespaces filtered by `PolicyEngine::filter_blob_namespaces`.
///  - Idempotent: Yes.
pub(crate) async fn exec_list_blob_namespaces(auth: &AuthContext) -> Result<Value, String> {
    let engine = axiom_blob::get_blob_engine().map_err(|e| e.to_string())?;
    let all_namespaces = tokio::task::spawn_blocking(move || engine.list_namespaces())
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| e.to_string())?;
    let authorized = PolicyEngine::filter_blob_namespaces(auth, &all_namespaces);

    Ok(json!({
        "namespaces": authorized
    }))
}

/// Lists objects and folders in a blob namespace matching an optional prefix and cursor.
/// CONTRACT:
///  - Precondition: `namespace` must be provided and caller must hold `READ` permissions.
///  - Postcondition: Returns paginated `ListResult` containing metadata items and next cursor.
///  - Invariants: Validates `PolicyEngine::evaluate_blob` for namespace and prefix pattern.
///  - Idempotent: Yes.
pub(crate) async fn exec_list_blobs(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let ns = args
        .get("namespace")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'namespace'".to_string())?;
    let prefix = args.get("prefix").and_then(|v| v.as_str());
    let cursor = args.get("cursor").and_then(|v| v.as_str());
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(50)
        .min(500) as usize;

    // Check READ permissions on the namespace / prefix pattern
    let check_key = prefix.unwrap_or("*");
    PolicyEngine::evaluate_blob(auth, ns, check_key, "READ").map_err(|e| e.to_string())?;

    let engine = axiom_blob::get_blob_engine().map_err(|e| e.to_string())?;
    let ns_owned = ns.to_string();
    let prefix_owned = prefix.map(|s| s.to_string());
    let cursor_owned = cursor.map(|s| s.to_string());
    let list_res = tokio::task::spawn_blocking(move || {
        engine.list(
            &ns_owned,
            prefix_owned.as_deref(),
            cursor_owned.as_deref(),
            limit,
        )
    })
    .await
    .map_err(|e| format!("Task join error: {}", e))?
    .map_err(|e| e.to_string())?;

    Ok(json!({
        "namespace": ns,
        "items": list_res.items,
        "next_cursor": list_res.next_cursor
    }))
}

/// Retrieves metadata and storage tier details for an object key without downloading payload.
/// CONTRACT:
///  - Precondition: `namespace` and `key` required; caller authorized for `READ`.
///  - Postcondition: Returns `BlobMetadata` JSON including size, hash, and tier.
///  - Invariants: Zero disk/LSM body I/O; reads index metadata only.
///  - Idempotent: Yes.
pub(crate) async fn exec_get_blob_metadata(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let ns = args
        .get("namespace")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'namespace'".to_string())?;
    let key = args
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'key'".to_string())?;

    PolicyEngine::evaluate_blob(auth, ns, key, "READ").map_err(|e| e.to_string())?;

    let engine = axiom_blob::get_blob_engine().map_err(|e| e.to_string())?;
    let ns_owned = ns.to_string();
    let key_owned = key.to_string();
    let meta = tokio::task::spawn_blocking(move || engine.head(&ns_owned, &key_owned))
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "namespace": ns,
        "key": key,
        "size": meta.size,
        "content_type": meta.content_type,
        "hash": meta.hash,
        "created_at": meta.created_at,
        "inline": meta.inline,
        "expires_at": meta.expires_at,
        "storage_tier": if meta.inline { "LSM Inline" } else { "Disk Shard" }
    }))
}

/// Reads object payload into the agent context with safety size capping and encoding fallback.
/// CONTRACT:
///  - Precondition: `namespace` and `key` required; caller authorized for `READ`.
///  - Postcondition: Returns content encoded as UTF-8 string or Base64 string.
///  - Invariants: Rejects files > `max_bytes` (default 5MB, cap 20MB) to protect LLM context windows.
///  - Idempotent: Yes.
pub(crate) async fn exec_read_blob(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let ns = args
        .get("namespace")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'namespace'".to_string())?;
    let key = args
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'key'".to_string())?;
    let encoding = args
        .get("encoding")
        .and_then(|v| v.as_str())
        .unwrap_or("utf8")
        .to_lowercase();
    let max_bytes = match args.get("max_bytes").and_then(|v| v.as_u64()) {
        Some(mb) if mb > 20 * 1024 * 1024 => {
            return Err("Safety guardrail: requested max_bytes exceeds 20MB limit. Use 'axiom_create_download_ticket' for larger objects.".to_string());
        }
        Some(mb) => mb,
        None => 256 * 1024,
    };

    PolicyEngine::evaluate_blob(auth, ns, key, "READ").map_err(|e| e.to_string())?;

    let engine = axiom_blob::get_blob_engine().map_err(|e| e.to_string())?;
    let ns_owned = ns.to_string();
    let key_owned = key.to_string();
    let engine_head = engine.clone();
    let meta = tokio::task::spawn_blocking(move || engine_head.head(&ns_owned, &key_owned))
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| e.to_string())?;

    // Safety guardrail: prevent multi-GB disk files from exhausting LLM context buffers or agent RAM
    if meta.size > max_bytes {
        return Err(format!(
            "Safety guardrail: Object size ({} bytes) exceeds max_bytes limit ({} bytes). Use 'axiom_create_download_ticket' to generate a download URL instead.",
            meta.size, max_bytes
        ));
    }

    let (_, bytes) = engine.get_bytes(ns, key).await.map_err(|e| e.to_string())?;

    let (data_str, actual_encoding) = if encoding == "base64" {
        (BASE64_STANDARD.encode(&bytes), "base64")
    } else {
        match String::from_utf8(bytes) {
            Ok(s) => (s, "utf8"),
            Err(e) => {
                // WHY: When binary data (images, PDFs) is requested with utf8, fallback to base64
                // rather than corrupting byte sequences or erroring out.
                (BASE64_STANDARD.encode(e.as_bytes()), "base64")
            }
        }
    };

    Ok(json!({
        "namespace": ns,
        "key": key,
        "size": meta.size,
        "content_type": meta.content_type,
        "encoding": actual_encoding,
        "data": data_str
    }))
}

/// Stores or overwrites a blob object using UTF-8 text or Base64 payload.
/// CONTRACT:
///  - Precondition: `namespace`, `key`, and `content` required; caller authorized for `WRITE`.
///  - Postcondition: Writes payload to storage and commits BLAKE3 content-addressed metadata.
///  - Invariants: Small files (<=64KB) inlined into LSM; larger files written to chunked shards.
///  - Idempotent: Yes on identical content.
pub(crate) async fn exec_write_blob(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let ns = args
        .get("namespace")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'namespace'".to_string())?;
    let key = args
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'key'".to_string())?;
    let content = args
        .get("content")
        .or_else(|| args.get("data"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'content'".to_string())?;
    let encoding = args
        .get("encoding")
        .and_then(|v| v.as_str())
        .unwrap_or("utf8")
        .to_lowercase();
    let content_type = args.get("content_type").and_then(|v| v.as_str());
    let ttl_seconds = args.get("ttl_seconds").and_then(|v| v.as_u64());

    PolicyEngine::evaluate_blob(auth, ns, key, "WRITE").map_err(|e| e.to_string())?;

    let decoded_storage;
    let slice_to_write = if encoding == "base64" {
        decoded_storage = BASE64_STANDARD
            .decode(content.trim())
            .map_err(|e| format!("Invalid base64 payload: {}", e))?;
        decoded_storage.as_slice()
    } else {
        content.as_bytes()
    };

    let engine = axiom_blob::get_blob_engine().map_err(|e| e.to_string())?;
    let meta = engine
        .put_with_options(ns, key, content_type, slice_to_write, ttl_seconds, None)
        .await
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "success": true,
        "namespace": ns,
        "key": key,
        "size": meta.size,
        "hash": meta.hash,
        "inline": meta.inline
    }))
}

/// Deletes an object key from the specified namespace.
/// CONTRACT:
///  - Precondition: `namespace` and `key` required; caller authorized for `DELETE`.
///  - Postcondition: Decrements content refcount and removes key from namespace index.
///  - Invariants: Physical disk shard unlinked if refcount hits zero.
///  - Idempotent: Yes (returns deleted=false if key was not present).
pub(crate) async fn exec_delete_blob(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let ns = args
        .get("namespace")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'namespace'".to_string())?;
    let key = args
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'key'".to_string())?;

    PolicyEngine::evaluate_blob(auth, ns, key, "DELETE").map_err(|e| e.to_string())?;

    let engine = axiom_blob::get_blob_engine().map_err(|e| e.to_string())?;
    let deleted = engine.delete(ns, key).await.map_err(|e| e.to_string())?;

    Ok(json!({
        "success": true,
        "deleted": deleted
    }))
}

/// Generates a time-bounded cryptographic pre-signed capability download ticket URL.
/// CONTRACT:
///  - Precondition: `namespace` and `key` required; caller authorized for specified operation.
///  - Postcondition: Returns signed ticket parameters and relative gateway download URL.
///  - Invariants: Zero server-side session state; verified via BLAKE3-keyed MAC on redemption.
///  - Idempotent: Yes.
pub(crate) async fn exec_create_download_ticket(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let ns = args
        .get("namespace")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'namespace'".to_string())?;
    let key = args
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'key'".to_string())?;
    let operation = args
        .get("operation")
        .and_then(|v| v.as_str())
        .unwrap_or("READ")
        .to_uppercase();
    let ttl_seconds = args
        .get("ttl_seconds")
        .and_then(|v| v.as_u64())
        .unwrap_or(3600)
        .min(86400);

    PolicyEngine::evaluate_blob(auth, ns, key, &operation).map_err(|e| e.to_string())?;

    let secret = axiom_blob::tickets::get_ticket_secret();

    let ticket = axiom_blob::generate_ticket(secret, ns, key, &operation, ttl_seconds);
    let url = format!(
        "/api/v1/blobs/{}/{}?ticket_sig={}&ticket_exp={}",
        ns, key, ticket.signature, ticket.expires_at
    );

    Ok(json!({
        "success": true,
        "namespace": ns,
        "key": key,
        "operation": operation,
        "expires_at": ticket.expires_at,
        "signature": ticket.signature,
        "download_url": url
    }))
}
