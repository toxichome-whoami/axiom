/*
 * Mutual cluster peer handshake handler.
 * Owned by: crates/cluster (handshake)
 * Key deps: axum, serde, axiom-metadata, crate::signing
 * Invariants: Shared cluster secret verified in constant time; peer is registered symmetrically.
 */

use axum::{
    extract::Json,
    http::StatusCode,
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::signing::constant_time_str_eq;
use axiom_metadata::{models::*, MetadataStore};

#[derive(Debug, Deserialize, Serialize)]
pub struct HandshakeRequest {
    pub node_id: String,
    pub moniker: String,
    pub advertise_url: String,
    pub cluster_secret: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub node_id: String,
    pub moniker: String,
    pub status: String,
}

/// Mutual peer pairing endpoint: validates shared cluster secret and symmetrically registers peer.
pub async fn handle_handshake(Json(req): Json<HandshakeRequest>) -> impl IntoResponse {
    let identity = match MetadataStore::get_or_create_cluster_identity().await {
        Ok(id) => id,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("Cluster identity error: {}", e) })),
            );
        }
    };
    let (my_node_id, my_moniker, my_secret) = identity;

    // Verify provided cluster secret in constant time
    if !constant_time_str_eq(&req.cluster_secret, &my_secret) {
        tracing::warn!(
            "Cluster handshake rejected: invalid secret from node '{}' ({})",
            req.node_id,
            req.advertise_url
        );
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "Invalid cluster secret" })),
        );
    }

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let peer = PeerNodeRecord {
        node_id: req.node_id.clone(),
        moniker: req.moniker.clone(),
        url: req.advertise_url.clone(),
        shared_secret_hash: blake3::hash(my_secret.as_bytes()).as_bytes().to_vec(),
        status: "connected".to_string(),
        last_ping_ms: 0,
        last_seen_at: now_unix,
        created_at: now_unix,
    };

    if let Err(e) = MetadataStore::upsert_peer(&peer).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to register peer: {}", e) })),
        );
    }

    tracing::info!(
        "Cluster peer registered successfully: '{}' ({})",
        peer.moniker,
        peer.node_id
    );

    (
        StatusCode::OK,
        Json(serde_json::json!(HandshakeResponse {
            node_id: my_node_id,
            moniker: my_moniker,
            status: "connected".to_string(),
        })),
    )
}
