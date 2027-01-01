/*
 * Administrative permission guards and capability payload validation.
 * Owned by: crates/admin
 * Key deps: axiom-policy, serde
 * Invariants: Core PBAC evaluation lives in axiom-policy; this module exposes the admin guard surface.
 */

pub use axiom_policy::check_permission;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionPayload {
    pub database: String,
    pub table_name: String,
    pub operations: Vec<String>,
    #[serde(default)]
    pub rls_filter: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axiom_core::AuthContext;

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
