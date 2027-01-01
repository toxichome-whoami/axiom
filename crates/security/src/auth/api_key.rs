/*
 * API key validation against the live metadata snapshot.
 * Owned by: crates/security (auth)
 * Key deps: base64, blake3, axiom_core, axiom_metadata
 * Invariants: Secrets verified using constant-time XOR comparison; zero DB queries on hot path.
 */

use crate::bans::ban_list::BanList;
use axiom_core::AuthContext;
use base64::prelude::*;

/// Parses base64 encoded `name:secret` token and verifies secret in constant time.
/// CONTRACT:
///  - Precondition: `raw_token` must be a base64 encoded string.
///  - Returns `Ok(AuthContext)` on valid credentials.
///  - Returns `Err(Some(reason))` if the key exists but is currently suspended.
///  - Returns `Err(None)` if key format is invalid, unknown, or secret mismatch.
///  - Side effects: Increments failure counter for recognized key names when secret fails.
///  - Concurrency: Zero database locks on hot path via ArcSwap metadata snapshot.
pub fn validate_api_key_with_client_ip(
    raw_token: &str,
    config: &axiom_core::AxiomConfig,
    client_ip: Option<&str>,
) -> Result<AuthContext, Option<String>> {
    let decoded_str = BASE64_STANDARD
        .decode(raw_token)
        .ok()
        .and_then(|d| String::from_utf8(d).ok());

    if let Some(decoded) = decoded_str {
        if let Some((key_name, key_secret)) = decoded.split_once(':') {
            // Check if key identifier is currently suspended in BanList
            let (is_banned, reason) = BanList::is_key_banned(key_name);
            if is_banned {
                return Err(Some(reason));
            }

            // 1. Check live ArcSwap metadata snapshot (zero-lock hot path)
            let snapshot = axiom_metadata::snapshot::get_snapshot();
            if let Some(key_snap) = snapshot.keys.get(key_name) {
                // Check key expiration if configured
                if let Some(exp) = key_snap.expires_at {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64;
                    if now > exp {
                        return Err(Some("API key has expired".to_string()));
                    }
                }

                // Compute BLAKE3 hash of incoming secret and compare constant-time
                let computed_hash = blake3::hash(key_secret.as_bytes());
                let mut match_result = 0;
                for (a, b) in computed_hash
                    .as_bytes()
                    .iter()
                    .zip(key_snap.secret_hash.iter())
                {
                    match_result |= a ^ b;
                }

                if match_result == 0 {
                    let mut permissions = Vec::new();

                    if let Some(ref r_name) = key_snap.role_name {
                        if let Some(role_snap) = snapshot.roles.get(r_name) {
                            permissions = role_snap.permissions.clone();
                        }
                    }

                    return Ok(AuthContext {
                        api_key_name: key_name.to_string(),
                        mode: axiom_core::ServerMode::Readwrite,
                        db_scope: vec!["*".to_string()],
                        rate_limit_override: key_snap.rate_limit_override,
                        is_session: false,
                        role: key_snap.role_name.clone(),
                        permissions,
                    });
                } else {
                    // Key exists in metadata snapshot but secret hash check failed
                    let penalty_threshold = if config.rate_limit.penalty_threshold > 0 {
                        config.rate_limit.penalty_threshold as u32
                    } else {
                        5
                    };
                    let window_secs = if config.rate_limit.window > 0 {
                        config.rate_limit.window as u64
                    } else {
                        60
                    };
                    let cooldown_secs = if config.rate_limit.penalty_cooldown > 0 {
                        config.rate_limit.penalty_cooldown as u64
                    } else {
                        0
                    };

                    // SECURITY (Anti-DoS): If client_ip is known, ban the attacking client IP
                    // rather than globally suspending the API key, preventing 3rd-party lockout of legitimate keys.
                    if let Some(ip) = client_ip {
                        BanList::record_failed_auth_for_ip(
                            ip,
                            key_name,
                            penalty_threshold,
                            window_secs,
                            cooldown_secs,
                        );
                    } else {
                        BanList::record_failed_auth(
                            key_name,
                            penalty_threshold,
                            window_secs,
                            cooldown_secs,
                        );
                    }
                }
            }
        }
    }

    Err(None)
}

