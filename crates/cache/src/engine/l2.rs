/*
 * Persistent L2 cache tier backed by libsql/SQLite or Turso.
 * Owned by: cache (engine)
 * Key deps: libsql, bytes, tokio
 * Invariants: Transient query cache and session keys bypass L2 storage.
 */

use bytes::Bytes;
use tokio::sync::OnceCell;

use super::stats::Durability;

static L2_CONN: OnceCell<libsql::Connection> = OnceCell::const_new();

pub(crate) async fn init_l2(l2_url: &str, l2_token: &str) -> Result<(), String> {
    if l2_url.is_empty() {
        return Ok(());
    }

    let db_res = if l2_url.starts_with("http") || l2_url.starts_with("libsql") {
        libsql::Builder::new_remote(l2_url.to_string(), l2_token.to_string())
            .build()
            .await
    } else {
        let path = l2_url.strip_prefix("file:").unwrap_or(l2_url);
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        libsql::Builder::new_local(path).build().await
    };

    let db = db_res.map_err(|e| format!("Failed to build L2 cache database: {}", e))?;
    let conn = db
        .connect()
        .map_err(|e| format!("Failed to connect to L2 cache: {}", e))?;

    // Initialize persistent AOF cache table
    conn.execute(
        "CREATE TABLE IF NOT EXISTS cache_aof (
            key TEXT PRIMARY KEY,
            value BLOB NOT NULL,
            expires_at INTEGER NOT NULL,
            durability TEXT NOT NULL
        )",
        (),
    )
    .await
    .map_err(|e| format!("Failed to create cache_aof table: {}", e))?;

    let _ = L2_CONN.set(conn);
    Ok(())
}

/// Looks up a non-expired entry in L2 storage.
/// Returns `(value, expires_at, durability)`.
pub(crate) async fn get_l2(key: &str, now: u64) -> Option<(Bytes, u64, Durability)> {
    let conn = L2_CONN.get()?;
    let query =
        "SELECT value, expires_at, durability FROM cache_aof WHERE key = ?1 AND expires_at > ?2";
    if let Ok(mut rows) = conn.query(query, libsql::params![key, now as i64]).await {
        if let Ok(Some(row)) = rows.next().await {
            if let Ok(blob) = row.get::<Vec<u8>>(0) {
                let expires_at = row.get::<i64>(1).unwrap_or(0) as u64;
                let durability_str: String = row.get(2).unwrap_or_default();
                let durability = match durability_str.as_str() {
                    "journaled" => Durability::Journaled,
                    "snapshot" => Durability::Snapshot,
                    "journaled_and_snapshot" => Durability::JournaledAndSnapshot,
                    _ => Durability::MemoryOnly,
                };
                return Some((Bytes::from(blob), expires_at, durability));
            }
        }
    }
    None
}

pub(crate) fn durable(durability: Durability) -> bool {
    matches!(
        durability,
        Durability::Journaled | Durability::Snapshot | Durability::JournaledAndSnapshot
    )
}

pub(crate) async fn put_l2(key: &str, value: &[u8], expires_at: u64, durability: Durability) {
    if let Some(conn) = L2_CONN.get() {
        let dur_str = match durability {
            Durability::Journaled => "journaled",
            Durability::Snapshot => "snapshot",
            Durability::JournaledAndSnapshot => "journaled_and_snapshot",
            _ => "memory_only",
        };

        let _ = conn
            .execute(
                "INSERT INTO cache_aof (key, value, expires_at, durability) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(key) DO UPDATE SET value = ?2, expires_at = ?3, durability = ?4",
                libsql::params![key.to_string(), value.to_vec(), expires_at as i64, dur_str],
            )
            .await;
    }
}

pub(crate) async fn delete_l2(key: &str) {
    if let Some(conn) = L2_CONN.get() {
        let _ = conn
            .execute("DELETE FROM cache_aof WHERE key = ?1", [key])
            .await;
    }
}

pub(crate) async fn sweep_l2(now: u64) {
    if let Some(conn) = L2_CONN.get() {
        let _ = conn
            .execute(
                "DELETE FROM cache_aof WHERE expires_at <= ?1",
                libsql::params![now as i64],
            )
            .await;
    }
}

pub(crate) async fn flush_l2() {
    if let Some(conn) = L2_CONN.get() {
        let _ = conn
            .execute(
                "DELETE FROM cache_aof WHERE key NOT LIKE 'rl:%' AND key NOT LIKE 'ticket:revoked:%' AND key NOT LIKE 'ban:%'",
                (),
            )
            .await;
    }
}

pub(crate) async fn flush_all_l2() {
    if let Some(conn) = L2_CONN.get() {
        let _ = conn.execute("DELETE FROM cache_aof", ()).await;
    }
}

pub(crate) fn has_l2() -> bool {
    L2_CONN.get().is_some()
}
