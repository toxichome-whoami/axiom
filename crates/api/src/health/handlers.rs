/*
 * Core health check, readiness probe, and system telemetry endpoints.
 * Owned by: crates/api (core)
 * Key deps: axum, axiom_core, axiom_db, axiom_metrics, axiom_security
 * Invariants: Detailed infrastructure checks are restricted to is_session API keys to avoid reconnaissance leakage.
 * Last structural change: Delegated telemetry to axiom-metrics and auth middleware to axiom-security.
 */

use axum::{routing::get, Json, Router};
use serde_json::{json, Value};

use axiom_db::DatabasePoolManager;

pub use axiom_metrics::{get_system_stats, get_uptime, init_health_timer};

use axiom_security::auth::auth_middleware;
use axum::middleware;

/// Builds and returns the router for `/`, `/ready`, and `/health` endpoints.
/// CONTRACT:
///  - Returns `axum::Router`.
pub fn get_router() -> Router {
    Router::new()
        .route("/", get(root))
        .route("/ready", get(ready))
        .nest(
            "/health",
            Router::new()
                .route("/", get(health))
                .layer(middleware::from_fn(auth_middleware)),
        )
}

async fn root() -> Json<Value> {
    Json(json!({
        "name": "Axiom",
        "status": "online"
    }))
}

async fn ready() -> Json<Value> {
    Json(json!({"ready": true}))
}

async fn health(
    axum::extract::Extension(ctx): axum::extract::Extension<axiom_core::AuthContext>,
) -> Result<Json<Value>, axiom_core::AxiomError> {
    let snapshot = axiom_metadata::snapshot::get_snapshot();
    let mut all_dbs_up = true;
    for alias in snapshot.databases.keys() {
        if let Some(engine) = DatabasePoolManager::get_engine(alias).await {
            if !engine.health_check().await {
                all_dbs_up = false;
                break;
            }
        } else {
            all_dbs_up = false;
            break;
        }
    }

    if !ctx.is_session {
        return Ok(Json(json!({
            "status": if all_dbs_up { "healthy" } else { "degraded" }
        })));
    }

    Ok(Json(json!({
        "status": if all_dbs_up { "healthy" } else { "degraded" },
        "uptime_seconds": get_uptime() as u64
    })))
}
