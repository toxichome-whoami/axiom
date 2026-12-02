/*
 * Admin HTTP API route handlers for keys, databases, status, and metadata synchronization.
 * Owned by: api/admin
 * Key deps: axum, serde, serde_json, base64, crate::metadata
 * Invariants: Endpoints require an active admin session token; keys are returned in plaintext only upon creation.
 * Last structural change: Phase 1 initial implementation of Admin API.
 */

use axum::http::StatusCode;

use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::store::MetadataStore;

pub const SETUP_SESSION_TTL_SECS: i64 = 30 * 24 * 60 * 60; // 30 days initial admin setup session
pub const LOGIN_SESSION_TTL_SECS: i64 = 7 * 24 * 60 * 60; // 7 days standard admin login session

/// Validates that an administrative identifier (database alias, role name, or API key name)
/// is strictly lowercase alphanumeric with underscores or hyphens (`^[a-z0-9_-]+$`).
/// Rejects spaces, uppercase characters, and special symbols.
pub fn validate_clean_name(kind: &str, name: &str) -> Result<(), AxiomError> {
    if name.is_empty() {
        return Err(AxiomError::new(
            "INVALID_NAME",
            &format!("{} cannot be empty", kind),
            StatusCode::BAD_REQUEST,
        ));
    }

    if name.len() > 64 {
        return Err(AxiomError::new(
            "INVALID_NAME",
            &format!("{} exceeds maximum length of 64 characters", kind),
            StatusCode::BAD_REQUEST,
        ));
    }

    // Require first and last characters to be alphanumeric
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(AxiomError::new(
            "INVALID_NAME",
            &format!("{} must start with a lowercase letter or digit", kind),
            StatusCode::BAD_REQUEST,
        ));
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return Err(AxiomError::new(
            "INVALID_NAME",
            &format!("{} must end with a lowercase letter or digit", kind),
            StatusCode::BAD_REQUEST,
        ));
    }

    for c in name.chars() {
        if !c.is_ascii_lowercase() && !c.is_ascii_digit() && c != '_' && c != '-' {
            return Err(AxiomError::new(
                "INVALID_NAME",
                &format!(
                    "{} '{}' is invalid: must be strictly lowercase alphanumeric with hyphens or underscores (e.g. 'data_element' or 'data-element')",
                    kind, name
                ),
                StatusCode::BAD_REQUEST,
            ));
        }
    }

    Ok(())
}

/// Enforces that the calling operator session possesses the required PBAC capability.
/// Super-admin accounts (role == "admin" or is_super_admin == true) bypass all checks.
pub async fn check_permission(auth: &AuthContext, required: &str) -> Result<(), AxiomError> {
    if !auth.is_session {
        return Err(AxiomError::new(
            "FORBIDDEN",
            "Admin session privileges required",
            StatusCode::FORBIDDEN,
        ));
    }

    // Fast-path: Super-administrator session bypasses all capability checks
    if auth.role.as_deref() == Some("admin") {
        return Ok(());
    }

    // In-memory fast-path: Check granular system capabilities synthesized in AuthContext
    let has_in_memory_perm = auth.permissions.iter().any(|p| {
        (p.database == "system" || p.database == "*")
            && p.operations.iter().any(|op| {
                op == "*"
                    || op == required
                    || (op.ends_with(".*") && required.starts_with(op.trim_end_matches('*')))
            })
    });
    if has_in_memory_perm {
        return Ok(());
    }

    // Fallback: Check operator's granular capabilities from metadata store
    let actor = auth
        .api_key_name
        .strip_prefix("user:")
        .unwrap_or(&auth.api_key_name);
    if let Ok(Some(calling_user)) = MetadataStore::get_user_by_username(actor).await {
        if calling_user.is_super_admin || calling_user.permissions.has_system_permission(required) {
            return Ok(());
        }
    }

    Err(AxiomError::new(
        "FORBIDDEN",
        &format!(
            "Insufficient privileges: permission '{}' is required for this action",
            required
        ),
        StatusCode::FORBIDDEN,
    ))
}

