use libsql::Connection;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::*;

use super::{AuditTask, MetadataStore, AUDIT_CHANNEL, SYSTEM_SECRETS_CACHE};

impl MetadataStore {
    /// Ensures the system_secrets table exists.
    pub async fn ensure_system_secrets_table(conn: &Connection) -> Result<(), String> {
        conn.execute(
            "CREATE TABLE IF NOT EXISTS system_secrets (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );",
            (),
        )
        .await
        .map_err(|e| format!("Failed to ensure system_secrets table: {}", e))?;
        Ok(())
    }

    /// Retrieves an existing system secret or generates and persists a new cryptographically secure secret.
    /// CONTRACT:
    ///  - Precondition: `key` must not be empty.
    ///  - Postcondition: Returns the persistent secret string from `system_secrets` table.
    ///  - Side effects: Inserts a new 64-character hex-encoded cryptographic secret if none exists.
    ///  - Idempotency: Yes (subsequent calls with the same key return the identical stored secret).
    pub async fn get_or_create_system_secret(key: &str) -> Result<String, String> {
        if let Ok(cache) = SYSTEM_SECRETS_CACHE.read() {
            if let Some(val) = cache.get(key) {
                return Ok(val.clone());
            }
        }

        let conn = Self::get_conn().await?;

        let mut rows = conn
            .query("SELECT value FROM system_secrets WHERE key = ?1", [key])
            .await
            .map_err(|e| format!("Failed to query system_secrets for key '{}': {}", key, e))?;

        if let Ok(Some(row)) = rows.next().await {
            let val: String = row
                .get(0)
                .map_err(|e| format!("Failed to read system secret: {}", e))?;
            if let Ok(mut cache) = SYSTEM_SECRETS_CACHE.write() {
                cache.insert(key.to_string(), val.clone());
            }
            return Ok(val);
        }

        // Generate 32 bytes (256 bits) of cryptographically secure entropy
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let entropy = format!(
            "{}_{}_{}",
            uuid::Uuid::new_v4(),
            now_unix,
            uuid::Uuid::new_v4()
        );
        let new_secret = blake3::hash(entropy.as_bytes()).to_hex().to_string();

        conn.execute(
            "INSERT INTO system_secrets (key, value, created_at) VALUES (?1, ?2, ?3)",
            libsql::params![key, new_secret.clone(), now_unix],
        )
        .await
        .map_err(|e| format!("Failed to persist system secret for key '{}': {}", key, e))?;

        if let Ok(mut cache) = SYSTEM_SECRETS_CACHE.write() {
            cache.insert(key.to_string(), new_secret.clone());
        }

        tracing::info!("Initialized and persisted system secret for '{}'", key);
        Ok(new_secret)
    }

    /// Checks whether the anti-bot CAPTCHA verification challenge is enabled on the login screen.
    /// Defaults to `true` (secure-by-default) if unset.
    pub async fn is_login_captcha_enabled() -> bool {
        let key = "login_captcha_enabled";
        if let Ok(cache) = SYSTEM_SECRETS_CACHE.read() {
            if let Some(val) = cache.get(key) {
                return val != "false" && val != "0";
            }
        }

        let conn = match Self::get_conn().await {
            Ok(c) => c,
            Err(_) => return true, // Fallback to secure default
        };

        let mut rows = match conn
            .query("SELECT value FROM system_secrets WHERE key = ?1", [key])
            .await
        {
            Ok(r) => r,
            Err(_) => return true,
        };

        if let Ok(Some(row)) = rows.next().await {
            if let Ok(val) = row.get::<String>(0) {
                if let Ok(mut cache) = SYSTEM_SECRETS_CACHE.write() {
                    cache.insert(key.to_string(), val.clone());
                }
                return val != "false" && val != "0";
            }
        }

        true
    }

    /// Updates whether the anti-bot CAPTCHA is enabled on the login screen.
    pub async fn set_login_captcha_enabled(enabled: bool) -> Result<(), String> {
        let key = "login_captcha_enabled";
        let val_str = if enabled { "true" } else { "false" };
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let conn = Self::get_conn().await?;
        conn.execute(
            "INSERT INTO system_secrets (key, value, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            libsql::params![key, val_str, now_unix],
        )
        .await
        .map_err(|e| format!("Failed to update login_captcha_enabled: {}", e))?;

        if let Ok(mut cache) = SYSTEM_SECRETS_CACHE.write() {
            cache.insert(key.to_string(), val_str.to_string());
        }

        tracing::info!("Updated login_captcha_enabled to '{}'", val_str);
        Ok(())
    }

    // ─── Audit Trail Management ────────────────────────────────────────────
    // Exposes immutable historical records of system modifications for compliance and forensic auditing.

