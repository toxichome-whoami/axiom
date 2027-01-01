/*
 * Row-level security predicate extraction.
 * Owned by: policy (engine)
 * Key deps: axiom_core
 * Invariants: `:auth_key` and `:auth.key_name` tokens expand with escaped caller identity.
 */

use axiom_core::AuthContext;

use super::system::is_admin_bypass;
use super::PolicyEngine;

impl PolicyEngine {
    /// Extracts any active Row-Level Security (RLS) predicate for the specified table and operation.
    /// CONTRACT:
    ///  - Precondition: `auth` contains verified identity context.
    ///  - Returns `Some(String)` containing the SQL filter expression if an RLS policy is active.
    ///  - Returns `None` if the caller has full unrestricted access or no RLS filter is defined.
    ///  - Substituted tokens: `:auth_key` or `:auth.key_name` replaced with sanitized API key identifier.
    ///  - Concurrency: Zero locks, zero dynamic allocations on hot path unless RLS is configured.
    pub fn get_rls_predicate(
        auth: &AuthContext,
        database: &str,
        table: &str,
        operation: &str,
    ) -> Option<String> {
        if is_admin_bypass(auth) {
            return None;
        }

        let op_normalized = operation.to_ascii_uppercase();

        for perm in &auth.permissions {
            let db_match = perm.database == "*" || perm.database.eq_ignore_ascii_case(database);
            let table_match = perm.table_name == "*" || perm.table_name.eq_ignore_ascii_case(table);

            if db_match && table_match {
                let op_allowed = perm
                    .operations
                    .iter()
                    .any(|op| op == "*" || op.eq_ignore_ascii_case(&op_normalized));

                if op_allowed {
                    if let Some(ref raw_filter) = perm.rls_filter {
                        let trimmed = raw_filter.trim();
                        if !trimmed.is_empty() {
                            let sanitized_key = auth.api_key_name.replace('\'', "''");
                            let expanded = trimmed
                                .replace(":auth.key_name", &format!("'{}'", sanitized_key))
                                .replace(":auth_key", &format!("'{}'", sanitized_key));
                            return Some(expanded);
                        }
                    }
                }
            }
        }

        None
    }
}
