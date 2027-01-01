/*
 * Background worker task supervisor coordinating log rotation, cache eviction, and metadata synchronization.
 * Owned by: crates/api
 * Key deps: tokio::task::JoinHandle, crate::logging, crate::metadata
 * Invariants: All spawned background tasks must be registered in DAEMONS and aborted on stop_daemons.
 * Last structural change: Phase 1 periodic metadata snapshot synchronization background task.
 */

use axiom_core::logging::rotator::LogRotator;
use once_cell::sync::Lazy;
use std::sync::Mutex;
use tokio::task::JoinHandle;

static DAEMONS: Lazy<Mutex<Vec<JoinHandle<()>>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// Launches all long-running background tasks.
/// CONTRACT:
///  - Side effects: Spawns Tokio tasks and registers their handles in `DAEMONS`.
///  - Idempotent: No (spawns tasks each time called).
pub async fn start_daemons() {
    let config = axiom_core::ConfigManager::get();
    axiom_cluster::register_ban_event_bridge();
    let cache_backend = config.cache.backend.to_ascii_lowercase();
    let cache_needs_turso = cache_backend == "hybrid" || cache_backend == "hybird";
    let rl_needs_turso = config.rate_limit.backend == "turso";

    // Initialize Unified CacheEngine (L1 RAM + L2 Persistent Storage)
    let max_l1 = if config.performance.query_cache_size > 0 {
        config.performance.query_cache_size as usize
    } else {
        10_000
    };
    if let Err(e) =
        axiom_cache::CacheEngine::init(&config.cache.turso_url, &config.cache.turso_token, max_l1)
            .await
    {
        tracing::warn!("Failed to initialize L2 cache persistence: {}", e);
    }
    let max_mem = axiom_core::parse_size(&config.cache.max_memory).unwrap_or(100 * 1024 * 1024);
    axiom_cache::CacheEngine::set_max_memory(max_mem);

    if cache_needs_turso || rl_needs_turso {
        let url = if cache_needs_turso {
            &config.cache.turso_url
        } else {
            &config.rate_limit.turso_url
        };
        let token = if cache_needs_turso {
            &config.cache.turso_token
        } else {
            &config.rate_limit.turso_token
        };
        match axiom_cache::TursoCache::init(url, token).await {
            Err(e) => tracing::error!("Failed to initialize Turso cache: {}", e),
            Ok(handle) => {
                if let Some(handle) = handle {
                    register_daemon(handle);
                }
                if cache_needs_turso && config.cache.enabled && config.cache.query_cache {
                    let entries =
                        axiom_cache::TursoCache::get_all_active_query_cache().await;
                    let count = entries.len();
                    axiom_db::http::handlers::warm_cache_from_turso(entries).await;
                    tracing::info!(
                        "Pre-warmed L1 RAM cache with {} entries from Turso L2 storage",
                        count
                    );
                }
            }
        }
    }

    // Initialize Persistent IP and API Key Ban Registry (M-7)
    axiom_security::BanList::init_persistent().await;

    // Initialize Persistent Capability Ticket Secret from metadata store
    match axiom_metadata::store::MetadataStore::get_or_create_system_secret("blob_ticket_secret")
        .await
    {
        Ok(secret) => {
            axiom_blob::tickets::set_ticket_secret(&secret);
            tracing::info!(
                "Capability ticket cryptographic secret synchronized from metadata store"
            );
        }
        Err(e) => {
            tracing::error!(
                "Failed to initialize capability ticket secret from metadata store: {}",
                e
            );
        }
    }

    // Initialize Cluster Node Identity (Node ID, Moniker, Secret)
    match axiom_metadata::store::MetadataStore::get_or_create_cluster_identity().await {
        Ok((node_id, moniker, _)) => {
            tracing::info!(
                "Cluster mesh identity initialized: '{}' ({})",
                moniker,
                node_id
            );
        }
        Err(e) => {
            tracing::error!("Failed to initialize cluster node identity: {}", e);
        }
    }

    // Cache sweep daemon: purges expired entries, bans, tickets, cluster nonces/events, and >90d audit logs every 60s
    let cache_sweep_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            axiom_cache::CacheEngine::sweep_expired().await;
            let _ = axiom_metadata::store::MetadataStore::cleanup_expired_bans().await;
            let _ = axiom_metadata::store::MetadataStore::cleanup_expired_tickets().await;
            axiom_cluster::signing::prune_nonces_now();
            axiom_cluster::handlers::prune_cluster_events_now();
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let _ = axiom_metadata::store::MetadataStore::cleanup_old_cluster_events(
                now_unix.saturating_sub(7 * 86_400),
            )
            .await;
            let _ = axiom_metadata::store::MetadataStore::cleanup_old_audit_logs(
                now_unix.saturating_sub(90 * 86_400),
            )
            .await;
        }
    });

    // Log rotation daemon
    let rotator_handle = LogRotator::start();

    // Periodic metadata snapshot refresh daemon (reloads axiom.db every reload_interval seconds)
    let reload_interval = config.metadata.reload_interval.max(5);
    let metadata_sync_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(reload_interval));
        loop {
            interval.tick().await;
            if let Err(e) = axiom_metadata::store::MetadataStore::sync_snapshot().await {
                tracing::warn!("Periodic metadata snapshot sync failed: {}", e);
            }
        }
    });

    // Background cluster peer heartbeat prober
    let cluster_heartbeat_handle = tokio::spawn(async move {
        axiom_cluster::ClusterBroadcaster::run_heartbeat_loop().await;
    });

    {
        let mut tasks = DAEMONS.lock().unwrap_or_else(|p| p.into_inner());
        tasks.push(cache_sweep_handle);
        tasks.push(rotator_handle);
        tasks.push(metadata_sync_handle);
        tasks.push(cluster_heartbeat_handle);
    }

    // Initialize Native Blob Storage Engine (always enabled as native gateway feature)
    let inline_max = axiom_core::parse_size(&config.blob.inline_max).unwrap_or(64 * 1024);
    let max_object =
        axiom_core::parse_size(&config.blob.max_object).unwrap_or(5 * 1024 * 1024 * 1024);
    if let Err(e) = axiom_blob::init_blob_engine(
        &config.blob.path,
        inline_max as u64,
        max_object as u64,
        config.blob.verify_reads,
    )
    .await
    {
        tracing::error!("Failed to initialize Native Blob Engine: {}", e);
    } else {
        tracing::info!(
            "Native Blob Storage Engine initialized at '{}'",
            config.blob.path
        );
        if let Ok(blob_engine) = axiom_blob::get_blob_engine() {
            let blob_maintenance_handle = tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
                loop {
                    interval.tick().await;
                    let _ = blob_engine.sweep_expired().await;
                    let _ = blob_engine.scrub_batch(64).await;
                }
            });
            register_daemon(blob_maintenance_handle);
        }
    }
}

/// Registers an externally spawned daemon handle with the lifecycle supervisor.
pub fn register_daemon(handle: tokio::task::JoinHandle<()>) {
    if let Ok(mut tasks) = DAEMONS.lock() {
        tasks.push(handle);
    }
}

/// Aborts all active background daemon tasks during graceful server shutdown.
pub async fn stop_daemons() {
    let mut tasks = DAEMONS.lock().unwrap_or_else(|p| p.into_inner());
    for task in tasks.drain(..) {
        task.abort();
    }
}
