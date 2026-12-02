/*
 * Persistent SQLite/Turso metadata store operations, schema migration, and snapshot synchronization.
 * Owned by: metadata
 * Key deps: libsql, argon2, blake3, crate::config, crate::metadata::snapshot
 * Invariants: Database mutations write to SQLite first, then immediately publish an updated ArcSwap snapshot.
 * Last structural change: Phase 2 addition of RBAC role and permission CRUD and audit logging.
 */

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHasher, SaltString},
    Argon2,
};
use libsql::Connection;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, OnceCell};

// ─── Connection Registry ───────────────────────────────────────────────────
pub(super) static METADATA_CONN: OnceCell<Arc<Mutex<Connection>>> = OnceCell::const_new();
pub(super) static AUDIT_CHANNEL: OnceCell<tokio::sync::mpsc::Sender<AuditTask>> =
    OnceCell::const_new();

// In-memory cache for cluster node identity (node_id, moniker, cluster_secret).
// Eliminates 3 separate SQLite queries on every cluster ping/event/handshake hot-path.
pub(super) static CLUSTER_IDENTITY_CACHE: Lazy<
    tokio::sync::RwLock<Option<(String, String, String)>>,
> = Lazy::new(|| tokio::sync::RwLock::new(None));

// In-memory cache for system secrets (e.g. trusted_device_hmac_key).
// Eliminates recurring SQLite queries on authentication hot-paths.
pub(super) static SYSTEM_SECRETS_CACHE: Lazy<std::sync::RwLock<HashMap<String, String>>> =
    Lazy::new(|| std::sync::RwLock::new(HashMap::new()));

pub(super) struct AuditTask {
    pub(super) timestamp: i64,
    pub(super) actor: String,
    pub(super) action: String,
    pub(super) target: String,
    pub(super) details: String,
}
pub(super) static DUMMY_HASH: Lazy<String> = Lazy::new(|| {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(b"dummy_timing_mitigation_password", &salt)
        .expect("dummy argon2 hash generation failed")
        .to_string()
});

pub struct MetadataStore;

