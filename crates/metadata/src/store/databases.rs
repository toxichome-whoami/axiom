use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::*;

use super::MetadataStore;

impl MetadataStore {
    /// Evaluates if two database connection strings refer to the same underlying database target.
    ///
    /// Invariant: Protocol aliases (e.g. postgresql:// vs postgres://, mysql:// vs mariadb://)
    /// and trailing slashes are canonicalized.
    pub fn urls_match(url1: &str, url2: &str) -> bool {
        let u1 = url1.trim().trim_end_matches('/');
        let u2 = url2.trim().trim_end_matches('/');
        if u1.eq_ignore_ascii_case(u2) {
            return true;
        }

        fn canonicalize_scheme(s: &str) -> &str {
            if let Some(rest) = s.strip_prefix("postgresql://") {
                rest
            } else if let Some(rest) = s.strip_prefix("postgres://") {
                rest
            } else if let Some(rest) = s.strip_prefix("mariadb://") {
                rest
            } else if let Some(rest) = s.strip_prefix("mysql://") {
                rest
            } else if let Some(rest) = s.strip_prefix("sqlserver://") {
                rest
            } else if let Some(rest) = s.strip_prefix("mssql://") {
                rest
            } else if let Some(rest) = s.strip_prefix("clickhouse+https://") {
                rest
            } else if let Some(rest) = s.strip_prefix("clickhouse://") {
                rest
            } else {
                s
            }
        }

        let c1 = canonicalize_scheme(u1);
        let c2 = canonicalize_scheme(u2);
        c1.eq_ignore_ascii_case(c2)
    }

    /// Adds or updates a target database configuration and refreshes the snapshot.
    /// CONTRACT:
    ///  - Precondition: `alias` non-empty identifier; `url` valid connection string.
    ///  - Side effects: Writes to SQLite `databases` table, logs audit event, updates ArcSwap snapshot.
    ///  - Idempotent: Yes (upsert behavior).
    pub async fn add_database(
        alias: &str,
        url: &str,
        engine: Option<&str>,
        pool_min: Option<i64>,
        pool_max: Option<i64>,
        old_alias: Option<&str>,
    ) -> Result<(), String> {
        let conn = Self::get_conn().await?;
        let key = super::database_crypto::get_or_create_key(&conn).await?;

        let lookup_alias = old_alias.unwrap_or(alias);

        // If URL is empty or masked, fetch the existing URL from the database for lookup_alias
        let effective_url = if url.trim().is_empty() || url.contains('•') {
            let mut rows = conn
                .query("SELECT url FROM databases WHERE alias = ?1", [lookup_alias])
                .await
                .map_err(|e| format!("Database query error: {}", e))?;
            if let Ok(Some(row)) = rows.next().await {
                let stored: String = row
                    .get(0)
                    .map_err(|e| format!("Failed to read existing url: {}", e))?;
                super::database_crypto::decrypt_url(&key, &stored)?
            } else {
                return Err(
                    "Database connection URL cannot be empty for a new database".to_string()
                );
            }
        } else {
            url.to_string()
        };

        // Enforce uniqueness: Reject if another database alias is already using this same URL
        let mut check_rows = conn
            .query(
                "SELECT alias, url FROM databases WHERE alias != ?1 AND alias != ?2",
                [alias, lookup_alias],
            )
            .await
            .map_err(|e| format!("Database query error: {}", e))?;
        while let Ok(Some(row)) = check_rows.next().await {
            let other_alias: String = row.get(0).unwrap_or_default();
            let other_stored: String = row.get(1).unwrap_or_default();
            let other_url = super::database_crypto::decrypt_url(&key, &other_stored)?;
            if Self::urls_match(&other_url, &effective_url) {
                return Err(format!(
                    "This database connection URL is already registered under alias '{}'",
                    other_alias
                ));
            }
        }

        // Dialect inference if not explicitly provided
        let engine_dialect = if let Some(e) = engine {
            e.to_string()
        } else if effective_url.starts_with("postgres") {
            "postgres".to_string()
        } else if effective_url.starts_with("mysql") || effective_url.starts_with("mariadb") {
            "mysql".to_string()
        } else if effective_url.starts_with("mssql") || effective_url.starts_with("sqlserver") {
            "mssql".to_string()
        } else if effective_url.starts_with("clickhouse") {
            "clickhouse".to_string()
        } else {
            "sqlite".to_string()
        };

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        if let Some(old) = old_alias {
            if old != alias {
                let _ = conn
                    .execute("DELETE FROM databases WHERE alias = ?1", [old])
                    .await;
                let _ = conn
                    .execute(
                        "UPDATE permissions SET database = ?1 WHERE database = ?2",
                        libsql::params![alias, old],
                    )
                    .await;
            }
        }

        let encrypted_url = super::database_crypto::encrypt_url(&key, &effective_url)?;
        conn.execute(
            "INSERT OR REPLACE INTO databases (alias, url, engine, pool_min, pool_max, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            libsql::params![
                alias,
                encrypted_url.as_str(),
                engine_dialect.as_str(),
                pool_min.unwrap_or(1),
                pool_max.unwrap_or(10),
                now_unix
            ],
        )
        .await
        .map_err(|e| format!("Failed to register database: {}", e))?;

