/*
 * Legacy API-key compatibility rules for database and blob authorization.
 * Owned by: policy (engine)
 * Key deps: axiom_core
 * Invariants: Legacy scopes apply only to non-session identities without granular permissions.
 */

use axiom_core::{AuthContext, AxiomError, ServerMode};
use axum::http::StatusCode;

/// Legacy fallback for database scope and mode checks.
pub(crate) fn legacy_database_fallback(
    auth: &AuthContext,
    database: &str,
    operation: &str,
) -> Result<(), AxiomError> {
    // Backward compatibility fallback: evaluate legacy `db_scope` and `mode`
    let db_in_scope = auth
        .db_scope
        .iter()
        .any(|s| s == "*" || s.eq_ignore_ascii_case(database));
    if !db_in_scope {
        return Err(AxiomError::new(
            "AUTH_SCOPE_DENIED",
            &format!("API key does not have access to database '{}'", database),
            StatusCode::FORBIDDEN,
        ));
    }

    let op_normalized = operation.to_ascii_uppercase();
    match auth.mode {
        ServerMode::Readonly => {
            if op_normalized == "SELECT" {
                Ok(())
            } else {
                Err(AxiomError::new(
                    "AUTH_INSUFFICIENT_MODE",
                    "Read-only keys cannot execute mutations or modifications",
                    StatusCode::FORBIDDEN,
                ))
            }
        }
        ServerMode::Writeonly => {
            if op_normalized == "SELECT" {
                Err(AxiomError::new(
                    "AUTH_INSUFFICIENT_MODE",
                    "Write-only keys cannot execute SELECT queries",
                    StatusCode::FORBIDDEN,
                ))
            } else if op_normalized == "INSERT"
                || op_normalized == "UPDATE"
                || op_normalized == "DELETE"
            {
                Ok(())
            } else {
                Err(AxiomError::new(
                    "AUTH_INSUFFICIENT_MODE",
                    "Write-only keys can only execute INSERT, UPDATE, or DELETE operations",
                    StatusCode::FORBIDDEN,
                ))
            }
        }
        ServerMode::Readwrite => {
            if op_normalized == "DENY" {
                Err(AxiomError::new(
                    "AUTH_FORBIDDEN",
                    "Operation forbidden",
                    StatusCode::FORBIDDEN,
                ))
            } else {
                Ok(())
            }
        }
    }
}

/// Legacy fallback for blob namespace and mode checks.
pub(crate) fn legacy_blob_fallback(
    auth: &AuthContext,
    namespace: &str,
    op_normalized: &str,
) -> Result<(), AxiomError> {
    // Backward compatibility fallback for legacy API keys.
    // SECURITY (H-4/A5): capability tickets must never escalate WRITE -> DELETE.
    // A WRITE ticket yields mode=Readwrite; explicitly deny DELETE for ticket identities.
    if auth.role.as_deref() == Some("ticket") && op_normalized == "DELETE" {
        return Err(AxiomError::new(
            "AUTH_FORBIDDEN",
            "Ticket capabilities do not grant DELETE (request a dedicated grant)",
            StatusCode::FORBIDDEN,
        ));
    }
    let db_in_scope = auth
        .db_scope
        .iter()
        .any(|s| s == "*" || s.eq_ignore_ascii_case(namespace));
    if !db_in_scope {
        return Err(AxiomError::new(
            "AUTH_SCOPE_DENIED",
            &format!(
                "API key does not have access to blob namespace '{}'",
                namespace
            ),
            StatusCode::FORBIDDEN,
        ));
    }

    match auth.mode {
        ServerMode::Readonly => {
            if op_normalized == "READ" {
                Ok(())
            } else {
                Err(AxiomError::new(
                    "AUTH_INSUFFICIENT_MODE",
                    "Read-only keys cannot mutate blob storage",
                    StatusCode::FORBIDDEN,
                ))
            }
        }
        ServerMode::Writeonly => {
            if op_normalized == "READ" {
                Err(AxiomError::new(
                    "AUTH_INSUFFICIENT_MODE",
                    "Write-only keys cannot read blob objects",
                    StatusCode::FORBIDDEN,
                ))
            } else if op_normalized == "WRITE" {
                // WRITE-only: DELETE requires an explicit DELETE/BLOB_DELETE grant (see granular path above).
                Ok(())
            } else {
                Err(AxiomError::new(
                    "AUTH_INSUFFICIENT_MODE",
                    "Write-only keys cannot DELETE blob objects",
                    StatusCode::FORBIDDEN,
                ))
            }
        }
        ServerMode::Readwrite => {
            // Legacy Readwrite keys retain full access, but ticket identities are
            // already denied DELETE above. Non-ticket legacy keys keep compat.
            Ok(())
        }
    }
}