/// Resolves and sanitizes database connection URLs with security constraints:
/// - LibSQL / SQLite:
///   - If URL is empty or whitespace: defaults to local file `sqlite://data/{alias}.db`
///   - If local file path: enforces strict jail to the `data/` directory.
///     Rejects directory traversal (`..`), absolute drive paths (e.g. `C:`), and root paths.
///   - If token is provided (for Turso or remote LibSQL): appends `?authToken={token}` if not already present.
/// - Other engines:
///   - Requires non-empty URL.
pub fn resolve_and_sanitize_db_url(
    alias: &str,
    raw_url: &str,
    engine: Option<&str>,
    token: Option<&str>,
) -> Result<String, AxiomError> {
    let trimmed = raw_url.trim();
    let engine_lower = engine.unwrap_or("").trim().to_lowercase();
    let is_libsql = engine_lower == "libsql"
        || engine_lower == "sqlite"
        || trimmed.starts_with("libsql://")
        || trimmed.starts_with("sqlite://")
        || trimmed.starts_with("file:")
        || trimmed.starts_with("file://");

    let mut resolved = if is_libsql {
        if trimmed.is_empty() {
            // Default to embedded sqlite file in data/ directory
            let clean_alias = alias.trim();
            if clean_alias.is_empty() {
                "sqlite://data/database.db".to_string()
            } else {
                format!("sqlite://data/{}.db", clean_alias)
            }
        } else if trimmed == ":memory:"
            || trimmed == "sqlite://:memory:"
            || trimmed == "file::memory:"
            || trimmed == "file://:memory:"
        {
            "sqlite://:memory:".to_string()
        } else if trimmed.starts_with("libsql://")
            || trimmed.starts_with("https://")
            || trimmed.starts_with("http://")
        {
            // Remote Turso or LibSQL server
            trimmed.to_string()
        } else {
            // Local file path - must be jailed strictly to data/
            let stripped = trimmed
                .strip_prefix("sqlite://")
                .or_else(|| trimmed.strip_prefix("file://"))
                .or_else(|| trimmed.strip_prefix("file:"))
                .unwrap_or(trimmed);

            let normalized = stripped.replace('\\', "/");

            // Disallow directory traversal
            if normalized.contains("..") {
                return Err(AxiomError::new(
                    "FORBIDDEN_PATH",
                    "Local database files are restricted to the 'data/' directory. Directory traversal ('..') is prohibited.",
                    StatusCode::FORBIDDEN,
                ));
            }

            // Disallow Windows drive letters (e.g. C:, D:)
            if normalized.contains(':') {
                return Err(AxiomError::new(
                    "FORBIDDEN_PATH",
                    "Local database files are restricted to the 'data/' directory. Absolute drive paths are prohibited.",
                    StatusCode::FORBIDDEN,
                ));
            }

            // Disallow Unix root paths (e.g. /etc/passwd)
            if normalized.starts_with('/') {
                return Err(AxiomError::new(
                    "FORBIDDEN_PATH",
                    "Local database files are restricted to the 'data/' directory. Absolute root paths are prohibited.",
                    StatusCode::FORBIDDEN,
                ));
            }

            let path_part = normalized.trim_start_matches("./");
            if path_part.starts_with("data/") {
                format!("sqlite://{}", path_part)
            } else {
                format!("sqlite://data/{}", path_part.trim_start_matches('/'))
            }
        }
    } else {
        if trimmed.is_empty() {
            return Err(AxiomError::new(
                "INVALID_URL",
                "Database connection URL cannot be empty",
                StatusCode::BAD_REQUEST,
            ));
        }
        trimmed.to_string()
    };

    // If an auth token was supplied and the resolved URL doesn't already contain authToken
    if let Some(tok) = token.map(|t| t.trim()).filter(|t| !t.is_empty()) {
        if !resolved.contains("authToken=") {
            if resolved.contains('?') {
                resolved.push_str(&format!("&authToken={}", tok));
            } else {
                resolved.push_str(&format!("?authToken={}", tok));
            }
        }
    }

    Ok(resolved)
}

// ─── Request Schemas ───────────────────────────────────────────────────────

mod auth_users;
mod cluster;
mod databases;
mod keys_roles;
mod system;

