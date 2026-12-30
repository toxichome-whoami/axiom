use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

use crate::models::*;

use super::{MetadataStore, CLUSTER_IDENTITY_CACHE};

static PEERS_CACHE: once_cell::sync::Lazy<RwLock<Option<Arc<Vec<PeerNodeRecord>>>>> =
    once_cell::sync::Lazy::new(|| RwLock::new(None));

impl MetadataStore {
    /// Resets the in-memory cluster identity cache (useful for test isolation).
    pub async fn reset_cluster_identity_cache() {
        let mut guard = CLUSTER_IDENTITY_CACHE.write().await;
        *guard = None;
    }

    /// Retrieves or securely generates the local node's cluster identity (node_id, moniker, cluster_secret).
    /// CONTRACT:
    ///  - Postcondition: Returns `(node_id, moniker, cluster_secret)`.
    ///  - Invariants: Uses in-memory caching to eliminate repeated SQLite queries on cluster packet hot-paths.
    ///  - Side effects: Persists missing identity tokens into `system_secrets`.
    ///  - Idempotency: Yes.
    pub async fn get_or_create_cluster_identity() -> Result<(String, String, String), String> {
        // Fast in-memory check
        {
            let guard = CLUSTER_IDENTITY_CACHE.read().await;
            if let Some(ref id) = *guard {
                return Ok(id.clone());
            }
        }

        let mut guard = CLUSTER_IDENTITY_CACHE.write().await;
        if let Some(ref id) = *guard {
            return Ok(id.clone());
        }

        let conn = Self::get_conn().await?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        // 1. Local Node ID
        let mut node_rows = conn
            .query(
                "SELECT value FROM system_secrets WHERE key = 'cluster_node_id'",
                (),
            )
            .await
            .map_err(|e| format!("Query cluster_node_id failed: {}", e))?;

        let node_id = if let Ok(Some(row)) = node_rows.next().await {
            row.get::<String>(0).map_err(|e| e.to_string())?
        } else {
            let raw_uuid = uuid::Uuid::new_v4().to_string().replace('-', "");
            let generated_id = format!("axm_node_{}", &raw_uuid[..16]);
            conn.execute(
                "INSERT INTO system_secrets (key, value, created_at) VALUES ('cluster_node_id', ?1, ?2)",
                libsql::params![generated_id.clone(), now_unix],
            )
            .await
            .map_err(|e| format!("Failed to persist cluster_node_id: {}", e))?;
            generated_id
        };

        // 2. Moniker (human-readable node label)
        let mut moniker_rows = conn
            .query(
                "SELECT value FROM system_secrets WHERE key = 'cluster_moniker'",
                (),
            )
            .await
            .map_err(|e| format!("Query cluster_moniker failed: {}", e))?;

        let moniker = if let Ok(Some(row)) = moniker_rows.next().await {
            row.get::<String>(0).map_err(|e| e.to_string())?
        } else {
            let default_moniker = format!("axiom-node-{}", &node_id[9..13]);
            conn.execute(
                "INSERT INTO system_secrets (key, value, created_at) VALUES ('cluster_moniker', ?1, ?2)",
                libsql::params![default_moniker.clone(), now_unix],
            )
            .await
            .map_err(|e| format!("Failed to persist cluster_moniker: {}", e))?;
            default_moniker
        };

        // 3. Cluster Shared Secret
        let mut secret_rows = conn
            .query(
                "SELECT value FROM system_secrets WHERE key = 'cluster_secret'",
                (),
            )
            .await
            .map_err(|e| format!("Query cluster_secret failed: {}", e))?;

        let cluster_secret = if let Ok(Some(row)) = secret_rows.next().await {
            row.get::<String>(0).map_err(|e| e.to_string())?
        } else {
            let entropy = format!(
                "{}_{}_{}",
                uuid::Uuid::new_v4(),
                now_unix,
                uuid::Uuid::new_v4()
            );
            let generated_secret = blake3::hash(entropy.as_bytes()).to_hex().to_string();
            conn.execute(
                "INSERT INTO system_secrets (key, value, created_at) VALUES ('cluster_secret', ?1, ?2)",
                libsql::params![generated_secret.clone(), now_unix],
            )
            .await
            .map_err(|e| format!("Failed to persist cluster_secret: {}", e))?;
            generated_secret
        };

        let identity = (node_id, moniker, cluster_secret);
        *guard = Some(identity.clone());
        Ok(identity)
    }

