/*
 * Metadata catalog synchronization endpoint for peer introspection.
 * Owned by: crates/cluster (events)
 * Key deps: axum, axiom-metadata, axiom-security, crate::signing
 * Invariants: Connection secrets are never included in sync payloads.
 */

use axum::{
    extract::Json,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};

use crate::peers::handlers::ClusterAuthHeaders;
use crate::signing::verify_inbound_packet;
use axiom_metadata::{get_snapshot, models::*, MetadataStore};
use axiom_security::BanList;

/// Metadata catalog synchronization endpoint: returns complete snapshot for peer cross-node introspection.
pub async fn handle_sync(headers: HeaderMap) -> axum::response::Response {
    let identity = match MetadataStore::get_or_create_cluster_identity().await {
        Ok(id) => id,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": e })),
            )
                .into_response();
        }
    };
    let (my_node_id, _moniker, cluster_secret) = identity;

    let auth = match ClusterAuthHeaders::extract(&headers) {
        Ok(a) => a,
        Err((status, msg)) => {
            return (status, Json(serde_json::json!({ "error": msg }))).into_response();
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
        )
            .into_response();
    }

    let snapshot = get_snapshot();
    let active_bans = BanList::list_active_banned_ips();

    let roles_records: Vec<RoleRecord> = snapshot
        .roles
        .iter()
        .map(|(name, role)| RoleRecord {
            name: name.clone(),
            description: None,
            created_at: 0,
            permissions: role
                .permissions
                .iter()
                .map(|p| PermissionRecord {
                    id: 0,
                    role_name: name.clone(),
                    database: p.database.clone(),
                    table_name: p.table_name.clone(),
                    operations: p.operations.clone(),
                    rls_filter: p.rls_filter.clone(),
                })
                .collect(),
        })
        .collect();

    let api_keys_records: Vec<ApiKeyRecord> = snapshot
        .keys
        .iter()
        .map(|(name, key)| ApiKeyRecord {
            name: name.clone(),
            secret_hash: Vec::new(), // skipped during serialization
            role_name: key.role_name.clone(),
            rate_limit: key.rate_limit_override as i64,
            expires_at: key.expires_at,
            created_at: 0,
        })
        .collect();

    let databases_records: Vec<DatabaseRecord> = snapshot
        .databases
        .iter()
        .map(|(alias, db)| DatabaseRecord {
            alias: alias.clone(),
            url: String::new(), // Invariant: Connection secrets are NEVER leaked in sync payloads
            engine: db.engine.clone(),
            pool_min: db.pool_min as i64,
            pool_max: db.pool_max as i64,
            created_at: 0,
        })
        .collect();

    let payload = ClusterSyncPayload {
        node_id: my_node_id,
        epoch_version: snapshot.loaded_at_unix as u64,
        roles: roles_records,
        api_keys: api_keys_records,
        databases: databases_records,
        active_bans,
    };

    (StatusCode::OK, Json(payload)).into_response()
}