pub use auth_users::*;
pub use cluster::*;
pub use databases::*;
pub use keys_roles::*;
pub use system::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trusted_device_token_lifecycle() {
        let username = "admin_sec_test";
        let secret = "axiom_secret_test_entropy_9988";
        let (token, exp) = create_trusted_device_token(username, secret);

        assert!(exp > 0);
        assert!(verify_trusted_device_token(&token, username, secret));

        // Tampered username fails
        assert!(!verify_trusted_device_token(&token, "attacker", secret));

        // Tampered secret fails
        assert!(!verify_trusted_device_token(
            &token,
            username,
            "wrong_secret"
        ));

        // Malformed token fails
        assert!(!verify_trusted_device_token(
            "garbage.token",
            username,
            secret
        ));
    }

    #[test]
    fn test_lockout_constants() {
        assert_eq!(MAX_ACCOUNT_FAILED_ATTEMPTS, 5);
        assert_eq!(MAX_TRUSTED_ACCOUNT_FAILED_ATTEMPTS, 15);
        assert_eq!(ACCOUNT_LOCKOUT_WINDOW_SECS, 900);
    }

    #[test]
    fn test_validate_clean_name() {
        // Valid names
        assert!(validate_clean_name("database", "data_element").is_ok());
        assert!(validate_clean_name("role", "data-element").is_ok());
        assert!(validate_clean_name("key", "analytics_db_01").is_ok());
        assert!(validate_clean_name("role", "admin-read-only").is_ok());

        // Invalid names: uppercase, spaces, special symbols
        assert!(validate_clean_name("database", "adadad ADADAD").is_err());
        assert!(validate_clean_name("database", "DataElement").is_err());
        assert!(validate_clean_name("database", "DATA_ELEMENT").is_err());
        assert!(validate_clean_name("role", "role with spaces").is_err());
        assert!(validate_clean_name("key", "key@name!").is_err());
        assert!(validate_clean_name("key", "-start_with_dash").is_err());
        assert!(validate_clean_name("key", "end_with_dash-").is_err());
        assert!(validate_clean_name("key", "").is_err());
    }

    #[test]
    fn test_resolve_and_sanitize_db_url() {
        // 1. LibSQL / SQLite empty URL defaults to sqlite://data/{alias}.db
        let default_url = resolve_and_sanitize_db_url("mydb", "", Some("libsql"), None).unwrap();
        assert_eq!(default_url, "sqlite://data/mydb.db");

        // 2. LibSQL / SQLite with relative filename puts it in data/
        let rel_url =
            resolve_and_sanitize_db_url("mydb", "my_custom.db", Some("libsql"), None).unwrap();
        assert_eq!(rel_url, "sqlite://data/my_custom.db");

        // 3. LibSQL / SQLite with data/ prefix stays intact
        let in_data =
            resolve_and_sanitize_db_url("mydb", "data/nested.db", Some("libsql"), None).unwrap();
        assert_eq!(in_data, "sqlite://data/nested.db");

        let sqlite_in_data =
            resolve_and_sanitize_db_url("mydb", "sqlite://data/nested.db", None, None).unwrap();
        assert_eq!(sqlite_in_data, "sqlite://data/nested.db");

        // 4. Memory databases permitted
        let mem = resolve_and_sanitize_db_url("mydb", ":memory:", Some("libsql"), None).unwrap();
        assert_eq!(mem, "sqlite://:memory:");

        // 5. Remote Turso URL with token
        let turso = resolve_and_sanitize_db_url(
            "turso_db",
            "libsql://my-org.turso.io",
            Some("libsql"),
            Some("jwt_token_123"),
        )
        .unwrap();
        assert_eq!(turso, "libsql://my-org.turso.io?authToken=jwt_token_123");

        // 6. Remote Turso with existing param
        let turso_existing = resolve_and_sanitize_db_url(
            "turso_db",
            "libsql://my-org.turso.io?tls=true",
            Some("libsql"),
            Some("jwt_token_123"),
        )
        .unwrap();
        assert_eq!(
            turso_existing,
            "libsql://my-org.turso.io?tls=true&authToken=jwt_token_123"
        );

        // 7. Security: Directory traversal rejected
        let trav = resolve_and_sanitize_db_url("mydb", "../evil.db", Some("libsql"), None);
        assert!(trav.is_err());
        assert_eq!(trav.unwrap_err().code, "FORBIDDEN_PATH");

        let trav_nested =
            resolve_and_sanitize_db_url("mydb", "data/../../evil.db", Some("libsql"), None);
        assert!(trav_nested.is_err());
        assert_eq!(trav_nested.unwrap_err().code, "FORBIDDEN_PATH");

        // 8. Security: Absolute drive paths rejected
        let drive = resolve_and_sanitize_db_url("mydb", "C:/Windows/win.db", Some("libsql"), None);
        assert!(drive.is_err());
        assert_eq!(drive.unwrap_err().code, "FORBIDDEN_PATH");

        // 9. Security: Root paths rejected
        let root = resolve_and_sanitize_db_url("mydb", "/etc/shadow.db", Some("libsql"), None);
        assert!(root.is_err());
        assert_eq!(root.unwrap_err().code, "FORBIDDEN_PATH");

        // 10. Non-libsql empty URL rejected
        let empty_pg = resolve_and_sanitize_db_url("pgdb", "", Some("postgres"), None);
        assert!(empty_pg.is_err());
        assert_eq!(empty_pg.unwrap_err().code, "INVALID_URL");
    }

    #[tokio::test]
    async fn test_check_permission_enforcement() {
        // 1. Non-session auth context must be rejected unconditionally
        let non_session_ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            role: Some("admin".to_string()),
            is_session: false,
            ..Default::default()
        };
        let res = check_permission(&non_session_ctx, "databases.create").await;
        assert!(res.is_err());
        assert_eq!(res.unwrap_err().code, "FORBIDDEN");

        // 2. Superadmin session bypasses check_permission
        let superadmin_ctx = AuthContext {
            api_key_name: "user:root".to_string(),
            role: Some("admin".to_string()),
            is_session: true,
            ..Default::default()
        };
        assert!(check_permission(&superadmin_ctx, "databases.create")
            .await
            .is_ok());
        assert!(check_permission(&superadmin_ctx, "blobs.delete")
            .await
            .is_ok());
        assert!(check_permission(&superadmin_ctx, "users.delete")
            .await
            .is_ok());

        // 3. Custom session user without privileges must be rejected
        let custom_missing = AuthContext {
            api_key_name: "user:ghost_operator".to_string(),
            role: Some("custom".to_string()),
            is_session: true,
            ..Default::default()
        };
        assert!(check_permission(&custom_missing, "databases.create")
            .await
            .is_err());
    }
}
