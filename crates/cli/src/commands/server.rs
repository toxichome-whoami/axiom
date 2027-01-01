/*
 * Diagnostics, setup, health, and metrics command handlers.
 * Owned by: crates/cli
 */

use serde_json::json;
use std::path::Path;

use crate::cli::output::{render_output, OutputFormat};
use crate::client::AdminClient;

// ─── Diagnostics and System Doctor ─────────────────────────────────────────

pub(crate) async fn run_doctor(
    base_url: &str,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut checks = Vec::new();

    // 1. Config file check & syntax parsing
    let config_path = Path::new("config.toml");
    if config_path.exists() {
        match std::fs::read_to_string(config_path) {
            Ok(content) => match toml::from_str::<toml::Value>(&content) {
                Ok(_) => {
                    checks.push(json!({
                        "item": "Configuration file (config.toml)",
                        "status": "PASS",
                        "detail": "Found config.toml with valid TOML syntax"
                    }));
                }
                Err(e) => {
                    checks.push(json!({
                        "item": "Configuration file (config.toml)",
                        "status": "FAIL",
                        "detail": format!("config.toml has invalid TOML: {}", e)
                    }));
                }
            },
            Err(e) => {
                checks.push(json!({
                    "item": "Configuration file (config.toml)",
                    "status": "WARN",
                    "detail": format!("Cannot read config.toml: {}", e)
                }));
            }
        }
    } else {
        checks.push(json!({
            "item": "Configuration file (config.toml)",
            "status": "WARN",
            "detail": "config.toml not found, using internal defaults"
        }));
    }

    // 2. Metadata SQLite store check
    let axiom_db_path = Path::new("data/axiom.db");
    if axiom_db_path.exists() {
        match std::fs::metadata(axiom_db_path) {
            Ok(meta) => {
                checks.push(json!({
                    "item": "Metadata store (data/axiom.db)",
                    "status": "PASS",
                    "detail": format!("Found data/axiom.db ({} bytes)", meta.len())
                }));
            }
            Err(e) => {
                checks.push(json!({
                    "item": "Metadata store (data/axiom.db)",
                    "status": "WARN",
                    "detail": format!("data/axiom.db exists but inaccessible: {}", e)
                }));
            }
        }
    } else {
        checks.push(json!({
            "item": "Metadata store (data/axiom.db)",
            "status": "INFO",
            "detail": "data/axiom.db not yet created (will initialize on first boot)"
        }));
    }

    // 3. Gateway server reachability probe
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .build()?;
    let health_url = format!("{}/health", base_url.trim_end_matches('/'));
    let probe_start = std::time::Instant::now();
    match client.get(&health_url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let latency_ms = probe_start.elapsed().as_secs_f64() * 1000.0;
            checks.push(json!({
                "item": "Gateway HTTP probe",
                "status": "PASS",
                "detail": format!("Gateway reachable at {} ({:.2}ms)", health_url, latency_ms)
            }));
        }
        Ok(resp) => {
            checks.push(json!({
                "item": "Gateway HTTP probe",
                "status": "WARN",
                "detail": format!("Gateway responded with HTTP {} at {}", resp.status(), health_url)
            }));
        }
        Err(e) => {
            checks.push(json!({
                "item": "Gateway HTTP probe",
                "status": "WARN",
                "detail": format!("Gateway unreachable at {}: {}", health_url, e)
            }));
        }
    }

    // 4. Cluster mesh status check
    let cluster_url = format!("{}/admin/v1/cluster/status", base_url.trim_end_matches('/'));
    match client.get(&cluster_url).send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(body) = resp.json::<serde_json::Value>().await {
                let moniker = body
                    .get("data")
                    .and_then(|d| d.get("moniker"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("node");
                let connected = body
                    .get("data")
                    .and_then(|d| d.get("connected_peers"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let total = body
                    .get("data")
                    .and_then(|d| d.get("total_peers"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                checks.push(json!({
                    "item": "Cluster mesh status",
                    "status": "PASS",
                    "detail": format!("Node '{}' active with {} connected / {} total peers", moniker, connected, total)
                }));
            }
        }
        _ => {
            checks.push(json!({
                "item": "Cluster mesh status",
                "status": "INFO",
                "detail": "Cluster status requires running gateway and admin credentials"
            }));
        }
    }

    // 5. Runtime environment
    checks.push(json!({
        "item": "Host environment",
        "status": "PASS",
        "detail": format!("OS: {}, Arch: {}", std::env::consts::OS, std::env::consts::ARCH)
    }));

    if format == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "success": true,
                "data": { "checks": checks }
            }))?
        );
    } else if format == OutputFormat::Jsonl {
        for c in &checks {
            println!("{}", serde_json::to_string(c)?);
        }
    } else {
        println!("Axiom Doctor Diagnostic Report");
        println!("{:-<70}", "");
        for c in &checks {
            let item = c["item"].as_str().unwrap_or("");
            let status = c["status"].as_str().unwrap_or("");
            let detail = c["detail"].as_str().unwrap_or("");
            let badge = match status {
                "PASS" => "PASS",
                "FAIL" => "FAIL",
                "WARN" => "WARN",
                _ => "INFO",
            };
            println!("[{:<4}] {:<34} - {}", badge, item, detail);
        }
    }

    Ok(())
}


