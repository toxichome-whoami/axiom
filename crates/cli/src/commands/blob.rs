/*
 * Native blob storage command handlers.
 * Owned by: crates/cli
 */

use crate::cli::args::{BlobCommands, BlobNsCommands};
use crate::cli::output::OutputFormat;
use crate::client::AdminClient;

// ─── Table Formatting Helpers ──────────────────────────────────────────────

fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

// ─── Blob Command Handlers ─────────────────────────────────────────────────

pub(crate) async fn handle_blob_command(
    client: AdminClient,
    command: BlobCommands,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        BlobCommands::Stats => {
            let resp = client.get_blob_stats().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let data = resp.get("data").cloned().unwrap_or(resp);
                println!("Axiom Native Blob Storage Telemetry");
                println!("{:-<45}", "");
                println!("{:<28} {:<15}", "METRIC", "VALUE");
                println!("{:-<45}", "");
                let total_blobs = data
                    .get("total_blobs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let namespaces_count = data
                    .get("namespaces_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let total_bytes = data
                    .get("total_bytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let inline_blobs = data
                    .get("inline_blobs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let external_blobs = data
                    .get("external_blobs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                println!("{:<28} {:<15}", "Total Stored Blobs", total_blobs);
                println!("{:<28} {:<15}", "Active Namespaces", namespaces_count);
                println!(
                    "{:<28} {} ({} B)",
                    "Total Storage Size",
                    format_bytes(total_bytes),
                    total_bytes
                );
                println!("{:<28} {:<15}", "Inline Blobs (<64KB)", inline_blobs);
                println!("{:<28} {:<15}", "External Chunk Blobs", external_blobs);
            }
        }

        BlobCommands::Scrub => {
            let resp = client.scrub_blobs().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let data = resp.get("data").cloned().unwrap_or(resp);
                let verified = data
                    .get("verified_blobs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let corrupted = data
                    .get("corrupted_blobs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                println!("Axiom Storage Integrity Scrub Audit");
                println!("{:-<40}", "");
                println!("Verified Blobs (BLAKE3 OK): {}", verified);
                println!("Corrupted Blobs Detected:   {}", corrupted);
                if corrupted == 0 {
                    println!("\nAll stored objects passed cryptographic integrity verification.");
                } else {
                    println!("\nWARNING: {} corrupted object(s) detected!", corrupted);
                }
            }
        }

        BlobCommands::Sweep => {
            let resp = client.sweep_blobs().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let data = resp.get("data").cloned().unwrap_or(resp);
                let swept = data
                    .get("swept_objects")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                println!("TTL Expiration Sweep Complete.");
                println!("Purged expired objects: {}", swept);
            }
        }

        BlobCommands::Ns { command } => match command {
            BlobNsCommands::List => {
                let resp = client.list_blob_namespaces().await?;
                if format == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else if format == OutputFormat::Jsonl {
                    if let Some(list) = resp.get("data").and_then(|d| d.as_array()) {
                        for item in list {
                            println!("{}", serde_json::to_string(item)?);
                        }
                    } else {
                        println!("{}", serde_json::to_string(&resp)?);
                    }
                } else {
                    println!(
                        "{:<22} {:<12} {:<10} {:<18} {:<16}",
                        "NAMESPACE", "VISIBILITY", "OBJECTS", "TOTAL SIZE", "QUOTA"
                    );
                    println!("{:-<80}", "");
                    if let Some(list) = resp.get("data").and_then(|d| d.as_array()) {
                        for ns in list {
                            let name = ns.get("name").and_then(|n| n.as_str()).unwrap_or("-");
                            let is_pub = ns
                                .get("is_public")
                                .and_then(|p| p.as_bool())
                                .unwrap_or(false);
                            let vis = if is_pub { "public" } else { "private" };
                            let objects =
                                ns.get("object_count").and_then(|c| c.as_u64()).unwrap_or(0);
                            let bytes = ns.get("total_bytes").and_then(|b| b.as_u64()).unwrap_or(0);
                            let quota_str =
                                if let Some(q) = ns.get("max_bytes").and_then(|m| m.as_u64()) {
                                    format_bytes(q)
                                } else {
                                    "unlimited".to_string()
                                };
                            println!(
                                "{:<22} {:<12} {:<10} {:<18} {:<16}",
                                name,
                                vis,
                                objects,
                                format_bytes(bytes),
                                quota_str
                            );
                        }
                    }
                }
            }
            BlobNsCommands::Get { name, name_flag } => {
                let name = name
                    .or(name_flag)
                    .ok_or("Namespace name is required (--name, -n, or positional)")?;
                let resp = client.get_blob_namespace(&name).await?;
                if format == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else if format == OutputFormat::Jsonl {
                    println!("{}", serde_json::to_string(&resp)?);
                } else {
                    let data = resp.get("data").cloned().unwrap_or(resp);
                    let ns_name = data.get("name").and_then(|n| n.as_str()).unwrap_or(&name);
                    let is_pub = data
                        .get("is_public")
                        .and_then(|p| p.as_bool())
                        .unwrap_or(false);
                    let vis = if is_pub { "public" } else { "private" };
                    let objects = data
                        .get("object_count")
                        .and_then(|c| c.as_u64())
                        .unwrap_or(0);
                    let bytes = data
                        .get("total_bytes")
                        .and_then(|b| b.as_u64())
                        .unwrap_or(0);
                    let quota_str = if let Some(q) = data.get("max_bytes").and_then(|m| m.as_u64())
                    {
                        format_bytes(q)
                    } else {
                        "unlimited".to_string()
                    };
                    let created = data.get("created_at").and_then(|c| c.as_i64()).unwrap_or(0);

                    println!("Storage Namespace: {}", ns_name);
                    println!("{:-<45}", "");
                    println!("{:<20} {}", "Visibility:", vis);
                    println!("{:<20} {}", "Object Count:", objects);
                    println!(
                        "{:<20} {} ({} bytes)",
                        "Total Size:",
                        format_bytes(bytes),
                        bytes
                    );
                    println!("{:<20} {}", "Storage Quota:", quota_str);
                    println!("{:<20} {}", "Created At (UNIX):", created);
                }
            }
            BlobNsCommands::Usage { name, name_flag } => {
                let name = name
                    .or(name_flag)
                    .ok_or("Namespace name is required (--name, -n, or positional)")?;
                let resp = client.get_blob_namespace_usage(&name).await?;
                if format == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else if format == OutputFormat::Jsonl {
                    println!("{}", serde_json::to_string(&resp)?);
                } else {
                    let data = resp.get("data").cloned().unwrap_or(resp);
                    let ns_name = data
                        .get("namespace")
                        .and_then(|n| n.as_str())
                        .unwrap_or(&name);
                    let is_pub = data
                        .get("is_public")
                        .and_then(|p| p.as_bool())
                        .unwrap_or(false);
                    let vis = if is_pub { "public" } else { "private" };
                    let objects = data
                        .get("object_count")
                        .and_then(|c| c.as_u64())
                        .unwrap_or(0);
                    let used_bytes = data.get("used_bytes").and_then(|b| b.as_u64()).unwrap_or(0);
                    let max_str = if let Some(m) = data.get("max_bytes").and_then(|q| q.as_u64()) {
                        format_bytes(m)
                    } else {
                        "unlimited".to_string()
                    };
                    let rem_str =
                        if let Some(r) = data.get("remaining_bytes").and_then(|q| q.as_u64()) {
                            format_bytes(r)
                        } else {
                            "unlimited".to_string()
                        };
                    let pct_str =
                        if let Some(p) = data.get("percent_used").and_then(|pct| pct.as_f64()) {
                            format!("{:.2}%", p)
                        } else {
                            "N/A".to_string()
                        };
                    let exceeded = data
                        .get("is_quota_exceeded")
                        .and_then(|e| e.as_bool())
                        .unwrap_or(false);

                    println!("Namespace Storage Usage & Quota Headroom: {}", ns_name);
                    println!("{:-<50}", "");
                    println!("{:<22} {}", "Visibility:", vis);
                    println!("{:<22} {}", "Stored Objects:", objects);
                    println!(
                        "{:<22} {} ({} bytes)",
                        "Used Storage:",
                        format_bytes(used_bytes),
                        used_bytes
                    );
                    println!("{:<22} {}", "Quota Limit:", max_str);
                    println!("{:<22} {}", "Remaining Headroom:", rem_str);
                    println!("{:<22} {}", "Quota Utilization:", pct_str);
                    println!(
                        "{:<22} {}",
                        "Quota Status:",
                        if exceeded { "EXCEEDED" } else { "HEALTHY" }
                    );
                }
            }
            BlobNsCommands::Create {
                name,
                name_flag,
                max_bytes,
                public,
            } => {
                let name = name
                    .or(name_flag)
                    .ok_or("Namespace name is required (--name, -n, or positional)")?;
                let resp = client
                    .create_blob_namespace(&name, max_bytes, Some(public))
                    .await?;
                if format == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else if format == OutputFormat::Jsonl {
                    println!("{}", serde_json::to_string(&resp)?);
                } else {
                    let vis_desc = if public { "public" } else { "private" };
                    println!(
                        "Namespace '{}' created successfully (visibility: {}).",
                        name, vis_desc
                    );
                }
            }
            BlobNsCommands::Update {
                name,
                name_flag,
                new_name,
                max_bytes,
                public,
            } => {
                let name = name
                    .or(name_flag)
                    .ok_or("Namespace name is required (--name, -n, or positional)")?;
                let resp = client
                    .update_blob_namespace(&name, new_name.as_deref(), max_bytes, public)
                    .await?;
                if format == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else if format == OutputFormat::Jsonl {
                    println!("{}", serde_json::to_string(&resp)?);
                } else {
                    println!("Namespace '{}' updated successfully.", name);
                }
            }
            BlobNsCommands::Delete { name, name_flag } => {
                let name = name
                    .or(name_flag)
                    .ok_or("Namespace name is required (--name, -n, or positional)")?;
                let resp = client.delete_blob_namespace(&name).await?;
                if format == OutputFormat::Json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else if format == OutputFormat::Jsonl {
                    println!("{}", serde_json::to_string(&resp)?);
                } else {
                    let count = resp
                        .get("data")
                        .and_then(|d| d.get("deleted_objects"))
                        .and_then(|c| c.as_u64())
                        .unwrap_or(0);
                    println!(
                        "Namespace '{}' deleted successfully ({} objects removed).",
                        name, count
                    );
                }
            }
        },

        BlobCommands::Verify {
            namespace,
            namespace_flag,
            object_key,
            key_flag,
        } => {
            let namespace = namespace
                .or(namespace_flag)
                .ok_or("Storage namespace is required (--ns, -n, or positional)")?;
            let object_key = object_key
                .or(key_flag)
                .ok_or("Object key is required (--key, -k, or positional)")?;
            let resp = client.verify_blob(&namespace, &object_key).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let valid = resp
                    .get("data")
                    .and_then(|d| d.get("valid"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if valid {
                    println!("Cryptographic Integrity: VALID (BLAKE3 hash matches disk chunks)");
                } else {
                    println!("Cryptographic Integrity: CORRUPTED (BLAKE3 hash mismatch)");
                }
            }
        }
    }
    Ok(())
}
