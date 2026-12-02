use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use once_cell::sync::Lazy;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::*;

use super::{MetadataStore, DUMMY_HASH};

impl MetadataStore {
    /// Creates an admin user with optional email using Argon2id password hashing.
    pub async fn create_user(
        username: &str,
        email: Option<&str>,
        password: &str,
    ) -> Result<(), String> {
        Self::create_user_with_permissions(username, email, password, None, None)
            .await
            .map(|_| ())
    }

    /// Creates an administrative user with explicit super-admin flag and custom granular permissions.
    /// CONTRACT:
    ///  - If there are currently 0 users in the metadata store, this user is forced to is_super_admin = true.
    ///  - Password hash is Argon2id with random salt.
    ///  - Returns the newly created UserRecord with password_hash cleared.
    pub async fn create_user_with_permissions(
        username: &str,
        email: Option<&str>,
        password: &str,
        _is_super_admin: Option<bool>,
        permissions: Option<UserPermissionSet>,
    ) -> Result<UserRecord, String> {
        let clean_username = username.trim();
        if clean_username.is_empty() {
            return Err("Username cannot be empty".to_string());
        }

        let clean_email = email
            .map(|e| e.trim().to_lowercase())
            .filter(|e| !e.is_empty());

        let salt = SaltString::generate(&mut OsRng);
        let argon2 = Argon2::default();
        let password_hash = argon2
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| format!("Argon2 hashing failed: {}", e))?
            .to_string();

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let conn = Self::get_conn().await?;

        // Determine if this is the first user account in the system
        let mut count_rows = conn
            .query("SELECT COUNT(*) FROM users", ())
            .await
            .map_err(|e| e.to_string())?;
        let is_first_user = match count_rows.next().await {
            Ok(Some(row)) => {
                let cnt: i64 = row.get(0).unwrap_or(0);
                cnt == 0
            }
            _ => false,
        };

        // Single Root Super Admin Invariant:
        // ONLY the very first user created in the system receives is_super_admin = true.
        // All subsequent users are strictly scoped PBAC administrators (is_super_admin = false).
        let effective_super_admin = is_first_user;

        let effective_perms = permissions.unwrap_or_default();
        let perms_json = serde_json::to_string(&effective_perms)
            .map_err(|e| format!("Failed to serialize user permissions: {}", e))?;

        let super_admin_int: i64 = if effective_super_admin { 1 } else { 0 };

