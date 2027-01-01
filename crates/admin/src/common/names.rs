use axum::http::StatusCode;
use axiom_core::AxiomError;

/// Validates that an administrative identifier (database alias, role name, or API key name)
/// is strictly lowercase alphanumeric with underscores or hyphens (`^[a-z0-9_-]+$`).
/// Rejects spaces, uppercase characters, and special symbols.
pub fn validate_clean_name(kind: &str, name: &str) -> Result<(), AxiomError> {
    if name.is_empty() {
        return Err(AxiomError::new(
            "INVALID_NAME",
            &format!("{} cannot be empty", kind),
            StatusCode::BAD_REQUEST,
        ));
    }

    if name.len() > 64 {
        return Err(AxiomError::new(
            "INVALID_NAME",
            &format!("{} exceeds maximum length of 64 characters", kind),
            StatusCode::BAD_REQUEST,
        ));
    }

    // Require first and last characters to be alphanumeric
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return Err(AxiomError::new(
            "INVALID_NAME",
            &format!("{} must start with a lowercase letter or digit", kind),
            StatusCode::BAD_REQUEST,
        ));
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return Err(AxiomError::new(
            "INVALID_NAME",
            &format!("{} must end with a lowercase letter or digit", kind),
            StatusCode::BAD_REQUEST,
        ));
    }

    for c in name.chars() {
        if !c.is_ascii_lowercase() && !c.is_ascii_digit() && c != '_' && c != '-' {
            return Err(AxiomError::new(
                "INVALID_NAME",
                &format!(
                    "{} '{}' is invalid: must be strictly lowercase alphanumeric with hyphens or underscores (e.g. 'data_element' or 'data-element')",
                    kind, name
                ),
                StatusCode::BAD_REQUEST,
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_clean_name() {
        // Valid names
        assert!(validate_clean_name("database", "data_element").is_ok());
        assert!(validate_clean_name("role", "data-element").is_ok());
        assert!(validate_clean_name("key", "analytics_db_01").is_ok());
        assert!(validate_clean_name("role", "admin-read-only").is_ok());

        // Invalid names: uppercase, spaces, special symbols
        assert!(validate_clean_name("database", "adadad ADADAD").is_err());
        assert!(validate_clean_name("database", "DataElement").is_err());
        assert!(validate_clean_name("database", "DATA_ELEMENT").is_err());
        assert!(validate_clean_name("role", "role with spaces").is_err());
        assert!(validate_clean_name("key", "key@name!").is_err());
        assert!(validate_clean_name("key", "-start_with_dash").is_err());
        assert!(validate_clean_name("key", "end_with_dash-").is_err());
        assert!(validate_clean_name("key", "").is_err());
    }
}
