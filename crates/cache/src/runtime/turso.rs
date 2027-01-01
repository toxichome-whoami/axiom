/*
 * Turso/libsql persistent cache backend for rate limiting and query caching.
 * Owned by: cache (runtime)
 * Key deps: libsql, tokio, bytes
 * Invariants: Falls back to MemoryCache when the Turso connection is not initialized.
 */

use tokio::sync::OnceCell;

use super::memory::MemoryCache;
use super::now_secs;

static TURSO_DB: OnceCell<libsql::Connection> = OnceCell::const_new();

pub struct TursoCache;

impl TursoCache {
    pub async fn init(
        url: &str,
        token: &str,
    ) -> Result<Option<tokio::task::JoinHandle<()>>, Box<dyn std::error::Error>> {
        let db = if url.starts_with("http") || url.starts_with("libsql") {
            libsql::Builder::new_remote(url.to_string(), token.to_string())
                .build()
                .await?
        } else {
            let path = url.strip_prefix("file:").unwrap_or(url);
            if let Some(parent) = std::path::Path::new(path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            libsql::Builder::new_local(path).build().await?
        };

        let conn = db.connect()?;

        // Initialize tables
        conn.execute(
            "CREATE TABLE IF NOT EXISTS rate_limits (
                ip TEXT PRIMARY KEY,
                hits INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            )",
            (),
        )
        .await?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS penalties (
                ip TEXT PRIMARY KEY,
                violations INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            )",
            (),
        )
        .await?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS query_cache (
                key TEXT PRIMARY KEY,
                value BLOB NOT NULL,
                expires_at INTEGER NOT NULL
            )",
            (),
        )
        .await?;

        let _ = TURSO_DB.set(conn);

        // Start cleanup daemon
        let handle = tokio::spawn(async move {
            let Some(conn) = TURSO_DB.get() else {
                return;
            };
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                interval.tick().await;
                let now = now_secs() as i64;
                let _ = conn
                    .execute(
                        "DELETE FROM rate_limits WHERE expires_at < ?1",
                        libsql::params![now],
                    )
                    .await;
                let _ = conn
                    .execute(
                        "DELETE FROM penalties WHERE expires_at < ?1",
                        libsql::params![now],
                    )
                    .await;
                let _ = conn
                    .execute(
                        "DELETE FROM query_cache WHERE expires_at < ?1",
                        libsql::params![now],
                    )
                    .await;
            }
        });
        Ok(Some(handle))
    }

    pub async fn check_rate_limit(
        client_ip: &str,
        window: u32,
        limit: u32,
        _burst: u32,
        penalty_cooldown: u32,
        penalty_threshold: u32,
    ) -> (bool, u32) {
        let Some(conn) = TURSO_DB.get() else {
            return MemoryCache::check_rate_limit(
                &format!("rl:ip:{}", client_ip),
                window,
                limit,
                &format!("penalty:{}", client_ip),
                _burst,
                penalty_cooldown,
                penalty_threshold,
            )
            .await;
        };

        let now = now_secs() as i64;
        let expires_at = now + window as i64;
        let penalty_expires = now + penalty_cooldown as i64;

        // Check if IP is currently banned
        if let Ok(mut rows) = conn
            .query(
                "SELECT violations FROM penalties WHERE ip = ?1 AND expires_at > ?2",
                libsql::params![client_ip.to_string(), now],
            )
            .await
        {
            if let Ok(Some(row)) = rows.next().await {
                let violations: i32 = row.get(0).unwrap_or(0);
                if violations >= penalty_threshold as i32 {
                    return (true, 0);
                }
            }
        }

        // Increment hit count
        let _ = conn
            .execute(
                "INSERT INTO rate_limits (ip, hits, expires_at) \n             VALUES (?1, 1, ?2) \n             ON CONFLICT(ip) DO UPDATE SET \n             hits = CASE WHEN expires_at < ?3 THEN 1 ELSE hits + 1 END,\n             expires_at = CASE WHEN expires_at < ?3 THEN ?2 ELSE expires_at END",
                libsql::params![client_ip.to_string(), expires_at, now],
            )
            .await;

        let mut hits = 1;
        if let Ok(mut rows) = conn
            .query(
                "SELECT hits FROM rate_limits WHERE ip = ?1",
                libsql::params![client_ip.to_string()],
            )
            .await
        {
            if let Ok(Some(row)) = rows.next().await {
                hits = row.get(0).unwrap_or(1);
            }
        }

        if hits > limit as i32 {
            // Apply penalty
            let _ = conn
                .execute(
                    "INSERT INTO penalties (ip, violations, expires_at)\n                 VALUES (?1, 1, ?2)\n                 ON CONFLICT(ip) DO UPDATE SET \n                 violations = CASE WHEN expires_at < ?3 THEN 1 ELSE violations + 1 END,\n                 expires_at = CASE WHEN expires_at < ?3 THEN ?2 ELSE expires_at END",
                    libsql::params![client_ip.to_string(), penalty_expires, now],
                )
                .await;
            return (true, hits as u32);
        }

        (false, hits as u32)
    }

    pub async fn get_query_cache(key: &str) -> Option<bytes::Bytes> {
        let conn = TURSO_DB.get()?;
        let now = now_secs() as i64;
        if let Ok(mut rows) = conn
            .query(
                "SELECT value FROM query_cache WHERE key = ?1 AND expires_at > ?2",
                libsql::params![key.to_string(), now],
            )
            .await
        {
            if let Ok(Some(row)) = rows.next().await {
                let bytes: Vec<u8> = row.get(0).ok()?;
                return Some(bytes::Bytes::from(bytes));
            }
        }
        None
    }

    pub async fn set_query_cache(key: &str, value: &[u8], ttl_secs: u32) {
        if let Some(conn) = TURSO_DB.get() {
            let expires_at = now_secs() as i64 + ttl_secs as i64;
            let _ = conn.execute(
                "INSERT INTO query_cache (key, value, expires_at) VALUES (?1, ?2, ?3)\n                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, expires_at = excluded.expires_at",
                 libsql::params![key.to_string(), value.to_vec(), expires_at]
            ).await;
        }
    }

    pub async fn get_all_active_query_cache() -> Vec<(String, bytes::Bytes, i64)> {
        let Some(conn) = TURSO_DB.get() else {
            return Vec::new();
        };
        let now = now_secs() as i64;
        let mut results = Vec::new();
        if let Ok(mut rows) = conn
            .query(
                "SELECT key, value, expires_at FROM query_cache WHERE expires_at > ?1",
                libsql::params![now],
            )
            .await
        {
            while let Ok(Some(row)) = rows.next().await {
                if let (Ok(key), Ok(bytes), Ok(exp)) = (
                    row.get::<String>(0),
                    row.get::<Vec<u8>>(1),
                    row.get::<i64>(2),
                ) {
                    results.push((key, bytes::Bytes::from(bytes), exp));
                }
            }
        }
        results
    }
}