// ─── Server, Setup, Health, and Metrics Command Handlers ───────────────────

/// Displays setup guidance for bootstrapping the gateway and first admin.
pub(crate) async fn handle_setup_command(
    url: &str,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    if format == OutputFormat::Json || format == OutputFormat::Jsonl {
        println!(
            "{}",
            serde_json::json!({
                "status": "ok",
                "setup_mode": "web_ui",
                "url": format!("{}/system", url),
                "server_command": "axiom server",
                "superadmin_command": "axiom user show",
                "message": "Start gateway with 'axiom server' and complete initial setup at /system"
            })
        );
    } else {
        println!("Axiom Gateway Setup & Initialization:");
        println!("  1. Start Gateway:       axiom server        (Launch daemon on http://127.0.0.1:4500)");
        println!(
            "  2. Web Setup Wizard:    {}/system  (Connect databases & setup master admin)",
            url
        );
        println!("  3. Super Admin CLI:     axiom user show     (Inspect or update root credentials directly offline)");
    }
    Ok(())
}

/// Queries gateway health and renders status details according to the output format.
pub(crate) async fn handle_health_command(
    client: AdminClient,
    url: &str,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let resp = if client.auth_key().is_some() {
        match client.get_admin_health().await {
            Ok(admin_health) => admin_health,
            Err(_) => client.get_health().await?,
        }
    } else {
        client.get_health().await?
    };

    render_output(format, &resp, |r| {
        let data = r.get("data");
        if let Some(d) = data {
            let status = d.get("status").and_then(|s| s.as_str()).unwrap_or("ONLINE");
            let uptime = d
                .get("uptime_seconds")
                .and_then(|u| u.as_i64())
                .unwrap_or(0);
            println!("Gateway Target:  {}", url);
            println!("Axiom Status:    {}", status.to_uppercase());
            println!("{:-<50}", "");
            println!("Uptime:          {} seconds", uptime);
            if client.auth_key().is_some() {
                println!("Auth Context:    Active (API key or session token provided)");
            } else {
                println!(
                    "Auth Context:    Unauthenticated (provide '--api-key <KEY>' or set AXIOM_KEY)"
                );
            }
            if let Some(sys) = d.get("system") {
                let cpu = sys
                    .get("cpu_percent")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let mem = sys
                    .get("memory_used_mb")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                println!("System:          CPU: {:.1}% | Memory: {} MB", cpu, mem);
            }
            if let Some(dbs) = d.get("databases").and_then(|v| v.as_object()) {
                if !dbs.is_empty() {
                    println!("\nDatabases ({} registered):", dbs.len());
                    for (alias, st) in dbs {
                        let st_str = st.as_str().unwrap_or("unknown");
                        println!("  - {:<18}: {}", alias, st_str.to_uppercase());
                    }
                }
            }
        } else {
            println!("Gateway Target:  {}", url);
            println!("Axiom Status:    ONLINE");
            if let Some(status) = resp.get("status") {
                println!("Details:         {}", status);
            }
        }
    })?;
    Ok(())
}

/// Fetches Prometheus metrics text and renders it in the requested format.
pub(crate) async fn handle_metrics_command(
    client: AdminClient,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let metrics = client.get_metrics().await?;
    let payload = serde_json::json!({ "metrics": metrics });
    render_output(format, &payload, |_| {
        print!("{}", metrics);
    })?;
    Ok(())
}
