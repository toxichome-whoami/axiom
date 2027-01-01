/*
 * RBAC role management command handlers.
 * Owned by: crates/cli
 */

use serde_json::{json, Value};

use crate::cli::args::RoleCommands;
use crate::cli::output::OutputFormat;
use crate::client::AdminClient;

// ─── Role Command Handlers ─────────────────────────────────────────────────

pub(crate) async fn handle_role_command(
    client: AdminClient,
    command: RoleCommands,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        RoleCommands::Create {
            name,
            name_flag,
            description,
            permissions,
        } => {
            let name = name
                .or(name_flag)
                .ok_or("Role name is required (positional or via -n/--name)")?;
            let perms_val: Value = match permissions {
                Some(p_str) => serde_json::from_str(&p_str)
                    .map_err(|e| format!("Invalid JSON permissions array: {}", e))?,
                None => json!([]),
            };

            let resp = client
                .create_role(&name, description.as_deref(), perms_val)
                .await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("Role '{}' created successfully.", name);
            }
        }

        RoleCommands::List => {
            let resp = client.list_roles().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                if let Some(roles) = resp
                    .get("data")
                    .and_then(|d| d.get("roles"))
                    .and_then(|r| r.as_array())
                {
                    for r in roles {
                        println!("{}", serde_json::to_string(r)?);
                    }
                } else {
                    println!("{}", serde_json::to_string(&resp)?);
                }
            } else {
                println!(
                    "{:<20} {:<32} {:<12}",
                    "ROLE NAME", "DESCRIPTION", "PERMISSIONS"
                );
                println!("{:-<72}", "");
                if let Some(roles) = resp
                    .get("data")
                    .and_then(|d| d.get("roles"))
                    .and_then(|r| r.as_array())
                {
                    for r in roles {
                        let name = r.get("name").and_then(|n| n.as_str()).unwrap_or("-");
                        let desc = r.get("description").and_then(|d| d.as_str()).unwrap_or("");
                        let perm_count = r
                            .get("permissions")
                            .and_then(|p| p.as_array())
                            .map(|p| p.len())
                            .unwrap_or(0);
                        println!("{:<20} {:<32} {:<12}", name, desc, perm_count);
                    }
                }
            }
        }

        RoleCommands::Update {
            name,
            name_flag,
            description,
            permissions,
        } => {
            let name = name
                .or(name_flag)
                .ok_or("Role name is required (positional or via -n/--name)")?;
            let perms_val: Option<Value> = match permissions {
                Some(p_str) => Some(
                    serde_json::from_str(&p_str)
                        .map_err(|e| format!("Invalid JSON permissions array: {}", e))?,
                ),
                None => None,
            };

            let resp = client
                .update_role(&name, description.as_deref(), perms_val)
                .await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("Role '{}' updated successfully.", name);
            }
        }

        RoleCommands::Remove { name, name_flag } => {
            let name = name
                .or(name_flag)
                .ok_or("Role name is required (positional or via -n/--name)")?;
            let resp = client.delete_role(&name).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("Role '{}' deleted successfully.", name);
            }
        }
    }
    Ok(())
}