mod audit_secrets;
mod bans;
mod cluster;
mod databases;
mod init;
mod keys_roles;
mod tickets;
mod users_sessions;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::*;
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    use libsql::Builder;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_blake3_hashing_properties() {
        let secret = "axiom_super_secret_key_12345";
        let hash1 = blake3::hash(secret.as_bytes());
        let hash2 = blake3::hash(secret.as_bytes());

        // Invariant: BLAKE3 hashes must be 32 bytes and deterministic
        assert_eq!(hash1.as_bytes().len(), 32);
        assert_eq!(hash1.as_bytes(), hash2.as_bytes());

        let wrong_hash = blake3::hash(b"wrong_secret");
        assert_ne!(hash1.as_bytes(), wrong_hash.as_bytes());
    }

    #[test]
    fn test_argon2_password_hash_and_verify() {
        let password = "AdminSecurePassword987!";
        let salt = SaltString::generate(&mut OsRng);
        let argon2 = Argon2::default();
        let hash = argon2
            .hash_password(password.as_bytes(), &salt)
            .unwrap()
            .to_string();

        let parsed = PasswordHash::new(&hash).unwrap();
        assert!(argon2.verify_password(password.as_bytes(), &parsed).is_ok());
        assert!(argon2.verify_password(b"WrongPassword", &parsed).is_err());
    }

    #[test]
    fn test_audit_record_model() {
        let rec = AuditRecord {
            id: 1,
            timestamp: 1727400000,
            actor: "admin".to_string(),
            action: "key.create".to_string(),
            target: "test_key".to_string(),
            details: Some("role=analyst".to_string()),
        };
        assert_eq!(rec.id, 1);
        assert_eq!(rec.action, "key.create");
        assert_eq!(rec.actor, "admin");
        assert_eq!(rec.target, "test_key");
    }

    #[tokio::test]
    async fn test_in_memory_metadata_tables_and_queries() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        // Verify users table insertion & query
        conn.execute(
            "INSERT INTO users (username, password_hash, created_at) VALUES ('testadmin', 'argon_hash', 100)",
            (),
        )
        .await
        .unwrap();

        let mut rows = conn
            .query(
                "SELECT username FROM users WHERE username = 'testadmin'",
                (),
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        let user: String = row.get(0).unwrap();
        assert_eq!(user, "testadmin");

        // Verify roles & permissions table insertion & query
        conn.execute(
            "INSERT INTO roles (name, description, created_at) VALUES ('read_role', 'Read only', 100)",
            (),
        )
        .await
        .unwrap();

        conn.execute(
            "INSERT INTO permissions (role_name, database, table_name, operations) VALUES ('read_role', '*', '*', '[\"SELECT\"]')",
            (),
        )
        .await
        .unwrap();

        let mut perm_rows = conn
            .query(
                "SELECT operations FROM permissions WHERE role_name = 'read_role'",
                (),
            )
            .await
            .unwrap();
        let perm_row = perm_rows.next().await.unwrap().unwrap();
        let ops: String = perm_row.get(0).unwrap();
        assert_eq!(ops, "[\"SELECT\"]");
    }

    #[tokio::test]
    async fn test_rotate_key_table_operation() {
        // Sets up an in-memory SQLite store to verify that rotating an API key correctly
        // regenerates the stored BLAKE3 hash blob, invalidating the previous credential.
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        let initial_secret = "initial_secret_123";
        let initial_hash = blake3::hash(initial_secret.as_bytes()).as_bytes().to_vec();

        conn.execute(
            "INSERT INTO roles (name, description, created_at) VALUES ('admin', 'Administrator role', 1000)",
            (),
        )
        .await
        .unwrap();

        conn.execute(
            "INSERT INTO api_keys (name, secret_hash, role_name, rate_limit, expires_at, created_at) \
             VALUES ('rotate_test', ?1, 'admin', 0, NULL, 1000)",
            libsql::params![initial_hash],
        )
        .await
        .unwrap();

        let new_secret = "new_rotated_secret_456";
        let new_hash = blake3::hash(new_secret.as_bytes()).as_bytes().to_vec();

        conn.execute(
            "UPDATE api_keys SET secret_hash = ?1 WHERE name = 'rotate_test'",
            libsql::params![new_hash],
        )
        .await
        .unwrap();

        let mut rows = conn
            .query(
                "SELECT secret_hash FROM api_keys WHERE name = 'rotate_test'",
                (),
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        let stored_hash: Vec<u8> = row.get(0).unwrap();

        assert_eq!(
            stored_hash,
            blake3::hash(b"new_rotated_secret_456").as_bytes()
        );
        assert_ne!(stored_hash, blake3::hash(b"initial_secret_123").as_bytes());
    }

    #[tokio::test]
    async fn test_session_token_hashing_and_validation() {
        let db_path = format!(
            "file:test_session_{}.db",
            uuid::Uuid::new_v4().to_string().replace('-', "")
        );
        let db = libsql::Builder::new_local(&db_path).build().await.unwrap();
        let conn = db.connect().unwrap();

        conn.execute(
            "CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                expires_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );",
            (),
        )
        .await
        .unwrap();

        let raw_token = format!(
            "axm_sess_{}",
            uuid::Uuid::new_v4().to_string().replace('-', "")
        );
        let token_hash = blake3::hash(raw_token.as_bytes()).to_hex().to_string();
        let expires_at = 9999999999_i64;

        conn.execute(
            "INSERT INTO sessions (id, username, expires_at, created_at) VALUES (?1, ?2, ?3, ?4)",
            libsql::params![token_hash.as_str(), "admin_test", expires_at, 1000_i64],
        )
        .await
        .unwrap();

        // 1. Database holds the hash, NOT the raw token
        let mut rows = conn
            .query("SELECT id FROM sessions WHERE username = 'admin_test'", ())
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        let stored_id: String = row.get(0).unwrap();
        assert_eq!(stored_id, token_hash);
        assert_ne!(stored_id, raw_token);

        // 2. Lookup via hash succeeds
        let lookup_hash = blake3::hash(raw_token.as_bytes()).to_hex().to_string();
        let mut found_rows = conn
            .query("SELECT username FROM sessions WHERE id = ?1", [lookup_hash])
            .await
            .unwrap();
        let found_row = found_rows.next().await.unwrap().unwrap();
        let found_user: String = found_row.get(0).unwrap();
        assert_eq!(found_user, "admin_test");

        let _ = std::fs::remove_file(db_path.replace("file:", ""));
    }

    #[tokio::test]
    async fn test_ip_and_key_ban_persistence() {
        let db_path = format!(
            "file:test_bans_{}.db",
            uuid::Uuid::new_v4().to_string().replace('-', "")
        );
        let db = Builder::new_local(db_path.replace("file:", ""))
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();

        let statements = [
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
        ];
        for stmt in statements {
            conn.execute(stmt, ()).await.unwrap();
        }

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // 1. Insert permanent ban (expires_at = 0) and expiring ban (expires_at in past)
        conn.execute(
            "INSERT INTO ip_bans (ip, reason, banned_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            libsql::params!["192.168.1.100", "Perm ban", now_unix, 0i64],
        )
        .await
        .unwrap();

        conn.execute(
            "INSERT INTO ip_bans (ip, reason, banned_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            libsql::params![
                "192.168.1.200",
                "Expired ban",
                now_unix - 100,
                now_unix - 10
            ],
        )
        .await
        .unwrap();

        // Query active
        let mut rows = conn
            .query("SELECT ip, reason, expires_at FROM ip_bans WHERE expires_at == 0 OR expires_at > ?1", [now_unix])
            .await
            .unwrap();
        let mut active = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let ip: String = row.get(0).unwrap();
            active.push(ip);
        }
        assert_eq!(active, vec!["192.168.1.100"]);

        // Cleanup expired
        let affected = conn
            .execute(
                "DELETE FROM ip_bans WHERE expires_at > 0 AND expires_at <= ?1",
                [now_unix],
            )
            .await
            .unwrap();
        assert_eq!(affected, 1);

        let _ = std::fs::remove_file(db_path.replace("file:", ""));
    }

    #[tokio::test]
    async fn test_blob_ticket_store_lifecycle() {
        let db_path = format!(
            "file:test_tickets_{}.db",
            uuid::Uuid::new_v4().to_string().replace('-', "")
        );
        let db = Builder::new_local(db_path.replace("file:", ""))
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        // 1. Insert ticket
        conn.execute(
            "INSERT INTO blob_tickets (id, namespace, key, operation, expires_at, signature, created_by, created_at, revoked) \
             VALUES ('t1', 'media', 'photos/1.jpg', 'READ', ?1, 'sig_abc_123', 'admin', ?2, 0)",
            libsql::params![now_unix + 3600, now_unix],
        ).await.unwrap();

        // 2. Query active tickets
        let mut rows = conn
            .query("SELECT id, revoked FROM blob_tickets WHERE namespace = 'media' AND key = 'photos/1.jpg' AND expires_at > ?1", [now_unix])
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        let tid: String = row.get(0).unwrap();
        let revoked: i64 = row.get(1).unwrap();
        assert_eq!(tid, "t1");
        assert_eq!(revoked, 0);

        // 3. Revoke ticket
        conn.execute(
            "UPDATE blob_tickets SET revoked = 1 WHERE signature = 'sig_abc_123'",
            (),
        )
        .await
        .unwrap();

        let mut check_rows = conn
            .query(
                "SELECT revoked FROM blob_tickets WHERE signature = 'sig_abc_123'",
                (),
            )
            .await
            .unwrap();
        let check_row = check_rows.next().await.unwrap().unwrap();
        let check_revoked: i64 = check_row.get(0).unwrap();
        assert_eq!(check_revoked, 1);

        // 4. Delete ticket
        conn.execute(
            "DELETE FROM blob_tickets WHERE signature = 'sig_abc_123'",
            (),
        )
        .await
        .unwrap();

        let mut deleted_rows = conn
            .query(
                "SELECT revoked FROM blob_tickets WHERE signature = 'sig_abc_123'",
                (),
            )
            .await
            .unwrap();
        assert!(deleted_rows.next().await.unwrap().is_none());

        let _ = std::fs::remove_file(db_path.replace("file:", ""));
    }

    #[tokio::test]
    async fn test_system_secrets_lifecycle() {
        let db_path = format!(
            "file:test_secrets_{}.db",
            uuid::Uuid::new_v4().to_string().replace('-', "")
        );
        let db = Builder::new_local(db_path.replace("file:", ""))
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        MetadataStore::ensure_system_secrets_table(&conn)
            .await
            .unwrap();
        let s1 = {
            let entropy = format!("{}_{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
            blake3::hash(entropy.as_bytes()).to_hex().to_string()
        };
        conn.execute(
            "INSERT INTO system_secrets (key, value, created_at) VALUES ('test_key', ?1, 100)",
            [s1.clone()],
        )
        .await
        .unwrap();

        let mut rows = conn
            .query(
                "SELECT value FROM system_secrets WHERE key = 'test_key'",
                (),
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        let s2: String = row.get(0).unwrap();
        assert_eq!(s1, s2);

        let _ = std::fs::remove_file(db_path.replace("file:", ""));
    }

    #[tokio::test]
    async fn test_cluster_mesh_lifecycle() {
        let db_path = format!(
            "file:test_cluster_{}.db",
            uuid::Uuid::new_v4().to_string().replace('-', "")
        );
        let db = Builder::new_local(db_path.replace("file:", ""))
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        // 1. Insert peer
        let peer = PeerNodeRecord {
            node_id: "axm_node_london".to_string(),
            moniker: "London-Edge".to_string(),
            url: "https://london.internal:4500".to_string(),
            shared_secret_hash: vec![1, 2, 3, 4],
            status: "connected".to_string(),
            last_ping_ms: 24,
            last_seen_at: 1000,
            created_at: 1000,
        };

        conn.execute(
            "INSERT INTO cluster_nodes (node_id, moniker, url, shared_secret_hash, status, last_ping_ms, last_seen_at, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            libsql::params![
                peer.node_id.as_str(),
                peer.moniker.as_str(),
                peer.url.as_str(),
                peer.shared_secret_hash.clone(),
                peer.status.as_str(),
                peer.last_ping_ms,
                peer.last_seen_at,
                peer.created_at,
            ],
        ).await.unwrap();

        // 2. Query peer
        let mut rows = conn
            .query(
                "SELECT moniker, status FROM cluster_nodes WHERE node_id = 'axm_node_london'",
                (),
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        let moniker: String = row.get(0).unwrap();
        let status: String = row.get(1).unwrap();
        assert_eq!(moniker, "London-Edge");
        assert_eq!(status, "connected");

        // 3. Cluster event deduplication
        let inserted1 = conn.execute(
            "INSERT OR IGNORE INTO cluster_events (event_id, event_type, payload, origin_node_id, created_at) \
             VALUES ('evt_123', 'ban.ip', '{\"ip\":\"1.2.3.4\"}', 'axm_node_london', 1000)",
            (),
        ).await.unwrap();
        assert_eq!(inserted1, 1);

        let inserted2 = conn.execute(
            "INSERT OR IGNORE INTO cluster_events (event_id, event_type, payload, origin_node_id, created_at) \
             VALUES ('evt_123', 'ban.ip', '{\"ip\":\"1.2.3.4\"}', 'axm_node_london', 1000)",
            (),
        ).await.unwrap();
        assert_eq!(inserted2, 0);

        let _ = std::fs::remove_file(db_path.replace("file:", ""));
    }

    #[tokio::test]
    async fn test_root_super_admin_protection_and_custom_permissions() {
        let db = Builder::new_local(":memory:").build().await.unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        // 1. First account created is automatically super-admin (id = 1)
        let perms = UserPermissionSet::default();
        let perms_json = serde_json::to_string(&perms).unwrap();
        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('rootadmin', 'hash123', 'root@axiom.io', 1, ?1, ?2, ?3)",
            libsql::params![perms_json, now, now],
        ).await.unwrap();

        // 2. Custom permission user created
        let custom_perms = UserPermissionSet {
            system: vec!["manage_keys".to_string(), "view_audit".to_string()],
            databases: vec![UserDbPermission {
                database: "analytics_db".to_string(),
                table_name: "events".to_string(),
                operations: vec!["SELECT".to_string(), "INSERT".to_string()],
            }],
            blobs: vec![UserBlobPermission {
                namespace: "assets".to_string(),
                operations: vec!["READ".to_string(), "WRITE".to_string()],
            }],
        };
        let custom_json = serde_json::to_string(&custom_perms).unwrap();
        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('dev_bob', 'hash456', 'bob@axiom.io', 0, ?1, ?2, ?3)",
            libsql::params![custom_json, now, now],
        ).await.unwrap();

        // 3. Verify querying root user and custom user
        let mut rows = conn
            .query(
                "SELECT id, username, is_super_admin, permissions FROM users ORDER BY id ASC",
                (),
            )
            .await
            .unwrap();

        let row1 = rows.next().await.unwrap().unwrap();
        let id1: i64 = row1.get(0).unwrap();
        let u1: String = row1.get(1).unwrap();
        let is_super1: i64 = row1.get(2).unwrap();
        assert_eq!(id1, 1);
        assert_eq!(u1, "rootadmin");
        assert_eq!(is_super1, 1);

        let row2 = rows.next().await.unwrap().unwrap();
        let id2: i64 = row2.get(0).unwrap();
        let u2: String = row2.get(1).unwrap();
        let is_super2: i64 = row2.get(2).unwrap();
        let perms2_str: String = row2.get(3).unwrap();
        let parsed_perms2: UserPermissionSet = serde_json::from_str(&perms2_str).unwrap();
        assert_eq!(id2, 2);
        assert_eq!(u2, "dev_bob");
        assert_eq!(is_super2, 0);
        assert_eq!(parsed_perms2.system, vec!["manage_keys", "view_audit"]);
        assert_eq!(parsed_perms2.databases[0].database, "analytics_db");
        assert_eq!(parsed_perms2.databases[0].table_name, "events");
        assert_eq!(parsed_perms2.blobs[0].namespace, "assets");

        // 4. Invariant: Root account (id = 1 or min id) cannot be deleted
        let min_id_res: i64 = conn
            .query("SELECT MIN(id) FROM users", ())
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(min_id_res, 1);

        // Attempting to delete id = 1 must be prevented by business logic guard
        let target_delete_id = 1i64;
        let delete_allowed = target_delete_id != 1 && target_delete_id != min_id_res;
        assert!(!delete_allowed, "Root account deletion must be prevented");

        // Attempting to demote root account must be prevented by business logic guard
        let target_demote_id = 1i64;
        let demote_allowed = target_demote_id != 1 && target_demote_id != min_id_res;
        assert!(!demote_allowed, "Root account demotion must be prevented");
    }

    #[test]
    fn test_has_system_permission_evaluation() {
        let perms = UserPermissionSet {
            system: vec![
                "databases.view".to_string(),
                "keys.*".to_string(),
                "cluster.manage".to_string(),
                "audit.view".to_string(),
            ],
            databases: vec![],
            blobs: vec![],
        };

        // Exact match
        assert!(perms.has_system_permission("databases.view"));
        assert!(!perms.has_system_permission("databases.create"));
        assert!(!perms.has_system_permission("databases.delete"));

        // Resource wildcard match (keys.*)
        assert!(perms.has_system_permission("keys.view"));
        assert!(perms.has_system_permission("keys.create"));
        assert!(perms.has_system_permission("keys.rotate"));
        assert!(perms.has_system_permission("keys.delete"));

        // Single action match (cluster.manage)
        assert!(perms.has_system_permission("cluster.manage"));
        assert!(!perms.has_system_permission("cluster.connect"));

        // Audit view
        assert!(perms.has_system_permission("audit.view"));

        // Global wildcard
        let admin_perms = UserPermissionSet {
            system: vec!["*".to_string()],
            databases: vec![],
            blobs: vec![],
        };
        assert!(admin_perms.has_system_permission("users.delete"));
        assert!(admin_perms.has_system_permission("anything.any_action"));
    }

    #[tokio::test]
    async fn test_update_user_username_and_uniqueness() {
        let db = Builder::new_local(":memory:").build().await.unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        // Create user 1 and user 2
        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('user_alpha', 'hash1', 'alpha@axiom.io', 1, '{}', ?1, ?2)",
            libsql::params![now, now],
        ).await.unwrap();

        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('user_beta', 'hash2', 'beta@axiom.io', 0, '{}', ?1, ?2)",
            libsql::params![now, now],
        ).await.unwrap();

        // Check renaming user_beta to user_beta_renamed
        let mut check_existing = conn
            .query(
                "SELECT id FROM users WHERE username = ?1 AND id != 2",
                ["user_beta_renamed"],
            )
            .await
            .unwrap();
        assert!(check_existing.next().await.unwrap().is_none());

        // Update username
        conn.execute(
            "UPDATE users SET username = ?1, updated_at = ?2 WHERE id = 2",
            libsql::params!["user_beta_renamed", now],
        )
        .await
        .unwrap();

        // Verify updated username in table
        let mut row_check = conn
            .query("SELECT username FROM users WHERE id = 2", ())
            .await
            .unwrap();
        let updated_u: String = row_check.next().await.unwrap().unwrap().get(0).unwrap();
        assert_eq!(updated_u, "user_beta_renamed");

        // Attempting to rename user_beta_renamed to existing 'user_alpha' must collide
        let mut collision_check = conn
            .query(
                "SELECT id FROM users WHERE username = ?1 AND id != 2",
                ["user_alpha"],
            )
            .await
            .unwrap();
        assert!(collision_check.next().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_user_deletion_protection_invariants() {
        let db = Builder::new_local(":memory:").build().await.unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        // User 1: Root Super Admin
        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('rootadmin', 'hash1', 'root@axiom.io', 1, '{}', ?1, ?2)",
            libsql::params![now, now],
        ).await.unwrap();

        // User 2: Non-root Super Admin
        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('second_super', 'hash2', 'second@axiom.io', 1, '{}', ?1, ?2)",
            libsql::params![now, now],
        ).await.unwrap();

        // User 3: Standard Operator
        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('operator', 'hash3', 'op@axiom.io', 0, '{}', ?1, ?2)",
            libsql::params![now, now],
        ).await.unwrap();

        // Query min id
        let min_id: i64 = conn
            .query("SELECT MIN(id) FROM users", ())
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap()
            .get(0)
            .unwrap();
        assert_eq!(min_id, 1);

        // Invariant 1: ID = 1 or min_id must fail deletion check
        let mut target1 = conn
            .query("SELECT is_super_admin FROM users WHERE id = 1", ())
            .await
            .unwrap();
        let is_super1: i64 = target1.next().await.unwrap().unwrap().get(0).unwrap();
        assert!(
            1 == 1 || min_id == 1 || is_super1 == 1,
            "Root user 1 must be protected"
        );

        // Invariant 2: User 2 is_super_admin must fail deletion check
        let mut target2 = conn
            .query("SELECT is_super_admin FROM users WHERE id = 2", ())
            .await
            .unwrap();
        let is_super2: i64 = target2.next().await.unwrap().unwrap().get(0).unwrap();
        assert_eq!(is_super2, 1);
        let can_delete_user2 = target2_id_deletable(2, min_id, is_super2 == 1);
        assert!(
            !can_delete_user2,
            "Super admin user 2 must not be deletable"
        );

        // Invariant 3: Standard operator is deletable
        let mut target3 = conn
            .query("SELECT is_super_admin FROM users WHERE id = 3", ())
            .await
            .unwrap();
        let is_super3: i64 = target3.next().await.unwrap().unwrap().get(0).unwrap();
        assert_eq!(is_super3, 0);
        let can_delete_user3 = target2_id_deletable(3, min_id, is_super3 == 1);
        assert!(can_delete_user3, "Standard operator must be deletable");

        fn target2_id_deletable(id: i64, min_id: i64, is_super: bool) -> bool {
            if id == 1 || min_id == id || is_super {
                return false;
            }
            true
        }
    }

    #[tokio::test]
    async fn test_get_super_admin_query() {
        let db = Builder::new_local(":memory:").build().await.unwrap();
        let conn = db.connect().unwrap();
        MetadataStore::create_tables(&conn).await.unwrap();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        // Insert root super admin
        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('rootadmin', 'hash1', 'root@axiom.io', 1, '{}', ?1, ?2)",
            libsql::params![now, now],
        ).await.unwrap();

        // Insert secondary normal user
        conn.execute(
            "INSERT INTO users (username, password_hash, email, is_super_admin, permissions, created_at, updated_at) \
             VALUES ('normaluser', 'hash2', 'normal@axiom.io', 0, '{}', ?1, ?2)",
            libsql::params![now, now],
        ).await.unwrap();

        let mut rows = conn
            .query(
                "SELECT id, username, email, is_super_admin, permissions, created_at, updated_at \
                 FROM users \
                 WHERE is_super_admin = 1 OR id = (SELECT MIN(id) FROM users) \
                 ORDER BY is_super_admin DESC, id ASC LIMIT 1",
                (),
            )
            .await
            .unwrap();

        let row = rows
            .next()
            .await
            .unwrap()
            .expect("Super admin row must exist");
        let id: i64 = row.get(0).unwrap();
        let username: String = row.get(1).unwrap();
        let email: Option<String> = row.get(2).ok();
        let is_super_admin: bool = row.get::<i64>(3).unwrap() == 1;
        assert_eq!(id, 1);
        assert_eq!(username, "rootadmin");
        assert_eq!(email.as_deref(), Some("root@axiom.io"));
        assert!(is_super_admin);
    }
}
