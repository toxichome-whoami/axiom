/*
 * Administrative session resolution with RAM caching and SQLite validation.
 * Owned by: crates/security (auth)
 * Key deps: axiom_core, axiom_metadata, axiom_cache
 * Invariants: Validated sessions and synthesized permissions are cached in RAM for 60 seconds.
 */

use axiom_core::AuthContext;

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedSession {
    username: String,
    is_super_admin: bool,
    permissions: Vec<axiom_core::PermissionSnapshot>,
}

/// Resolves an administrative session token into an AuthContext.
/// Returns None when the session is unknown or expired.
pub(crate) async fn resolve_session_context(session_id: &str) -> Option<AuthContext> {
    // Fast-path: Check RAM cache for active session before hitting SQLite
    let cache_key = format!("sess:{}", session_id);
    if let Some(user_bytes) = axiom_cache::CacheEngine::get(&cache_key).await {
        if let Ok(cached) = serde_json::from_slice::<CachedSession>(&user_bytes) {
            let ctx = AuthContext {
                api_key_name: format!("user:{}", cached.username),
                role: if cached.is_super_admin {
                    Some("admin".to_string())
                } else {
                    Some("custom".to_string())
                },
                is_session: true,
                permissions: cached.permissions,
                ..Default::default()
            };
            return Some(ctx);
        }
    }

    let username =
        match axiom_metadata::store::MetadataStore::validate_session(session_id).await {
            Ok(Some(username)) => username,
            _ => return None,
        };

    let mut is_super = false;
    let mut permissions = Vec::new();

    if let Ok(Some(user_rec)) =
        axiom_metadata::store::MetadataStore::get_user_by_username(&username).await
    {
        is_super = user_rec.is_super_admin;
        if !is_super {
            // 1. Granular Database permissions
            for db_perm in &user_rec.permissions.databases {
                permissions.push(axiom_core::PermissionSnapshot {
                    database: db_perm.database.clone(),
                    table_name: db_perm.table_name.clone(),
                    operations: db_perm.operations.clone(),
                    rls_filter: None,
                });
            }

            // 2. Granular Blob permissions
            for blob_perm in &user_rec.permissions.blobs {
                permissions.push(axiom_core::PermissionSnapshot {
                    database: format!("blob:{}", blob_perm.namespace),
                    table_name: "*".to_string(),
                    operations: blob_perm.operations.clone(),
                    rls_filter: None,
                });
            }

            // 3. System capabilities synthesis for blobs and databases
            if user_rec.permissions.has_system_permission("*") {
                permissions.push(axiom_core::PermissionSnapshot {
                    database: "*".to_string(),
                    table_name: "*".to_string(),
                    operations: vec!["*".to_string()],
                    rls_filter: None,
                });
                permissions.push(axiom_core::PermissionSnapshot {
                    database: "blob:*".to_string(),
                    table_name: "*".to_string(),
                    operations: vec!["*".to_string()],
                    rls_filter: None,
                });
            } else {
                // Blob wildcard system permission
                if user_rec.permissions.has_system_permission("blobs.*") {
                    permissions.push(axiom_core::PermissionSnapshot {
                        database: "blob:*".to_string(),
                        table_name: "*".to_string(),
                        operations: vec!["*".to_string()],
                        rls_filter: None,
                    });
                }

                // Database wildcard system permission
                if user_rec.permissions.has_system_permission("databases.*") {
                    permissions.push(axiom_core::PermissionSnapshot {
                        database: "*".to_string(),
                        table_name: "*".to_string(),
                        operations: vec!["*".to_string()],
                        rls_filter: None,
                    });
                }
            }

            // 4. System permissions synthesis for administrative control-plane
            permissions.push(axiom_core::PermissionSnapshot {
                database: "system".to_string(),
                table_name: "*".to_string(),
                operations: user_rec.permissions.system.clone(),
                rls_filter: None,
            });
        }
    }

    // Cache validated session and granular permissions in RAM for 60 seconds
    let cached = CachedSession {
        username: username.clone(),
        is_super_admin: is_super,
        permissions: permissions.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec(&cached) {
        axiom_cache::CacheEngine::set(
            &cache_key,
            bytes::Bytes::from(bytes),
            60,
            axiom_cache::Durability::MemoryOnly,
        )
        .await;
    }

    Some(AuthContext {
        api_key_name: format!("user:{}", username),
        role: if is_super {
            Some("admin".to_string())
        } else {
            Some("custom".to_string())
        },
        is_session: true,
        permissions,
        ..Default::default()
    })
}
