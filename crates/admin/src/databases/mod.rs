use axum::{extract::Path, http::StatusCode, response::IntoResponse, Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use axiom_core::{AuthContext, AxiomError};
use axiom_db::DatabasePoolManager;
use axiom_metadata::store::MetadataStore;
use axiom_policy::PolicyEngine;

use crate::common::{resolve_and_sanitize_db_url, validate_clean_name};
use crate::permissions::check_permission;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddDatabaseRequest {
    pub alias: String,
    pub url: String,
    pub engine: Option<String>,
    pub pool_min: Option<i64>,
    pub pool_max: Option<i64>,
    #[serde(default)]
    pub old_alias: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
}

/// Lists all configured database connections.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Returns list of registered database metadata (raw credentials redacted).
///  - Idempotent: Yes.
pub async fn list_databases(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    let is_super = auth.role.as_deref() == Some("admin");
    let has_view_perm = check_permission(&auth, "databases.view").await.is_ok();
    let has_granular_db = auth
        .permissions
        .iter()
        .any(|p| !p.database.starts_with("blob:"));

    if !is_super && !has_view_perm && !has_granular_db {
        return Err(AxiomError::new(
            "FORBIDDEN",
            "Insufficient privileges: databases.view permission required",
            StatusCode::FORBIDDEN,
        ));
    }

    let snapshot = axiom_metadata::snapshot::get_snapshot();
    let mut databases: Vec<axiom_metadata::DatabaseRecord> = snapshot
        .databases
        .values()
        .map(|d| axiom_metadata::DatabaseRecord {
            alias: d.alias.clone(),
            url: d.url.clone(),
            engine: d.engine.clone(),
            pool_min: d.pool_min as i64,
            pool_max: d.pool_max as i64,
            created_at: d.created_at,
        })
        .collect();
    databases.sort_by(|a, b| a.alias.cmp(&b.alias));

    let filtered_dbs: Vec<_> = if has_granular_db {
        let aliases: Vec<String> = databases.iter().map(|d| d.alias.clone()).collect();
        let allowed_aliases = PolicyEngine::filter_databases(&auth, &aliases);
        databases
            .into_iter()
            .filter(|d| {
                allowed_aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(&d.alias))
            })
            .collect()
    } else {
        databases
    };

    Ok(Json(json!({
        "success": true,
        "data": {
            "databases": filtered_dbs
        },
        "error": Value::Null
    })))
}

/// Registers a new upstream database connection or updates an existing alias.
/// CONTRACT:
///  - Precondition: `payload.alias` and `payload.url` must be non-empty strings.
///  - Side effects: Persists to SQLite `databases` table and updates `ArcSwap` snapshot.
///  - Idempotent: Yes (upsert behavior).
pub async fn add_database(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<AddDatabaseRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "databases.create").await?;

    validate_clean_name("Database alias", &payload.alias)?;

    let url_trimmed = payload.url.trim();
    let lookup_alias = payload.old_alias.as_deref().unwrap_or(&payload.alias);
    let is_existing = axiom_metadata::snapshot::get_snapshot()
        .databases
        .contains_key(lookup_alias);

    // Determine the effective connection URL to test and save
    let effective_url =
        if is_existing && (url_trimmed.is_empty() || url_trimmed.contains('\u{2022}')) {
            if let Some(existing) = axiom_metadata::snapshot::get_snapshot()
                .databases
                .get(lookup_alias)
            {
                existing.url.clone()
            } else {
                return Err(AxiomError::new(
                    "INVALID_URL",
                    "Database connection URL cannot be empty",
                    StatusCode::BAD_REQUEST,
                ));
            }
        } else {
            resolve_and_sanitize_db_url(
                &payload.alias,
                url_trimmed,
                payload.engine.as_deref(),
                payload.token.as_deref(),
            )?
        };

    // Enforce uniqueness: Reject if another database alias already uses this connection URL
    let snapshot = axiom_metadata::snapshot::get_snapshot();
    for (existing_alias, existing_db) in snapshot.databases.iter() {
        if existing_alias != &payload.alias
            && existing_alias != lookup_alias
            && MetadataStore::urls_match(&existing_db.url, &effective_url)
        {
            return Err(AxiomError::new(
                "DATABASE_URL_ALREADY_EXISTS",
                &format!(
                    "This database connection URL is already registered under alias '{}'",
                    existing_alias
                ),
                StatusCode::CONFLICT,
            ));
        }
    }

    // Mandatory live connection check every time when adding or updating
    let dialect = DatabasePoolManager::test_url(&effective_url)
        .await
        .map_err(|e| {
            AxiomError::new(
                "DATABASE_CONNECTION_FAILED",
                &format!("Connection check failed: {}", e),
                StatusCode::BAD_REQUEST,
            )
        })?;

    let engine_to_use = payload.engine.as_deref().unwrap_or(&dialect);

    MetadataStore::add_database(
        &payload.alias,
        &effective_url,
        Some(engine_to_use),
        payload.pool_min,
        payload.pool_max,
        payload.old_alias.as_deref(),
    )
    .await
    .map_err(|e| AxiomError::new("DATABASE_REGISTRATION_FAILED", &e, StatusCode::BAD_REQUEST))?;

    // Invalidate cached engine in pool manager so next call connects with updated configuration
    if let Some(ref old) = payload.old_alias {
        if old != &payload.alias {
            DatabasePoolManager::remove_engine(old).await;
        }
    }
    DatabasePoolManager::remove_engine(&payload.alias).await;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "data": {
                "alias": payload.alias,
                "dialect": dialect,
                "engine": engine_to_use,
                "message": format!("Database '{}' successfully verified and configured", payload.alias)
            },
            "error": Value::Null
        })),
    ))
}

