use libsql::{Builder, Connection, Database};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

use crate::snapshot::{
    update_snapshot, ApiKeySnapshot, DatabaseSnapshot, MetadataSnapshot, PermissionSnapshot,
    RoleSnapshot,
};

use super::{AuditTask, MetadataStore, AUDIT_CHANNEL, METADATA_CONN};

impl MetadataStore {
    /// Initializes the metadata database connection and creates required schema tables.
    /// CONTRACT:
    ///  - Precondition: `url` must be a valid libsql or sqlite URI.
    ///  - Side effects: Creates local directory if needed; runs table DDL; populates OnceCell.
    ///  - Idempotent: Yes (subsequent calls return active connection).
    pub async fn init(url: &str, token: &str) -> Result<(), String> {
        if METADATA_CONN.get().is_some() {
            return Ok(());
        }

        // Ensure parent directory exists if using local file path
        if url.starts_with("file:") || url.starts_with("sqlite:") {
            let path_str = url.replace("sqlite://", "").replace("file:", "");
            if let Some(parent) = std::path::Path::new(&path_str).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
            }
        }

        let db: Database = if url.starts_with("libsql://") || url.starts_with("https://") {
            Builder::new_remote(url.to_string(), token.to_string())
                .build()
                .await
                .map_err(|e| format!("Failed to connect to remote Turso metadata: {}", e))?
        } else {
            let path = url.replace("sqlite://", "").replace("file:", "");
            Builder::new_local(path)
                .build()
                .await
                .map_err(|e| format!("Failed to initialize local metadata SQLite: {}", e))?
        };

        let conn = db
            .connect()
            .map_err(|e| format!("Failed to open metadata connection: {}", e))?;

        // Initialize schema tables
        Self::create_tables(&conn).await?;

        // Encrypt any legacy plaintext database URLs before serving traffic
        Self::migrate_plaintext_database_urls(&conn).await?;

        let _ = METADATA_CONN.set(Arc::new(Mutex::new(conn)));

