/*
 * Table schema inspection and column DDL route handlers.
 * Owned by: crates/db
 */

use axum::http::StatusCode;
use std::sync::Arc;

use axiom_core::AuthContext;
use axiom_core::AxiomError;
use crate::DatabasePoolManager;
use axiom_policy::PolicyEngine;
use super::databases::get_db_config;
use super::shared::*;

pub async fn describe_table(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
) -> Result<axum::Json<serde_json::Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "SELECT")?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database not found",
                axum::http::StatusCode::NOT_FOUND,
            )
        })?;

    let columns = if let Some(cols) = get_cached_table_columns(&engine, &db_name, &table_name).await
    {
        cols
    } else {
        Arc::new(engine.describe_table(&table_name).await.map_err(|e| {
            tracing::error!("Describe failed: {}", e);
            AxiomError::new(
                "DESCRIBE_FAILED",
                "Failed to retrieve table schema",
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?)
    };

    let foreign_keys = engine.get_foreign_keys(&table_name).await.map_err(|e| {
        tracing::error!("FK fetch failed: {}", e);
        AxiomError::new(
            "FK_FETCH_FAILED",
            "Failed to retrieve foreign keys",
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "data": {
            "database": db_name,
            "table": table_name,
            "columns": columns,
            "foreign_keys": foreign_keys
        },
        "error": serde_json::Value::Null
    })))
}

const MAX_DATA_TYPE_LEN: usize = 64;
const MAX_DEFAULT_VALUE_LEN: usize = 128;
const MAX_CHECK_EXPR_LEN: usize = 512;

/// Validates a SQL type fragment used by column DDL. Only allowlisted type names
/// with optional numeric arguments are accepted, so the type cannot inject SQL.
fn validate_data_type(raw: &str) -> Result<(), AxiomError> {
    let bad = |msg: &str| AxiomError::new("BAD_COLUMN_DEF", msg, StatusCode::BAD_REQUEST);
    let dt = raw.trim();
    if dt.is_empty() || dt.len() > MAX_DATA_TYPE_LEN {
        return Err(bad("Invalid data_type"));
    }
    let dt_up = dt.to_ascii_uppercase();
    const BASES: &[&str] = &[
        "TEXT",
        "VARCHAR",
        "CHAR",
        "NVARCHAR",
        "NCHAR",
        "INT",
        "INTEGER",
        "BIGINT",
        "SMALLINT",
        "TINYINT",
        "BOOLEAN",
        "BOOL",
        "BIT",
        "FLOAT",
        "REAL",
        "DOUBLE",
        "DECIMAL",
        "NUMERIC",
        "DATE",
        "TIME",
        "TIMESTAMP",
        "DATETIME",
        "DATETIME2",
        "BLOB",
        "BYTEA",
        "JSON",
        "JSONB",
        "UUID",
        "SERIAL",
        "BIGSERIAL",
    ];
    let base_ok = BASES
        .iter()
        .any(|b| dt_up == *b || dt_up.starts_with(&format!("{}(", b)));
    // Allow e.g. VARCHAR(255), DECIMAL(10,2), CHAR(1)
    let paren_ok = if dt.contains('(') {
        dt.chars()
            .all(|c| c.is_alphanumeric() || c == '(' || c == ')' || c == ',' || c == ' ' || c == '.')
            && dt.ends_with(')')
            && !dt.contains(';')
    } else {
        true
    };
    if !base_ok || !paren_ok || dt.contains(';') || dt.contains("--") || dt.contains("/*") {
        return Err(bad("Invalid data_type"));
    }
    Ok(())
}

/// SECURITY (H-4b): validate `add_column` free-text DDL fragments before they reach
/// engine string interpolation. Column names are sanitized downstream; these are not.
fn validate_add_column_payload(
    payload: &axiom_core::CreateColumnRequest,
) -> Result<(), AxiomError> {
    let bad = |msg: &str| AxiomError::new("BAD_COLUMN_DEF", msg, StatusCode::BAD_REQUEST);
    validate_data_type(&payload.data_type)?;
    // default_value: literals only (numbers, bools, quoted strings, CURRENT_*).
    if let Some(def) = payload.default_value.as_deref() {
        let d = def.trim();
        if d.len() > MAX_DEFAULT_VALUE_LEN
            || d.contains(';')
            || d.contains("--")
            || d.contains("/*")
        {
            return Err(bad("Invalid default_value"));
        }
        let du = d.to_ascii_uppercase();
        let literal_ok = du == "NULL"
            || du == "TRUE"
            || du == "FALSE"
            || du == "CURRENT_TIMESTAMP"
            || du == "CURRENT_DATE"
            || du == "CURRENT_TIME"
            || du == "NOW()"
            || d.parse::<f64>().is_ok()
            || (d.starts_with('\'') && d.ends_with('\'') && d.len() >= 2);
        if !literal_ok {
            return Err(bad("Invalid default_value"));
        }
    }
    if let Some(check) = payload.check_expression.as_deref() {
        if check.len() > MAX_CHECK_EXPR_LEN
            || check.contains(';')
            || check.contains("--")
            || check.contains("/*")
        {
            return Err(bad("Invalid check_expression"));
        }
    }
    if let Some(fk) = payload.foreign_key.as_ref() {
        for action in [&fk.on_update, &fk.on_delete].into_iter().flatten() {
            let a = action.trim().to_ascii_uppercase();
            if !matches!(
                a.as_str(),
                "CASCADE" | "SET NULL" | "SET DEFAULT" | "RESTRICT" | "NO ACTION"
            ) {
                return Err(bad("Invalid foreign key action"));
            }
        }
    }
    Ok(())
}

pub async fn add_column(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<axiom_core::CreateColumnRequest>,
) -> Result<axum::Json<serde_json::Value>, AxiomError> {
    // Check DDL permissions for role
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "DDL")?;
    validate_add_column_payload(&payload)?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database not found",
                axum::http::StatusCode::NOT_FOUND,
            )
        })?;

    engine
        .add_column(&table_name, &payload)
        .await
        .map_err(|e| {
            tracing::error!("Add column failed: {}", e);
            AxiomError::new(
                "ADD_COLUMN_FAILED",
                "Failed to add column",
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    // Invalidate cached schema so subsequent queries observe the new column definition
    invalidate_table_schema(&db_name, &table_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "data": {
            "database": db_name,
            "table": table_name,
            "column": payload.name
        },
        "error": serde_json::Value::Null
    })))
}