/// Deregisters an upstream database connection and evicts it from the active snapshot.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Side effects: Removes database row from SQLite and updates `ArcSwap` snapshot.
///  - Idempotent: Yes.
pub async fn delete_database(
    Extension(auth): Extension<AuthContext>,
    Path(alias): Path<String>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "databases.delete").await?;

    let deleted = MetadataStore::delete_database(&alias).await.map_err(|e| {
        AxiomError::new(
            "DATABASE_DELETION_FAILED",
            &e,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    if !deleted {
        return Err(AxiomError::new(
            "DATABASE_NOT_FOUND",
            "Database alias does not exist",
            StatusCode::NOT_FOUND,
        ));
    }

    // Invalidate and disconnect cached pool in DatabasePoolManager
    DatabasePoolManager::remove_engine(&alias).await;

    Ok(Json(json!({
        "success": true,
        "data": {
            "message": format!("Database '{}' deleted successfully", alias)
        },
        "error": Value::Null
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateDatabaseRequest {
    pub new_alias: Option<String>,
    pub url: Option<String>,
    pub engine: Option<String>,
    pub pool_min: Option<i64>,
    pub pool_max: Option<i64>,
}

/// Updates an existing database configuration (and tests connection if URL provided).
pub async fn update_database(
    Extension(auth): Extension<AuthContext>,
    Path(alias): Path<String>,
    Json(payload): Json<UpdateDatabaseRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "databases.update").await?;

    if let Some(ref new_a) = payload.new_alias {
        validate_clean_name("Database alias", new_a)?;
    }

    // Call MetadataStore::update_database
    MetadataStore::update_database(
        &alias,
        payload.new_alias.as_deref(),
        payload.url.as_deref(),
        payload.engine.as_deref(),
        payload.pool_min,
        payload.pool_max,
    )
    .await
    .map_err(|e| AxiomError::new("DATABASE_UPDATE_FAILED", &e, StatusCode::BAD_REQUEST))?;

    // Invalidate old connection pool so new settings take effect immediately
    DatabasePoolManager::remove_engine(&alias).await;
    if let Some(ref new_a) = payload.new_alias {
        DatabasePoolManager::remove_engine(new_a).await;
    }

    let effective_alias = payload.new_alias.unwrap_or(alias);
    Ok(Json(json!({
        "success": true,
        "data": {
            "alias": effective_alias,
            "status": "updated"
        },
        "error": Value::Null
    })))
}

/// Tests connectivity and queries health status for a configured database target.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Precondition: `alias` must match a configured database connection.
///  - Returns JSON payload reporting health status and engine dialect.
///  - Idempotent: Yes.
pub async fn test_database(
    Extension(auth): Extension<AuthContext>,
    Path(alias): Path<String>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "databases.view").await?;

    let exists = axiom_metadata::snapshot::get_snapshot()
        .databases
        .contains_key(&alias);

    if !exists {
        return Err(AxiomError::new(
            "DATABASE_NOT_FOUND",
            &format!("Database alias '{}' not configured", alias),
            StatusCode::NOT_FOUND,
        ));
    }

    let engine = DatabasePoolManager::get_engine(&alias)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "CONNECTION_FAILED",
                &format!("Failed to connect to database '{}'", alias),
                StatusCode::BAD_GATEWAY,
            )
        })?;

    let healthy = engine.health_check().await;
    if !healthy {
        return Err(AxiomError::new(
            "HEALTH_CHECK_FAILED",
            &format!("Database '{}' health check failed", alias),
            StatusCode::BAD_GATEWAY,
        ));
    }

    Ok(Json(json!({
        "success": true,
        "data": {
            "alias": alias,
            "status": "connected",
            "dialect": engine.dialect(),
            "message": "Connection healthy"
        },
        "error": Value::Null
    })))
}

// â”€â”€â”€ Role & Permission Endpoints â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
// RBAC administrative endpoints allowing definition and assignment of fine-grained
// table and operation permissions. Updates immediately sync to the ArcSwap snapshot.

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestUrlRequest {
    pub url: String,
    pub alias: Option<String>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
}

/// Tests connectivity against a raw database URL directly without saving it.
pub async fn test_database_url(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<TestUrlRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    let has_users = MetadataStore::has_users().await.map_err(|e| {
        AxiomError::new(
            "METADATA_STORE_ERROR",
            &e,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;
    if has_users {
        check_permission(&auth, "databases.view").await?;
    }

    let effective_url = resolve_and_sanitize_db_url(
        payload.alias.as_deref().unwrap_or("test_db"),
        &payload.url,
        payload.engine.as_deref(),
        payload.token.as_deref(),
    )?;

    let dialect = DatabasePoolManager::test_url(&effective_url)
        .await
        .map_err(|e| AxiomError::new("DATABASE_CONNECTION_FAILED", &e, StatusCode::BAD_REQUEST))?;

    // Check if this URL is already registered under another database alias
    let snapshot = axiom_metadata::snapshot::get_snapshot();
    for (existing_alias, existing_db) in snapshot.databases.iter() {
        if Some(existing_alias) != payload.alias.as_ref()
            && MetadataStore::urls_match(&existing_db.url, &effective_url)
        {
            return Err(AxiomError::new(
                "DATABASE_URL_ALREADY_EXISTS",
                &format!(
                    "This database connection URL is already registered under alias '{}'",
                    existing_alias
                ),
                StatusCode::CONFLICT,
            ));
        }
    }

    Ok(Json(json!({
        "success": true,
        "data": {
            "status": "connected",
            "dialect": dialect,
            "resolved_url": effective_url,
            "message": "Connection healthy"
        },
        "error": Value::Null
    })))
}

/// Adds the first database during the setup wizard.
/// CONTRACT:
///  - Tests database connection before registering.
///  - Side effects: Registers database in axiom.db.
pub async fn setup_database(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<AddDatabaseRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    if !auth.is_session {
        return Err(AxiomError::new(
            "FORBIDDEN",
            "Admin privileges required",
            StatusCode::FORBIDDEN,
        ));
    }

    validate_clean_name("Database alias", &payload.alias)?;

    let effective_url = resolve_and_sanitize_db_url(
        &payload.alias,
        &payload.url,
        payload.engine.as_deref(),
        payload.token.as_deref(),
    )?;

    // 1. Verify database connectivity before saving
    let dialect = DatabasePoolManager::test_url(&effective_url)
        .await
        .map_err(|e| {
            AxiomError::new(
                "DATABASE_CONNECTION_FAILED",
                &format!("Connection failed: {}", e),
                StatusCode::BAD_REQUEST,
            )
        })?;

    // 2. Enforce uniqueness: Check if this URL is already registered
    let snapshot = axiom_metadata::snapshot::get_snapshot();
    for (existing_alias, existing_db) in snapshot.databases.iter() {
        if existing_alias != &payload.alias
            && MetadataStore::urls_match(&existing_db.url, &effective_url)
        {
            return Err(AxiomError::new(
                "DATABASE_URL_ALREADY_EXISTS",
                &format!(
                    "This database connection URL is already registered under alias '{}'",
                    existing_alias
                ),
                StatusCode::CONFLICT,
            ));
        }
    }

    MetadataStore::add_database(
        &payload.alias,
        &effective_url,
        payload.engine.as_deref().or(Some(&dialect)),
        payload.pool_min,
        payload.pool_max,
        None,
    )
    .await
    .map_err(|e| {
        AxiomError::new(
            "DATABASE_REGISTRATION_FAILED",
            &e,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    let actor = if !auth.api_key_name.is_empty() {
        &auth.api_key_name
    } else {
        "admin"
    };
    let _ = MetadataStore::record_audit(actor, "database.add", &payload.alias, None).await;

    Ok(Json(json!({
        "success": true,
        "data": {
            "message": format!("Database '{}' registered and verified", payload.alias),
            "dialect": dialect
        },
        "error": Value::Null
    })))
}
