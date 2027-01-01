/*
 * Axiom Backend DLL — gateway server runtime loaded at runtime by the `axiom` launcher.
 * Owned by: crates/backend_dll
 * Key deps: tokio, axum, axiom-core, axiom-metadata, axiom-api
 * Invariants: Initializes logging, stores, and background daemons before binding TCP listener;
 *             graceful shutdown drains in-flight requests before exiting.
 */

#[cfg(not(all(windows, target_env = "gnu")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::net::SocketAddr;
use tokio::net::TcpListener;

fn config_path_from_args() -> String {
    let args: Vec<String> = std::env::args().collect();
    let mut config_path = "config.toml".to_string();
    for i in 0..args.len() {
        if (args[i] == "-c" || args[i] == "--config") && i + 1 < args.len() {
            config_path = args[i + 1].clone();
            break;
        }
    }
    config_path
}

fn build_runtime(requested_workers: usize) -> std::io::Result<tokio::runtime::Runtime> {
    let workers = if requested_workers == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(2, 8)
    } else {
        requested_workers
    };

    if workers == 1 {
        let mut builder = tokio::runtime::Builder::new_current_thread();
        builder.enable_all();
        builder.max_blocking_threads(1);
        builder.build()
    } else {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.enable_all();
        builder.worker_threads(workers);
        // Cap blocking thread pool to 32 (Tokio default is 512) to conserve OS thread handles and stacks
        builder.max_blocking_threads(32);
        builder.build()
    }
}

/// Runs the Axiom gateway server daemon.
fn run_backend() -> Result<(), Box<dyn std::error::Error>> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config_path = config_path_from_args();
    axiom_core::ConfigManager::load(&config_path).ok();

    let config = axiom_core::ConfigManager::get();
    let mut workers = config.server.workers as usize;
    if let Ok(env_w) = std::env::var("TOKIO_WORKER_THREADS") {
        if let Ok(w) = env_w.parse::<usize>() {
            workers = w;
        }
    }

    let rt = build_runtime(workers)?;
    rt.block_on(run_server())
}

/// Runs the embedded Axiom server daemon.
/// CONTRACT:
///  - Precondition: `axiom_core::ConfigManager::load(...)` has been called.
///  - Initializes structured tracing logger and guarantees log guard remains active until shutdown.
///  - Bootstraps the embedded SQLite/libsql metadata store and runs auto-seeding if empty.
///  - Spawns background lifespan daemons (cache TTL evictions, metrics, Turso sync).
///  - Binds TCP listener on configured host and port, serving both REST API and embedded Web UI.
///  - Returns `Ok(())` on clean shutdown, or `Err` if TCP binding or serving fails.
async fn run_server() -> Result<(), Box<dyn std::error::Error>> {
    let config = axiom_core::ConfigManager::get();

    // 1. Initialize structured logging. Guard is preserved in this scope to guarantee
    // disk flushes during graceful process termination.
    let _log_guard = match axiom_core::logging::setup::setup_logging() {
        Ok(guard) => Some(guard),
        Err(e) => {
            eprintln!("Failed to setup logging: {}", e);
            None
        }
    };

    // 2. Initialize Persistent Metadata Store (axiom.db) and publish initial ArcSwap snapshot
    let metadata_url = &config.metadata.url;
    let metadata_token = &config.metadata.token;
    if let Err(e) = axiom_metadata::MetadataStore::init(metadata_url, metadata_token).await {
        tracing::error!(
            "Failed to initialize metadata store ({}): {}",
            metadata_url,
            e
        );
    }

    // 3. Start Background Daemons (TTL sweeper, metrics flusher, etc.)
    axiom_api::server::lifespan::start_daemons().await;

    // 4. Create Axum App Router with REST endpoints, Admin API, and Web UI
    axiom_api::health::init_health_timer();
    let app = axiom_api::server::app::create_app();

    // 5. Resolve host and port from configuration with safe fallback
    let config = axiom_core::ConfigManager::get();
    let host_str = config.server.host.trim();
    let host_ip = if host_str.eq_ignore_ascii_case("localhost") {
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1))
    } else {
        host_str.parse::<std::net::IpAddr>().unwrap_or_else(|_| {
            eprintln!(
                "Invalid host IP '{}' in config.toml, falling back to 0.0.0.0",
                config.server.host
            );
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(0, 0, 0, 0))
        })
    };
    let addr = SocketAddr::new(host_ip, config.server.port as u16);

    // High-performance network socket tuning:
    // - SO_REUSEADDR: enable immediate daemon restarts without TIME_WAIT port conflict
    // - TCP_NODELAY: disable Nagle's algorithm to eliminate 40ms delayed-ACK stalls
    // - Backlog 1024: raise OS listen queue from default 128 to absorb spikes
    let socket = socket2::Socket::new(
        if addr.is_ipv6() {
            socket2::Domain::IPV6
        } else {
            socket2::Domain::IPV4
        },
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;

    let _ = socket.set_reuse_address(true);
    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
    let _ = socket.set_reuse_port(true);
    socket.set_nonblocking(true)?;
    socket.set_nodelay(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;

    let std_listener: std::net::TcpListener = socket.into();
    let listener = TcpListener::from_std(std_listener)?;

    tracing::info!(
        "Axiom Unified Server v{} running on http://{}",
        env!("CARGO_PKG_VERSION"),
        addr
    );
    println!(
        "Axiom Server v{} running on http://{}",
        env!("CARGO_PKG_VERSION"),
        addr
    );
    println!("Web UI dashboard available at http://{}/system", addr);

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    Ok(())
}

/// Waits for SIGINT (Ctrl+C) or SIGTERM and coordinates daemon shutdown.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::warn!("Shutdown signal received. Gracefully stopping Axiom daemons...");
    axiom_api::server::lifespan::stop_daemons().await;

    // Force exit after configured shutdown_timeout seconds to avoid lingering blocked connections
    let timeout = axiom_core::ConfigManager::get().server.shutdown_timeout as u64;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(timeout)).await;
        std::process::exit(0);
    });
}

/// C-ABI entry point exported by `axiom_backend.dll` / `libaxiom_backend.so`.
#[no_mangle]
pub extern "C" fn axiom_backend_run() -> i32 {
    match run_backend() {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("axiom backend error: {err}");
            1
        }
    }
}
