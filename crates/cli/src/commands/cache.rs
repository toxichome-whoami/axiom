/*
 * Cache inspection and flush command handlers.
 * Owned by: crates/cli
 */

use crate::cli::args::CacheCommands;
use crate::cli::output::OutputFormat;
use crate::client::AdminClient;

// ─── Cache Command Handlers ────────────────────────────────────────────────

pub(crate) async fn handle_cache_command(
    client: AdminClient,
    command: CacheCommands,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        CacheCommands::Stats => {
            let resp = client.get_cache_stats().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let data = resp.get("data").cloned().unwrap_or(resp);
                println!("Axiom Unified Cache Statistics");
                println!("{:-<42}", "");
                println!("{:<26} {:<12}", "METRIC", "VALUE");
                println!("{:-<42}", "");
                println!(
                    "{:<26} {:<12}",
                    "L1 Cache Hits (RAM)",
                    data.get("hits_l1").and_then(|v| v.as_u64()).unwrap_or(0)
                );
                println!(
                    "{:<26} {:<12}",
                    "L2 Cache Hits (Disk)",
                    data.get("hits_l2").and_then(|v| v.as_u64()).unwrap_or(0)
                );
                println!(
                    "{:<26} {:<12}",
                    "Cache Misses",
                    data.get("misses").and_then(|v| v.as_u64()).unwrap_or(0)
                );
                println!(
                    "{:<26} {:<12}",
                    "Evictions (LRU)",
                    data.get("evictions").and_then(|v| v.as_u64()).unwrap_or(0)
                );
                println!(
                    "{:<26} {:<12}",
                    "Active L1 Entries",
                    data.get("entries_count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0)
                );
                let hit_rate = data
                    .get("hit_rate_pct")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                println!("{:<26} {:.2}%", "Hit Rate", hit_rate);
                let mem = data
                    .get("memory_bytes_approx")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                println!("{:<26} {} bytes", "Approx Memory", mem);
            }
        }
        CacheCommands::Flush => {
            let resp = client.flush_cache().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("All cache entries flushed successfully.");
            }
        }
    }
    Ok(())
}