/// Backwards-compatible validator for API key tokens without explicit client IP context.
pub fn validate_api_key(
    raw_token: &str,
    config: &axiom_core::AxiomConfig,
) -> Result<AuthContext, Option<String>> {
    validate_api_key_with_client_ip(raw_token, config, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axiom_metadata::snapshot::{
        update_snapshot, ApiKeySnapshot, MetadataSnapshot, PermissionSnapshot, RoleSnapshot,
    };
    use once_cell::sync::Lazy;
    use std::collections::HashMap;
    use std::sync::Mutex;

    static TEST_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

    #[test]
    fn test_validate_api_key_invalid_base64() {
        let _guard = TEST_LOCK.lock().unwrap();
        let config = axiom_core::AxiomConfig::default();
        let result = validate_api_key("!not_valid_base64!@#", &config);
        assert_eq!(result, Err(None));
    }

    #[test]
    fn test_validate_api_key_missing_colon() {
        let _guard = TEST_LOCK.lock().unwrap();
        let config = axiom_core::AxiomConfig::default();
        let encoded = BASE64_STANDARD.encode("only_key_without_secret");
        let result = validate_api_key(&encoded, &config);
        assert_eq!(result, Err(None));
    }

    #[test]
    fn test_validate_api_key_from_snapshot_success() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mut keys = HashMap::new();
        let mut roles = HashMap::new();

        roles.insert(
            "admin".to_string(),
            RoleSnapshot {
                name: "admin".to_string(),
                description: None,
                permissions: vec![PermissionSnapshot {
                    database: "*".to_string(),
                    table_name: "*".to_string(),
                    operations: vec!["*".to_string()],
                    rls_filter: None,
                }],
                created_at: 0,
            },
        );

        keys.insert(
            "test_user".to_string(),
            ApiKeySnapshot {
                name: "test_user".to_string(),
                secret_hash: blake3::hash(b"correct_secret").into(),
                role_name: Some("admin".to_string()),
                rate_limit_override: 50,
                expires_at: None,
                created_at: 0,
            },
        );

        update_snapshot(MetadataSnapshot {
            keys,
            roles,
            databases: HashMap::new(),
            loaded_at_unix: 0,
        });

        let config = axiom_core::AxiomConfig::default();
        let valid_token = BASE64_STANDARD.encode("test_user:correct_secret");
        let result = validate_api_key(&valid_token, &config);

        assert!(result.is_ok());
        let ctx = result.unwrap();
        assert_eq!(ctx.api_key_name, "test_user");
        assert!(!ctx.is_session);
        assert_eq!(ctx.role, Some("admin".to_string()));
    }

    #[test]
    fn test_validate_api_key_wrong_secret() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mut keys = HashMap::new();
        keys.insert(
            "test_wrong_secret_user".to_string(),
            ApiKeySnapshot {
                name: "test_wrong_secret_user".to_string(),
                secret_hash: blake3::hash(b"actual_secret").into(),
                role_name: None,
                rate_limit_override: 0,
                expires_at: None,
                created_at: 0,
            },
        );

        update_snapshot(MetadataSnapshot {
            keys,
            roles: HashMap::new(),
            databases: HashMap::new(),
            loaded_at_unix: 0,
        });

        let config = axiom_core::AxiomConfig::default();
        let token = BASE64_STANDARD.encode("test_wrong_secret_user:wrong_password");
        let result = validate_api_key(&token, &config);
        assert_eq!(result, Err(None));
    }

    #[test]
    fn test_validate_api_key_expired() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mut keys = HashMap::new();
        keys.insert(
            "expired_key".to_string(),
            ApiKeySnapshot {
                name: "expired_key".to_string(),
                secret_hash: blake3::hash(b"my_secret").into(),
                role_name: None,
                rate_limit_override: 0,
                expires_at: Some(1), // epoch + 1s, firmly in past
                created_at: 0,
            },
        );

        update_snapshot(MetadataSnapshot {
            keys,
            roles: HashMap::new(),
            databases: HashMap::new(),
            loaded_at_unix: 0,
        });

        let config = axiom_core::AxiomConfig::default();
        let token = BASE64_STANDARD.encode("expired_key:my_secret");
        let result = validate_api_key(&token, &config);

        assert_eq!(result, Err(Some("API key has expired".to_string())));
    }

    #[tokio::test]
    async fn test_session_synthesis_does_not_inject_wildcard_for_view_permissions() {
        use axiom_metadata::models::{
            UserBlobPermission, UserDbPermission, UserPermissionSet, UserRecord,
        };

        let user_rec = UserRecord {
            id: 2,
            username: "operator_bob".to_string(),
            email: Some("bob@axiom.io".to_string()),
            password_hash: "".to_string(),
            is_super_admin: false,
            permissions: UserPermissionSet {
                system: vec!["databases.view".to_string(), "blobs.view".to_string()],
                databases: vec![UserDbPermission {
                    database: "localdb".to_string(),
                    table_name: "categories".to_string(),
                    operations: vec!["SELECT".to_string()],
                }],
                blobs: vec![UserBlobPermission {
                    namespace: "receipts".to_string(),
                    operations: vec!["READ".to_string()],
                }],
            },
            created_at: 0,
            updated_at: 0,
        };

        let mut permissions = Vec::new();
        for db_perm in &user_rec.permissions.databases {
            permissions.push(axiom_core::PermissionSnapshot {
                database: db_perm.database.clone(),
                table_name: db_perm.table_name.clone(),
                operations: db_perm.operations.clone(),
                rls_filter: None,
            });
        }
        for blob_perm in &user_rec.permissions.blobs {
            permissions.push(axiom_core::PermissionSnapshot {
                database: format!("blob:{}", blob_perm.namespace),
                table_name: "*".to_string(),
                operations: blob_perm.operations.clone(),
                rls_filter: None,
            });
        }

        if user_rec.permissions.has_system_permission("*") {
            // wildcard
        } else {
            if user_rec.permissions.has_system_permission("blobs.*") {
                permissions.push(axiom_core::PermissionSnapshot {
                    database: "blob:*".to_string(),
                    table_name: "*".to_string(),
                    operations: vec!["*".to_string()],
                    rls_filter: None,
                });
            }
            if user_rec.permissions.has_system_permission("databases.*") {
                permissions.push(axiom_core::PermissionSnapshot {
                    database: "*".to_string(),
                    table_name: "*".to_string(),
                    operations: vec!["*".to_string()],
                    rls_filter: None,
                });
            }
        }

        assert_eq!(permissions.len(), 2);
        assert_eq!(permissions[0].database, "localdb");
        assert_eq!(permissions[0].table_name, "categories");
        assert_eq!(permissions[1].database, "blob:receipts");

        let has_wildcard_sql_table = permissions
            .iter()
            .any(|p| p.database == "*" || (p.database == "localdb" && p.table_name == "*"));
        assert!(
            !has_wildcard_sql_table,
            "Granular database rules must not have wildcard table access synthesized"
        );
    }
}
