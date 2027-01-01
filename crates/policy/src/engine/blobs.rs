/*
 * Native blob storage authorization evaluation and namespace filtering.
 * Owned by: policy (engine)
 * Key deps: axiom_core
 * Invariants: Capability tickets can never execute DELETE; custom sessions never fall back to legacy keys.
 */

use axiom_core::{AuthContext, AxiomError, ServerMode};
use axum::http::StatusCode;

use super::compatibility::legacy_blob_fallback;
use super::system::is_admin_bypass;
use super::PolicyEngine;

impl PolicyEngine {
    /// Filters a list of blob namespaces to only those accessible to the current identity for READ.
    /// CONTRACT:
    ///  - Returns vector of namespace strings authorized for the caller.
    ///  - Idempotent: Yes.
    pub fn filter_blob_namespaces(auth: &AuthContext, namespaces: &[String]) -> Vec<String> {
        if is_admin_bypass(auth) {
            return namespaces.to_vec();
        }

        namespaces
            .iter()
            .filter(|ns| {
                if !auth.permissions.is_empty() {
                    let ns_prefix = format!("blob:{}", ns);
                    auth.permissions.iter().any(|p| {
                        (p.database == "*"
                            || p.database.eq_ignore_ascii_case("blob:*")
                            || p.database.eq_ignore_ascii_case(ns)
                            || p.database.eq_ignore_ascii_case(&ns_prefix))
                            && p.operations.iter().any(|op| {
                                op == "*"
                                    || op.eq_ignore_ascii_case("READ")
                                    || op.eq_ignore_ascii_case("SELECT")
                                    || op.eq_ignore_ascii_case("BLOB_READ")
                            })
                    })
                } else if auth.is_session {
                    false
                } else {
                    let in_scope = auth
                        .db_scope
                        .iter()
                        .any(|s| s == "*" || s.eq_ignore_ascii_case(ns));
                    in_scope && auth.mode != ServerMode::Writeonly
                }
            })
            .cloned()
            .collect()
    }

    // ─── Native Blob Storage Policy Evaluation ──────────────────────────────────

    /// Evaluates authorization for native blob storage operations.
    /// CONTRACT:
    ///  - Precondition: `operation` is "READ", "WRITE", or "DELETE" (case-insensitive).
    ///  - Checks granular permissions matching `*`, `namespace`, or `blob:{namespace}`.
    ///  - Throws `AxiomError(AUTH_FORBIDDEN, 403)` or `AxiomError(AUTH_SCOPE_DENIED, 403)` on unauthorized access.
    ///  - Invariant: Capability tickets can NEVER execute DELETE operations regardless of mode.
    ///  - Idempotent: Yes.
    pub fn evaluate_blob(
        auth: &AuthContext,
        namespace: &str,
        key: &str,
        operation: &str,
    ) -> Result<(), AxiomError> {
        // Fast-path: Human admin sessions bypass policy evaluation
        if is_admin_bypass(auth) {
            return Ok(());
        }

        let op_normalized = operation.to_ascii_uppercase();

        if !auth.permissions.is_empty() {
            let ns_prefix = format!("blob:{}", namespace);

            for perm in &auth.permissions {
                // Namespace matching: allows "*", "blob:*", explicit namespace, or "blob:<namespace>"
                let db_match = perm.database == "*"
                    || perm.database.eq_ignore_ascii_case("blob:*")
                    || perm.database.eq_ignore_ascii_case(namespace)
                    || perm.database.eq_ignore_ascii_case(&ns_prefix);

                // Key pattern matching: allows "*" wildcard, exact match, or prefix matching when pattern ends with "*"
                let key_match = perm.table_name == "*"
                    || perm.table_name.eq_ignore_ascii_case(key)
                    || (perm.table_name.ends_with('*')
                        && key.starts_with(&perm.table_name[..perm.table_name.len() - 1]));

                if db_match && key_match {
                    let op_allowed = perm.operations.iter().any(|op| {
                        op == "*"
                            || op.eq_ignore_ascii_case(&op_normalized)
                            || (op_normalized == "READ" && (op == "SELECT" || op == "BLOB_READ"))
                            || (op_normalized == "WRITE"
                                && (op == "INSERT" || op == "UPDATE" || op == "BLOB_WRITE"))
                            || (op_normalized == "DELETE"
                                && (op == "DELETE" || op == "BLOB_DELETE"))
                    });

                    if op_allowed {
                        return Ok(());
                    }
                }
            }

            return Err(AxiomError::new(
                "AUTH_FORBIDDEN",
                &format!(
                    "Operation '{}' on blob '{}/{}' denied by role policy",
                    operation, namespace, key
                ),
                StatusCode::FORBIDDEN,
            ));
        }

        // Session users with role=custom must NEVER fall through to legacy API key checks
        if auth.is_session {
            return Err(AxiomError::new(
                "AUTH_FORBIDDEN",
                &format!(
                    "Operation '{}' on blob '{}/{}' denied by user policy: no permissions granted",
                    operation, namespace, key
                ),
                StatusCode::FORBIDDEN,
            ));
        }

        legacy_blob_fallback(auth, namespace, &op_normalized)
    }
}
