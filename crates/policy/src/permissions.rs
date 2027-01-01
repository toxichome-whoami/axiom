/*
 * Shared capability permission checks for admin and data-plane handlers.
 * Owned by: policy
 * Key deps: axiom_core, axiom_metadata
 * Invariants: Non-session callers are always rejected; super-admin sessions bypass checks.
 */

use axiom_core::{AuthContext, AxiomError};
use axum::http::StatusCode;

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
    if let Ok(Some(calling_user)) =
        axiom_metadata::store::MetadataStore::get_user_by_username(actor).await
    {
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
