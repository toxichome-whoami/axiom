use std::time::{SystemTime, UNIX_EPOCH};

use super::MetadataStore;

impl MetadataStore {
    /// Persists or updates an IP ban record in SQLite.
    pub async fn save_ip_ban(ip: &str, reason: &str, expires_at: i64) -> Result<(), String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        conn.execute(
            "INSERT INTO ip_bans (ip, reason, banned_at, expires_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(ip) DO UPDATE SET reason = ?2, banned_at = ?3, expires_at = ?4",
            libsql::params![ip, reason, now_unix, expires_at],
        )
        .await
        .map_err(|e| format!("Failed to save IP ban for {}: {}", ip, e))?;

        Ok(())
    }

    /// Removes an IP ban record from SQLite.
    pub async fn remove_ip_ban(ip: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;
        let affected = conn
            .execute("DELETE FROM ip_bans WHERE ip = ?1", [ip])
            .await
            .map_err(|e| format!("Failed to delete IP ban for {}: {}", ip, e))?;
        Ok(affected > 0)
    }

    /// Loads all active IP bans (non-expired or permanent where expires_at == 0) from SQLite.
    pub async fn load_active_ip_bans() -> Result<Vec<(String, String, i64)>, String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let mut rows = conn
            .query(
                "SELECT ip, reason, expires_at FROM ip_bans WHERE expires_at == 0 OR expires_at > ?1",
                [now_unix],
            )
            .await
            .map_err(|e| format!("Failed to query active IP bans: {}", e))?;

        let mut bans = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let ip: String = row.get(0).unwrap_or_default();
            let reason: String = row.get(1).unwrap_or_default();
            let expires_at: i64 = row.get(2).unwrap_or_default();
            bans.push((ip, reason, expires_at));
        }

        Ok(bans)
    }

    /// Persists or updates an API key suspension record in SQLite.
    pub async fn save_key_ban(key_name: &str, reason: &str, expires_at: i64) -> Result<(), String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        conn.execute(
            "INSERT INTO key_bans (key_name, reason, banned_at, expires_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(key_name) DO UPDATE SET reason = ?2, banned_at = ?3, expires_at = ?4",
            libsql::params![key_name, reason, now_unix, expires_at],
        )
        .await
        .map_err(|e| format!("Failed to save key ban for {}: {}", key_name, e))?;

        Ok(())
    }

    /// Removes an API key suspension record from SQLite.
    pub async fn remove_key_ban(key_name: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;
        let affected = conn
            .execute("DELETE FROM key_bans WHERE key_name = ?1", [key_name])
            .await
            .map_err(|e| format!("Failed to delete key ban for {}: {}", key_name, e))?;
        Ok(affected > 0)
    }

    /// Loads all active API key suspensions (non-expired or permanent where expires_at == 0) from SQLite.
    pub async fn load_active_key_bans() -> Result<Vec<(String, String, i64)>, String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let mut rows = conn
            .query(
                "SELECT key_name, reason, expires_at FROM key_bans WHERE expires_at == 0 OR expires_at > ?1",
                [now_unix],
            )
            .await
            .map_err(|e| format!("Failed to query active key bans: {}", e))?;

        let mut bans = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let key_name: String = row.get(0).unwrap_or_default();
            let reason: String = row.get(1).unwrap_or_default();
            let expires_at: i64 = row.get(2).unwrap_or_default();
            bans.push((key_name, reason, expires_at));
        }

        Ok(bans)
    }

    /// Purges expired IP and key bans from SQLite.
    pub async fn cleanup_expired_bans() -> Result<(), String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let _ = conn
            .execute(
                "DELETE FROM ip_bans WHERE expires_at > 0 AND expires_at <= ?1",
                [now_unix],
            )
            .await;
        let _ = conn
            .execute(
                "DELETE FROM key_bans WHERE expires_at > 0 AND expires_at <= ?1",
                [now_unix],
            )
            .await;

        Ok(())
    }

    // ─── Blob Capability Ticket Management ─────────────────────────────────
    // Persistent tracking and revocation registry for pre-signed blob access capability tickets.
}
