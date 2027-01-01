/*
 * Shared policy helpers and resource listing filters.
 * Owned by: policy (engine)
 * Key deps: axiom_core
 * Invariants: Admin sessions bypass policy checks; custom sessions never fall back to legacy keys.
 */

use axiom_core::AuthContext;

use super::PolicyEngine;

/// True when the identity is an administrative session that bypasses granular policy checks.
pub(crate) fn is_admin_bypass(auth: &AuthContext) -> bool {
    auth.is_session && auth.role.as_deref() != Some("custom")
}

impl PolicyEngine {
    // ─── Resource Listing Filters ───────────────────────────────────────────────

    /// Filters a list of database aliases to only those accessible to the current identity.
    ///
    /// CONTRACT:
    ///  - Returns vector of database alias strings authorized for the caller.
    ///  - Idempotent: Yes.
    pub fn filter_databases(auth: &AuthContext, databases: &[String]) -> Vec<String> {
        if is_admin_bypass(auth) {
            return databases.to_vec();
        }

        databases
            .iter()
            .filter(|db| {
                if !auth.permissions.is_empty() {
                    auth.permissions
                        .iter()
                        .any(|p| p.database == "*" || p.database.eq_ignore_ascii_case(db))
                } else if auth.is_session {
                    false
                } else {
                    auth.db_scope
                        .iter()
                        .any(|s| s == "*" || s.eq_ignore_ascii_case(db))
                }
            })
            .cloned()
            .collect()
    }

    /// Checks whether the caller is authorized to view or access a specific table within a database.
    pub fn can_access_table(auth: &AuthContext, database: &str, table: &str) -> bool {
        if is_admin_bypass(auth) {
            return true;
        }

        if !auth.permissions.is_empty() {
            auth.permissions.iter().any(|p| {
                let db_match = p.database == "*" || p.database.eq_ignore_ascii_case(database);
                if !db_match {
                    return false;
                }
                p.table_name == "*" || p.table_name.eq_ignore_ascii_case(table)
            })
        } else if auth.is_session {
            false
        } else {
            auth.db_scope
                .iter()
                .any(|s| s == "*" || s.eq_ignore_ascii_case(database))
        }
    }

    /// Filters a list of table names to only those accessible to the current identity.
    pub fn filter_tables(auth: &AuthContext, database: &str, tables: &[String]) -> Vec<String> {
        if is_admin_bypass(auth) {
            return tables.to_vec();
        }

        tables
            .iter()
            .filter(|tbl| Self::can_access_table(auth, database, tbl))
            .cloned()
            .collect()
    }
}
