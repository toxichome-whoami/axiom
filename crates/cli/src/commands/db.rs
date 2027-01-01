/*
 * Database target management command handlers.
 * Owned by: crates/cli
 */

use crate::cli::args::DbCommands;
use crate::cli::output::OutputFormat;
use crate::client::AdminClient;

// ─── Database Target Command Handlers ──────────────────────────────────────

pub(crate) async fn handle_db_command(
    client: AdminClient,
    command: DbCommands,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        DbCommands::Add {
            alias,
            alias_flag,
            connection_url,
            engine,
            pool_min,
            pool_max,
        } => {
            let alias = alias
                .or(alias_flag)
                .ok_or("Database alias is required (positional or via -a/--alias)")?;
            let resp = client
                .add_database(
                    &alias,
                    &connection_url,
                    engine.as_deref(),
                    pool_min,
                    pool_max,
                )
                .await?;

            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("Database target '{}' configured successfully.", alias);
            }
        }

        DbCommands::Update {
            alias,
            alias_flag,
            new_alias,
            connection_url,
            engine,
            pool_min,
            pool_max,
        } => {
            let alias = alias
                .or(alias_flag)
                .ok_or("Database alias is required (positional or via -a/--alias)")?;
            let resp = client
                .update_database(
                    &alias,
                    new_alias.as_deref(),
                    connection_url.as_deref(),
                    engine.as_deref(),
                    pool_min,
                    pool_max,
                )
                .await?;

            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let effective_alias = new_alias.unwrap_or(alias);
                println!(
                    "Database target '{}' updated successfully.",
                    effective_alias
                );
            }
        }

        DbCommands::List => {
            let resp = client.list_databases().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                if let Some(dbs) = resp
                    .get("data")
                    .and_then(|d| d.get("databases"))
                    .and_then(|d| d.as_array())
                {
                    for db in dbs {
                        println!("{}", serde_json::to_string(db)?);
                    }
                } else {
                    println!("{}", serde_json::to_string(&resp)?);
                }
            } else {
                println!(
                    "{:<20} {:<16} {:<10} {:<10}",
                    "ALIAS", "ENGINE", "POOL MIN", "POOL MAX"
                );
                println!("{:-<60}", "");
                if let Some(dbs) = resp
                    .get("data")
                    .and_then(|d| d.get("databases"))
                    .and_then(|d| d.as_array())
                {
                    for db in dbs {
                        let alias = db.get("alias").and_then(|a| a.as_str()).unwrap_or("-");
                        let engine = db.get("engine").and_then(|e| e.as_str()).unwrap_or("-");
                        let p_min = db.get("pool_min").and_then(|p| p.as_i64()).unwrap_or(1);
                        let p_max = db.get("pool_max").and_then(|p| p.as_i64()).unwrap_or(10);
                        println!("{:<20} {:<16} {:<10} {:<10}", alias, engine, p_min, p_max);
                    }
                    println!("{:-<60}", "");
                    println!("Total: {} database(s)", dbs.len());
                }
            }
        }

        DbCommands::Test { alias, alias_flag } => {
            let alias = alias
                .or(alias_flag)
                .ok_or("Database alias is required (positional or via -a/--alias)")?;
            let resp = client.test_database(&alias).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let data = resp.get("data").cloned().unwrap_or(resp);
                let dialect = data
                    .get("dialect")
                    .and_then(|d| d.as_str())
                    .unwrap_or("unknown");
                let status = data.get("status").and_then(|s| s.as_str()).unwrap_or("ok");
                let msg = data.get("message").and_then(|m| m.as_str()).unwrap_or("");
                println!("Database Connection Probe for '{}'", alias);
                println!("{:-<45}", "");
                println!("Status:   {}", status);
                println!("Dialect:  {}", dialect);
                println!("Message:  {}", msg);
            }
        }

        DbCommands::TestUrl {
            url,
            url_flag,
            alias,
        } => {
            let url = url
                .or(url_flag)
                .ok_or("Database URL is required (positional or via -c/--conn/--url)")?;
            let resp = client.test_database_url(&url, alias.as_deref()).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let data = resp.get("data").cloned().unwrap_or(resp);
                let dialect = data
                    .get("dialect")
                    .and_then(|d| d.as_str())
                    .unwrap_or("unknown");
                let status = data
                    .get("status")
                    .and_then(|s| s.as_str())
                    .unwrap_or("connected");
                let msg = data
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("Connection test successful");
                println!("Raw Database URL Connectivity Probe");
                println!("{:-<45}", "");
                println!("Status:   {}", status);
                println!("Dialect:  {}", dialect);
                println!("Message:  {}", msg);
            }
        }

        DbCommands::Remove { alias, alias_flag } => {
            let alias = alias
                .or(alias_flag)
                .ok_or("Database alias is required (positional or via -a/--alias)")?;
            let resp = client.delete_database(&alias).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("Database target '{}' removed successfully.", alias);
            }
        }
    }
    Ok(())
}
