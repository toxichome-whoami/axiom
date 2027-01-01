/*
 * CLI entry point, argument normalization, and module wiring.
 * Owned by: crates/cli
 */

pub mod args;
pub mod dispatch;
pub mod output;

pub use output::*;

use clap::Parser;
use serde_json::json;
use std::io::IsTerminal;

use crate::cli::args::Cli;

/// Dispatches CLI commands provided via command-line arguments.
/// CONTRACT:
///  - Returns `Ok(false)` if the server daemon should start.
///  - Returns `Ok(true)` if a CLI command was executed and the process should terminate.
///  - Returns `Err` on unrecoverable command or network failure.
///  - Side effects: Modifies console output; may modify metadata store or make HTTP requests.
pub async fn run() -> Result<bool, Box<dyn std::error::Error>> {
    reset_windows_console_mode();
    let args: Vec<String> = std::env::args().collect();
    // Fast-path: In interactive terminals, bare invocation displays the quickstart guide.
    // In headless/piped environments (e.g. Docker container entrypoints), launch the server daemon.
    if args.len() <= 1 {
        if std::io::stdout().is_terminal() {
            print_quickstart_guide();
            return Ok(true);
        } else {
            return Ok(false);
        }
    }

    // Intercept version flag handled upstream
    if args.iter().any(|arg| arg == "--version" || arg == "-v") {
        return Ok(false);
    }

    // Intelligent argument normalization:
    // Re-orders arguments so that -h or --help placed at any position or nesting depth
    // correctly routes to the most specific subcommand's help menu.
    let normalized_args = normalize_cli_args(&args);

    let cli = Cli::parse_from(&normalized_args);
    let format = if cli.jsonl {
        OutputFormat::Jsonl
    } else if cli.json {
        OutputFormat::Json
    } else {
        OutputFormat::Table
    };

    if cli.brief {
        let brief_data = json!({
            "name": "axiom",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Axiom API Gateway & Data Access Platform CLI",
            "capabilities": [
                "server",
                "setup",
                "user",
                "key",
                "role",
                "db",
                "blob",
                "cluster",
                "mcp",
                "cache",
                "audit",
                "health",
                "metrics",
                "doctor",
                "config",
                "completions"
            ],
            "docs": "https://github.com/Toxichome/axiom"
        });
        if format == OutputFormat::Json {
            println!("{}", serde_json::to_string_pretty(&brief_data)?);
        } else if format == OutputFormat::Jsonl {
            println!("{}", serde_json::to_string(&brief_data)?);
        } else {
            println!(
                "Axiom CLI v{} — High-Performance API Gateway & Data Platform",
                env!("CARGO_PKG_VERSION")
            );
            println!("Unified data federation, distributed blob storage, cluster mesh, and Model Context Protocol (MCP) server.");
            println!("Run 'axiom --help' for full subcommand documentation or 'axiom completions <shell>' for autocompletion.");
        }
        return Ok(true);
    }

    let dispatch_result = dispatch::dispatch(cli, format).await;

    match dispatch_result {
        Ok(should_run) => Ok(should_run),
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

/// Intelligently normalizes CLI arguments so that -h or --help placed at any position
/// or nesting depth correctly routes to the most specific subcommand's help menu.
/// For example:
///   `axiom -h db add`         -> `axiom db add --help`
///   `axiom db -h add`         -> `axiom db add --help`
///   `axiom blob ns -h create` -> `axiom blob ns create --help`
///   `axiom -U http://.. -h db`-> `axiom db --help -U http://..`
pub fn normalize_cli_args(args: &[String]) -> Vec<String> {
    if args.len() <= 1 {
        return args.to_vec();
    }

    let has_help = args.iter().any(|a| a == "-h" || a == "--help");
    if !has_help {
        return args.to_vec();
    }

    let program = args[0].clone();
    let rest = &args[1..];

    let mut subcommands = Vec::new();
    let mut flags = Vec::new();
    let mut i = 0;

    while i < rest.len() {
        let arg = &rest[i];
        if arg == "-h" || arg == "--help" {
            i += 1;
            continue;
        }

        // Check if this is a flag with an argument value: -U, --url, --api-key, --token
        if arg == "-U" || arg == "--url" || arg == "--api-key" || arg == "--token" {
            flags.push(arg.clone());
            if i + 1 < rest.len() {
                flags.push(rest[i + 1].clone());
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        if arg.starts_with("--url=") || arg.starts_with("--api-key=") || arg.starts_with("--token=")
        {
            flags.push(arg.clone());
            i += 1;
            continue;
        }

        if arg.starts_with('-') {
            flags.push(arg.clone());
            i += 1;
            continue;
        }

        // Positional word (subcommand path segment)
        subcommands.push(arg.clone());
        i += 1;
    }

    let mut normalized = vec![program];
    normalized.extend(subcommands);
    normalized.push("--help".to_string());
    normalized.extend(flags);
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::config::toml_to_env_string;

    #[test]
    fn test_toml_to_env_string_basic() {
        let toml_sample = r#"
[server]
host = "0.0.0.0"
port = 4500
allowed_ips = ["127.0.0.1", "10.0.0.1"]

[rate_limit]
enabled = true
window = 60
"#;
        let env_str = toml_to_env_string(toml_sample).expect("Should convert to env string");
        assert!(env_str.contains("SERVER__HOST=0.0.0.0"));
        assert!(env_str.contains("SERVER__PORT=4500"));
        assert!(env_str.contains("SERVER__ALLOWED_IPS=[\"127.0.0.1\",\"10.0.0.1\"]"));
        assert!(env_str.contains("RATE_LIMIT__ENABLED=true"));
        assert!(env_str.contains("RATE_LIMIT__WINDOW=60"));
    }

    #[test]
    fn test_toml_to_env_string_quoted_strings() {
        let toml_sample = r#"
[server]
description = "Axiom Gateway = Prod #1"
"#;
        let env_str = toml_to_env_string(toml_sample).expect("Should convert to env string");
        assert!(env_str.contains("SERVER__DESCRIPTION=\"Axiom Gateway = Prod #1\""));
    }

    #[test]
    fn test_format_output_json_jsonl_table() {
        let payload = serde_json::json!({
            "status": "ok",
            "count": 42
        });

        // Test Json formatting
        let json_out = format_output(OutputFormat::Json, &payload)
            .expect("should format json")
            .expect("should be Some");
        assert!(json_out.contains("\"status\": \"ok\""));
        assert!(json_out.contains('\n'));

        // Test Jsonl formatting
        let jsonl_out = format_output(OutputFormat::Jsonl, &payload)
            .expect("should format jsonl")
            .expect("should be Some");
        assert!(jsonl_out.contains("\"status\":\"ok\""));
        assert!(!jsonl_out.contains('\n'));

        // Test Table formatting
        let table_out =
            format_output(OutputFormat::Table, &payload).expect("should handle table format");
        assert!(table_out.is_none());

        // Test render_output with closure execution
        let mut executed = false;
        render_output(OutputFormat::Table, &payload, |_| {
            executed = true;
        })
        .expect("render_output table should succeed");
        assert!(executed);
    }

    #[test]
    fn test_normalize_cli_args_nested_subcommands() {
        // Test no help flag
        let args = vec!["axiom".to_string(), "db".to_string(), "list".to_string()];
        assert_eq!(normalize_cli_args(&args), args);

        // Test root help
        let args_root_help = vec!["axiom".to_string(), "-h".to_string()];
        assert_eq!(
            normalize_cli_args(&args_root_help),
            vec!["axiom".to_string(), "--help".to_string()]
        );

        // Test -h before subcommands
        let args_before = vec![
            "axiom".to_string(),
            "-h".to_string(),
            "db".to_string(),
            "add".to_string(),
        ];
        assert_eq!(
            normalize_cli_args(&args_before),
            vec![
                "axiom".to_string(),
                "db".to_string(),
                "add".to_string(),
                "--help".to_string()
            ]
        );

        // Test -h in the middle of subcommands
        let args_mid = vec![
            "axiom".to_string(),
            "blob".to_string(),
            "ns".to_string(),
            "-h".to_string(),
            "create".to_string(),
        ];
        assert_eq!(
            normalize_cli_args(&args_mid),
            vec![
                "axiom".to_string(),
                "blob".to_string(),
                "ns".to_string(),
                "create".to_string(),
                "--help".to_string()
            ]
        );

        // Test -h with options like -U
        let args_with_opt = vec![
            "axiom".to_string(),
            "-U".to_string(),
            "http://127.0.0.1:4500".to_string(),
            "-h".to_string(),
            "db".to_string(),
        ];
        assert_eq!(
            normalize_cli_args(&args_with_opt),
            vec![
                "axiom".to_string(),
                "db".to_string(),
                "--help".to_string(),
                "-U".to_string(),
                "http://127.0.0.1:4500".to_string(),
            ]
        );
    }
}
