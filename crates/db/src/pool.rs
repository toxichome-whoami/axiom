/*
 * Database connection pool registry and lazy engine initialization manager.
 * Owned by: db
 * Key deps: dashmap::DashMap, tokio::sync::Mutex, crate::config, crate::db::engines
 * Invariants: Engine initialization is lazy and locked per-alias; shutdown cleanly disconnects all active pools.
 * Last structural change: Phase 0 cleanup replacing global INIT_LOCK with per-alias locks (Debt #8).
 */

use dashmap::DashMap;
use once_cell::sync::Lazy;
use std::sync::Arc;

use crate::engines::base::DatabaseEngine;
use crate::engines::clickhouse::ClickHouseDatabaseEngine;
use crate::engines::libsql::LibsqlDatabaseEngine;
use crate::engines::mssql::MssqlDatabaseEngine;
use crate::engines::mysql::MysqlDatabaseEngine;
use crate::engines::oracle::OracleDatabaseEngine;
use crate::engines::postgres::PostgresDatabaseEngine;
use crate::engines::snowflake::SnowflakeDatabaseEngine;

// ─── Engine Registry & Per-Alias Synchronization ───────────────────────────
// Active connected database engine singletons keyed by configuration alias name.
static ENGINES: Lazy<DashMap<String, Arc<dyn DatabaseEngine>>> = Lazy::new(DashMap::new);

// Per-alias mutex map. Prevents thundering-herd connection attempts on cold-start
// without creating head-of-line blocking across unrelated databases (Debt #8).
static INIT_LOCKS: Lazy<DashMap<String, Arc<tokio::sync::Mutex<()>>>> = Lazy::new(DashMap::new);

pub struct DatabasePoolManager;

impl DatabasePoolManager {
    /// Retrieves an existing engine instance or lazily initializes a new connection pool.
    /// CONTRACT:
    ///  - Precondition: `alias` corresponds to a configured entry in `config.toml`.
    ///  - Returns `Some(Arc<dyn DatabaseEngine>)` if connected or already active, `None` on failure or empty URL.
    ///  - Side effects: Initializes pool on first call and caches engine in `ENGINES`.
    ///  - Idempotent: Yes (subsequent calls return the cached Arc).
    pub async fn get_engine(alias: &str) -> Option<Arc<dyn DatabaseEngine>> {
        // Fast-path: Lock-free read for pre-initialized engines
        if let Some(engine) = ENGINES.get(alias) {
            return Some(engine.clone());
        }

        let snapshot = axiom_metadata::get_snapshot();
        let snap_db = snapshot.databases.get(alias)?;
        let default_pool_max = (std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2) as i32
            * 2)
        .clamp(4, 32);
        // Strictly honor configured pool_max if specified (> 0) to avoid socket/memory bloat;
        // fall back to adaptive default only when unspecified or <= 0.
        let pool_max = if snap_db.pool_max > 0 {
            snap_db.pool_max as i32
        } else {
            default_pool_max
        };
        let pool_min = (snap_db.pool_min as i32).clamp(0, pool_max);

        let db_config = axiom_core::config::schema::DatabaseDefConfig {
            url: snap_db.url.clone(),
            pool_min,
            pool_max,
            connection_timeout: 5,
            idle_timeout: 60,
            ..Default::default()
        };

        // Do not attempt to connect if the URL is empty
        if db_config.url.is_empty() {
            tracing::warn!(
                database = alias,
                "Database has an empty URL, skipping connection"
            );
            return None;
        }

