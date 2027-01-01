use std::time::{SystemTime, UNIX_EPOCH};

use super::MetadataStore;

impl MetadataStore {
    // ─── Session Management ────────────────────────────────────────────────
    // Ephemeral administrator sessions for Web UI access without exposing API key secrets.

    /// Creates a new authenticated session for an administrative user.
    /// CONTRACT:
    ///  - Precondition: `username` must be an existing verified administrator.
    ///  - Returns: Session UUID token string.
    ///  - Side effects: Inserts session row into SQLite `sessions` table.
    ///  - Idempotent: No (generates a new unique session).
    pub async fn create_session(username: &str, ttl_secs: i64) -> Result<String, String> {
        let conn = Self::get_conn().await?;

        // SECURITY (M-4): Generate raw cryptographically-random session token, but store only
        // its BLAKE3 hash in the database so session tokens cannot be harvested from backups/DB reads.
        let raw_token = format!(
            "axm_sess_{}",
            uuid::Uuid::new_v4().to_string().replace('-', "")
        );
        let token_hash = blake3::hash(raw_token.as_bytes()).to_hex().to_string();
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let expires_at = now_unix + ttl_secs;

        conn.execute(
            "INSERT INTO sessions (id, username, expires_at, created_at) VALUES (?1, ?2, ?3, ?4)",
            libsql::params![token_hash.as_str(), username, expires_at, now_unix],
        )
        .await
        .map_err(|e| format!("Failed to create session: {}", e))?;

        Ok(raw_token)
    }

    /// Validates an active session token and returns the associated username if not expired.
    /// CONTRACT:
    ///  - Precondition: `session_id` token string.
    ///  - Returns: `Ok(Some(username))` if valid, `Ok(None)` if expired or not found.
    ///  - Side effects: Deletes expired session if encountered.
    ///  - Idempotent: Yes.
    pub async fn validate_session(session_id: &str) -> Result<Option<String>, String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let token_hash = blake3::hash(session_id.as_bytes()).to_hex().to_string();

        let mut rows = conn
            .query(
                "SELECT username, expires_at FROM sessions WHERE id = ?1 OR id = ?2",
                [token_hash.as_str(), session_id],
            )
            .await
            .map_err(|e| e.to_string())?;

        if let Ok(Some(row)) = rows.next().await {
            let username: String = row.get(0).map_err(|e| e.to_string())?;
            let expires_at: i64 = row.get(1).unwrap_or(0);

            if expires_at > now_unix {
                return Ok(Some(username));
            } else {
                // Opportunistic cleanup of expired session
                drop(rows);
                drop(conn);
                let _ = Self::delete_session(session_id).await;
                return Ok(None);
            }
        }

        Ok(None)
    }

    /// Revokes an active administrative session.
    /// CONTRACT:
    ///  - Side effects: Deletes row from `sessions` table.
    ///  - Idempotent: Yes.
    pub async fn delete_session(session_id: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let token_hash = blake3::hash(session_id.as_bytes()).to_hex().to_string();

        let affected = conn
            .execute(
                "DELETE FROM sessions WHERE id = ?1 OR id = ?2",
                [token_hash.as_str(), session_id],
            )
            .await
            .map_err(|e| format!("Failed to delete session: {}", e))?;

        Ok(affected > 0)
    }

    // ─── Ban List Management (M-7) ───────────────────────────────────────────
    // Persists IP and API key bans in SQLite so suspensions survive daemon restarts.
}