        // Audit log entry for tracking infrastructure modifications
        let _ = conn
            .execute(
                "INSERT INTO audit_log (timestamp, actor, action, target, details) \
             VALUES (?1, 'admin', 'db.add', ?2, ?3)",
                libsql::params![now_unix, alias, format!("engine={}", engine_dialect)],
            )
            .await;

        drop(conn);
        Self::sync_snapshot().await?;

        Ok(())
    }

    /// Updates an existing database configuration (or renames its alias).
    pub async fn update_database(
        alias: &str,
        new_alias: Option<&str>,
        url: Option<&str>,
        engine: Option<&str>,
        pool_min: Option<i64>,
        pool_max: Option<i64>,
    ) -> Result<(), String> {
        let effective_alias = new_alias.unwrap_or(alias);
        let effective_url = url.unwrap_or("");
        Self::add_database(
            effective_alias,
            effective_url,
            engine,
            pool_min,
            pool_max,
            Some(alias),
        )
        .await
    }

    /// Removes a registered database configuration and removes it from the snapshot.
    /// CONTRACT:
    ///  - Side effects: Deletes from `databases` table, logs audit event, updates snapshot.
    ///  - Idempotent: Yes.
    pub async fn delete_database(alias: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let affected = conn
            .execute("DELETE FROM databases WHERE alias = ?1", [alias])
            .await
            .map_err(|e| format!("Failed to delete database: {}", e))?;

        if affected > 0 {
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;

            let _ = conn
                .execute(
                    "INSERT INTO audit_log (timestamp, actor, action, target, details) \
                 VALUES (?1, 'admin', 'db.delete', ?2, NULL)",
                    libsql::params![now_unix, alias],
                )
                .await;
        }

        drop(conn);
        Self::sync_snapshot().await?;

        Ok(affected > 0)
    }

    /// Lists all configured databases from the metadata store.
    /// CONTRACT:
    ///  - Returns list of DatabaseRecord models.
    ///  - Invariant: Connection URL credentials are masked/skipped during serialization.
    pub async fn list_databases() -> Result<Vec<DatabaseRecord>, String> {
        let conn = Self::get_conn().await?;
        let key = super::database_crypto::get_or_create_key(&conn).await?;
        let mut rows = conn
            .query(
                "SELECT alias, url, engine, pool_min, pool_max, created_at FROM databases ORDER BY alias ASC",
                (),
            )
            .await
            .map_err(|e| e.to_string())?;

        let mut databases = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let alias: String = row.get(0).map_err(|e| e.to_string())?;
            let stored_url: String = row.get(1).map_err(|e| e.to_string())?;
            let url = super::database_crypto::decrypt_url(&key, &stored_url)?;
            let engine: String = row.get(2).map_err(|e| e.to_string())?;
            let pool_min: i64 = row.get(3).unwrap_or(1);
            let pool_max: i64 = row.get(4).unwrap_or(10);
            let created_at: i64 = row.get(5).unwrap_or(0);

            databases.push(DatabaseRecord {
                alias,
                url,
                engine,
                pool_min,
                pool_max,
                created_at,
            });
        }
        Ok(databases)
    }

    /// Encrypts any legacy plaintext database URLs already stored in SQLite.
    pub(super) async fn migrate_plaintext_database_urls(conn: &libsql::Connection) -> Result<(), String> {
        let key = super::database_crypto::get_or_create_key(conn).await?;
        let mut rows = conn
            .query("SELECT alias, url FROM databases", ())
            .await
            .map_err(|e| format!("Failed to query databases for encryption migration: {}", e))?;

        let mut pending = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let alias: String = row.get(0).map_err(|e| e.to_string())?;
            let stored_url: String = row.get(1).map_err(|e| e.to_string())?;
            if !super::database_crypto::is_encrypted_url(&stored_url) {
                pending.push((alias, stored_url));
            }
        }
        drop(rows);

        for (alias, stored_url) in pending {
            let encrypted_url = super::database_crypto::encrypt_url(&key, &stored_url)?;
            conn.execute(
                "UPDATE databases SET url = ?1 WHERE alias = ?2",
                libsql::params![encrypted_url, alias.as_str()],
            )
            .await
            .map_err(|e| format!("Failed to encrypt database URL for '{}': {}", alias, e))?;
            tracing::info!("Encrypted legacy plaintext database URL for alias '{}'", alias);
        }
        Ok(())
    }

    // ─── Human User (Admin) Management ─────────────────────────────────────
}