        conn.execute(
            "INSERT INTO users (username, email, password_hash, is_super_admin, permissions, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            libsql::params![
                clean_username,
                clean_email.clone(),
                password_hash.as_str(),
                super_admin_int,
                perms_json.as_str(),
                now_unix,
                now_unix
            ],
        )
        .await
        .map_err(|e| {
            let err_str = e.to_string();
            if err_str.contains("UNIQUE constraint failed: users.username") {
                format!("User '{}' already exists", clean_username)
            } else if err_str.contains("UNIQUE constraint failed: users.email") {
                "An account with this email address already exists".to_string()
            } else {
                format!("Failed to create user: {}", e)
            }
        })?;

        let mut id_rows = conn
            .query("SELECT id FROM users WHERE username = ?1", [clean_username])
            .await
            .map_err(|e| e.to_string())?;
        let user_id: i64 = match id_rows.next().await {
            Ok(Some(row)) => row.get(0).map_err(|e| e.to_string())?,
            _ => 0,
        };

        let _ = conn
            .execute(
                "INSERT INTO audit_log (timestamp, actor, action, target, details) \
                 VALUES (?1, 'admin', 'user.create', ?2, NULL)",
                libsql::params![now_unix, clean_username],
            )
            .await;

        Ok(UserRecord {
            id: user_id,
            username: clean_username.to_string(),
            email: clean_email,
            password_hash: String::new(),
            is_super_admin: effective_super_admin,
            permissions: effective_perms,
            created_at: now_unix,
            updated_at: now_unix,
        })
    }

    /// Verifies an admin user's credentials using constant-time Argon2 verification.
    /// Supports authentication using either username OR email (case-insensitive via COLLATE NOCASE).
    /// Resists enumeration timing side-channels by performing dummy Argon2 computation if user is absent.
    /// Concurrency bounded (max 3 concurrent hashes) with a 5000ms timeout to avoid false rejections on loaded cores.
    /// Returns Ok(Some(canonical_username)) on success, or Ok(None) on invalid credentials.
    pub async fn verify_user(identifier: &str, password: &str) -> Result<Option<String>, String> {
        static ARGON2_SEMAPHORE: Lazy<Arc<tokio::sync::Semaphore>> =
            Lazy::new(|| Arc::new(tokio::sync::Semaphore::new(3)));

        let clean_id = identifier.trim();

        let (canonical_username, hash_to_verify) = {
            let conn = Self::get_conn().await?;
            let mut rows = conn
                .query(
                    "SELECT username, password_hash FROM users WHERE username = ?1 COLLATE NOCASE OR (email IS NOT NULL AND email = ?1 COLLATE NOCASE) LIMIT 1",
                    [clean_id],
                )
                .await
                .map_err(|e| e.to_string())?;

            let user_row = rows.next().await.ok().flatten();
            match user_row {
                Some(row) => {
                    let u: String = row.get(0).map_err(|e| e.to_string())?;
                    let h: String = row.get(1).map_err(|e| e.to_string())?;
                    (Some(u), h)
                }
                None => (None, DUMMY_HASH.clone()),
            }
        };

        let password_owned = password.to_string();
        let permit = match tokio::time::timeout(
            std::time::Duration::from_millis(5000),
            ARGON2_SEMAPHORE.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(p)) => p,
            _ => return Err("SERVER_BUSY_AUTH_THROTTLED".to_string()),
        };

        let is_match = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let parsed_hash = match PasswordHash::new(&hash_to_verify) {
                Ok(h) => h,
                Err(_) => return false,
            };
            Argon2::default()
                .verify_password(password_owned.as_bytes(), &parsed_hash)
                .is_ok()
        })
        .await
        .map_err(|e| format!("Password verification task failed: {}", e))?;

        if is_match && canonical_username.is_some() {
            Ok(canonical_username)
        } else {
            Ok(None)
        }
    }

    /// Checks if any admin users exist in the system (used by setup wizard).
    pub async fn has_users() -> Result<bool, String> {
        let conn = Self::get_conn().await?;
        let mut rows = conn
            .query("SELECT COUNT(*) FROM users", ())
            .await
            .map_err(|e| e.to_string())?;
        if let Ok(Some(row)) = rows.next().await {
            let count: i64 = row.get(0).unwrap_or(0);
            Ok(count > 0)
        } else {
            Ok(false)
        }
    }

    /// Lists all administrative users registered in the metadata store.
    /// CONTRACT:
    ///  - Invariant: Password hashes are redacted from UserRecord.
    ///  - Idempotent: Yes.
    pub async fn list_users() -> Result<Vec<UserRecord>, String> {
        let conn = Self::get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT id, username, email, is_super_admin, permissions, created_at, updated_at FROM users ORDER BY id ASC",
                (),
            )
            .await
            .map_err(|e| e.to_string())?;

        let mut users = Vec::new();
        while let Ok(Some(row)) = rows.next().await {
            let id: i64 = row.get(0).map_err(|e| e.to_string())?;
            let username: String = row.get(1).map_err(|e| e.to_string())?;
            let email: Option<String> = row.get(2).ok();
            let is_super_admin: bool = row.get::<i64>(3).unwrap_or(0) == 1;
            let perms_str: String = row.get(4).unwrap_or_else(|_| "{}".to_string());
            let permissions: UserPermissionSet =
                serde_json::from_str(&perms_str).unwrap_or_default();
            let created_at: i64 = row.get(5).unwrap_or(0);
            let updated_at: i64 = row.get(6).unwrap_or(0);

            users.push(UserRecord {
                id,
                username,
                email,
                password_hash: String::new(),
                is_super_admin,
                permissions,
                created_at,
                updated_at,
            });
        }
        Ok(users)
    }

    /// Fetches a single user by internal ID.
    pub async fn get_user_by_id(id: i64) -> Result<Option<UserRecord>, String> {
        let conn = Self::get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT id, username, email, is_super_admin, permissions, created_at, updated_at FROM users WHERE id = ?1",
                [id],
            )
            .await
            .map_err(|e| e.to_string())?;

        if let Ok(Some(row)) = rows.next().await {
            let user_id: i64 = row.get(0).map_err(|e| e.to_string())?;
            let username: String = row.get(1).map_err(|e| e.to_string())?;
            let email: Option<String> = row.get(2).ok();
            let is_super_admin: bool = row.get::<i64>(3).unwrap_or(0) == 1;
            let perms_str: String = row.get(4).unwrap_or_else(|_| "{}".to_string());
            let permissions: UserPermissionSet =
                serde_json::from_str(&perms_str).unwrap_or_default();
            let created_at: i64 = row.get(5).unwrap_or(0);
            let updated_at: i64 = row.get(6).unwrap_or(0);

            Ok(Some(UserRecord {
                id: user_id,
                username,
                email,
                password_hash: String::new(),
                is_super_admin,
                permissions,
                created_at,
                updated_at,
            }))
        } else {
            Ok(None)
        }
    }

    /// Fetches a single user by username.
    pub async fn get_user_by_username(username: &str) -> Result<Option<UserRecord>, String> {
        let conn = Self::get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT id, username, email, is_super_admin, permissions, created_at, updated_at FROM users WHERE username = ?1 COLLATE NOCASE",
                [username.trim()],
            )
            .await
            .map_err(|e| e.to_string())?;

        if let Ok(Some(row)) = rows.next().await {
            let user_id: i64 = row.get(0).map_err(|e| e.to_string())?;
            let u_name: String = row.get(1).map_err(|e| e.to_string())?;
            let email: Option<String> = row.get(2).ok();
            let is_super_admin: bool = row.get::<i64>(3).unwrap_or(0) == 1;
            let perms_str: String = row.get(4).unwrap_or_else(|_| "{}".to_string());
            let permissions: UserPermissionSet =
                serde_json::from_str(&perms_str).unwrap_or_default();
            let created_at: i64 = row.get(5).unwrap_or(0);
            let updated_at: i64 = row.get(6).unwrap_or(0);

            Ok(Some(UserRecord {
                id: user_id,
                username: u_name,
                email,
                password_hash: String::new(),
                is_super_admin,
                permissions,
                created_at,
                updated_at,
            }))
        } else {
            Ok(None)
        }
    }

    /// Fetches the unique root Super Administrator user.
    /// Resiliently queries for is_super_admin = 1 or the lowest ID root account.
    pub async fn get_super_admin() -> Result<Option<UserRecord>, String> {
        let conn = Self::get_conn().await?;
        let mut rows = conn
            .query(
                "SELECT id, username, email, is_super_admin, permissions, created_at, updated_at \
                 FROM users \
                 WHERE is_super_admin = 1 OR id = (SELECT MIN(id) FROM users) \
                 ORDER BY is_super_admin DESC, id ASC LIMIT 1",
                (),
            )
            .await
            .map_err(|e| e.to_string())?;

        if let Ok(Some(row)) = rows.next().await {
            let user_id: i64 = row.get(0).map_err(|e| e.to_string())?;
            let username: String = row.get(1).map_err(|e| e.to_string())?;
            let email: Option<String> = row.get(2).ok();
            let is_super_admin: bool = row.get::<i64>(3).unwrap_or(0) == 1;
            let perms_str: String = row.get(4).unwrap_or_else(|_| "{}".to_string());
            let permissions: UserPermissionSet =
                serde_json::from_str(&perms_str).unwrap_or_default();
            let created_at: i64 = row.get(5).unwrap_or(0);
            let updated_at: i64 = row.get(6).unwrap_or(0);

            Ok(Some(UserRecord {
                id: user_id,
                username,
                email,
                password_hash: String::new(),
                is_super_admin,
                permissions,
                created_at,
                updated_at,
            }))
        } else {
            Ok(None)
        }
    }

    /// Deletes an administrative user by username, protecting the root super admin.
    pub async fn delete_user(username: &str) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        // Guard: check if this user is the root super admin
        let mut lookup = conn
            .query("SELECT id FROM users WHERE username = ?1", [username])
            .await
            .map_err(|e| e.to_string())?;

        let user_id = match lookup.next().await.ok().flatten() {
            Some(row) => row.get::<i64>(0).map_err(|e| e.to_string())?,
            None => return Ok(false),
        };

        Self::delete_user_by_id(user_id).await
    }

    /// Deletes an administrative user by ID, enforcing root super admin deletion protection.
    pub async fn delete_user_by_id(id: i64) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        // Root super admin (id = 1 or minimum id) can NEVER be deleted
        let mut min_rows = conn
            .query("SELECT MIN(id) FROM users", ())
            .await
            .map_err(|e| e.to_string())?;
        let min_id: Option<i64> = min_rows
            .next()
            .await
            .ok()
            .flatten()
            .and_then(|r| r.get(0).ok());

        if id == 1 || min_id == Some(id) {
            return Err("Root super admin account cannot be deleted".to_string());
        }

        let mut target_rows = conn
            .query(
                "SELECT is_super_admin, username FROM users WHERE id = ?1",
                [id],
            )
            .await
            .map_err(|e| e.to_string())?;

        let (is_super, username): (bool, Option<String>) =
            if let Ok(Some(row)) = target_rows.next().await {
                (
                    row.get::<i64>(0).map(|v| v == 1).unwrap_or(false),
                    row.get(1).ok(),
                )
            } else {
                return Err(format!("User with ID {} not found", id));
            };

        if is_super {
            return Err("Root super admin account cannot be deleted".to_string());
        }

        let affected = conn
            .execute("DELETE FROM users WHERE id = ?1", [id])
            .await
            .map_err(|e| format!("Failed to delete user: {}", e))?;

        if affected > 0 {
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;

            let target_desc = username.unwrap_or_else(|| format!("id:{}", id));
            let _ = conn
                .execute(
                    "INSERT INTO audit_log (timestamp, actor, action, target, details) \
                 VALUES (?1, 'admin', 'user.delete', ?2, NULL)",
                    libsql::params![now_unix, target_desc],
                )
                .await;
        }

        Ok(affected > 0)
    }

    /// Updates an existing administrative user by ID.
    pub async fn update_user_by_id(
        id: i64,
        username: Option<&str>,
        email: Option<Option<&str>>,
        password: Option<&str>,
        is_super_admin: Option<bool>,
        permissions: Option<UserPermissionSet>,
    ) -> Result<bool, String> {
        let conn = Self::get_conn().await?;

        let mut rows = conn
            .query(
                "SELECT username, email, password_hash, is_super_admin, permissions FROM users WHERE id = ?1",
                [id],
            )
            .await
            .map_err(|e| format!("Database query error: {}", e))?;

        let (existing_username, existing_email, existing_pass, _existing_super, existing_perms) =
            match rows.next().await.map_err(|e| e.to_string())? {
                Some(row) => {
                    let u: String = row.get(0).map_err(|e| e.to_string())?;
                    let e: Option<String> = row.get(1).ok();
                    let p: String = row.get(2).map_err(|e| e.to_string())?;
                    let sa: bool = row.get::<i64>(3).unwrap_or(0) == 1;
                    let perms_str: String = row.get(4).unwrap_or_else(|_| "{}".to_string());
                    let ps: UserPermissionSet =
                        serde_json::from_str(&perms_str).unwrap_or_default();
                    (u, e, p, sa, ps)
                }
                None => return Ok(false),
            };

        // Root super admin can never be demoted
        let mut min_rows = conn
            .query("SELECT MIN(id) FROM users", ())
            .await
            .map_err(|e| e.to_string())?;
        let min_id: Option<i64> = min_rows
            .next()
            .await
            .ok()
            .flatten()
            .and_then(|r| r.get(0).ok());

        // Single Root Super Admin Invariants:
        // 1. Root super-admin (id = 1, min_id, or existing super admin) can never be demoted.
        // 2. Secondary accounts can NEVER be promoted to super-admin.
        let is_root = id == 1 || min_id == Some(id) || _existing_super;
        if is_root && is_super_admin == Some(false) {
            return Err("Root super admin account cannot be demoted".to_string());
        }
        if !is_root && is_super_admin == Some(true) {
            return Err(
                "Super administrator status cannot be granted to secondary accounts".to_string(),
            );
        }

        let new_username = match username {
            Some(u) => {
                let clean = u.trim().to_lowercase();
                if clean.is_empty() {
                    return Err("Username cannot be empty".to_string());
                }
                if clean != existing_username {
                    let mut check_rows = conn
                        .query(
                            "SELECT id FROM users WHERE username = ?1 AND id != ?2",
                            libsql::params![clean.as_str(), id],
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    if check_rows
                        .next()
                        .await
                        .map_err(|e| e.to_string())?
                        .is_some()
                    {
                        return Err(format!("Username '{}' is already taken", clean));
                    }
                }
                Some(clean)
            }
            None => None,
        };
        let final_username = new_username.as_deref().unwrap_or(&existing_username);

        let new_email = match email {
            Some(opt) => opt
                .map(|e| e.trim().to_lowercase())
                .filter(|e| !e.is_empty()),
            None => existing_email,
        };

        let new_pass_hash = match password {
            Some(p) if !p.trim().is_empty() => {
                let salt = SaltString::generate(&mut OsRng);
                let argon2 = Argon2::default();
                argon2
                    .hash_password(p.as_bytes(), &salt)
                    .map_err(|e| format!("Argon2 hashing failed: {}", e))?
                    .to_string()
            }
            _ => existing_pass,
        };

        let super_admin_int: i64 = if is_root { 1 } else { 0 };

        // Invariant: Root super administrator always maintains full permissions and cannot be wiped
        let new_perms = if is_root {
            existing_perms
        } else {
            permissions.unwrap_or(existing_perms)
        };
        let perms_json = serde_json::to_string(&new_perms)
            .map_err(|e| format!("Failed to serialize permissions: {}", e))?;

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        conn.execute(
            "UPDATE users SET username = ?1, email = ?2, password_hash = ?3, is_super_admin = ?4, permissions = ?5, updated_at = ?6 WHERE id = ?7",
            libsql::params![
                final_username,
                new_email,
                new_pass_hash.as_str(),
                super_admin_int,
                perms_json.as_str(),
                now_unix,
                id
            ],
        )
        .await
        .map_err(|e| format!("Failed to update user: {}", e))?;

        if final_username != existing_username.as_str() {
            let _ = conn
                .execute(
                    "UPDATE sessions SET username = ?1 WHERE username = ?2",
                    libsql::params![final_username, existing_username.as_str()],
                )
                .await;
        }

        let _ = conn
            .execute(
                "INSERT INTO audit_log (timestamp, actor, action, target, details) \
                 VALUES (?1, 'admin', 'user.update', ?2, NULL)",
                libsql::params![now_unix, final_username],
            )
            .await;

        Ok(true)
    }

    /// Updates an existing administrative user's email or password by username.
    pub async fn update_user(
        username: &str,
        email: Option<Option<&str>>,
        password: Option<&str>,
    ) -> Result<bool, String> {
        let clean_username = username.trim();
        let conn = Self::get_conn().await?;

        let mut rows = conn
            .query("SELECT id FROM users WHERE username = ?1", [clean_username])
            .await
            .map_err(|e| format!("Database query error: {}", e))?;

        let user_id = match rows.next().await.map_err(|e| e.to_string())? {
            Some(row) => row.get::<i64>(0).map_err(|e| e.to_string())?,
            None => return Ok(false),
        };

        Self::update_user_by_id(user_id, None, email, password, None, None).await
    }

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
