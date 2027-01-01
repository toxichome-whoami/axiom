/*
 * Inbound cluster event receiver with in-memory deduplication.
 * Owned by: crates/cluster (events)
 * Key deps: axum, bytes, serde, axiom-security, axiom-metadata, crate::signing
 * Invariants: Event signatures verified before deduplication or application; events persisted asynchronously.
 */

use axum::{
    extract::Json,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::peers::handlers::ClusterAuthHeaders;
use crate::signing::verify_inbound_packet;
use axiom_metadata::MetadataStore;
use axiom_security::BanList;

#[derive(Debug, Deserialize, Serialize)]
pub struct ClusterEventPacket {
    pub event_id: String,
    pub event_type: String,
    pub payload: serde_json::Value,
    pub origin_node_id: String,
    pub timestamp: i64,
}

// ─── Fast In-Memory Deduplication & Auth Extraction ────────────────────────

static SEEN_CLUSTER_EVENTS: once_cell::sync::Lazy<dashmap::DashMap<String, i64>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);
static LAST_EVENT_PRUNE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

fn prune_cluster_events_if_due(now_unix: i64) {
    if SEEN_CLUSTER_EVENTS.len() > 2000 {
        use std::sync::atomic::Ordering;
        let last = LAST_EVENT_PRUNE.load(Ordering::Relaxed);
        if now_unix - last >= 10
            && LAST_EVENT_PRUNE
                .compare_exchange(last, now_unix, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            SEEN_CLUSTER_EVENTS.retain(|_, &mut exp| exp > now_unix);
        }
    }
}

/// Evicts expired cluster event deduplication entries (invoked by background maintenance sweep).
pub fn prune_cluster_events_now() {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    LAST_EVENT_PRUNE.store(now_unix, std::sync::atomic::Ordering::Relaxed);
    SEEN_CLUSTER_EVENTS.retain(|_, &mut exp| exp > now_unix);
}

/// Marks an outbound or processed event as seen in the in-memory deduplication registry.
pub fn mark_cluster_event_seen(event_id: &str, now_unix: i64) {
    prune_cluster_events_if_due(now_unix);
    SEEN_CLUSTER_EVENTS.insert(event_id.to_string(), now_unix + 600);
}

/// Checks whether an event ID was previously processed; if not, registers it atomically in memory.
fn check_and_mark_cluster_event(event_id: &str, now_unix: i64) -> bool {
    prune_cluster_events_if_due(now_unix);
    match SEEN_CLUSTER_EVENTS.entry(event_id.to_string()) {
        dashmap::mapref::entry::Entry::Occupied(mut occ) => {
            if *occ.get() > now_unix {
                true
            } else {
                *occ.get_mut() = now_unix + 600;
                false
            }
        }
        dashmap::mapref::entry::Entry::Vacant(vac) => {
            vac.insert(now_unix + 600);
            false
        }
    }
}

/// Inbound cluster event receiver (e.g., instant ban propagation from peer).
pub async fn handle_event(headers: HeaderMap, body: Bytes) -> impl IntoResponse {
    let identity = match MetadataStore::get_or_create_cluster_identity().await {
        Ok(id) => id,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e })),
            );
        }
    };
    let (_my_node_id, _moniker, cluster_secret) = identity;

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
        &body,
        auth.signature,
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": err.to_string() })),
        );
    }

    let packet: ClusterEventPacket = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("Invalid JSON event packet: {}", e) })),
            );
        }
    };

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    // Fast in-memory deduplication check: rejects loops or retransmissions without hitting SQLite disk
    if check_and_mark_cluster_event(&packet.event_id, now_unix) {
        return (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "duplicate_ignored", "event_id": packet.event_id })),
        );
    }

    // Persist event record in SQLite asynchronously
    let event_id_clone = packet.event_id.clone();
    let event_type_clone = packet.event_type.clone();
    let payload_str = packet.payload.to_string();
    let origin_id = packet.origin_node_id.clone();
    tokio::spawn(async move {
        let _ = MetadataStore::record_cluster_event(
            &event_id_clone,
            &event_type_clone,
            &payload_str,
            &origin_id,
        )
        .await;
    });

    // Process event based on type
    match packet.event_type.as_str() {
        "ban.ip" => {
            if let Some(ip) = packet.payload.get("ip").and_then(|v| v.as_str()) {
                let reason = packet
                    .payload
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Banned by cluster peer");
                let ttl_secs = packet
                    .payload
                    .get("ttl_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                BanList::ban_ip_local(ip, reason, ttl_secs);
                tracing::info!(
                    "Cluster event applied: Suspended IP '{}' propagated from peer node '{}'",
                    ip,
                    packet.origin_node_id
                );
            }
        }
        "unban.ip" => {
            if let Some(ip) = packet.payload.get("ip").and_then(|v| v.as_str()) {
                BanList::unban_ip_local(ip);
                tracing::info!(
                    "Cluster event applied: Lifted suspension for IP '{}' propagated from peer node '{}'",
                    ip,
                    packet.origin_node_id
                );
            }
        }
        "ban.key" => {
            if let Some(key_name) = packet.payload.get("key_name").and_then(|v| v.as_str()) {
                let reason = packet
                    .payload
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Suspended by cluster peer");
                let ttl_secs = packet
                    .payload
                    .get("ttl_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                BanList::ban_key_local(key_name, reason, ttl_secs);
                tracing::info!(
                    "Cluster event applied: Suspended API key '{}' propagated from peer node '{}'",
                    key_name,
                    packet.origin_node_id
                );
            }
        }
        "unban.key" => {
            if let Some(key_name) = packet.payload.get("key_name").and_then(|v| v.as_str()) {
                BanList::unban_key_local(key_name);
                tracing::info!(
                    "Cluster event applied: Lifted suspension for API key '{}' propagated from peer node '{}'",
                    key_name,
                    packet.origin_node_id
                );
            }
        }
        unknown => {
            tracing::warn!("Received unrecognized cluster event type: '{}'", unknown);
        }
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({ "status": "applied", "event_id": packet.event_id })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_memory_event_deduplication() {
        let event_id = format!("test_evt_{}", uuid::Uuid::new_v4());
        let now = 1700000000;

        assert!(!check_and_mark_cluster_event(&event_id, now));
        assert!(check_and_mark_cluster_event(&event_id, now));
    }
}
