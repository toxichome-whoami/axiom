use libsql::Connection;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::*;

use super::MetadataStore;

impl MetadataStore {
    /// Ensures the blob capability tickets table exists in the metadata database.
    pub async fn ensure_blob_tickets_table(conn: &Connection) -> Result<(), String> {
        let statements = [
            "CREATE TABLE IF NOT EXISTS blob_tickets (
                id TEXT PRIMARY KEY,
                namespace TEXT NOT NULL,
                key TEXT NOT NULL,
                operation TEXT NOT NULL,
                expires_at INTEGER NOT NULL,
                signature TEXT UNIQUE NOT NULL,
                created_by TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                revoked INTEGER DEFAULT 0
            );",
            "CREATE INDEX IF NOT EXISTS idx_blob_tickets_lookup ON blob_tickets(namespace, key, revoked);",
            "CREATE INDEX IF NOT EXISTS idx_blob_tickets_sig ON blob_tickets(signature);",
            "CREATE INDEX IF NOT EXISTS idx_blob_tickets_created ON blob_tickets(namespace, created_at, id);",
        ];
        for stmt in statements {
            let _ = conn.execute(stmt, ()).await;
        }
        Ok(())
    }

    /// Records an issued blob capability ticket in SQLite.
    pub async fn record_blob_ticket(
        id: &str,
        namespace: &str,
        key: &str,
        operation: &str,
        expires_at: i64,
        signature: &str,
        created_by: &str,
    ) -> Result<(), String> {
        let conn = Self::get_conn().await?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        conn.execute(
            "INSERT INTO blob_tickets (id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)",
            libsql::params![id, namespace, key, operation, expires_at, signature, created_by, now_unix],
        )
        .await
        .map_err(|e| format!("Failed to record blob ticket: {}", e))?;

        Ok(())
    }

    /// Queries blob capability tickets matching an optional namespace and optional key filter with keyset cursor pagination.
    pub async fn list_blob_tickets(
        namespace: &str,
        key: Option<&str>,
        include_expired: bool,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<(Vec<BlobTicketRecord>, Option<String>), String> {
        let conn = Self::get_conn().await?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let safe_limit = limit.unwrap_or(100).clamp(1, 500) as i64;
        let query_limit = safe_limit + 1;

        // Parse cursor: "<created_at>_<id>"
        let parsed_cursor = cursor.and_then(|c| {
            c.split_once('_').and_then(|(ts_str, id_str)| {
                ts_str
                    .parse::<i64>()
                    .ok()
                    .map(|ts| (ts, id_str.to_string()))
            })
        });

        let clean_key = key.map(|k| k.trim_start_matches('/'));
        let mut rows = match (key, clean_key, include_expired, parsed_cursor) {
            (Some(raw_k), Some(clean_k), false, Some((cur_ts, cur_id))) => {
                conn.query(
                    "SELECT id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked \
                     FROM blob_tickets \
                     WHERE (?1 = '*' OR ?1 = '' OR namespace = ?1) \
                       AND (key = ?2 OR key = ?3 OR key = '/' || ?3) \
                       AND expires_at > ?4 \
                       AND (created_at < ?5 OR (created_at = ?5 AND id < ?6)) \
                     ORDER BY created_at DESC, id DESC LIMIT ?7",
                    libsql::params![namespace, raw_k, clean_k, now_unix, cur_ts, cur_id, query_limit],
                )
                .await
            }
            (Some(raw_k), Some(clean_k), false, None) => {
                conn.query(
                    "SELECT id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked \
                     FROM blob_tickets \
                     WHERE (?1 = '*' OR ?1 = '' OR namespace = ?1) \
                       AND (key = ?2 OR key = ?3 OR key = '/' || ?3) \
                       AND expires_at > ?4 \
                     ORDER BY created_at DESC, id DESC LIMIT ?5",
                    libsql::params![namespace, raw_k, clean_k, now_unix, query_limit],
                )
                .await
            }
            (Some(raw_k), Some(clean_k), true, Some((cur_ts, cur_id))) => {
                conn.query(
                    "SELECT id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked \
                     FROM blob_tickets \
                     WHERE (?1 = '*' OR ?1 = '' OR namespace = ?1) \
                       AND (key = ?2 OR key = ?3 OR key = '/' || ?3) \
                       AND (created_at < ?4 OR (created_at = ?4 AND id < ?5)) \
                     ORDER BY created_at DESC, id DESC LIMIT ?6",
                    libsql::params![namespace, raw_k, clean_k, cur_ts, cur_id, query_limit],
                )
                .await
            }
            (Some(raw_k), Some(clean_k), true, None) => {
                conn.query(
                    "SELECT id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked \
                     FROM blob_tickets \
                     WHERE (?1 = '*' OR ?1 = '' OR namespace = ?1) \
                       AND (key = ?2 OR key = ?3 OR key = '/' || ?3) \
                     ORDER BY created_at DESC, id DESC LIMIT ?4",
                    libsql::params![namespace, raw_k, clean_k, query_limit],
                )
                .await
            }
            (_, _, false, Some((cur_ts, cur_id))) => {
                conn.query(
                    "SELECT id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked \
                     FROM blob_tickets \
                     WHERE (?1 = '*' OR ?1 = '' OR namespace = ?1) \
                       AND expires_at > ?2 \
                       AND (created_at < ?3 OR (created_at = ?3 AND id < ?4)) \
                     ORDER BY created_at DESC, id DESC LIMIT ?5",
                    libsql::params![namespace, now_unix, cur_ts, cur_id, query_limit],
                )
                .await
            }
            (_, _, false, None) => {
                conn.query(
                    "SELECT id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked \
                     FROM blob_tickets \
                     WHERE (?1 = '*' OR ?1 = '' OR namespace = ?1) \
                       AND expires_at > ?2 \
                     ORDER BY created_at DESC, id DESC LIMIT ?3",
                    libsql::params![namespace, now_unix, query_limit],
                )
                .await
            }
            (_, _, true, Some((cur_ts, cur_id))) => {
                conn.query(
                    "SELECT id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked \
                     FROM blob_tickets \
                     WHERE (?1 = '*' OR ?1 = '' OR namespace = ?1) \
                       AND (created_at < ?2 OR (created_at = ?2 AND id < ?3)) \
                     ORDER BY created_at DESC, id DESC LIMIT ?4",
                    libsql::params![namespace, cur_ts, cur_id, query_limit],
                )
                .await
            }
            (_, _, true, None) => {
                conn.query(
                    "SELECT id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked \
                     FROM blob_tickets \
                     WHERE (?1 = '*' OR ?1 = '' OR namespace = ?1) \
                     ORDER BY created_at DESC, id DESC LIMIT ?2",
                    libsql::params![namespace, query_limit],
                )
                .await
            }
        }
        .map_err(|e| format!("Failed to list blob tickets: {}", e))?;

        let mut tickets = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let id: String = row.get(0).map_err(|e| e.to_string())?;
            let ns: String = row.get(1).map_err(|e| e.to_string())?;
            let k: String = row.get(2).map_err(|e| e.to_string())?;
            let op: String = row.get(3).map_err(|e| e.to_string())?;
            let expires_at: i64 = row.get(4).map_err(|e| e.to_string())?;
            let sig: String = row.get(5).map_err(|e| e.to_string())?;
            let created_by: String = row.get(6).map_err(|e| e.to_string())?;
            let created_at: i64 = row.get(7).map_err(|e| e.to_string())?;
            let revoked_int: i64 = row.get(8).unwrap_or(0);

            tickets.push(BlobTicketRecord {
                id,
                namespace: ns,
                key: k,
                operation: op,
                expires_at,
                signature: sig,
                created_by,
                created_at,
                revoked: revoked_int != 0,
            });
        }

        let next_cursor = if tickets.len() > safe_limit as usize {
            tickets.truncate(safe_limit as usize);
            tickets
                .last()
                .map(|last| format!("{}_{}", last.created_at, last.id))
        } else {
            None
        };

        Ok((tickets, next_cursor))
    }

    /// Finds the underlying cryptographic signature of a ticket given either its ID or signature.
    pub async fn find_blob_ticket_signature(
        signature_or_id: &str,
    ) -> Result<Option<String>, String> {
        let conn = Self::get_conn().await?;
        let mut rows = match conn
            .query(
                "SELECT signature FROM blob_tickets WHERE signature = ?1 OR id = ?1 LIMIT 1",
                libsql::params![signature_or_id],
            )
            .await
        {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };

        if let Ok(Some(row)) = rows.next().await {
            let sig: String = row.get(0).unwrap_or_default();
            Ok(Some(sig))
        } else {
            Ok(None)
        }
    }

    /// Finds exact ticket signature for a ticket within a specific namespace.
    pub async fn find_blob_ticket_signature_scoped(
        namespace: &str,
        signature_or_id: &str,
    ) -> Result<Option<String>, String> {
        let conn = Self::get_conn().await?;
        let mut rows = match conn
            .query(
                "SELECT signature FROM blob_tickets WHERE namespace = ?1 AND (signature = ?2 OR id = ?2) LIMIT 1",
                libsql::params![namespace, signature_or_id],
            )
            .await
        {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };

        if let Ok(Some(row)) = rows.next().await {
            let sig: String = row.get(0).unwrap_or_default();
            Ok(Some(sig))
        } else {
            Ok(None)
        }
    }

    /// Revokes a blob capability ticket by signature or id, immediately invalidating it.
    pub async fn revoke_blob_ticket(signature_or_id: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let affected = conn
            .execute(
                "UPDATE blob_tickets SET revoked = 1 WHERE (signature = ?1 OR id = ?1) AND revoked = 0",
                libsql::params![signature_or_id],
            )
            .await
            .map_err(|e| format!("Failed to revoke blob ticket: {}", e))?;

        Ok(affected > 0)
    }

    /// Revokes a blob capability ticket scoped to a specific namespace.
    pub async fn revoke_blob_ticket_scoped(
        namespace: &str,
        signature_or_id: &str,
    ) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let affected = conn
            .execute(
                "UPDATE blob_tickets SET revoked = 1 WHERE namespace = ?1 AND (signature = ?2 OR id = ?2) AND revoked = 0",
                libsql::params![namespace, signature_or_id],
            )
            .await
            .map_err(|e| format!("Failed to revoke blob ticket: {}", e))?;

        Ok(affected > 0)
    }

    /// Re-enables / restores a revoked blob capability ticket by signature or id.
    pub async fn enable_blob_ticket(signature_or_id: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let affected = conn
            .execute(
                "UPDATE blob_tickets SET revoked = 0 WHERE (signature = ?1 OR id = ?1) AND revoked = 1",
                libsql::params![signature_or_id],
            )
            .await
            .map_err(|e| format!("Failed to enable blob ticket: {}", e))?;

        Ok(affected > 0)
    }

    /// Re-enables / restores a revoked blob capability ticket scoped to a specific namespace.
    pub async fn enable_blob_ticket_scoped(
        namespace: &str,
        signature_or_id: &str,
    ) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let affected = conn
            .execute(
                "UPDATE blob_tickets SET revoked = 0 WHERE namespace = ?1 AND (signature = ?2 OR id = ?2) AND revoked = 1",
                libsql::params![namespace, signature_or_id],
            )
            .await
            .map_err(|e| format!("Failed to enable blob ticket: {}", e))?;

        Ok(affected > 0)
    }

    /// Permanently deletes a blob capability ticket from SQLite.
    pub async fn delete_blob_ticket(signature_or_id: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let affected = conn
            .execute(
                "DELETE FROM blob_tickets WHERE signature = ?1 OR id = ?1",
                libsql::params![signature_or_id],
            )
            .await
            .map_err(|e| format!("Failed to delete blob ticket: {}", e))?;

        Ok(affected > 0)
    }

    /// Permanently deletes a blob capability ticket scoped to a specific namespace.
    pub async fn delete_blob_ticket_scoped(
        namespace: &str,
        signature_or_id: &str,
    ) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let affected = conn
            .execute(
                "DELETE FROM blob_tickets WHERE namespace = ?1 AND (signature = ?2 OR id = ?2)",
                libsql::params![namespace, signature_or_id],
            )
            .await
            .map_err(|e| format!("Failed to delete blob ticket: {}", e))?;

        Ok(affected > 0)
    }

    /// Validates whether a capability ticket signature is actively registered, unrevoked, and unexpired.
    /// CONTRACT: Returns Ok(true) only if the ticket exists in the registry, revoked == 0, and expires_at > now.
    pub async fn is_blob_ticket_active(signature: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;
        let mut rows = match conn
            .query(
                "SELECT revoked, expires_at FROM blob_tickets WHERE signature = ?1 LIMIT 1",
                libsql::params![signature],
            )
            .await
        {
            Ok(r) => r,
            Err(_) => return Ok(false),
        };

        if let Ok(Some(row)) = rows.next().await {
            let revoked_int: i64 = row.get(0).unwrap_or(1);
            let expires_at: i64 = row.get(1).unwrap_or(0);
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            Ok(revoked_int == 0 && expires_at > now_unix)
        } else {
            // Deleted from registry or never issued -> immediately invalid
            Ok(false)
        }
    }

    /// Checks if a ticket signature has been explicitly revoked or deleted from registry.
    pub async fn is_blob_ticket_revoked(signature: &str) -> Result<bool, String> {
        Self::is_blob_ticket_active(signature)
            .await
            .map(|active| !active)
    }

    /// Purges expired blob tickets older than 7 days from SQLite.
    pub async fn cleanup_expired_tickets() -> Result<u64, String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let retention_threshold = now_unix - (7 * 86_400);

        let affected = conn
            .execute(
                "DELETE FROM blob_tickets WHERE expires_at < ?1",
                [retention_threshold],
            )
            .await
            .map_err(|e| format!("Failed to cleanup expired tickets: {}", e))?;

        Ok(affected)
    }

    // ─── System Secrets Management ─────────────────────────────────────────
    // Persistent cryptographic secrets (e.g. blob capability ticket signing secret) generated once on first boot.
}