        // Spawn background lock-free audit ingestion worker
        if AUDIT_CHANNEL.get().is_none() {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<AuditTask>(10_000);
            let _ = AUDIT_CHANNEL.set(tx);

            tokio::spawn(async move {
                let mut buffer = Vec::with_capacity(256);
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(250));

                loop {
                    tokio::select! {
                        biased;
                        Some(task) = rx.recv() => {
                            buffer.push(task);
                            if buffer.len() >= 256 {
                                Self::flush_audit_batch(&mut buffer).await;
                            }
                        }
                        _ = interval.tick() => {
                            if !buffer.is_empty() {
                                Self::flush_audit_batch(&mut buffer).await;
                            }
                        }
                    }
                }
            });
        }

        // Synchronize in-memory snapshot immediately upon connection
        Self::sync_snapshot().await?;

        Ok(())
    }

    /// Executes table creation DDL statements.
    pub(super) async fn create_tables(conn: &Connection) -> Result<(), String> {
        let statements = [
            "CREATE TABLE IF NOT EXISTS users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                username TEXT UNIQUE NOT NULL,
                email TEXT UNIQUE,
                password_hash TEXT NOT NULL,
                is_super_admin INTEGER NOT NULL DEFAULT 0,
                permissions TEXT NOT NULL DEFAULT '{}',
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT 0
            );",
            "CREATE TABLE IF NOT EXISTS roles (
                name TEXT PRIMARY KEY,
                description TEXT,
                created_at INTEGER NOT NULL
            );",
            "CREATE TABLE IF NOT EXISTS permissions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                role_name TEXT NOT NULL REFERENCES roles(name) ON DELETE CASCADE,
                database TEXT NOT NULL,
                table_name TEXT NOT NULL,
                operations TEXT NOT NULL,
                rls_filter TEXT
            );",
            "CREATE TABLE IF NOT EXISTS api_keys (
                name TEXT PRIMARY KEY,
                secret_hash BLOB NOT NULL,
                role_name TEXT REFERENCES roles(name) ON DELETE SET NULL,
                rate_limit INTEGER DEFAULT 0,
                expires_at INTEGER,
                created_at INTEGER NOT NULL
            );",
            "CREATE TABLE IF NOT EXISTS databases (
                alias TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                engine TEXT NOT NULL,
                pool_min INTEGER DEFAULT 1,
                pool_max INTEGER DEFAULT 10,
                created_at INTEGER NOT NULL
            );",
            "CREATE TABLE IF NOT EXISTS audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                actor TEXT NOT NULL,
                action TEXT NOT NULL,
                target TEXT NOT NULL,
                details TEXT
            );",
            "CREATE INDEX IF NOT EXISTS idx_audit_timestamp ON audit_log(timestamp DESC, id DESC);",
            "CREATE INDEX IF NOT EXISTS idx_audit_actor_action ON audit_log(actor, action);",
            "CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                expires_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );",
            "CREATE TABLE IF NOT EXISTS ip_bans (
                ip TEXT PRIMARY KEY,
                reason TEXT NOT NULL,
                banned_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );",
            "CREATE TABLE IF NOT EXISTS key_bans (
                key_name TEXT PRIMARY KEY,
                reason TEXT NOT NULL,
                banned_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );",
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
            "CREATE TABLE IF NOT EXISTS system_secrets (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );",
            "CREATE TABLE IF NOT EXISTS cluster_nodes (
                node_id TEXT PRIMARY KEY,
                moniker TEXT NOT NULL,
                url TEXT NOT NULL,
                shared_secret_hash BLOB NOT NULL,
                status TEXT NOT NULL,
                last_ping_ms INTEGER DEFAULT 0,
                last_seen_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );",
            "CREATE TABLE IF NOT EXISTS cluster_events (
                event_id TEXT PRIMARY KEY,
                event_type TEXT NOT NULL,
                payload TEXT NOT NULL,
                origin_node_id TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );",
        ];

        for stmt in statements {
            conn.execute(stmt, ())
                .await
                .map_err(|e| format!("Metadata schema creation failed on '{}': {}", stmt, e))?;
        }

        // Idempotently ensure rls_filter column exists for preexisting databases
        let _ = conn
            .execute("ALTER TABLE permissions ADD COLUMN rls_filter TEXT", ())
            .await;

        // Idempotently ensure email column and unique index exist for preexisting databases
        let _ = conn
            .execute("ALTER TABLE users ADD COLUMN email TEXT", ())
            .await;
        let _ = conn
            .execute("CREATE UNIQUE INDEX IF NOT EXISTS idx_users_email ON users(email) WHERE email IS NOT NULL", ())
            .await;

        // Idempotently ensure is_super_admin, permissions, and updated_at columns exist in users table
        let _ = conn
            .execute(
                "ALTER TABLE users ADD COLUMN is_super_admin INTEGER NOT NULL DEFAULT 0",
                (),
            )
            .await;
        let _ = conn
            .execute(
                "ALTER TABLE users ADD COLUMN permissions TEXT NOT NULL DEFAULT '{}'",
                (),
            )
            .await;
        let _ = conn
            .execute(
                "ALTER TABLE users ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0",
                (),
            )
            .await;

        // Ensure the initial/first user account is marked as super admin
        let _ = conn
            .execute(
                "UPDATE users SET is_super_admin = 1 WHERE id = (SELECT MIN(id) FROM users)",
                (),
            )
            .await;

        Ok(())
    }

    /// Acquires a lock on the connection handle.
    pub(super) async fn get_conn() -> Result<tokio::sync::MutexGuard<'static, Connection>, String> {
        let conn_arc = METADATA_CONN
            .get()
            .ok_or_else(|| "Metadata store not initialized".to_string())?;
        Ok(conn_arc.lock().await)
    }

    /// Reads all active configuration records from SQLite and constructs an immutable snapshot.
    /// CONTRACT:
    ///  - Returns `MetadataSnapshot` ready to be loaded into `GLOBAL_METADATA`.
    ///  - Side effects: Reads SQLite tables.
    ///  - Idempotent: Yes.
    pub async fn load_snapshot() -> Result<MetadataSnapshot, String> {
        let conn = Self::get_conn().await?;
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        // 1. Load roles and permissions
        let mut roles_map: HashMap<String, RoleSnapshot> = HashMap::new();
        let mut role_rows = conn
            .query("SELECT name, description, created_at FROM roles", ())
            .await
            .map_err(|e| format!("Query roles failed: {}", e))?;

        while let Ok(Some(row)) = role_rows.next().await {
            if let Ok(name) = row.get_str(0) {
                let description: Option<String> = row.get(1).ok();
                let created_at: i64 = row.get(2).unwrap_or(0);
                roles_map.insert(
                    name.to_string(),
                    RoleSnapshot {
                        name: name.to_string(),
                        description,
                        permissions: Vec::new(),
                        created_at,
                    },
                );
            }
        }

        let mut perm_rows = conn
            .query(
                "SELECT role_name, database, table_name, operations, rls_filter FROM permissions",
                (),
            )
            .await
            .map_err(|e| format!("Query permissions failed: {}", e))?;

        while let Ok(Some(row)) = perm_rows.next().await {
            if let (Ok(role_name), Ok(database), Ok(table_name), Ok(ops_json)) = (
                row.get_str(0),
                row.get_str(1),
                row.get_str(2),
                row.get_str(3),
            ) {
                let operations: Vec<String> = serde_json::from_str(ops_json).unwrap_or_default();
                let rls_filter = row
                    .get_str(4)
                    .ok()
                    .map(|s| s.to_string())
                    .filter(|s| !s.trim().is_empty());
                if let Some(role) = roles_map.get_mut(role_name) {
                    role.permissions.push(PermissionSnapshot {
                        database: database.to_string(),
                        table_name: table_name.to_string(),
                        operations,
                        rls_filter,
                    });
                }
            }
        }

        // 2. Load API keys
        let mut keys_map: HashMap<String, ApiKeySnapshot> = HashMap::new();
        let mut key_rows = conn
            .query(
                "SELECT name, secret_hash, role_name, rate_limit, expires_at, created_at FROM api_keys",
                (),
            )
            .await
            .map_err(|e| format!("Query api_keys failed: {}", e))?;

        while let Ok(Some(row)) = key_rows.next().await {
            let name: String = row.get(0).map_err(|e| e.to_string())?;
            let hash_blob: Vec<u8> = row.get(1).map_err(|e| e.to_string())?;
            let role_name: Option<String> =
                row.get(2).ok().filter(|s: &String| !s.trim().is_empty());
            let rate_limit: i64 = row.get(3).unwrap_or(0);
            let expires_at: Option<i64> = row.get(4).ok();
            let created_at: i64 = row.get(5).unwrap_or(0);

            if hash_blob.len() == 32 {
                let mut secret_hash = [0u8; 32];
                secret_hash.copy_from_slice(&hash_blob);

                keys_map.insert(
                    name.clone(),
                    ApiKeySnapshot {
                        name,
                        secret_hash,
                        role_name,
                        rate_limit_override: rate_limit as u32,
                        expires_at,
                        created_at,
                    },
                );
            }
        }

        // 3. Load database configurations
        let db_key = super::database_crypto::get_or_create_key(&conn).await?;
        let mut dbs_map: HashMap<String, DatabaseSnapshot> = HashMap::new();
        let mut db_rows = conn
            .query(
                "SELECT alias, url, engine, pool_min, pool_max, created_at FROM databases",
                (),
            )
            .await
            .map_err(|e| format!("Query databases failed: {}", e))?;

        while let Ok(Some(row)) = db_rows.next().await {
            let alias: String = row.get(0).map_err(|e| e.to_string())?;
            let stored_url: String = row.get(1).map_err(|e| e.to_string())?;
            let url = super::database_crypto::decrypt_url(&db_key, &stored_url)?;
            let engine: String = row.get(2).map_err(|e| e.to_string())?;
            let pool_min: i64 = row.get(3).unwrap_or(1);
            let pool_max: i64 = row.get(4).unwrap_or(10);
            let created_at: i64 = row.get(5).unwrap_or(0);

            dbs_map.insert(
                alias.clone(),
                DatabaseSnapshot {
                    alias,
                    url,
                    engine,
                    pool_min: pool_min as u32,
                    pool_max: pool_max as u32,
                    created_at,
                },
            );
        }

        Ok(MetadataSnapshot {
            keys: keys_map,
            roles: roles_map,
            databases: dbs_map,
            loaded_at_unix: now_unix,
        })
    }

    /// Loads the latest state from SQLite and atomically publishes the new ArcSwap snapshot.
    pub async fn sync_snapshot() -> Result<(), String> {
        let snapshot = Self::load_snapshot().await?;
        if snapshot.keys.is_empty() && snapshot.roles.is_empty() && snapshot.databases.is_empty() {
            let current = crate::snapshot::get_snapshot();
            if !current.keys.is_empty()
                || !current.roles.is_empty()
                || !current.databases.is_empty()
            {
                return Ok(());
            }
        }
        update_snapshot(snapshot);
        Ok(())
    }

    // ─── Key Management API ────────────────────────────────────────────────
}
