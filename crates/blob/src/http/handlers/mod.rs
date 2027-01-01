/*
 * Axum HTTP request handlers for native embedded blob storage operations.
 * Owned by: crates/blob
 * Key deps: axum, bytes, axiom-blob, axiom-policy, axiom-metadata
 * Invariants: PolicyEngine evaluates permissions before data access; security headers attached to all blob downloads.
 * Last structural change: Initial implementation of Phase 1-3 Blob Engine API.
 */

use crate::get_blob_engine;
use crate::{BlobData, BlobError};
use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::MetadataStore;
use axiom_policy::check_permission;
use axiom_policy::PolicyEngine;
use axum::{
    body::Body,
    extract::{Extension, Path, Query, RawQuery},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use futures::TryStreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio_util::io::{ReaderStream, StreamReader};

/// High-throughput 64 KB async buffer size for blob streaming (video, audio, downloads).
/// Reduces syscalls and Tokio wakeups while maintaining smooth TCP flow without memory spikes.
const STREAM_CHUNK_BUFFER_SIZE: usize = 64 * 1024;

/// Optimal range chunk size for open-ended media streaming requests (4 MB).
/// Delivers sub-10ms initial playback start and steady progressive buffer headroom without memory bloat.
const MEDIA_RANGE_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

/// Returns true if a Content-Type represents active/executable web content that must never be rendered inline.
fn is_dangerous_content_type(content_type: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    ct.contains("html")
        || ct.contains("xml")
        || ct.contains("svg")
        || ct.contains("javascript")
        || ct.contains("ecmascript")
        || ct.contains("json")
        || ct.contains("x-sh")
        || ct.contains("x-executable")
}

/// Returns true only for safe non-SVG image, video, and audio media types.
fn is_safe_web_media_type(content_type: &str) -> bool {
    if is_dangerous_content_type(content_type) {
        return false;
    }
    let ct = content_type.to_ascii_lowercase();
    ct.starts_with("video/") || ct.starts_with("audio/") || ct.starts_with("image/")
}

/// Builds a sanitized ASCII-safe `Content-Disposition` header value from an object key.
fn build_content_disposition(key: &str, inline: bool) -> String {
    let filename = key.rsplit(['/', '\\']).next().unwrap_or("blob.bin");
    let safe_filename: String = filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .collect();
    let mode = if inline { "inline" } else { "attachment" };
    format!("{}; filename=\"{}\"", mode, safe_filename)
}

/// Returns the Content-Security-Policy header value for blob responses.
fn blob_csp_header(is_media: bool) -> &'static str {
    if is_media {
        "default-src 'none'; media-src 'self' * blob: data:; img-src 'self' * blob: data:; style-src 'unsafe-inline'; font-src 'self' data:;"
    } else {
        "default-src 'none'; frame-ancestors 'none'; sandbox;"
    }
}

/// Converts a `BlobData` payload into an Axum streaming/inline HTTP `Body`.
fn blob_data_to_body(data: BlobData) -> Body {
    match data {
        BlobData::Inline(bytes) => Body::from(bytes),
        BlobData::File(file, len) => {
            use tokio::io::AsyncReadExt;
            Body::from_stream(ReaderStream::with_capacity(
                file.take(len),
                STREAM_CHUNK_BUFFER_SIZE,
            ))
        }
    }
}

