/*
 * Axiom Unified Binary — Launcher and CLI management utility.
 * Owned by: crates/server
 * Key deps: tokio, libloading, axiom-core, axiom-cli, rustls
 * Invariants: Handles CLI commands in-process. When no CLI command (or `server`) is given,
 *             it loads the backend library (axiom_backend) and calls `axiom_backend_run`.
 *             The Web UI is served by axiom-frontend, loaded dynamically by the API.
 */

type BackendRunFn = unsafe extern "C" fn() -> i32;

fn platform_backend_lib_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "axiom_backend.dll"
    } else if cfg!(target_os = "macos") {
        "libaxiom_backend.dylib"
    } else {
        "libaxiom_backend.so"
    }
}

fn find_backend_lib() -> Option<std::path::PathBuf> {
    if let Ok(explicit) = std::env::var("AXIOM_BACKEND_LIB") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = std::path::PathBuf::from(trimmed);
            if p.exists() {
                return Some(p);
            }
        }
    }
    let lib_name = platform_backend_lib_name();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join(lib_name);
            if p.exists() {
                return Some(p);
            }
        }
    }
    let cwd = std::path::PathBuf::from(lib_name);
    if cwd.exists() {
        return Some(cwd);
    }
    None
}

fn run_backend() {
    let Some(lib_path) = find_backend_lib() else {
        eprintln!(
            "Failed to locate {} next to the executable or via AXIOM_BACKEND_LIB",
            platform_backend_lib_name()
        );
        std::process::exit(1);
    };

    unsafe {
        let lib = match libloading::Library::new(&lib_path) {
            Ok(lib) => lib,
            Err(err) => {
                eprintln!("Failed to load {}: {err}", lib_path.display());
                std::process::exit(1);
            }
        };
        let run: libloading::Symbol<BackendRunFn> = match lib.get(b"axiom_backend_run\0") {
            Ok(sym) => sym,
            Err(err) => {
                eprintln!("Missing axiom_backend_run in {}: {err}", lib_path.display());
                std::process::exit(1);
            }
        };
        let code = run();
        if code != 0 {
            std::process::exit(code);
        }
    }
}

/// Checks if CLI arguments request the application version.
fn handle_version_flag(args: &[String]) -> bool {
    if args.iter().any(|arg| arg == "--version" || arg == "-v") {
        println!("Axiom v{}", env!("CARGO_PKG_VERSION"));
        return true;
    }
    false
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args: Vec<String> = std::env::args().collect();
    if handle_version_flag(&args) {
        return Ok(());
    }

    let mut config_path = "config.toml".to_string();
    for i in 0..args.len() {
        if (args[i] == "-c" || args[i] == "--config") && i + 1 < args.len() {
            config_path = args[i + 1].clone();
            break;
        }
    }
    axiom_core::ConfigManager::load(&config_path).ok();

    let config = axiom_core::ConfigManager::get();
    let mut workers = config.server.workers as usize;
    if let Ok(env_w) = std::env::var("TOKIO_WORKER_THREADS") {
        if let Ok(w) = env_w.parse::<usize>() {
            workers = w;
        }
    }
    // Adaptive worker thread sizing: clamp default to [2, 8] to avoid thread/stack bloat on large machines
    if workers == 0 {
        let available = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        workers = available.clamp(2, 8);
    }
    let rt = if workers == 1 {
        let mut builder = tokio::runtime::Builder::new_current_thread();
        builder.enable_all();
        builder.max_blocking_threads(1);
        builder.build()?
    } else {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.enable_all();
        builder.worker_threads(workers);
        // Cap blocking thread pool to 32 (Tokio default is 512) to conserve OS thread handles and stacks
        builder.max_blocking_threads(32);
        builder.build()?
    };

    let cli_result = rt.block_on(axiom_cli::run());
    drop(rt);

    match cli_result {
        Ok(false) => run_backend(),
        Ok(true) => {}
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
    Ok(())
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handle_version_flag() {
        assert!(handle_version_flag(&["axiom".into(), "--version".into()]));
        assert!(handle_version_flag(&["axiom".into(), "-v".into()]));
        assert!(!handle_version_flag(&["axiom".into()]));
        assert!(!handle_version_flag(&[
            "axiom".into(),
            "user".into(),
            "list".into()
        ]));
    }

    #[test]
    fn test_server_config_defaults() {
        let config = axiom_core::AxiomConfig::default();
        assert_eq!(config.server.port, 4500);
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.shutdown_timeout, 30);
    }
}
