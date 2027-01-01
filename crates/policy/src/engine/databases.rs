/*
 * SQL database authorization evaluation.
 * Owned by: policy (engine)
 * Key deps: axiom_core
 * Invariants: Denies by default; granular permissions take precedence over legacy keys.
 */

use axiom_core::{AuthContext, AxiomError};
use axum::http::StatusCode;

use super::compatibility::legacy_database_fallback;
use super::system::is_admin_bypass;
use super::PolicyEngine;

impl PolicyEngine {
    // ─── SQL Database Policy Evaluation ─────────────────────────────────────────

    /// Evaluates whether an authenticated identity has permission to perform an operation on a database table.
    /// CONTRACT:
    ///  - Precondition: `auth` contains verified identity context from authentication middleware.
    ///  - Precondition: `operation` should be one of "SELECT", "INSERT", "UPDATE", "DELETE", "DDL", or "*" (case-insensitive).
    ///  - Returns `Ok(())` if authorized.
    ///  - Throws `AxiomError(AUTH_FORBIDDEN, 403)` or `AxiomError(AUTH_SCOPE_DENIED, 403)` if permission is denied.
    ///  - Side effects: None (pure evaluator).
    ///  - Concurrency: Zero locks, zero dynamic allocations on hot path.
    pub fn evaluate(
        auth: &AuthContext,
        database: &str,
        table: &str,
        operation: &str,
    ) -> Result<(), AxiomError> {
        // Fast-path: Full system administrators bypass granular policy evaluation
        if is_admin_bypass(auth) {
            return Ok(());
        }

        // Granular RBAC evaluation using snapshot permissions
        if !auth.permissions.is_empty() {
            let op_normalized = operation.to_ascii_uppercase();
            let is_wildcard_table = table == "*";

            for perm in &auth.permissions {
                // Database match: explicit wildcard "*" or case-insensitive alias match
                let db_match = perm.database == "*" || perm.database.eq_ignore_ascii_case(database);
                if !db_match {
                    continue;
                }

                let op_allowed = perm
                    .operations
                    .iter()
                    .any(|op| op == "*" || op.eq_ignore_ascii_case(&op_normalized));
                if !op_allowed {
                    continue;
                }

                // Table match:
                // If table is explicit: must match perm table or wildcard "*"
                // If table is wildcard "*" (e.g. list_tables or table-less scalar query):
                // caller is authorized if they have ANY permission for this operation in the database
                if is_wildcard_table
                    || perm.table_name == "*"
                    || perm.table_name.eq_ignore_ascii_case(table)
                {
                    return Ok(());
                }
            }

            return Err(AxiomError::new(
                "AUTH_FORBIDDEN",
                &format!(
                    "Operation '{}' on '{}.{}' denied by role policy",
                    operation, database, table
                ),
                StatusCode::FORBIDDEN,
            ));
        }

        // Session users with role=custom must NEVER fall through to legacy API key checks
        if auth.is_session {
            return Err(AxiomError::new(
                "AUTH_FORBIDDEN",
                &format!(
                    "Operation '{}' on '{}.{}' denied by user policy: no permissions granted",
                    operation, database, table
                ),
                StatusCode::FORBIDDEN,
            ));
        }

        legacy_database_fallback(auth, database, operation)
    }
}
