/*
 * Admin API router definition mounted under `/admin/v1`.
 * Owned by: crates/admin
 * Key deps: axum, crate::handlers
 * Invariants: Mounted behind authentication middleware enforcing administrative capabilities.
 * Last structural change: Phase 1 initial implementation of Admin router.
 */

use crate::{
    api_keys::{create_key, delete_key, list_keys, rotate_key, update_key},
    auth::{
        get_me_handler, login_handler, logout_handler, setup_account, setup_begin, setup_complete,
    },
    cluster::{
        connect_cluster_peer, get_cluster_status, list_cluster_peers, ping_cluster_peer,
        remove_cluster_peer, update_cluster_moniker, update_cluster_peer,
    },
    databases::{
        add_database, delete_database, list_databases, setup_database, test_database,
        test_database_url, update_database,
    },
    roles::{create_role, delete_role, list_roles, update_role},
    system::{
        flush_cache, get_admin_health, get_audit_log, get_cache_stats, get_metrics, get_settings,
        get_status, reload_metadata, update_settings,
    },
    users::{
        create_user_handler, delete_user_handler, get_user_handler, list_users_handler,
        update_user_handler,
    },
};
use axum::{
    routing::{delete, get, patch, post},
    Router,
};

/// Constructs the Admin API sub-router.
/// CONTRACT:
///  - Returns Router with public endpoints (/setup/begin, /setup/account, /auth/login)
///    and protected endpoints (/status, /keys, /databases, etc.) guarded by auth_middleware.
pub fn get_router() -> Router {
    let public_routes = Router::new()
        .route("/setup/begin", get(setup_begin).post(setup_begin))
        .route("/setup/account", post(setup_account))
        .route("/auth/login", post(login_handler));

    let protected_routes = Router::new()
        .route("/status", get(get_status))
        .route("/reload", post(reload_metadata))
        .route("/keys", get(list_keys).post(create_key))
        .route("/keys/:name/rotate", post(rotate_key))
        .route("/keys/:name", delete(delete_key).patch(update_key))
        .route("/roles", get(list_roles).post(create_role))
        .route("/roles/:name", patch(update_role).delete(delete_role))
        .route("/databases", get(list_databases).post(add_database))
        .route("/databases/test-url", post(test_database_url))
        .route("/setup/database/test", post(test_database_url))
        .route("/databases/:alias/test", get(test_database))
        .route(
            "/databases/:alias",
            delete(delete_database).patch(update_database),
        )
        .route("/cache/stats", get(get_cache_stats))
        .route("/cache/flush", post(flush_cache))
        .route("/settings", get(get_settings).patch(update_settings))
        .route("/audit", get(get_audit_log))
        .route("/metrics", get(get_metrics))
        .route("/health", get(get_admin_health))
        .route("/setup/database", post(setup_database))
        .route("/setup/complete", post(setup_complete))
        .route("/auth/me", get(get_me_handler))
        .route("/auth/logout", post(logout_handler))
        // Administrator User Accounts and Granular Capabilities
        .route("/users", get(list_users_handler).post(create_user_handler))
        .route(
            "/users/:id",
            get(get_user_handler)
                .patch(update_user_handler)
                .delete(delete_user_handler),
        )
        .route("/cluster/status", get(get_cluster_status))
        .route(
            "/cluster/peers",
            get(list_cluster_peers).post(connect_cluster_peer),
        )
        .route(
            "/cluster/peers/:node_id",
            delete(remove_cluster_peer).patch(update_cluster_peer),
        )
        .route("/cluster/peers/:node_id/ping", post(ping_cluster_peer))
        .route("/cluster/moniker", patch(update_cluster_moniker))
        .layer(axum::middleware::from_fn(
            axiom_security::auth::auth_middleware,
        ));

    Router::new().merge(public_routes).merge(protected_routes)
}
