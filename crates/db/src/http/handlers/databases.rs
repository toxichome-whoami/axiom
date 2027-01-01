/*
 * Database configuration lookup and table listing handlers.
 * Owned by: crates/db
 */

use axum::http::StatusCode;
use serde_json::Value;

use axiom_core::config::schema::DatabaseDefConfig;
use axiom_core::AuthContext;
use axiom_core::AxiomError;
use crate::DatabasePoolManager;
use axiom_policy::PolicyEngine;

pub async fn get_db_config(
    db_name: &str,
    auth: &AuthContext,
) -> Result<DatabaseDefConfig, AxiomError> {
    let allowed = if auth.is_session && auth.role.as_deref() != Some("custom") {
        true
    } else if !auth.permissions.is_empty() {
        auth.permissions
            .iter()
            .any(|p| p.database == "*" || p.database.eq_ignore_ascii_case(db_name))
    } else if auth.is_session {
        false
    } else {
        auth.db_scope
            .iter()
            .any(|s| s == "*" || s.eq_ignore_ascii_case(db_name))
    };

    if !allowed {
        return Err(AxiomError::new(
            "AUTH_SCOPE_DENIED",
            &format!("API key does not have access to database '{}'", db_name),
            StatusCode::FORBIDDEN,
        ));
    }

    if let Some(snap_db) = axiom_metadata::snapshot::get_snapshot()
        .databases
        .get(db_name)
    {
        Ok(DatabaseDefConfig {
            url: snap_db.url.clone(),
            pool_min: snap_db.pool_min as i32,
            pool_max: snap_db.pool_max as i32,
            ..Default::default()
        })
    } else {
        Err(AxiomError::new(
            "DB_NOT_FOUND",
            "Database not found",
            StatusCode::NOT_FOUND,
        ))
    }
}

pub async fn list_tables(
    axum::extract::Path(db_name): axum::extract::Path<String>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::extract::Query(params): axum::extract::Query<crate::http::schemas::ListTablesParams>,
) -> Result<axum::Json<Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, "*", "SELECT")?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new("DB_NOT_FOUND", "Database not found", StatusCode::NOT_FOUND)
        })?;

    let limit = params.limit.clamp(1, 500) as usize;
    match engine.list_tables(params.cursor, limit).await {
        Ok(tables) => {
            let mut next_cursor = None;
            if !tables.is_empty() && tables.len() == limit {
                if let Some(last_table) = tables.last() {
                    next_cursor = Some(last_table.name.clone());
                }
            }

            let filtered_tables: Vec<_> = tables
                .into_iter()
                .filter(|t| PolicyEngine::can_access_table(&auth, &db_name, &t.name))
                .collect();

            let pagination = serde_json::json!({
                "limit": limit,
                "has_more": next_cursor.is_some(),
                "next_cursor": next_cursor
            });

            Ok(axum::Json(serde_json::json!({
                "success": true,
                "data": {
                    "database": db_name,
                    "tables": filtered_tables,
                    "pagination": pagination,
                },
                "pagination": pagination,
                "error": serde_json::Value::Null
            })))
        }
        Err(e) => {
            tracing::error!("Database list tables failed: {}", e);
            Err(AxiomError::new(
                "DB_QUERY_FAILED",
                "Database query execution failed",
                StatusCode::INTERNAL_SERVER_ERROR,
            ))
        }
    }
}