    /// Sets or updates the human-readable moniker for the local cluster node.
    pub async fn set_cluster_moniker(moniker: &str) -> Result<(), String> {
        let conn = Self::get_conn().await?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        conn.execute(
            "INSERT INTO system_secrets (key, value, created_at) VALUES ('cluster_moniker', ?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = ?1",
            libsql::params![moniker, now_unix],
        )
        .await
        .map_err(|e| format!("Failed to set cluster_moniker: {}", e))?;

        // Synchronize in-memory cache
        let mut guard = CLUSTER_IDENTITY_CACHE.write().await;
        if let Some((_, ref mut cached_moniker, _)) = *guard {
            *cached_moniker = moniker.to_string();
        }

        Ok(())
    }

    /// Returns an `Arc`-shared cached list of peer nodes, querying SQLite only on cache miss.
    pub async fn list_peers_cached() -> Result<Arc<Vec<PeerNodeRecord>>, String> {
        {
            let guard = PEERS_CACHE.read().await;
            if let Some(ref peers) = *guard {
                return Ok(Arc::clone(peers));
            }
        }

        let mut guard = PEERS_CACHE.write().await;
        if let Some(ref peers) = *guard {
            return Ok(Arc::clone(peers));
        }

        let conn = Self::get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT node_id, moniker, url, status, last_ping_ms, last_seen_at, created_at \
                 FROM cluster_nodes ORDER BY moniker ASC",
                (),
            )
            .await
            .map_err(|e| format!("Query cluster_nodes failed: {}", e))?;

        let mut peers = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let node_id: String = row.get(0).map_err(|e| e.to_string())?;
            let moniker: String = row.get(1).map_err(|e| e.to_string())?;
            let url: String = row.get(2).map_err(|e| e.to_string())?;
            let status: String = row.get(3).map_err(|e| e.to_string())?;
            let last_ping_ms: i64 = row.get(4).unwrap_or(0);
            let last_seen_at: i64 = row.get(5).unwrap_or(0);
            let created_at: i64 = row.get(6).unwrap_or(0);

