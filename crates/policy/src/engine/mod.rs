/*
 * RBAC authorization evaluation engine checking database, table, and operation permissions.
 * Owned by: policy
 * Key deps: axum::http::StatusCode, axiom_core
 * Invariants: Single authorization checkpoint; denies by default; zero locks on hot path.
 * Last structural change: Split database, blob, RLS, system-filter, and compatibility rules into submodules.
 */

pub mod blobs;
pub mod compatibility;
pub mod databases;
pub mod rls;
pub mod system;

pub struct PolicyEngine;

#[cfg(test)]
mod tests {
    use super::*;
    use axiom_core::{AuthContext, PermissionSnapshot, ServerMode};

    #[test]
    fn test_admin_bypass() {
        let admin_ctx = AuthContext {
            api_key_name: "admin_key".to_string(),
            mode: ServerMode::Readwrite,
            db_scope: vec![],
            rate_limit_override: 0,
            is_session: true,
            role: Some("admin".to_string()),
            permissions: vec![],
        };

        assert!(PolicyEngine::evaluate(&admin_ctx, "prod_db", "secrets", "DELETE").is_ok());
    }

    #[test]
    fn test_granular_table_permission() {
        let user_ctx = AuthContext {
            api_key_name: "app_key".to_string(),
            mode: ServerMode::Readwrite,
            db_scope: vec!["*".to_string()],
            rate_limit_override: 0,
            is_session: false,
            role: Some("app_role".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "analytics".to_string(),
                table_name: "events".to_string(),
                operations: vec!["SELECT".to_string(), "INSERT".to_string()],
                rls_filter: None,
            }],
        };

        // Allowed actions
        assert!(PolicyEngine::evaluate(&user_ctx, "analytics", "events", "SELECT").is_ok());
        // Verify wildcard table query (e.g. list_tables or scalar SELECT) succeeds for table-scoped role
        assert!(PolicyEngine::evaluate(&user_ctx, "analytics", "*", "SELECT").is_ok());
        // Verify wildcard table query (e.g. list_tables or scalar SELECT) succeeds for table-scoped role
        assert!(PolicyEngine::evaluate(&user_ctx, "analytics", "*", "SELECT").is_ok());
        assert!(PolicyEngine::evaluate(&user_ctx, "analytics", "events", "INSERT").is_ok());

        // Denied: Disallowed operation on permitted table
        assert!(PolicyEngine::evaluate(&user_ctx, "analytics", "events", "DELETE").is_err());

        // Denied: Disallowed table in permitted database
        assert!(PolicyEngine::evaluate(&user_ctx, "analytics", "users", "SELECT").is_err());

