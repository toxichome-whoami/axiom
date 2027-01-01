/*
 * Metadata reload command handler.
 * Owned by: crates/cli
 */

use crate::cli::output::OutputFormat;
use crate::client::AdminClient;

// ─── Reload Command Handlers ────────────────────────────────────────────────

pub(crate) async fn handle_reload_command(
    client: AdminClient,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let resp = client.reload_metadata().await?;
    if format == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
    } else if format == OutputFormat::Jsonl {
        println!("{}", serde_json::to_string(&resp)?);
    } else {
        println!("Metadata snapshots and ArcSwap cache reloaded successfully.");
    }
    Ok(())
}