    /// Flushes a batch of queued audit records to SQLite inside a single transaction using chunked multi-row INSERTs.
    pub(super) async fn flush_audit_batch(buffer: &mut Vec<AuditTask>) {
        if buffer.is_empty() {
            return;
        }

        let conn = match Self::get_conn().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    "Dropping {} audit log(s); metadata connection unavailable: {}",
                    buffer.len(),
                    e
                );
                buffer.clear();
                return;
            }
        };

        if let Err(e) = conn.execute("BEGIN IMMEDIATE", ()).await {
            tracing::warn!("Failed to begin audit batch transaction: {}", e);
            return;
        }

        // 5 params per row -> chunks of 64 rows = 320 bind params (well below SQLite's 999 limit)
        let mut had_err = false;
        for chunk in buffer.chunks(64) {
            let mut sql = String::with_capacity(64 + chunk.len() * 18);
            sql.push_str(
                "INSERT INTO audit_log (timestamp, actor, action, target, details) VALUES ",
            );
            let mut params: Vec<libsql::Value> = Vec::with_capacity(chunk.len() * 5);
            for (i, task) in chunk.iter().enumerate() {
                if i > 0 {
                    sql.push(',');
                }
                let base = i * 5;
                use std::fmt::Write;
                let _ = write!(
                    sql,
                    "(?{},?{},?{},?{},?{})",
                    base + 1,
                    base + 2,
                    base + 3,
                    base + 4,
                    base + 5
                );
                params.push(libsql::Value::Integer(task.timestamp));
                params.push(libsql::Value::Text(task.actor.clone()));
                params.push(libsql::Value::Text(task.action.clone()));
                params.push(libsql::Value::Text(task.target.clone()));
                params.push(libsql::Value::Text(task.details.clone()));
            }
            if let Err(e) = conn.execute(&sql, libsql::params_from_iter(params)).await {
                tracing::warn!("Failed to insert audit batch chunk: {}", e);
                had_err = true;
                break;
            }
        }

        if had_err {
            let _ = conn.execute("ROLLBACK", ()).await;
        } else if let Err(e) = conn.execute("COMMIT", ()).await {
            tracing::warn!("Failed to commit audit batch transaction: {}", e);
        }
        buffer.clear();
    }

    /// Records an audit log entry via non-blocking asynchronous queue (lock-free on data plane).
    /// Falls back to direct write if background channel is uninitialized.
    pub async fn record_audit(
        actor: &str,
        action: &str,
        target: &str,
        details: Option<&str>,
    ) -> Result<(), String> {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        if let Some(tx) = AUDIT_CHANNEL.get() {
            let task = AuditTask {
                timestamp: now_unix,
                actor: actor.to_string(),
                action: action.to_string(),
                target: target.to_string(),
                details: details.unwrap_or("").to_string(),
            };
            if let Err(e) = tx.try_send(task) {
                tracing::warn!("Audit queue full or dropped: {}", e);
            }
            return Ok(());
        }

        let conn = Self::get_conn().await?;
        conn.execute(
            "INSERT INTO audit_log (timestamp, actor, action, target, details) VALUES (?1, ?2, ?3, ?4, ?5)",
            libsql::params![now_unix, actor, action, target, details.unwrap_or("")],
        )
        .await
        .map_err(|e| format!("Failed to record audit log: {}", e))?;

        Ok(())
    }

    /// Returns the total count of audit log entries, optionally matching a search query.
    /// CONTRACT:
    ///  - Precondition: None.
    ///  - Returns: `Result<i64, String>` total count of matching audit rows.
    ///  - Side effects: None (read-only SQLite query).
    ///  - Idempotency: Yes.
    pub async fn count_audit_log(search: Option<&str>) -> Result<i64, String> {
        let conn = Self::get_conn().await?;
        let count: i64 = if let Some(q) = search {
            let pattern = format!("%{}%", q);
            let mut rows = conn
                .query(
                    "SELECT COUNT(*) FROM audit_log WHERE actor LIKE ?1 OR action LIKE ?1 OR target LIKE ?1 OR details LIKE ?1",
                    libsql::params![pattern],
                )
                .await
                .map_err(|e| format!("Count audit_log failed: {}", e))?;
            if let Ok(Some(row)) = rows.next().await {
                row.get(0).unwrap_or(0)
            } else {
                0
            }
        } else {
            let mut rows = conn
                .query("SELECT COUNT(*) FROM audit_log", ())
                .await
                .map_err(|e| format!("Count audit_log failed: {}", e))?;
            if let Ok(Some(row)) = rows.next().await {
                row.get(0).unwrap_or(0)
            } else {
                0
            }
        };
        Ok(count)
    }

    /// Retrieves paginated audit log entries documenting system administrative actions.
    ///
    /// CONTRACT:
    ///  - Precondition: `limit` capped at 500 rows maximum to prevent memory exhaustion.
    ///  - Keyset cursor: If `before_id` is provided, executes an O(1) B-tree seek (`WHERE id < ?1 ORDER BY id DESC LIMIT ?2`).
    ///    Otherwise falls back to standard offset pagination (`LIMIT ?1 OFFSET ?2`).
    ///  - Returns: `Result<Vec<AuditRecord>, String>` containing historical audit rows.
    ///  - Side effects: None (read-only SQLite query).
    ///  - Idempotency: Yes.
    pub async fn query_audit_log_cursor(
        limit: usize,
        offset: usize,
        before_id: Option<i64>,
        search: Option<&str>,
    ) -> Result<Vec<AuditRecord>, String> {
        let (records, _) =
            Self::query_audit_log_cursor_lookahead(limit, offset, before_id, search).await?;
        Ok(records)
    }

    /// Keyset/offset audit query fetching `limit + 1` rows to determine `has_more` in a single DB roundtrip.
    pub async fn query_audit_log_cursor_lookahead(
        limit: usize,
        offset: usize,
        before_id: Option<i64>,
        search: Option<&str>,
    ) -> Result<(Vec<AuditRecord>, bool), String> {
        let conn = Self::get_conn().await?;
        let safe_limit = limit.clamp(1, 500);
        let query_limit = (safe_limit + 1) as i64;

        let mut rows = if let Some(cursor_id) = before_id {
            if let Some(q) = search {
                let pattern = format!("%{}%", q);
                conn.query(
                    "SELECT id, timestamp, actor, action, target, details \
                     FROM audit_log WHERE id < ?1 AND (actor LIKE ?2 OR action LIKE ?2 OR target LIKE ?2 OR details LIKE ?2) \
                     ORDER BY id DESC LIMIT ?3",
                    libsql::params![cursor_id, pattern, query_limit],
                )
                .await
                .map_err(|e| format!("Query audit_log failed: {}", e))?
            } else {
                conn.query(
                    "SELECT id, timestamp, actor, action, target, details \
                     FROM audit_log WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
                    libsql::params![cursor_id, query_limit],
                )
                .await
                .map_err(|e| format!("Query audit_log failed: {}", e))?
            }
        } else {
            let safe_offset = offset.min(10_000) as i64;
            if let Some(q) = search {
                let pattern = format!("%{}%", q);
                conn.query(
                    "SELECT id, timestamp, actor, action, target, details \
                     FROM audit_log WHERE (actor LIKE ?1 OR action LIKE ?1 OR target LIKE ?1 OR details LIKE ?1) \
                     ORDER BY id DESC LIMIT ?2 OFFSET ?3",
                    libsql::params![pattern, query_limit, safe_offset],
                )
                .await
                .map_err(|e| format!("Query audit_log failed: {}", e))?
            } else {
                conn.query(
                    "SELECT id, timestamp, actor, action, target, details \
                     FROM audit_log ORDER BY id DESC LIMIT ?1 OFFSET ?2",
                    libsql::params![query_limit, safe_offset],
                )
                .await
                .map_err(|e| format!("Query audit_log failed: {}", e))?
            }
        };

        let mut records = Vec::with_capacity(safe_limit + 1);
        while let Ok(Some(row)) = rows.next().await {
            let id: i64 = row.get(0).map_err(|e| e.to_string())?;
            let timestamp: i64 = row.get(1).unwrap_or(0);
            let actor: String = row.get(2).map_err(|e| e.to_string())?;
            let action: String = row.get(3).map_err(|e| e.to_string())?;
            let target: String = row.get(4).map_err(|e| e.to_string())?;
            let details: Option<String> = row.get(5).ok();

            records.push(AuditRecord {
                id,
                timestamp,
                actor,
                action,
                target,
                details,
            });
        }

        let has_more = records.len() > safe_limit;
        if has_more {
            records.truncate(safe_limit);
        }

        Ok((records, has_more))
    }

    /// Prunes audit log entries older than `older_than_unix` seconds (retention cleanup).
    pub async fn cleanup_old_audit_logs(older_than_unix: i64) -> Result<u64, String> {
        let conn = Self::get_conn().await?;
        let deleted = conn
            .execute(
                "DELETE FROM audit_log WHERE timestamp < ?1",
                [older_than_unix],
            )
            .await
            .map_err(|e| format!("Failed to prune old audit logs: {}", e))?;
        Ok(deleted)
    }

    /// Legacy offset-based query wrapper for audit logs.
    pub async fn query_audit_log(limit: usize, offset: usize) -> Result<Vec<AuditRecord>, String> {
        Self::query_audit_log_cursor(limit, offset, None, None).await
    }

    // ─── Cluster P2P Mesh Management ──────────────────────────────────────────
    // Coordinates zero-config peer-to-peer discovery, mutual TLS/HMAC pairings, and state synchronization.
}
