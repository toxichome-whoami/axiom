use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::*;

use super::MetadataStore;

impl MetadataStore {
    /// Creates a new API key, persists BLAKE3 hash to SQLite, and returns generated secret.
    pub async fn create_key(
        name: &str,
        role_name: Option<&str>,
        custom_secret: Option<&str>,
        rate_limit: i64,
        expires_at: Option<i64>,
    ) -> Result<String, String> {
        let conn = Self::get_conn().await?;

        let secret = match custom_secret {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => uuid::Uuid::new_v4().to_string().replace('-', ""),
        };

        let secret_hash = blake3::hash(secret.as_bytes());
        let hash_blob = secret_hash.as_bytes().to_vec();

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let clean_role: Option<&str> = role_name.map(|s| s.trim()).filter(|s| !s.is_empty());

        conn.execute(
            "INSERT INTO api_keys (name, secret_hash, role_name, rate_limit, expires_at, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            libsql::params![
                name,
                hash_blob,
                clean_role,
                rate_limit,
                expires_at,
                now_unix
            ],
        )
        .await
        .map_err(|e| format!("Failed to create API key: {}", e))?;

        let _ = conn
            .execute(
                "INSERT INTO audit_log (timestamp, actor, action, target, details) \
             VALUES (?1, 'admin', 'key.create', ?2, ?3)",
                libsql::params![
                    now_unix,
                    name,
                    format!("role={}", clean_role.unwrap_or("none"))
                ],
            )
            .await;

        drop(conn);
        Self::sync_snapshot().await?;

        Ok(secret)
    }

    /// Rotates the secret for an existing API key, updates its BLAKE3 hash, and publishes the new snapshot.
    /// CONTRACT:
    ///  - Precondition: Key with `name` must exist in `api_keys` table.
    ///  - Returns new plaintext secret string.
    ///  - Side effects: Modifies `api_keys` row, appends to `audit_log`, and triggers `sync_snapshot`.
    ///  - Idempotent: No (generates a new unique secret on each call).
    pub async fn rotate_key(name: &str) -> Result<String, String> {
        let conn = Self::get_conn().await?;

        // Verify key exists
        let mut rows = conn
            .query("SELECT name FROM api_keys WHERE name = ?1", [name])
            .await
            .map_err(|e| format!("Database query error: {}", e))?;

        if rows.next().await.map_err(|e| e.to_string())?.is_none() {
            return Err(format!("API key '{}' not found", name));
        }

        let new_secret = uuid::Uuid::new_v4().to_string().replace('-', "");
        let secret_hash = blake3::hash(new_secret.as_bytes());
        let hash_blob = secret_hash.as_bytes().to_vec();

        conn.execute(
            "UPDATE api_keys SET secret_hash = ?1 WHERE name = ?2",
            libsql::params![hash_blob, name],
        )
        .await
        .map_err(|e| format!("Failed to update secret hash: {}", e))?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let _ = conn
            .execute(
                "INSERT INTO audit_log (timestamp, actor, action, target, details) \
             VALUES (?1, 'admin', 'key.rotate', ?2, 'Secret regenerated')",
                libsql::params![now_unix, name],
            )
            .await;

        drop(conn);
        Self::sync_snapshot().await?;

        Ok(new_secret)
    }

    /// Deletes an API key by name and refreshes the in-memory snapshot.
    pub async fn delete_key(name: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let affected = conn
            .execute("DELETE FROM api_keys WHERE name = ?1", [name])
            .await
            .map_err(|e| format!("Failed to delete API key: {}", e))?;

        if affected > 0 {
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;

            let _ = conn
                .execute(
                    "INSERT INTO audit_log (timestamp, actor, action, target, details) \
                 VALUES (?1, 'admin', 'key.delete', ?2, NULL)",
                    libsql::params![now_unix, name],
                )
                .await;
        }

        drop(conn);
        Self::sync_snapshot().await?;

        Ok(affected > 0)
    }

    /// Updates an existing API key's role, rate limit, or expiration timestamp.
    pub async fn update_key(
        name: &str,
        role_name: Option<Option<&str>>,
        rate_limit: Option<i64>,
        expires_at: Option<Option<i64>>,
    ) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let mut rows = conn
            .query(
                "SELECT role_name, rate_limit, expires_at FROM api_keys WHERE name = ?1",
                [name],
            )
            .await
            .map_err(|e| format!("Database query error: {}", e))?;

        let (existing_role, existing_rl, existing_exp) =
            match rows.next().await.map_err(|e| e.to_string())? {
                Some(row) => {
                    let r: Option<String> =
                        row.get(0).ok().filter(|s: &String| !s.trim().is_empty());
                    let rl: i64 = row.get(1).unwrap_or(0);
                    let exp: Option<i64> = row.get(2).ok();
                    (r, rl, exp)
                }
                None => return Ok(false),
            };

        let new_role = match role_name {
            Some(opt) => opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            None => existing_role,
        };
        let new_rl = rate_limit.unwrap_or(existing_rl);
        let new_exp = match expires_at {
            Some(opt) => opt,
            None => existing_exp,
        };

        // If role specified, verify it exists
        if let Some(ref r) = new_role {
            let mut role_rows = conn
                .query("SELECT name FROM roles WHERE name = ?1", [r.as_str()])
                .await
                .map_err(|e| format!("Database query error: {}", e))?;
            if role_rows.next().await.map_err(|e| e.to_string())?.is_none() {
                return Err(format!("Role '{}' does not exist", r));
            }
        }

        conn.execute(
            "UPDATE api_keys SET role_name = ?1, rate_limit = ?2, expires_at = ?3 WHERE name = ?4",
            libsql::params![new_role.clone(), new_rl, new_exp, name],
        )
        .await
        .map_err(|e| format!("Failed to update API key: {}", e))?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let _ = conn
            .execute(
                "INSERT INTO audit_log (timestamp, actor, action, target, details) \
                 VALUES (?1, 'cli', 'key.update', ?2, ?3)",
                libsql::params![
                    now_unix,
                    name,
                    format!("role={:?}, rate_limit={}", new_role, new_rl)
                ],
            )
            .await;

        drop(conn);
        Self::sync_snapshot().await?;

        Ok(true)
    }

    /// Lists all registered API keys (without disclosing secret hashes).
    pub async fn list_keys() -> Result<Vec<ApiKeyRecord>, String> {
        let conn = Self::get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT name, role_name, rate_limit, expires_at, created_at FROM api_keys ORDER BY created_at DESC",
                (),
            )
            .await
            .map_err(|e| e.to_string())?;

        let mut keys = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let name: String = row.get(0).map_err(|e| e.to_string())?;
            let role_name: Option<String> =
                row.get(1).ok().filter(|s: &String| !s.trim().is_empty());
            let rate_limit: i64 = row.get(2).unwrap_or(0);
            let expires_at: Option<i64> = row.get(3).ok();
            let created_at: i64 = row.get(4).unwrap_or(0);

            keys.push(ApiKeyRecord {
                name,
                secret_hash: Vec::new(), // Redacted for security
                role_name,
                rate_limit,
                expires_at,
                created_at,
            });
        }
        Ok(keys)
    }
}
