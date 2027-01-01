/*
 * Model Context Protocol (MCP) command handlers.
 * Owned by: crates/cli
 */

use serde_json::{json, Value};

use crate::cli::args::McpCommands;
use crate::cli::output::OutputFormat;
use crate::client::AdminClient;

// ─── Model Context Protocol (MCP) Command Handlers ─────────────────────────

pub(crate) async fn handle_mcp_command(
    client: AdminClient,
    command: McpCommands,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        McpCommands::Tools => {
            let resp = client.mcp_list_tools().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                if let Some(tools) = resp
                    .get("result")
                    .and_then(|r| r.get("tools"))
                    .and_then(|t| t.as_array())
                {
                    for tool in tools {
                        println!("{}", serde_json::to_string(tool)?);
                    }
                } else {
                    println!("{}", serde_json::to_string(&resp)?);
                }
            } else {
                println!("{:<24} {:<56}", "TOOL", "DESCRIPTION");
                println!("{:-<80}", "");
                if let Some(tools) = resp
                    .get("result")
                    .and_then(|r| r.get("tools"))
                    .and_then(|t| t.as_array())
                {
                    for tool in tools {
                        let name = tool.get("name").and_then(|n| n.as_str()).unwrap_or("-");
                        let desc = tool
                            .get("description")
                            .and_then(|d| d.as_str())
                            .unwrap_or("-");
                        println!("{:<24} {:<56}", name, desc);
                    }
                } else {
                    println!("No MCP tools discovered or unexpected response format.");
                }
            }
        }

        McpCommands::Call {
            tool,
            tool_flag,
            args,
        } => {
            let tool = tool
                .or(tool_flag)
                .ok_or("Tool name is required (--tool, -t, or positional)")?;
            let args_val = if let Some(a) = args {
                serde_json::from_str::<Value>(&a)
                    .map_err(|e| format!("Invalid JSON arguments for tool '{}': {}", tool, e))?
            } else {
                json!({})
            };
            let resp = client.mcp_call_tool(&tool, Some(args_val)).await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                println!("{}", serde_json::to_string(&resp)?);
            } else if let Some(content) = resp
                .get("result")
                .and_then(|r| r.get("content"))
                .and_then(|c| c.as_array())
            {
                for item in content {
                    if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                        println!("{}", text);
                    } else {
                        println!("{}", serde_json::to_string_pretty(item)?);
                    }
                }
            } else if let Some(err) = resp.get("error") {
                eprintln!("MCP Error: {}", serde_json::to_string_pretty(err)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
        }

        McpCommands::Resources => {
            let resp = client.mcp_list_resources().await?;
            if format == OutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if format == OutputFormat::Jsonl {
                if let Some(resources) = resp
                    .get("result")
                    .and_then(|r| r.get("resources"))
                    .and_then(|res| res.as_array())
                {
                    for item in resources {
                        println!("{}", serde_json::to_string(item)?);
                    }
                } else {
                    println!("{}", serde_json::to_string(&resp)?);
                }
            } else {
                println!("{:<32} {:<24} {:<24}", "URI", "NAME", "MIME TYPE");
                println!("{:-<80}", "");
                if let Some(resources) = resp
                    .get("result")
                    .and_then(|r| r.get("resources"))
                    .and_then(|res| res.as_array())
                {
                    for item in resources {
                        let uri = item.get("uri").and_then(|u| u.as_str()).unwrap_or("-");
                        let name = item.get("name").and_then(|n| n.as_str()).unwrap_or("-");
                        let mime = item.get("mimeType").and_then(|m| m.as_str()).unwrap_or("-");
                        println!("{:<32} {:<24} {:<24}", uri, name, mime);
                    }
                } else {
                    println!("No MCP resources found.");
                }
            }
        }

        McpCommands::Serve { .. } => {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let stdin = tokio::io::stdin();
            let mut reader = BufReader::new(stdin).lines();
            let mut stdout = tokio::io::stdout();

            while let Some(line) = reader.next_line().await? {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let parsed: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let err_resp = json!({
                            "jsonrpc": "2.0",
                            "id": null,
                            "error": {
                                "code": -32700,
                                "message": format!("Parse error: {}", e)
                            }
                        });
                        let mut out = serde_json::to_vec(&err_resp)?;
                        out.push(b'\n');
                        stdout.write_all(&out).await?;
                        stdout.flush().await?;
                        continue;
                    }
                };

                let resp = match client.mcp_dispatch(parsed.clone()).await {
                    Ok(val) => val,
                    Err(err_msg) => {
                        let id = parsed.get("id").cloned().unwrap_or(Value::Null);
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32603,
                                "message": format!("Axiom MCP gateway error: {}", err_msg)
                            }
                        })
                    }
                };

                let mut out = serde_json::to_vec(&resp)?;
                out.push(b'\n');
                stdout.write_all(&out).await?;
                stdout.flush().await?;
            }
        }
    }
    Ok(())
}