/// Drops a column from a table using a RESTful path parameter.
/// CONTRACT:
///  - Precondition: Valid AuthContext with DDL permission; valid database, table, and column names.
///  - Sanitizes column name to [a-zA-Z0-9_].
///  - Side effects: Invalidates cached schema for the table.
pub async fn drop_column(
    axum::extract::Path((db_name, table_name, column_name)): axum::extract::Path<(
        String,
        String,
        String,
    )>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
) -> Result<axum::Json<serde_json::Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "DDL")?;

    let clean: String = column_name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if clean.is_empty() || clean != column_name {
        return Err(AxiomError::new(
            "INVALID_COLUMN_NAME",
            "Column name must contain only alphanumeric characters and underscores",
            axum::http::StatusCode::BAD_REQUEST,
        ));
    }

    let _db_cfg = get_db_config(&db_name, &auth).await?;
    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database not found",
                axum::http::StatusCode::NOT_FOUND,
            )
        })?;

    engine.drop_column(&table_name, &clean).await.map_err(|e| {
        tracing::error!("Drop column failed: {}", e);
        AxiomError::new(
            "DROP_COLUMN_FAILED",
            "Failed to drop column",
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    invalidate_table_schema(&db_name, &table_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "data": {
            "database": db_name,
            "table": table_name,
            "column": clean
        },
        "error": serde_json::Value::Null
    })))
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ModifyColumnPayload {
    #[serde(default)]
    pub new_name: Option<String>,
    #[serde(default)]
    pub data_type: Option<String>,
}

/// Modifies a column's name or datatype using a canonical RESTful path parameter.
/// CONTRACT:
///  - Precondition: Valid AuthContext with DDL permission; valid database, table, and column names.
///  - Target column is identified by path `:column_name`.
///  - Sanitizes existing and new column names to [a-zA-Z0-9_].
///  - Side effects: Invalidates cached schema for the table.
pub async fn modify_column(
    axum::extract::Path((db_name, table_name, column_name)): axum::extract::Path<(
        String,
        String,
        String,
    )>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<ModifyColumnPayload>,
) -> Result<axum::Json<serde_json::Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "DDL")?;

    let clean_name: String = column_name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if clean_name.is_empty() || clean_name != column_name {
        return Err(AxiomError::new(
            "INVALID_COLUMN_NAME",
            "Column name must contain only alphanumeric characters and underscores",
            axum::http::StatusCode::BAD_REQUEST,
        ));
    }

    let mut clean_new_opt = None;
    if let Some(ref new_name) = payload.new_name {
        let clean_new: String = new_name
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if clean_new.is_empty() || clean_new != *new_name {
            return Err(AxiomError::new(
                "INVALID_COLUMN_NAME",
                "New column name must contain only alphanumeric characters and underscores",
                axum::http::StatusCode::BAD_REQUEST,
            ));
        }
        clean_new_opt = Some(clean_new);
    }

    if clean_new_opt.is_none() && payload.data_type.is_none() {
        return Err(AxiomError::new(
            "INVALID_PAYLOAD",
            "Either new_name or data_type must be specified to modify a column",
            axum::http::StatusCode::BAD_REQUEST,
        ));
    }

    if let Some(ref data_type) = payload.data_type {
        validate_data_type(data_type)?;
    }

    let req = axiom_core::ModifyColumnRequest {
        name: clean_name.clone(),
        new_name: clean_new_opt.clone(),
        data_type: payload.data_type.clone(),
    };

    let _db_cfg = get_db_config(&db_name, &auth).await?;
    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database not found",
                axum::http::StatusCode::NOT_FOUND,
            )
        })?;

    engine.modify_column(&table_name, &req).await.map_err(|e| {
        tracing::error!("Modify column failed: {}", e);
        AxiomError::new(
            "MODIFY_COLUMN_FAILED",
            "Failed to modify column",
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    invalidate_table_schema(&db_name, &table_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "data": {
            "database": db_name,
            "table": table_name,
            "column": clean_name,
            "new_name": clean_new_opt,
            "data_type": payload.data_type
        },
        "error": serde_json::Value::Null
    })))
}

#[cfg(test)]
mod tests {
    use super::validate_data_type;

    #[test]
    fn test_validate_data_type_rejects_sql_injection() {
        assert!(validate_data_type("VARCHAR(255)").is_ok());
        assert!(validate_data_type("DECIMAL(10,2)").is_ok());
        assert!(validate_data_type("TEXT; DROP TABLE users").is_err());
        assert!(validate_data_type("TEXT -- comment").is_err());
        assert!(validate_data_type("TEXT[]").is_err());
    }
}
