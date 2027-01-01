/*
 * API key management command handlers.
 * Owned by: crates/cli
 */

use crate::cli::args::KeyCommands;
use crate::cli::output::{render_output, OutputFormat};
use crate::client::AdminClient;

// ─── API Key Command Handlers ──────────────────────────────────────────────

pub(crate) async fn handle_key_command(
    client: AdminClient,
    command: KeyCommands,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        KeyCommands::Create {
            name,
            name_flag,
            role,
            secret,
            rate_limit,
            expires_at,
        } => {
            let name = name
                .or(name_flag)
                .ok_or("API key name is required (positional or via -n/--name)")?;
            let resp = client
                .create_key(
                    &name,
                    role.as_deref(),
                    secret.as_deref(),
                    rate_limit,
                    expires_at,
                )
                .await?;

            render_output(format, &resp, |_| {
                println!("API Key '{}' created successfully!\n", name);
                if let Some(data) = resp.get("data") {
                    if let Some(token) = data.get("token").and_then(|t| t.as_str()) {
                        println!("TOKEN:  {}", token);
                    }
                    if let Some(sec) = data.get("secret").and_then(|s| s.as_str()) {
                        println!("SECRET: {}", sec);
                    }
                    println!("\nKeep this token secure; the secret is hashed with BLAKE3 and cannot be recovered.");
                }
            })?;
        }

        KeyCommands::List => {
            let resp = client.list_keys().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                if let Some(keys) = resp
                    .get("data")
                    .and_then(|d| d.get("keys"))
                    .and_then(|k| k.as_array())
                {
                    for k in keys {
                        println!("{}", serde_json::to_string(k)?);
                    }
                } else {
                    println!("{}", serde_json::to_string(&resp)?);
                }
            } else {
                println!(
                    "{:<24} {:<20} {:<12} {:<20}",
                    "KEY NAME", "ROLE", "RATE LIMIT", "CREATED AT"
                );
                println!("{:-<80}", "");
                if let Some(keys) = resp
                    .get("data")
                    .and_then(|d| d.get("keys"))
                    .and_then(|k| k.as_array())
                {
                    for k in keys {
                        let name = k.get("name").and_then(|n| n.as_str()).unwrap_or("-");
                        let role = k
                            .get("role_name")
                            .and_then(|r| r.as_str())
                            .unwrap_or("none");
                        let rl = k.get("rate_limit").and_then(|r| r.as_i64()).unwrap_or(0);
                        let created = k.get("created_at").and_then(|c| c.as_i64()).unwrap_or(0);
                        println!("{:<24} {:<20} {:<12} {:<20}", name, role, rl, created);
                    }
                }
            }
        }

        KeyCommands::Rotate { name, name_flag } => {
            let name = name
                .or(name_flag)
                .ok_or("API key name is required (positional or via -n/--name)")?;
            let resp = client.rotate_key(&name).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("API Key '{}' rotated successfully!\n", name);
                if let Some(data) = resp.get("data") {
                    if let Some(token) = data.get("token").and_then(|t| t.as_str()) {
                        println!("NEW TOKEN:  {}", token);
                    }
                    if let Some(sec) = data.get("secret").and_then(|s| s.as_str()) {
                        println!("NEW SECRET: {}", sec);
                    }
                    println!("\nUpdate your client applications immediately; the previous secret is revoked.");
                }
            }
        }

        KeyCommands::Update {
            name,
            name_flag,
            role,
            rate_limit,
            expires_at,
        } => {
            let name = name
                .or(name_flag)
                .ok_or("API key name is required (positional or via -n/--name)")?;
            let resp = client
                .update_key(&name, role.as_deref(), rate_limit, expires_at)
                .await?;
            render_output(format, &resp, |_| {
                println!("API Key '{}' updated successfully.", name);
            })?;
        }

        KeyCommands::Remove { name, name_flag } => {
            let name = name
                .or(name_flag)
                .ok_or("API key name is required (positional or via -n/--name)")?;
            let resp = client.delete_key(&name).await?;
            render_output(format, &resp, |_| {
                println!("API Key '{}' deleted successfully.", name);
            })?;
        }
    }
    Ok(())
}