        // Per-alias mutex avoids thundering herd on single alias without blocking other aliases
        let lock = INIT_LOCKS
            .entry(alias.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;

        // Double-check inside the lock to ensure another task didn't connect while waiting
        if let Some(engine) = ENGINES.get(alias) {
            return Some(engine.clone());
        }

        tracing::info!(database = alias, "Initializing database connection pool");

        let url = db_config.url.as_str();
        let conn_timeout =
            std::time::Duration::from_secs(db_config.connection_timeout.clamp(1, 30) as u64);

        let arc_engine: Arc<dyn DatabaseEngine> = if url.starts_with("mssql://")
            || url.starts_with("sqlserver://")
        {
            let mut engine = MssqlDatabaseEngine::new(db_config.clone());
            match tokio::time::timeout(conn_timeout, engine.connect()).await {
                Ok(Ok(())) => Arc::new(engine),
                Ok(Err(e)) => {
                    tracing::error!(database = alias, error = %e, "Failed to connect to MSSQL");
                    return None;
                }
                Err(_) => {
                    tracing::error!(database = alias, "MSSQL connection timed out");
                    return None;
                }
            }
        } else if url.starts_with("sqlite://")
            || url.starts_with("libsql://")
            || url.starts_with("file:")
            || url.starts_with("file://")
        {
            let mut engine = LibsqlDatabaseEngine::new(db_config.clone());
            match tokio::time::timeout(conn_timeout, engine.connect()).await {
                Ok(Ok(())) => Arc::new(engine),
                Ok(Err(e)) => {
                    tracing::error!(database = alias, error = %e, "Failed to connect to SQLite/Turso");
                    return None;
                }
                Err(_) => {
                    tracing::error!(database = alias, "SQLite connection timed out");
                    return None;
                }
            }
        } else if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            let mut engine = PostgresDatabaseEngine::new(db_config.clone());
            match tokio::time::timeout(conn_timeout, engine.connect()).await {
                Ok(Ok(())) => Arc::new(engine),
                Ok(Err(e)) => {
                    tracing::error!(database = alias, error = %e, "Failed to connect to Postgres");
                    return None;
                }
                Err(_) => {
                    tracing::error!(database = alias, "Postgres connection timed out");
                    return None;
                }
            }
        } else if url.starts_with("clickhouse://") || url.starts_with("clickhouse+https://") {
            let mut engine = ClickHouseDatabaseEngine::new(db_config.clone());
            match tokio::time::timeout(conn_timeout, engine.connect()).await {
                Ok(Ok(())) => Arc::new(engine),
                Ok(Err(e)) => {
                    tracing::error!(database = alias, error = %e, "Failed to connect to ClickHouse");
                    return None;
                }
                Err(_) => {
                    tracing::error!(database = alias, "ClickHouse connection timed out");
                    return None;
                }
            }
        } else if url.starts_with("mysql://") || url.starts_with("mariadb://") {
            let mut engine = MysqlDatabaseEngine::new(db_config.clone());
            match tokio::time::timeout(conn_timeout, engine.connect()).await {
                Ok(Ok(())) => Arc::new(engine),
                Ok(Err(e)) => {
                    tracing::error!(database = alias, error = %e, "Failed to connect to MySQL");
                    return None;
                }
                Err(_) => {
                    tracing::error!(database = alias, "MySQL connection timed out");
                    return None;
                }
            }
        } else if url.starts_with("snowflake://") || url.starts_with("snowflake+https://") {
            let mut engine = SnowflakeDatabaseEngine::new(db_config.clone());
            match tokio::time::timeout(conn_timeout, engine.connect()).await {
                Ok(Ok(())) => Arc::new(engine),
                Ok(Err(e)) => {
                    tracing::error!(database = alias, error = %e, "Failed to connect to Snowflake");
                    return None;
                }
                Err(_) => {
                    tracing::error!(database = alias, "Snowflake connection timed out");
                    return None;
                }
            }
        } else if url.starts_with("oracle://")
            || url.starts_with("oracle+tcp://")
            || url.starts_with("ords://")
            || url.starts_with("ords+https://")
        {
            let mut engine = OracleDatabaseEngine::new(db_config.clone());
            match tokio::time::timeout(conn_timeout, engine.connect()).await {
                Ok(Ok(())) => Arc::new(engine),
                Ok(Err(e)) => {
                    tracing::error!(database = alias, error = %e, "Failed to connect to Oracle");
                    return None;
                }
                Err(_) => {
                    tracing::error!(database = alias, "Oracle connection timed out");
                    return None;
                }
            }
        } else {
            tracing::error!(
                database = alias,
                url = url,
                "Unsupported database URL protocol"
            );
            return None;
        };

        ENGINES.insert(alias.to_string(), arc_engine.clone());