            peers.push(PeerNodeRecord {
                node_id,
                moniker,
                url,
                shared_secret_hash: Vec::new(),
                status,
                last_ping_ms,
                last_seen_at,
                created_at,
            });
        }

        let arc_peers = Arc::new(peers);
        *guard = Some(Arc::clone(&arc_peers));
        Ok(arc_peers)
    }

    /// Lists all registered peer nodes in the cluster.
    pub async fn list_peers() -> Result<Vec<PeerNodeRecord>, String> {
        let cached = Self::list_peers_cached().await?;
        Ok((*cached).clone())
    }

    /// Retrieves a single peer record by node_id.
    pub async fn get_peer(node_id: &str) -> Result<Option<PeerNodeRecord>, String> {
        let conn = Self::get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT node_id, moniker, url, shared_secret_hash, status, last_ping_ms, last_seen_at, created_at \
                 FROM cluster_nodes WHERE node_id = ?1",
                [node_id],
            )
            .await
            .map_err(|e| format!("Query cluster_nodes for node '{}' failed: {}", node_id, e))?;

        if let Ok(Some(row)) = rows.next().await {
            let node_id: String = row.get(0).map_err(|e| e.to_string())?;
            let moniker: String = row.get(1).map_err(|e| e.to_string())?;
            let url: String = row.get(2).map_err(|e| e.to_string())?;
            let shared_secret_hash: Vec<u8> = row.get(3).unwrap_or_default();
            let status: String = row.get(4).map_err(|e| e.to_string())?;
            let last_ping_ms: i64 = row.get(5).unwrap_or(0);
            let last_seen_at: i64 = row.get(6).unwrap_or(0);
            let created_at: i64 = row.get(7).unwrap_or(0);

            Ok(Some(PeerNodeRecord {
                node_id,
                moniker,
                url,
                shared_secret_hash,
                status,
                last_ping_ms,
                last_seen_at,
                created_at,
            }))
        } else {
            Ok(None)
        }
    }

    /// Inserts or updates a peer record in the cluster registry.
    pub async fn upsert_peer(peer: &PeerNodeRecord) -> Result<(), String> {
        let conn = Self::get_conn().await?;

        conn.execute(
            "INSERT INTO cluster_nodes (node_id, moniker, url, shared_secret_hash, status, last_ping_ms, last_seen_at, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(node_id) DO UPDATE SET moniker=?2, url=?3, shared_secret_hash=?4, status=?5, last_ping_ms=?6, last_seen_at=?7",
            libsql::params![
                peer.node_id.as_str(),
                peer.moniker.as_str(),
                peer.url.as_str(),
                peer.shared_secret_hash.clone(),
                peer.status.as_str(),
                peer.last_ping_ms,
                peer.last_seen_at,
                peer.created_at,
            ],
        )
        .await
        .map_err(|e| format!("Failed to upsert peer '{}': {}", peer.node_id, e))?;

        *PEERS_CACHE.write().await = None;
        Ok(())
    }

    /// Removes a peer from the cluster mesh.
    pub async fn remove_peer(node_id: &str) -> Result<(), String> {
        let conn = Self::get_conn().await?;

        conn.execute("DELETE FROM cluster_nodes WHERE node_id = ?1", [node_id])
            .await
            .map_err(|e| format!("Failed to remove peer '{}': {}", node_id, e))?;

        *PEERS_CACHE.write().await = None;
        Ok(())
    }

    /// Updates peer liveness status and round-trip latency.
    pub async fn update_peer_status(
        node_id: &str,
        status: &str,
        latency_ms: i64,
    ) -> Result<(), String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        conn.execute(
            "UPDATE cluster_nodes SET status = ?1, last_ping_ms = ?2, last_seen_at = ?3 WHERE node_id = ?4",
            libsql::params![status, latency_ms, now_unix, node_id],
        )
        .await
        .map_err(|e| format!("Failed to update peer status for '{}': {}", node_id, e))?;

        *PEERS_CACHE.write().await = None;
        Ok(())
    }

    /// Prunes processed cluster_events older than `older_than_unix` seconds.
    pub async fn cleanup_old_cluster_events(older_than_unix: i64) -> Result<u64, String> {
        let conn = Self::get_conn().await?;
        let deleted = conn
            .execute(
                "DELETE FROM cluster_events WHERE created_at < ?1",
                [older_than_unix],
            )
            .await
            .map_err(|e| format!("Failed to prune old cluster_events: {}", e))?;
        Ok(deleted)
    }

    /// Records an ingested cluster event with deduplication.
    /// Returns `Ok(true)` if the event was newly recorded, or `Ok(false)` if it was already processed.
    pub async fn record_cluster_event(
        event_id: &str,
        event_type: &str,
        payload: &str,
        origin_node_id: &str,
    ) -> Result<bool, String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let affected = conn
            .execute(
                "INSERT OR IGNORE INTO cluster_events (event_id, event_type, payload, origin_node_id, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                libsql::params![event_id, event_type, payload, origin_node_id, now_unix],
            )
            .await
            .map_err(|e| format!("Failed to record cluster event '{}': {}", event_id, e))?;

        Ok(affected > 0)
    }
}