        // Denied: Disallowed database
        assert!(PolicyEngine::evaluate(&user_ctx, "production", "events", "SELECT").is_err());
    }

    #[test]
    fn test_wildcard_permissions() {
        let read_all_ctx = AuthContext {
            api_key_name: "audit_key".to_string(),
            mode: ServerMode::Readwrite,
            db_scope: vec![],
            rate_limit_override: 0,
            is_session: false,
            role: Some("auditor".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "*".to_string(),
                table_name: "*".to_string(),
                operations: vec!["SELECT".to_string()],
                rls_filter: None,
            }],
        };

        assert!(PolicyEngine::evaluate(&read_all_ctx, "db1", "table_x", "SELECT").is_ok());
        assert!(PolicyEngine::evaluate(&read_all_ctx, "db2", "table_y", "SELECT").is_ok());
        assert!(PolicyEngine::evaluate(&read_all_ctx, "db1", "table_x", "INSERT").is_err());
    }

    #[test]
    fn test_legacy_backward_compatibility() {
        let legacy_ro = AuthContext {
            api_key_name: "old_ro".to_string(),
            mode: ServerMode::Readonly,
            db_scope: vec!["my_db".to_string()],
            rate_limit_override: 0,
            is_session: false,
            role: None,
            permissions: vec![],
        };

        assert!(PolicyEngine::evaluate(&legacy_ro, "my_db", "any_table", "SELECT").is_ok());
        assert!(PolicyEngine::evaluate(&legacy_ro, "my_db", "any_table", "INSERT").is_err());
        assert!(PolicyEngine::evaluate(&legacy_ro, "other_db", "any_table", "SELECT").is_err());
    }

    #[test]
    fn test_select_only_role_cannot_insert() {
        let readonly_role_ctx = AuthContext {
            api_key_name: "ro_key".to_string(),
            mode: ServerMode::Readwrite,
            db_scope: vec![],
            rate_limit_override: 0,
            is_session: false,
            role: Some("readonly_role".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "app_db".to_string(),
                table_name: "customers".to_string(),
                operations: vec!["SELECT".to_string()],
                rls_filter: None,
            }],
        };

        // Allowed to SELECT
        assert!(
            PolicyEngine::evaluate(&readonly_role_ctx, "app_db", "customers", "SELECT").is_ok()
        );

        // Strictly forbidden to INSERT, UPDATE, or DELETE
        let insert_err =
            PolicyEngine::evaluate(&readonly_role_ctx, "app_db", "customers", "INSERT")
                .unwrap_err();
        assert_eq!(insert_err.code, "AUTH_FORBIDDEN");

        let update_err =
            PolicyEngine::evaluate(&readonly_role_ctx, "app_db", "customers", "UPDATE")
                .unwrap_err();
        assert_eq!(update_err.code, "AUTH_FORBIDDEN");

        let delete_err =
            PolicyEngine::evaluate(&readonly_role_ctx, "app_db", "customers", "DELETE")
                .unwrap_err();
        assert_eq!(delete_err.code, "AUTH_FORBIDDEN");
    }

    #[test]
    fn test_blob_policy_evaluation() {
        let user_ctx = AuthContext {
            api_key_name: "blob_writer".to_string(),
            mode: ServerMode::Readwrite,
            db_scope: vec![],
            rate_limit_override: 0,
            is_session: false,
            role: Some("blob_role".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "blob:media".to_string(),
                table_name: "*".to_string(),
                operations: vec!["READ".to_string(), "WRITE".to_string()],
                rls_filter: None,
            }],
        };

        // Allowed actions on "media" namespace
        assert!(PolicyEngine::evaluate_blob(&user_ctx, "media", "avatar.png", "READ").is_ok());
        assert!(PolicyEngine::evaluate_blob(&user_ctx, "media", "avatar.png", "WRITE").is_ok());

        // Denied DELETE on "media"
        let del_err =
            PolicyEngine::evaluate_blob(&user_ctx, "media", "avatar.png", "DELETE").unwrap_err();
        assert_eq!(del_err.code, "AUTH_FORBIDDEN");

        // Denied on another namespace "documents"
        let doc_err = PolicyEngine::evaluate_blob(&user_ctx, "documents", "contract.pdf", "READ")
            .unwrap_err();
        assert_eq!(doc_err.code, "AUTH_FORBIDDEN");
    }

    #[test]
    fn test_blob_wildcard_and_prefix_policy() {
        let wildcard_ctx = AuthContext {
            api_key_name: "global_blob_key".to_string(),
            mode: ServerMode::Readwrite,
            db_scope: vec![],
            rate_limit_override: 0,
            is_session: false,
            role: Some("global_blob".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "blob:*".to_string(),
                table_name: "uploads/*".to_string(),
                operations: vec!["READ".to_string()],
                rls_filter: None,
            }],
        };

        // Matching prefix on any namespace
        assert!(PolicyEngine::evaluate_blob(
            &wildcard_ctx,
            "photos",
            "uploads/profile.jpg",
            "READ"
        )
        .is_ok());
        assert!(
            PolicyEngine::evaluate_blob(&wildcard_ctx, "docs", "uploads/invoice.pdf", "READ")
                .is_ok()
        );

        // Non-matching key prefix
        let non_prefix_err =
            PolicyEngine::evaluate_blob(&wildcard_ctx, "photos", "system/config.json", "READ")
                .unwrap_err();
        assert_eq!(non_prefix_err.code, "AUTH_FORBIDDEN");

        // Write disallowed
        let write_err =
            PolicyEngine::evaluate_blob(&wildcard_ctx, "photos", "uploads/profile.jpg", "WRITE")
                .unwrap_err();
        assert_eq!(write_err.code, "AUTH_FORBIDDEN");

        // Namespace filtering
        let all_ns = vec![
            "photos".to_string(),
            "docs".to_string(),
            "private".to_string(),
        ];
        let filtered = PolicyEngine::filter_blob_namespaces(&wildcard_ctx, &all_ns);
        assert_eq!(filtered.len(), 3);
    }

    #[test]
    fn test_rls_predicate_extraction() {
        let rls_ctx = AuthContext {
            api_key_name: "tenant_tenantA".to_string(),
            mode: ServerMode::Readwrite,
            db_scope: vec![],
            rate_limit_override: 0,
            is_session: false,
            role: Some("tenant_role".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "analytics".to_string(),
                table_name: "orders".to_string(),
                operations: vec!["SELECT".to_string(), "UPDATE".to_string()],
                rls_filter: Some("org_id = :auth_key".to_string()),
            }],
        };

        // Matching SELECT
        let pred = PolicyEngine::get_rls_predicate(&rls_ctx, "analytics", "orders", "SELECT");
        assert_eq!(pred, Some("org_id = 'tenant_tenantA'".to_string()));

        // Matching UPDATE
        let pred_update =
            PolicyEngine::get_rls_predicate(&rls_ctx, "analytics", "orders", "UPDATE");
        assert_eq!(pred_update, Some("org_id = 'tenant_tenantA'".to_string()));

        // Non-matching operation DELETE
        let pred_del = PolicyEngine::get_rls_predicate(&rls_ctx, "analytics", "orders", "DELETE");
        assert_eq!(pred_del, None);

        // Different table
        let pred_other = PolicyEngine::get_rls_predicate(&rls_ctx, "analytics", "users", "SELECT");
        assert_eq!(pred_other, None);

        // Admin session bypasses RLS
        let admin_ctx = AuthContext {
            api_key_name: "admin".to_string(),
            is_session: true,
            ..Default::default()
        };
        assert_eq!(
            PolicyEngine::get_rls_predicate(&admin_ctx, "analytics", "orders", "SELECT"),
            None
        );
    }

    #[test]
    fn test_custom_permission_session_evaluation() {
        // Custom session user with only SELECT on public.posts
        let custom_ctx = AuthContext {
            api_key_name: "user:editor_alice".to_string(),
            is_session: true,
            role: Some("custom".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "main_db".to_string(),
                table_name: "posts".to_string(),
                operations: vec!["SELECT".to_string()],
                rls_filter: None,
            }],
            ..Default::default()
        };

        // Permitted SELECT on posts
        assert!(PolicyEngine::evaluate(&custom_ctx, "main_db", "posts", "SELECT").is_ok());

        // Denied INSERT on posts
        let insert_res = PolicyEngine::evaluate(&custom_ctx, "main_db", "posts", "INSERT");
        assert!(insert_res.is_err());

        // Denied SELECT on comments
        let comments_res = PolicyEngine::evaluate(&custom_ctx, "main_db", "comments", "SELECT");
        assert!(comments_res.is_err());

        // Denied access on other database
        let other_db_res = PolicyEngine::evaluate(&custom_ctx, "finance_db", "invoices", "SELECT");
        assert!(other_db_res.is_err());
    }

    #[test]
    fn test_custom_session_blob_permissions_enforcement() {
        // 1. Custom session with zero permissions
        let unprivileged_ctx = AuthContext {
            api_key_name: "user:bob".to_string(),
            is_session: true,
            role: Some("custom".to_string()),
            permissions: vec![],
            ..Default::default()
        };
        assert!(
            PolicyEngine::evaluate_blob(&unprivileged_ctx, "photos", "avatar.png", "READ").is_err()
        );
        assert!(
            PolicyEngine::evaluate_blob(&unprivileged_ctx, "photos", "avatar.png", "WRITE")
                .is_err()
        );
        assert!(
            PolicyEngine::evaluate_blob(&unprivileged_ctx, "photos", "avatar.png", "DELETE")
                .is_err()
        );
        let filtered_empty = PolicyEngine::filter_blob_namespaces(
            &unprivileged_ctx,
            &["photos".to_string(), "backups".to_string()],
        );
        assert!(filtered_empty.is_empty());

        // 2. Custom session with only database permissions
        let db_only_ctx = AuthContext {
            api_key_name: "user:charlie".to_string(),
            is_session: true,
            role: Some("custom".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "db1".to_string(),
                table_name: "*".to_string(),
                operations: vec!["SELECT".to_string()],
                rls_filter: None,
            }],
            ..Default::default()
        };
        assert!(PolicyEngine::evaluate_blob(&db_only_ctx, "photos", "avatar.png", "READ").is_err());
        assert!(
            PolicyEngine::filter_blob_namespaces(&db_only_ctx, &["photos".to_string()]).is_empty()
        );

        // 3. Custom session with granular READ on namespace 'photos'
        let blob_reader_ctx = AuthContext {
            api_key_name: "user:david".to_string(),
            is_session: true,
            role: Some("custom".to_string()),
            permissions: vec![PermissionSnapshot {
                database: "blob:photos".to_string(),
                table_name: "*".to_string(),
                operations: vec!["READ".to_string()],
                rls_filter: None,
            }],
            ..Default::default()
        };
        assert!(
            PolicyEngine::evaluate_blob(&blob_reader_ctx, "photos", "avatar.png", "READ").is_ok()
        );
        assert!(
            PolicyEngine::evaluate_blob(&blob_reader_ctx, "photos", "avatar.png", "WRITE").is_err()
        );
        assert!(
            PolicyEngine::evaluate_blob(&blob_reader_ctx, "photos", "avatar.png", "DELETE")
                .is_err()
        );
        assert!(
            PolicyEngine::evaluate_blob(&blob_reader_ctx, "secret_docs", "file.pdf", "READ")
                .is_err()
        );
        let filtered_reader = PolicyEngine::filter_blob_namespaces(
            &blob_reader_ctx,
            &["photos".to_string(), "secret_docs".to_string()],
        );
        assert_eq!(filtered_reader, vec!["photos".to_string()]);

        // 4. Super-administrator session bypasses evaluation
        let admin_ctx = AuthContext {
            api_key_name: "user:superadmin".to_string(),
            is_session: true,
            role: Some("admin".to_string()),
            permissions: vec![],
            ..Default::default()
        };
        assert!(PolicyEngine::evaluate_blob(&admin_ctx, "photos", "avatar.png", "DELETE").is_ok());
        let filtered_admin = PolicyEngine::filter_blob_namespaces(
            &admin_ctx,
            &["photos".to_string(), "secret_docs".to_string()],
        );
        assert_eq!(filtered_admin.len(), 2);
    }

    #[test]
    fn test_custom_session_database_and_table_filtering() {
        let custom_user_ctx = AuthContext {
            api_key_name: "user:analyst".to_string(),
            is_session: true,
            role: Some("custom".to_string()),
            permissions: vec![
                PermissionSnapshot {
                    database: "analytics".to_string(),
                    table_name: "events".to_string(),
                    operations: vec!["SELECT".to_string()],
                    rls_filter: None,
                },
                PermissionSnapshot {
                    database: "analytics".to_string(),
                    table_name: "metrics".to_string(),
                    operations: vec!["SELECT".to_string()],
                    rls_filter: None,
                },
            ],
            ..Default::default()
        };

        // Filter databases
        let all_dbs = vec![
            "analytics".to_string(),
            "finance".to_string(),
            "users_db".to_string(),
        ];
        let allowed_dbs = PolicyEngine::filter_databases(&custom_user_ctx, &all_dbs);
        assert_eq!(allowed_dbs, vec!["analytics".to_string()]);

        // Filter tables in analytics
        let all_tables = vec![
            "events".to_string(),
            "metrics".to_string(),
            "salary_secrets".to_string(),
        ];
        let allowed_tables =
            PolicyEngine::filter_tables(&custom_user_ctx, "analytics", &all_tables);
        assert_eq!(
            allowed_tables,
            vec!["events".to_string(), "metrics".to_string()]
        );

        // Filter tables in unauthorized db
        let unauthorized_db_tables =
            PolicyEngine::filter_tables(&custom_user_ctx, "finance", &all_tables);
        assert!(unauthorized_db_tables.is_empty());

        // Unprivileged custom session user
        let empty_ctx = AuthContext {
            api_key_name: "user:stranger".to_string(),
            is_session: true,
            role: Some("custom".to_string()),
            permissions: vec![],
            ..Default::default()
        };
        assert!(PolicyEngine::filter_databases(&empty_ctx, &all_dbs).is_empty());
        assert!(PolicyEngine::filter_tables(&empty_ctx, "analytics", &all_tables).is_empty());
    }

    #[test]
    fn test_granular_table_and_blob_isolation() {
        let scoped_user = AuthContext {
            api_key_name: "user:scoped_operator".to_string(),
            is_session: true,
            role: Some("custom".to_string()),
            permissions: vec![
                PermissionSnapshot {
                    database: "localdb".to_string(),
                    table_name: "categories".to_string(),
                    operations: vec!["SELECT".to_string(), "INSERT".to_string()],
                    rls_filter: None,
                },
                PermissionSnapshot {
                    database: "blob:public_assets".to_string(),
                    table_name: "*".to_string(),
                    operations: vec!["READ".to_string()],
                    rls_filter: None,
                },
            ],
            ..Default::default()
        };

        // Table access checks
        assert!(PolicyEngine::can_access_table(
            &scoped_user,
            "localdb",
            "categories"
        ));
        assert!(!PolicyEngine::can_access_table(
            &scoped_user,
            "localdb",
            "users"
        ));
        assert!(!PolicyEngine::can_access_table(
            &scoped_user,
            "localdb",
            "products"
        ));
        assert!(!PolicyEngine::can_access_table(
            &scoped_user,
            "otherdb",
            "categories"
        ));

        let tables = vec![
            "categories".to_string(),
            "users".to_string(),
            "products".to_string(),
        ];
        let filtered_tables = PolicyEngine::filter_tables(&scoped_user, "localdb", &tables);
        assert_eq!(filtered_tables, vec!["categories".to_string()]);

        // Blob namespace access checks
        let namespaces = vec!["public_assets".to_string(), "private_vault".to_string()];
        let filtered_ns = PolicyEngine::filter_blob_namespaces(&scoped_user, &namespaces);
        assert_eq!(filtered_ns, vec!["public_assets".to_string()]);

        // Evaluation
        assert!(PolicyEngine::evaluate(&scoped_user, "localdb", "categories", "SELECT").is_ok());
        assert!(PolicyEngine::evaluate(&scoped_user, "localdb", "categories", "INSERT").is_ok());
        assert!(PolicyEngine::evaluate(&scoped_user, "localdb", "categories", "DELETE").is_err());
        assert!(PolicyEngine::evaluate(&scoped_user, "localdb", "users", "SELECT").is_err());
    }

    #[test]
    fn test_ddl_operation_evaluation() {
        // Context with DML only (SELECT, INSERT, UPDATE, DELETE)
        let dml_only_ctx = AuthContext {
            api_key_name: "bot_key".to_string(),
            role: Some("bot_role".to_string()),
            is_session: false,
            permissions: vec![PermissionSnapshot {
                database: "local_db".to_string(),
                table_name: "*".to_string(),
                operations: vec![
                    "SELECT".to_string(),
                    "INSERT".to_string(),
                    "UPDATE".to_string(),
                    "DELETE".to_string(),
                ],
                rls_filter: None,
            }],
            ..Default::default()
        };

        // DDL without DDL permission must fail with AUTH_FORBIDDEN
        let ddl_res = PolicyEngine::evaluate(&dml_only_ctx, "local_db", "*", "DDL");
        assert!(ddl_res.is_err());
        let err = ddl_res.unwrap_err();
        assert_eq!(err.code, "AUTH_FORBIDDEN");

        // Context with explicit DDL permission
        let ddl_allowed_ctx = AuthContext {
            api_key_name: "bot_key".to_string(),
            role: Some("bot_role".to_string()),
            is_session: false,
            permissions: vec![PermissionSnapshot {
                database: "local_db".to_string(),
                table_name: "*".to_string(),
                operations: vec![
                    "SELECT".to_string(),
                    "INSERT".to_string(),
                    "UPDATE".to_string(),
                    "DELETE".to_string(),
                    "DDL".to_string(),
                ],
                rls_filter: None,
            }],
            ..Default::default()
        };
        assert!(PolicyEngine::evaluate(&ddl_allowed_ctx, "local_db", "*", "DDL").is_ok());

        // Context with wildcard * permission
        let wildcard_ctx = AuthContext {
            api_key_name: "bot_key".to_string(),
            role: Some("bot_role".to_string()),
            is_session: false,
            permissions: vec![PermissionSnapshot {
                database: "local_db".to_string(),
                table_name: "*".to_string(),
                operations: vec!["*".to_string()],
                rls_filter: None,
            }],
            ..Default::default()
        };
        assert!(PolicyEngine::evaluate(&wildcard_ctx, "local_db", "*", "DDL").is_ok());
    }
}
