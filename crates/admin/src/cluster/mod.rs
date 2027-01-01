use axum::{extract::Path, http::StatusCode, response::IntoResponse, Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::store::MetadataStore;

use crate::permissions::check_permission;

static CLUSTER_ADMIN_CLIENT: once_cell::sync::Lazy<reqwest::Client> =
    once_cell::sync::Lazy::new(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .expect("Failed to initialize cluster admin HTTP client")
    });

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectPeerRequest {
    pub url: String,
    pub cluster_secret: String,
    pub moniker: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateMonikerRequest {
    pub moniker: String,
}

/// Returns the local cluster node identity, cluster secret, and connected peer counts.
pub async fn get_cluster_status(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "cluster.view").await?;

    let identity = MetadataStore::get_or_create_cluster_identity()
        .await
        .map_err(|e| AxiomError::new("CLUSTER_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;
    let (node_id, moniker, cluster_secret) = identity;

    let peers = MetadataStore::list_peers()
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;

    let total_peers = peers.len();
    let connected_peers = peers.iter().filter(|p| p.status == "connected").count();

    Ok(Json(json!({
        "success": true,
        "data": {
            "node_id": node_id,
            "moniker": moniker,
            "cluster_secret": cluster_secret,
            "total_peers": total_peers,
            "connected_peers": connected_peers
        },
        "error": Value::Null
    })))
}

/// Lists all known peers in the cluster mesh.
pub async fn list_cluster_peers(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "cluster.view").await?;

    let peers = MetadataStore::list_peers()
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;

    Ok(Json(json!({
        "success": true,
        "data": {
            "peers": peers
        },
        "error": Value::Null
    })))
}

/// Initiates an authenticated pairing handshake with a remote Axiom node.
pub async fn connect_cluster_peer(
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<ConnectPeerRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "cluster.connect").await?;

    let target_url = req.url.trim().trim_end_matches('/').to_string();
    if !target_url.starts_with("http://") && !target_url.starts_with("https://") {
        return Err(AxiomError::new(
            "INVALID_URL",
            "Peer URL must begin with http:// or https://",
            StatusCode::BAD_REQUEST,
        ));
    }

    let identity = MetadataStore::get_or_create_cluster_identity()
        .await
        .map_err(|e| AxiomError::new("CLUSTER_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;
    let (my_node_id, my_moniker, _my_secret) = identity;

    let config = axiom_core::ConfigManager::get();
    let my_advertise_url = format!(
        "http://{}:{}",
        if config.server.host == "0.0.0.0" {
            "127.0.0.1"
        } else {
            &config.server.host
        },
        config.server.port
    );

    let handshake_payload = json!({
        "node_id": my_node_id,
        "moniker": my_moniker,
        "advertise_url": my_advertise_url,
        "cluster_secret": req.cluster_secret,
    });

    let endpoint = format!("{}/internal/v1/cluster/handshake", target_url);
    let start = std::time::Instant::now();
    let resp = CLUSTER_ADMIN_CLIENT
        .post(&endpoint)
        .json(&handshake_payload)
        .send()
        .await
        .map_err(|e| {
            AxiomError::new(
                "HANDSHAKE_NETWORK_ERROR",
                &format!("Could not reach peer at {}: {}", endpoint, e),
                StatusCode::BAD_GATEWAY,
            )
        })?;

    let latency_ms = start.elapsed().as_millis() as i64;

    if !resp.status().is_success() {
        let err_text = resp
            .text()
            .await
            .unwrap_or_else(|_| "Peer rejected handshake".to_string());
        return Err(AxiomError::new(
            "HANDSHAKE_REJECTED",
            &format!("Peer rejected handshake: {}", err_text),
            StatusCode::UNAUTHORIZED,
        ));
    }

    let handshake_res: axiom_cluster::handlers::HandshakeResponse =
        resp.json().await.map_err(|e| {
            AxiomError::new(
                "INVALID_HANDSHAKE_RESPONSE",
                &format!("Malformed response from peer: {}", e),
                StatusCode::BAD_GATEWAY,
            )
        })?;

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let peer = axiom_metadata::models::PeerNodeRecord {
        node_id: handshake_res.node_id.clone(),
        moniker: req.moniker.unwrap_or(handshake_res.moniker),
        url: target_url,
        shared_secret_hash: blake3::hash(req.cluster_secret.as_bytes())
            .as_bytes()
            .to_vec(),
        status: "connected".to_string(),
        last_ping_ms: latency_ms,
        last_seen_at: now_unix,
        created_at: now_unix,
    };

    MetadataStore::upsert_peer(&peer)
        .await
        .map_err(|e| AxiomError::new("STORE_PEER_FAILED", &e, StatusCode::INTERNAL_SERVER_ERROR))?;

    Ok(Json(json!({
        "success": true,
        "data": peer,
        "error": Value::Null
    })))
}

/// Removes a registered peer from the cluster mesh.
pub async fn remove_cluster_peer(
    Extension(auth): Extension<AuthContext>,
    Path(node_id): Path<String>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "cluster.manage").await?;

    MetadataStore::remove_peer(&node_id)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;

    Ok(Json(json!({
        "success": true,
        "data": {
            "message": format!("Peer '{}' successfully removed", node_id)
        },
        "error": Value::Null
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePeerRequest {
    pub moniker: Option<String>,
    pub url: Option<String>,
    pub cluster_secret: Option<String>,
}

/// Updates configuration (moniker, advertise URL, shared secret) for an existing registered peer node.
pub async fn update_cluster_peer(
    Extension(auth): Extension<AuthContext>,
    Path(node_id): Path<String>,
    Json(req): Json<UpdatePeerRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "cluster.manage").await?;

    let mut peer = MetadataStore::get_peer(&node_id)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?
        .ok_or_else(|| {
            AxiomError::new(
                "PEER_NOT_FOUND",
                "Peer node not found",
                StatusCode::NOT_FOUND,
            )
        })?;

    if let Some(m) = req.moniker {
        let trimmed = m.trim();
        if !trimmed.is_empty() {
            peer.moniker = trimmed.to_string();
        }
    }

    if let Some(u) = req.url {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            peer.url = trimmed.trim_end_matches('/').to_string();
        }
    }

    if let Some(s) = req.cluster_secret {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            peer.shared_secret_hash = blake3::hash(trimmed.as_bytes()).as_bytes().to_vec();
        }
    }

    MetadataStore::upsert_peer(&peer)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;

    Ok(Json(json!({
        "success": true,
        "data": peer,
        "error": Value::Null
    })))
}

/// Dispatches an immediate signed ping heartbeat to verify peer liveness and refresh latency telemetry.
pub async fn ping_cluster_peer(
    Extension(auth): Extension<AuthContext>,
    Path(node_id): Path<String>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "cluster.view").await?;

    let mut peer = MetadataStore::get_peer(&node_id)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?
        .ok_or_else(|| {
            AxiomError::new(
                "PEER_NOT_FOUND",
                "Peer node not found",
                StatusCode::NOT_FOUND,
            )
        })?;

    let identity = MetadataStore::get_or_create_cluster_identity()
        .await
        .map_err(|e| AxiomError::new("CLUSTER_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;
    let (my_node_id, _moniker, cluster_secret) = identity;

    let target_url = format!(
        "{}/internal/v1/cluster/ping",
        peer.url.trim_end_matches('/')
    );
    let (node_header, ts_header, nonce_header, sig_header) =
        axiom_cluster::signing::sign_outbound_packet(&my_node_id, &cluster_secret, b"");

    let start = std::time::Instant::now();
    let res = CLUSTER_ADMIN_CLIENT
        .get(&target_url)
        .header("X-Axiom-Node-Id", node_header)
        .header("X-Axiom-Timestamp", ts_header.to_string())
        .header("X-Axiom-Nonce", nonce_header)
        .header("X-Axiom-Signature", sig_header)
        .send()
        .await;

    let latency_ms = start.elapsed().as_millis() as i64;
    let (new_status, new_latency) = match res {
        Ok(resp) if resp.status().is_success() => ("connected", latency_ms),
        _ => ("unreachable", latency_ms),
    };

    let _ = MetadataStore::update_peer_status(&node_id, new_status, new_latency).await;
    peer.status = new_status.to_string();
    peer.last_ping_ms = new_latency;
    peer.last_seen_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    Ok(Json(json!({
        "success": true,
        "data": peer,
        "error": Value::Null
    })))
}

/// Updates the local node moniker.
pub async fn update_cluster_moniker(
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<UpdateMonikerRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "cluster.manage").await?;

    let moniker = req.moniker.trim();
    if moniker.is_empty() {
        return Err(AxiomError::new(
            "INVALID_MONIKER",
            "Node moniker cannot be empty",
            StatusCode::BAD_REQUEST,
        ));
    }

    MetadataStore::set_cluster_moniker(moniker)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;

    let actor = if !auth.api_key_name.is_empty() {
        &auth.api_key_name
    } else {
        "admin"
    };
    let _ = MetadataStore::record_audit(actor, "cluster.moniker_update", moniker, None).await;

    Ok(Json(json!({
        "success": true,
        "data": {
            "moniker": moniker
        },
        "error": Value::Null
    })))
}
