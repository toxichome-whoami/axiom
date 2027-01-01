use axum::{extract::Query, http::StatusCode, response::IntoResponse, Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

use axiom_core::{AuthContext, AxiomError};
use axiom_db::DatabasePoolManager;
use axiom_metadata::store::MetadataStore;

use crate::permissions::check_permission;

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub cursor: Option<i64>,
    pub before_id: Option<i64>,
    pub search: Option<String>,
}

/// Returns general server status, uptime, and metadata telemetry.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Returns JSON containing server version, uptime, key counts, and snapshot time.
///  - Idempotent: Yes.
pub async fn get_status(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "settings.view").await?;

    let snapshot = axiom_metadata::snapshot::get_snapshot();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let envelope = json!({
        "success": true,
        "data": {
            "version": env!("CARGO_PKG_VERSION"),
            "status": "healthy",
            "active_keys": snapshot.keys.len(),
            "active_databases": snapshot.databases.len(),
            "snapshot_loaded_at": snapshot.loaded_at_unix,
            "current_time": now
        },
        "error": Value::Null
    });
    let bytes = serde_json::to_vec(&envelope).map_err(|e| {
        AxiomError::new(
            "SERIALIZATION_FAILED",
            &e.to_string(),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(axum::http::header::CONTENT_LENGTH, bytes.len().to_string())
        .body(axum::body::Body::from(bytes))
        .map_err(|e| {
            AxiomError::new(
                "HTTP_ERROR",
                &e.to_string(),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })
}

/// Triggers an immediate reload and publication of the metadata snapshot from SQLite.
/// CONTRACT:
///  - Side effects: Reloads database tables and calls `update_snapshot()`.
///  - Idempotent: Yes.
pub async fn reload_metadata(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "settings.manage").await?;

    MetadataStore::sync_snapshot().await.map_err(|e| {
        AxiomError::new(
            "METADATA_SYNC_FAILED",
            &e,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    let actor = if !auth.api_key_name.is_empty() {
        &auth.api_key_name
    } else {
        "admin"
    };
    let _ = MetadataStore::record_audit(
        actor,
        "metadata.reload",
        "all",
        Some("Metadata snapshot reloaded from database"),
    )
    .await;

    let snapshot = axiom_metadata::snapshot::get_snapshot();
    Ok(Json(json!({
        "success": true,
        "data": {
            "message": "Metadata snapshot successfully synchronized",
            "active_keys": snapshot.keys.len(),
            "active_databases": snapshot.databases.len(),
            "loaded_at": snapshot.loaded_at_unix
        },
        "error": Value::Null
    })))
}

/// Returns runtime caching performance statistics and memory usage.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Returns CacheStatsSnapshot JSON payload.
///  - Idempotent: Yes.
pub async fn get_cache_stats(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "settings.view").await?;

    let stats = axiom_cache::CacheEngine::stats();
    Ok(Json(json!({
        "success": true,
        "data": stats,
        "error": Value::Null
    })))
}

/// Flushes all entries from L1 RAM cache and persistent L2 disk cache.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Side effects: Clears DashMap and empties SQLite cache table.
///  - Idempotent: Yes.
pub async fn flush_cache(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "settings.flush_cache").await?;

    axiom_cache::CacheEngine::flush().await;
    axiom_db::http::handlers::flush_database_caches();

    let actor = if !auth.api_key_name.is_empty() {
        &auth.api_key_name
    } else {
        "admin"
    };
    let _ = MetadataStore::record_audit(
        actor,
        "cache.flush",
        "all",
        Some("All L1 and L2 cache entries invalidated"),
    )
    .await;

    Ok(Json(json!({
        "success": true,
        "data": {
            "message": "All cache entries flushed successfully"
        },
        "error": Value::Null
    })))
}

/// Returns the current dynamic system settings.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext with settings.view capability.
///  - Returns: System settings JSON payload.
pub async fn get_settings(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "settings.view").await?;

    let login_captcha_enabled = MetadataStore::is_login_captcha_enabled().await;
    Ok(Json(json!({
        "success": true,
        "data": {
            "login_captcha_enabled": login_captcha_enabled,
        },
        "error": Value::Null
    })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateSettingsRequest {
    pub login_captcha_enabled: Option<bool>,
}

/// Updates system configuration settings.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext with settings.manage_security capability.
///  - Side effects: Persists setting into system_secrets and writes immutable audit record.
pub async fn update_settings(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<UpdateSettingsRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "settings.manage_security").await?;

    let actor = if !auth.api_key_name.is_empty() {
        &auth.api_key_name
    } else {
        "admin"
    };

    if let Some(enabled) = payload.login_captcha_enabled {
        MetadataStore::set_login_captcha_enabled(enabled)
            .await
            .map_err(|e| {
                AxiomError::new(
                    "UPDATE_SETTINGS_ERROR",
                    &e,
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            })?;

        let _ = MetadataStore::record_audit(
            actor,
            "settings.update",
            "login_captcha",
            Some(&format!("Set login_captcha_enabled = {}", enabled)),
        )
        .await;
    }

    let login_captcha_enabled = MetadataStore::is_login_captcha_enabled().await;
    Ok(Json(json!({
        "success": true,
        "data": {
            "login_captcha_enabled": login_captcha_enabled,
        },
        "error": Value::Null
    })))
}

/// Retrieves paginated audit logs documenting administrative control plane events.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Returns JSON list of AuditRecord entries.
///  - Side effects: None.
///  - Idempotent: Yes.
pub async fn get_audit_log(
    Extension(auth): Extension<AuthContext>,
    Query(query): Query<AuditQuery>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "audit.view").await?;

    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).min(10_000);
    let before_id = query.cursor.or(query.before_id);
    let search_term = query.search.as_deref().filter(|s| !s.trim().is_empty());

    let (logs, lookahead_more) =
        MetadataStore::query_audit_log_cursor_lookahead(limit, offset, before_id, search_term)
            .await
            .map_err(|e| {
                AxiomError::new("AUDIT_QUERY_FAILED", &e, StatusCode::INTERNAL_SERVER_ERROR)
            })?;

    let (total, has_more) = if before_id.is_some() {
        (0i64, lookahead_more)
    } else {
        let count = MetadataStore::count_audit_log(search_term)
            .await
            .unwrap_or(0);
        (count, lookahead_more)
    };

    let next_cursor = if has_more {
        logs.last().map(|r| r.id)
    } else {
        None
    };

    Ok(Json(json!({
        "success": true,
        "data": {
            "records": logs,
            "total": total,
            "has_more": has_more
        },
        "pagination": {
            "limit": limit,
            "offset": offset,
            "total": total,
            "has_more": has_more,
            "next_offset": if has_more { Some(offset + limit) } else { None },
            "next_cursor": next_cursor
        },
        "error": Value::Null
    })))
}

#[derive(Debug, Deserialize)]
pub struct MetricsQuery {
    pub format: Option<String>,
}

/// Returns Prometheus exposition format or JSON metrics for admin monitoring.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Supports `?format=json` or `Accept: application/json` for structured JSON output.
///  - Defaults to text/plain formatted Prometheus metrics.
///  - Side effects: None.
///  - Idempotent: Yes.
pub async fn get_metrics(
    Query(query): Query<MetricsQuery>,
    headers: axum::http::HeaderMap,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "settings.view").await?;

    let is_json = query.format.as_deref() == Some("json")
        || headers
            .get(axum::http::header::ACCEPT)
            .and_then(|h| h.to_str().ok())
            .map(|a| a.contains("application/json"))
            .unwrap_or(false);

    if is_json {
        let snapshot = axiom_metrics::MetricsEngine::snapshot();
        let body = serde_json::to_string(&json!({
            "success": true,
            "data": snapshot,
            "error": Value::Null
        }))
        .unwrap_or_default();
        return axum::response::Response::builder()
            .header(
                axum::http::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            )
            .body(axum::body::Body::from(body))
            .map_err(|e| {
                AxiomError::new(
                    "HTTP_ERROR",
                    &e.to_string(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            });
    }

    let metrics_text = axiom_metrics::MetricsEngine::render_prometheus();
    axum::response::Response::builder()
        .header(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )
        .body(axum::body::Body::from(metrics_text))
        .map_err(|e| {
            AxiomError::new(
                "HTTP_ERROR",
                &e.to_string(),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })
}

/// Detailed health check for administrators.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Returns JSON status of server uptime, system metrics, and upstream database targets.
///  - Idempotent: Yes.
pub async fn get_admin_health(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "settings.view").await?;

    let snapshot = axiom_metadata::snapshot::get_snapshot();

    let mut db_status = serde_json::Map::new();
    let mut all_dbs_up = true;

    // Parallelize engine health probes with a strict 3-second timeout per target
    // to prevent worker thread starvation and slow response degradation when upstreams hang.
    let aliases: Vec<String> = snapshot.databases.keys().cloned().collect();
    let probe_results = futures::future::join_all(aliases.into_iter().map(|alias| async move {
        let is_up = if let Some(engine) = DatabasePoolManager::get_engine(&alias).await {
            tokio::time::timeout(std::time::Duration::from_secs(3), engine.health_check())
                .await
                .unwrap_or(false)
        } else {
            false
        };
        (alias, is_up)
    }))
    .await;

    for (alias, is_up) in probe_results {
        db_status.insert(alias, json!(if is_up { "up" } else { "down" }));
        if !is_up {
            all_dbs_up = false;
        }
    }

    let (cpu_percent, memory_used_mb) =
        tokio::task::spawn_blocking(axiom_metrics::get_system_stats)
            .await
            .unwrap_or((0.0, 0));

    Ok(Json(json!({
        "success": true,
        "data": {
            "status": if all_dbs_up { "healthy" } else { "degraded" },
            "uptime_seconds": axiom_metrics::get_uptime(),
            "system": {
                "cpu_percent": cpu_percent,
                "memory_used_mb": memory_used_mb
            },
            "databases": db_status
        },
        "error": Value::Null
    })))
}

// â”€â”€â”€ Setup Wizard Handlers â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
