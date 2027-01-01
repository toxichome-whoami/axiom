/*
 * Cluster mesh management command handlers.
 * Owned by: crates/cli
 */

use crate::cli::args::ClusterCommands;
use crate::cli::output::OutputFormat;
use crate::client::AdminClient;

// ─── Cluster Mesh Command Handlers ──────────────────────────────────────────

pub(crate) async fn handle_cluster_command(
    client: AdminClient,
    command: ClusterCommands,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        ClusterCommands::Status => {
            let resp = client.get_cluster_status().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!("Axiom Cluster Mesh Status");
                println!("{:-<60}", "");
                if let Some(data) = resp.get("data") {
                    let node_id = data.get("node_id").and_then(|v| v.as_str()).unwrap_or("-");
                    let moniker = data.get("moniker").and_then(|v| v.as_str()).unwrap_or("-");
                    let secret = data
                        .get("cluster_secret")
                        .and_then(|v| v.as_str())
                        .unwrap_or("-");
                    let connected = data
                        .get("connected_peers")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let total = data
                        .get("total_peers")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);

                    println!("{:<18}: {}", "Node ID", node_id);
                    println!("{:<18}: {}", "Node Moniker", moniker);
                    println!("{:<18}: {}", "Cluster Secret", secret);
                    println!(
                        "{:<18}: {} connected / {} total",
                        "Peer Mesh", connected, total
                    );
                } else {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                }
            }
        }

        ClusterCommands::Peers => {
            let resp = client.list_cluster_peers().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                if let Some(peers) = resp
                    .get("data")
                    .and_then(|d| d.get("peers"))
                    .and_then(|p| p.as_array())
                {
                    for peer in peers {
                        println!("{}", serde_json::to_string(peer)?);
                    }
                } else {
                    println!("{}", serde_json::to_string(&resp)?);
                }
            } else {
                let peers = resp
                    .get("data")
                    .and_then(|d| d.get("peers"))
                    .and_then(|p| p.as_array());

                match peers {
                    Some(list) if !list.is_empty() => {
                        println!(
                            "{:<38} {:<18} {:<28} {:<12} {:<10} {:<16}",
                            "NODE ID", "MONIKER", "URL", "STATUS", "LATENCY", "LAST SEEN"
                        );
                        println!("{:-<126}", "");
                        for p in list {
                            let node_id = p.get("node_id").and_then(|v| v.as_str()).unwrap_or("-");
                            let moniker = p.get("moniker").and_then(|v| v.as_str()).unwrap_or("-");
                            let url = p.get("url").and_then(|v| v.as_str()).unwrap_or("-");
                            let status = p
                                .get("status")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown");
                            let latency = p
                                .get("latency_ms")
                                .and_then(|v| v.as_i64())
                                .map(|l| format!("{}ms", l))
                                .unwrap_or_else(|| "-".to_string());
                            let last_seen = p
                                .get("last_seen")
                                .and_then(|v| v.as_i64())
                                .map(|ts| {
                                    let now = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .unwrap_or_default()
                                        .as_secs()
                                        as i64;
                                    let diff = (now - ts).max(0);
                                    if diff < 60 {
                                        format!("{}s ago", diff)
                                    } else if diff < 3600 {
                                        format!("{}m ago", diff / 60)
                                    } else {
                                        format!("{}h ago", diff / 3600)
                                    }
                                })
                                .unwrap_or_else(|| "-".to_string());

                            println!(
                                "{:<38} {:<18} {:<28} {:<12} {:<10} {:<16}",
                                node_id, moniker, url, status, latency, last_seen
                            );
                        }
                    }
                    _ => {
                        println!("No cluster peers paired yet. Use 'axiom cluster connect <url> --secret <secret>' to join a node.");
                    }
                }
            }
        }

        ClusterCommands::Connect {
            target_url,
            url_flag,
            secret,
        } => {
            let target_url = target_url
                .or(url_flag)
                .ok_or("Remote peer URL is required (--url, -t, or positional)")?;
            let resp = client.connect_cluster_peer(&target_url, &secret).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!(
                    "Successfully paired and connected with cluster peer at '{}'.",
                    target_url
                );
                if let Some(peer) = resp.get("data") {
                    if let Some(moniker) = peer.get("moniker").and_then(|v| v.as_str()) {
                        println!("  Moniker: {}", moniker);
                    }
                    if let Some(node_id) = peer.get("node_id").and_then(|v| v.as_str()) {
                        println!("  Node ID: {}", node_id);
                    }
                }
            }
        }

        ClusterCommands::Remove { node_id, id_flag } => {
            let node_id = node_id
                .or(id_flag)
                .ok_or("Peer node ID is required (--id, -i, or positional)")?;
            let resp = client.remove_cluster_peer(&node_id).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!(
                    "Peer node '{}' successfully removed from cluster mesh.",
                    node_id
                );
            }
        }

        ClusterCommands::Update {
            node_id,
            id_flag,
            moniker,
            url,
            secret,
        } => {
            let node_id = node_id
                .or(id_flag)
                .ok_or("Peer node ID is required (--id, -i, or positional)")?;
            let resp = client
                .update_cluster_peer(
                    &node_id,
                    moniker.as_deref(),
                    url.as_deref(),
                    secret.as_deref(),
                )
                .await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!(
                    "Configuration for peer node '{}' successfully updated.",
                    node_id
                );
            }
        }

        ClusterCommands::Ping { node_id, id_flag } => {
            let node_id = node_id
                .or(id_flag)
                .ok_or("Peer node ID is required (--id, -i, or positional)")?;
            let resp = client.ping_cluster_peer(&node_id).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                let data = resp.get("data");
                let latency = data
                    .and_then(|d| d.get("latency_ms"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let moniker = data
                    .and_then(|d| d.get("moniker"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&node_id);
                let status = data
                    .and_then(|d| d.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("connected");

                println!(
                    "Peer '{}' ({}) responded in {}ms - Status: {}",
                    moniker, node_id, latency, status
                );
            }
        }

        ClusterCommands::Moniker {
            moniker,
            moniker_flag,
        } => {
            let moniker = moniker
                .or(moniker_flag)
                .ok_or("Cluster moniker is required (--moniker, -m, or positional)")?;
            let resp = client.update_cluster_moniker(&moniker).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else {
                println!(
                    "Local cluster node moniker successfully updated to '{}'.",
                    moniker
                );
            }
        }
    }

    Ok(())
}
