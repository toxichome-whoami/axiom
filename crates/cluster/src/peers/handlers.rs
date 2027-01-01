/*
 * Peer ping and shared cluster header extraction.
 * Owned by: crates/cluster (peers)
 * Key deps: axum, crate::signing, axiom-metadata
 * Invariants: Incoming cluster requests must carry signed headers.
 */

use axum::{
    extract::Json,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::signing::verify_inbound_packet;
use axiom_metadata::MetadataStore;

/// Zero-copy borrowed extractor for internal cluster cryptographic headers.
#[derive(Debug)]
pub struct ClusterAuthHeaders<'a> {
    pub node_id: &'a str,
    pub timestamp: i64,
    pub nonce: &'a str,
    pub signature: &'a str,
}

impl<'a> ClusterAuthHeaders<'a> {
    pub fn extract(headers: &'a HeaderMap) -> Result<Self, (StatusCode, &'static str)> {
        let node_id = headers
            .get("X-Axiom-Node-Id")
            .and_then(|h| h.to_str().ok())
            .ok_or((StatusCode::BAD_REQUEST, "Missing X-Axiom-Node-Id header"))?;

        let timestamp: i64 = headers
            .get("X-Axiom-Timestamp")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse().ok())
            .ok_or((
                StatusCode::BAD_REQUEST,
                "Missing or invalid X-Axiom-Timestamp header",
            ))?;

        let nonce = headers
            .get("X-Axiom-Nonce")
            .and_then(|h| h.to_str().ok())
            .ok_or((StatusCode::BAD_REQUEST, "Missing X-Axiom-Nonce header"))?;

        let signature = headers
            .get("X-Axiom-Signature")
            .and_then(|h| h.to_str().ok())
            .ok_or((StatusCode::BAD_REQUEST, "Missing X-Axiom-Signature header"))?;

        Ok(Self {
            node_id,
            timestamp,
            nonce,
            signature,
        })
    }
}

/// Heartbeat ping endpoint: verifies signature and confirms peer liveness.
pub async fn handle_ping(headers: HeaderMap) -> impl IntoResponse {
    let identity = match MetadataStore::get_or_create_cluster_identity().await {
        Ok(id) => id,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e })),
            );
        }
    };
    let (my_node_id, _moniker, cluster_secret) = identity;

    let auth = match ClusterAuthHeaders::extract(&headers) {
        Ok(a) => a,
        Err((status, msg)) => {
            return (status, Json(serde_json::json!({ "error": msg })));
        }
    };

    if let Err(err) = verify_inbound_packet(
        auth.node_id,
        &cluster_secret,
        auth.timestamp,
        auth.nonce,
        b"",
        auth.signature,
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": err.to_string() })),
        );
    }

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ok",
            "node_id": my_node_id,
            "timestamp": now_unix
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn test_cluster_auth_headers_extraction_success() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Axiom-Node-Id", HeaderValue::from_static("node_1"));
        headers.insert("X-Axiom-Timestamp", HeaderValue::from_static("1700000000"));
        headers.insert("X-Axiom-Nonce", HeaderValue::from_static("nonce_xyz"));
        headers.insert("X-Axiom-Signature", HeaderValue::from_static("sig_123"));

        let auth = ClusterAuthHeaders::extract(&headers).expect("should extract valid headers");
        assert_eq!(auth.node_id, "node_1");
        assert_eq!(auth.timestamp, 1700000000);
        assert_eq!(auth.nonce, "nonce_xyz");
        assert_eq!(auth.signature, "sig_123");
    }

    #[test]
    fn test_cluster_auth_headers_missing_rejection() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Axiom-Node-Id", HeaderValue::from_static("node_1"));
        // Missing timestamp, nonce, signature

        let err = ClusterAuthHeaders::extract(&headers).unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.contains("Timestamp"));
    }
}