        Some(arc_engine)
    }

    /// Checks whether a database alias is defined in static config or dynamic metadata.
    pub fn is_db_configured(alias: &str) -> bool {
        if ENGINES.contains_key(alias) {
            return true;
        }
        let snapshot = axiom_metadata::get_snapshot();
        snapshot.databases.contains_key(alias)
    }

    /// Disconnects and removes an engine from the active pool registry.
    /// CONTRACT:
    ///  - Side effects: Removes entry from `ENGINES` and invokes engine `disconnect()`.
    ///  - Idempotent: Yes.
    pub async fn remove_engine(alias: &str) {
        if let Some((_, engine)) = ENGINES.remove(alias) {
            tracing::info!(
                database = alias,
                "Closing pool for dynamically removed database"
            );
            let _ = engine.disconnect().await;
        }
        INIT_LOCKS.remove(alias);
    }

    /// Tests connectivity to a raw database URL by creating a temporary engine and executing health_check.
    /// CONTRACT:
    ///  - Precondition: URL must have a supported protocol scheme.
    ///  - Enforces 5-second timeout on connection and 3-second timeout on health check query.
    ///  - Returns `Ok(dialect)` if connection and health check succeed, or `Err(reason)` on failure.
    pub async fn test_url(url: &str) -> Result<String, String> {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return Err("Database URL cannot be empty".to_string());
        }

        let db_config = axiom_core::config::schema::DatabaseDefConfig {
            url: trimmed.to_string(),
            pool_min: 1,
            pool_max: 2,
            connection_timeout: 5,
            ..Default::default()
        };

        let mut engine: Box<dyn DatabaseEngine> = if trimmed.starts_with("mssql://")
            || trimmed.starts_with("sqlserver://")
        {
            Box::new(MssqlDatabaseEngine::new(db_config))
        } else if trimmed.starts_with("sqlite://")
            || trimmed.starts_with("libsql://")
            || trimmed.starts_with("file:")
            || trimmed.starts_with("file://")
        {
            Box::new(LibsqlDatabaseEngine::new(db_config))
        } else if trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://") {
            Box::new(PostgresDatabaseEngine::new(db_config))
        } else if trimmed.starts_with("clickhouse://") || trimmed.starts_with("clickhouse+https://")
        {
            Box::new(ClickHouseDatabaseEngine::new(db_config))
        } else if trimmed.starts_with("mysql://") || trimmed.starts_with("mariadb://") {
            Box::new(MysqlDatabaseEngine::new(db_config))
        } else if trimmed.starts_with("snowflake://") || trimmed.starts_with("snowflake+https://") {
            Box::new(SnowflakeDatabaseEngine::new(db_config))
        } else if trimmed.starts_with("oracle://")
            || trimmed.starts_with("oracle+tcp://")
            || trimmed.starts_with("ords://")
            || trimmed.starts_with("ords+https://")
        {
            Box::new(OracleDatabaseEngine::new(db_config))
        } else {
            return Err(format!(
                    "Unsupported database URL protocol: '{}'. Expected postgres://, mysql://, sqlite://, libsql://, mssql://, clickhouse://, snowflake://, or oracle://",
                    trimmed
                ));
        };

        tokio::time::timeout(std::time::Duration::from_secs(5), engine.connect())
            .await
            .map_err(|_| "Connection timed out after 5 seconds".to_string())?
            .map_err(|e| format!("Connection error: {}", e))?;

        let is_healthy =
            tokio::time::timeout(std::time::Duration::from_secs(3), engine.health_check())
                .await
                .unwrap_or(false);

        let dialect = engine.dialect().to_string();
        let _ = engine.disconnect().await;

        if !is_healthy {
            return Err("Database reached but health check probe failed".to_string());
        }

        Ok(dialect)
    }

    /// Gracefully closes all active database connections during server shutdown.
    /// CONTRACT:
    ///  - Side effects: Drains `ENGINES` map and awaits `disconnect()` across all active pools.
    ///  - Idempotent: Yes.
    pub async fn shutdown() {
        tracing::info!("Shutting down database connection pools");
        for entry in ENGINES.iter() {
            tracing::info!(database = entry.key().as_str(), "Closing pool");
            let _ = entry.value().disconnect().await;
        }
        ENGINES.clear();
        INIT_LOCKS.clear();
        tracing::info!("Database shutdown complete");
    }
}

// ─── Tests ─────────────────────────────────────────────────────────────────
// Unit tests for the connection pool manager, dynamic lazy loading, and shutdown.

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_pool_manager_unknown_alias_returns_none() {
        let engine = DatabasePoolManager::get_engine("unknown_alias_xyz_123").await;
        assert!(engine.is_none());
    }

    #[tokio::test]
    async fn test_pool_manager_dynamic_metadata_lookup_and_removal() {
        let snapshot = axiom_metadata::get_snapshot();
        let db_snap = axiom_metadata::DatabaseSnapshot {
            alias: "unit_test_mem_db".to_string(),
            url: "sqlite://:memory:".to_string(),
            engine: "sqlite".to_string(),
            pool_min: 1,
            pool_max: 2,
            created_at: 0,
        };
        let mut databases = snapshot.databases.clone();
        databases.insert("unit_test_mem_db".to_string(), db_snap);
        axiom_metadata::update_snapshot(axiom_metadata::MetadataSnapshot {
            keys: snapshot.keys.clone(),
            roles: snapshot.roles.clone(),
            databases,
            loaded_at_unix: 1,
        });

        // 1. Lazy connect through pool manager
        let engine = DatabasePoolManager::get_engine("unit_test_mem_db").await;
        assert!(engine.is_some());
        let engine = engine.unwrap();
        assert_eq!(engine.dialect(), "sqlite");
        assert!(engine.health_check().await);

        // 2. Remove engine from active pool
        DatabasePoolManager::remove_engine("unit_test_mem_db").await;
        assert!(!ENGINES.contains_key("unit_test_mem_db"));
    }
}