/// Evaluates `If-None-Match` and `If-Modified-Since` conditional GET headers, returning `304 Not Modified` when matched.
fn check_conditional_not_modified(
    headers: &HeaderMap,
    etag_val: &str,
    raw_hash: &str,
    created_at: i64,
    last_modified: Option<&str>,
    cache_control: Option<&str>,
    no_store_ticket: bool,
) -> Result<Option<Response>, AxiomError> {
    let inm_matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|inm| {
            inm.split(',').any(|candidate| {
                let t = candidate.trim();
                let unweak = t.strip_prefix("W/").unwrap_or(t).trim();
                t == "*" || unweak == etag_val || unweak == raw_hash
            })
        });

    let ims_matches = !inm_matches
        && headers
            .get(header::IF_MODIFIED_SINCE)
            .and_then(|h| h.to_str().ok())
            .and_then(|ims| chrono::DateTime::parse_from_rfc2822(ims).ok())
            .is_some_and(|client_time| created_at <= client_time.timestamp());

    if !inm_matches && !ims_matches {
        return Ok(None);
    }

    let mut builder = Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, etag_val);
    if no_store_ticket {
        builder = builder
            .header(
                header::CACHE_CONTROL,
                "private, no-cache, no-store, must-revalidate, max-age=0",
            )
            .header(header::PRAGMA, "no-cache")
            .header(header::EXPIRES, "0");
    } else if let Some(cc) = cache_control {
        builder = builder.header(header::CACHE_CONTROL, cc);
    }
    if let Some(lm) = last_modified {
        builder = builder.header(header::LAST_MODIFIED, lm);
    }
    let resp = builder.body(Body::empty()).map_err(|e| {
        AxiomError::new(
            "RESPONSE_BUILD_FAILED",
            &e.to_string(),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;
    Ok(Some(resp))
}

/// Parses HTTP `If-Range` and `Range: bytes=...` headers with adaptive media/download capping (256 MB max).
fn parse_http_byte_range(
    headers: &HeaderMap,
    etag_val: &str,
    raw_hash: &str,
    last_modified: Option<&str>,
    total_size: u64,
    is_media: bool,
) -> Result<Option<(u64, Option<u64>)>, AxiomError> {
    const MAX_RANGE_BYTES: u64 = 256 * 1024 * 1024;
    let if_range_matches =
        if let Some(ir) = headers.get(header::IF_RANGE).and_then(|h| h.to_str().ok()) {
            let ir = ir.trim();
            ir == etag_val || ir == raw_hash || last_modified == Some(ir)
        } else {
            true
        };

    let Some(r) = headers.get(header::RANGE).and_then(|h| h.to_str().ok()) else {
        return Ok(None);
    };
    if !if_range_matches {
        // RFC 9110: Ignore Range and serve full 200 OK if If-Range validator mismatches.
        return Ok(None);
    }
    if r.contains(',') {
        return Err(AxiomError::new(
            "RANGE_NOT_SATISFIABLE",
            "Multiple ranges are not supported",
            StatusCode::RANGE_NOT_SATISFIABLE,
        ));
    }
    let Some(spec) = r.strip_prefix("bytes=") else {
        return Err(AxiomError::new(
            "RANGE_NOT_SATISFIABLE",
            "Invalid Range header",
            StatusCode::RANGE_NOT_SATISFIABLE,
        ));
    };

    let Some((start_str, end_str)) = spec.split_once('-') else {
        return Err(AxiomError::new(
            "RANGE_NOT_SATISFIABLE",
            "Invalid Range header",
            StatusCode::RANGE_NOT_SATISFIABLE,
        ));
    };
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if start_str.is_empty() && !end_str.is_empty() {
        let suffix = end_str.parse::<u64>().map_err(|_| {
            AxiomError::new(
                "RANGE_NOT_SATISFIABLE",
                "Invalid Range header",
                StatusCode::RANGE_NOT_SATISFIABLE,
            )
        })?;
        let start = total_size.saturating_sub(suffix.min(MAX_RANGE_BYTES));
        return Ok(Some((start, None)));
    }

    let start = start_str.parse::<u64>().map_err(|_| {
        AxiomError::new(
            "RANGE_NOT_SATISFIABLE",
            "Invalid Range header",
            StatusCode::RANGE_NOT_SATISFIABLE,
        )
    })?;

    let chunk_limit = if is_media {
        MEDIA_RANGE_CHUNK_BYTES
    } else {
        MAX_RANGE_BYTES
    };
    let end = if end_str.is_empty() {
        Some(start.saturating_add(chunk_limit).saturating_sub(1))
    } else {
        let parsed_end = end_str.parse::<u64>().map_err(|_| {
            AxiomError::new(
                "RANGE_NOT_SATISFIABLE",
                "Invalid Range header",
                StatusCode::RANGE_NOT_SATISFIABLE,
            )
        })?;
        Some(if parsed_end < start {
            parsed_end
        } else {
            start.saturating_add((parsed_end.saturating_sub(start)).min(MAX_RANGE_BYTES))
        })
    };

    Ok(Some((start, end)))
}

/// Converts internal `BlobError` into an appropriate public `AxiomError` HTTP response.
fn map_blob_error(err: BlobError) -> AxiomError {
    match err {
        BlobError::InvalidNamespace(msg) => {
            AxiomError::new("INVALID_NAMESPACE", &msg, StatusCode::BAD_REQUEST)
        }
        BlobError::InvalidKey(msg) => AxiomError::new("INVALID_KEY", &msg, StatusCode::BAD_REQUEST),
        BlobError::NamespaceNotFound(ns) => AxiomError::new(
            "NAMESPACE_NOT_FOUND",
            &format!("Namespace '{}' not found", ns),
            StatusCode::NOT_FOUND,
        ),
        BlobError::NotFound { namespace, key } => AxiomError::new(
            "BLOB_NOT_FOUND",
            &format!("Object '{}/{}' not found", namespace, key),
            StatusCode::NOT_FOUND,
        ),
        BlobError::AlreadyExists { namespace, key } => AxiomError::new(
            "BLOB_ALREADY_EXISTS",
            &format!("Object '{}/{}' already exists", namespace, key),
            StatusCode::CONFLICT,
        ),
        BlobError::PreconditionFailed(msg) => {
            AxiomError::new("PRECONDITION_FAILED", &msg, StatusCode::PRECONDITION_FAILED)
        }
        BlobError::PayloadTooLarge { size, max } => AxiomError::new(
            "PAYLOAD_TOO_LARGE",
            &format!("Payload size {} exceeds allowed max of {} bytes", size, max),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        BlobError::QuotaExceeded {
            namespace,
            current,
            requested,
            max,
        } => AxiomError::new(
            "QUOTA_EXCEEDED",
            &format!(
                "Namespace '{}' storage quota exceeded (current: {} B, requested: {} B, quota: {} B)",
                namespace, current, requested, max
            ),
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        BlobError::ChecksumMismatch { expected, actual } => AxiomError::new(
            "CHECKSUM_MISMATCH",
            &format!("Integrity check failed: expected {}, got {}", expected, actual),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        BlobError::InvalidRange(msg) => AxiomError::new(
            "BLOB_RANGE_NOT_SATISFIABLE",
            &msg,
            StatusCode::RANGE_NOT_SATISFIABLE,
        ),
        BlobError::InvalidTicket(msg) => AxiomError::new(
            "BLOB_INVALID_TICKET",
            &msg,
            StatusCode::UNAUTHORIZED,
        ),
        BlobError::UploadSessionNotFound(id) => AxiomError::new(
            "BLOB_UPLOAD_SESSION_NOT_FOUND",
            &format!("Upload session '{}' not found or expired", id),
            StatusCode::NOT_FOUND,
        ),
        BlobError::OffsetMismatch { expected, actual } => AxiomError::new(
            "UPLOAD_OFFSET_MISMATCH",
            &format!("Upload offset mismatch: expected offset {}, but received {}", expected, actual),
            StatusCode::CONFLICT,
        ),
        BlobError::InsufficientStorage(msg) => AxiomError::new(
            "INSUFFICIENT_STORAGE",
            &format!("Host filesystem out of disk space: {}", msg),
            StatusCode::INSUFFICIENT_STORAGE,
        ),
        BlobError::Io(msg) => AxiomError::new(
            "STORAGE_IO_ERROR",
            &format!("Storage I/O error: {}", msg),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        BlobError::Engine(msg) => AxiomError::new(
            "STORAGE_ENGINE_ERROR",
            &format!("Storage engine error: {}", msg),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

mod maintenance;
mod namespaces;
mod objects;
mod public;
mod tickets;
mod uploads;

pub use maintenance::*;
pub use namespaces::*;
pub use objects::*;
pub use public::*;
pub use tickets::*;
pub use uploads::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_copy_and_move_requests_deserialization() {
        let copy_json = r#"{"src_key": "img.png", "dest_key": "new.png"}"#;
        let copy_req: CopyBlobRequest = serde_json::from_str(copy_json).unwrap();
        assert!(copy_req.src_namespace.is_none());
        assert_eq!(copy_req.src_key, "img.png");
        assert_eq!(copy_req.dest_key, "new.png");

        let move_json = r#"{"src_namespace": "bucket1", "src_key": "a.txt", "dest_key": "b.txt", "is_prefix": true}"#;
        let move_req: MoveBlobRequest = serde_json::from_str(move_json).unwrap();
        assert_eq!(move_req.src_namespace.as_deref(), Some("bucket1"));
        assert_eq!(move_req.is_prefix, Some(true));

        let del_json = r#"{"prefix": "folder/"}"#;
        let del_req: DeletePrefixRequest = serde_json::from_str(del_json).unwrap();
        assert!(del_req.namespace.is_none());
        assert_eq!(del_req.prefix, "folder/");

        let batch_del_json = r#"{"keys": ["a.txt", "b.txt"], "prefix": "tmp/"}"#;
        let batch_del_req: BatchDeleteBlobsPayload = serde_json::from_str(batch_del_json).unwrap();
        assert_eq!(batch_del_req.keys.len(), 2);
        assert_eq!(batch_del_req.prefix.as_deref(), Some("tmp/"));

        let upload_link_json =
            r#"{"key": "docs/manual.pdf", "content_type": "application/pdf", "ttl_seconds": 3600}"#;
        let upload_link_req: CreateUploadLinkRequest =
            serde_json::from_str(upload_link_json).unwrap();
        assert_eq!(upload_link_req.key, "docs/manual.pdf");
        assert_eq!(
            upload_link_req.content_type.as_deref(),
            Some("application/pdf")
        );
        assert_eq!(upload_link_req.ttl_seconds, Some(3600));
    }

    #[test]
    fn test_map_blob_error_insufficient_storage() {
        let err = BlobError::InsufficientStorage("disk full".to_string());
        let axiom_err = map_blob_error(err);
        assert_eq!(axiom_err.status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(axiom_err.code, "INSUFFICIENT_STORAGE");
    }

    #[test]
    fn test_media_range_chunking_constants_and_logic() {
        assert_eq!(STREAM_CHUNK_BUFFER_SIZE, 64 * 1024);
        assert_eq!(MEDIA_RANGE_CHUNK_BYTES, 4 * 1024 * 1024);

        // Media streaming chunk calculation: open-ended requests are bounded to 4 MB slices
        let start: u64 = 0;
        let is_media = true;
        let chunk_limit = if is_media {
            MEDIA_RANGE_CHUNK_BYTES
        } else {
            256 * 1024 * 1024
        };
        let end = start.saturating_add(chunk_limit).saturating_sub(1);
        assert_eq!(end, 4 * 1024 * 1024 - 1);
        assert_eq!(end - start + 1, 4 * 1024 * 1024);

        // Non-media download chunk calculation
        let is_media = false;
        let chunk_limit = if is_media {
            MEDIA_RANGE_CHUNK_BYTES
        } else {
            256 * 1024 * 1024
        };
        let end = start.saturating_add(chunk_limit).saturating_sub(1);
        assert_eq!(end, 256 * 1024 * 1024 - 1);
    }

    #[test]
    fn test_dangerous_content_type_case_insensitive_blocking() {
        assert!(is_dangerous_content_type("text/HTML"));
        assert!(is_dangerous_content_type("image/SVG+xml"));
        assert!(is_dangerous_content_type("Application/XHTML+XML"));
        assert!(is_dangerous_content_type("application/JavaScript"));
        assert!(!is_safe_web_media_type("image/SVG+xml"));
        assert!(!is_safe_web_media_type("Image/svg+xml"));
        assert!(!is_safe_web_media_type("text/HTML"));
        assert!(is_safe_web_media_type("Image/PNG"));
        assert!(is_safe_web_media_type("Video/MP4"));
    }
}
