/*
 * CLI subcommand dispatch table routing parsed commands to their handlers.
 * Owned by: crates/cli
 */

use crate::cli::args::{Cli, Commands};
use crate::cli::output::OutputFormat;
use crate::client::AdminClient;
use crate::commands;

pub(crate) async fn dispatch(
    cli: Cli,
    format: OutputFormat,
) -> Result<bool, Box<dyn std::error::Error>> {
    let dispatch_result: Result<bool, Box<dyn std::error::Error>> = match cli.command {
        None | Some(Commands::Server(_)) => Ok(false),

        Some(Commands::Setup) => {
            commands::server::handle_setup_command(&cli.url, format).await?;
            Ok(true)
        }

        Some(Commands::User { command }) => {
            commands::user::handle_user_command(command, format).await?;
            Ok(true)
        }

        Some(Commands::Key { command }) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::key::handle_key_command(client, command, format).await?;
            Ok(true)
        }

        Some(Commands::Role { command }) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::role::handle_role_command(client, command, format).await?;
            Ok(true)
        }

        Some(Commands::Db { command }) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::db::handle_db_command(client, command, format).await?;
            Ok(true)
        }

        Some(Commands::Blob { command }) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::blob::handle_blob_command(client, command, format).await?;
            Ok(true)
        }

        Some(Commands::Cache { command }) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::cache::handle_cache_command(client, command, format).await?;
            Ok(true)
        }

        Some(Commands::Reload) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::reload::handle_reload_command(client, format).await?;
            Ok(true)
        }

        Some(Commands::Health) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::server::handle_health_command(client, &cli.url, format).await?;
            Ok(true)
        }

        Some(Commands::Metrics) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::server::handle_metrics_command(client, format).await?;
            Ok(true)
        }

        Some(Commands::Doctor) => {
            commands::server::run_doctor(&cli.url, format).await?;
            Ok(true)
        }

        Some(Commands::Cluster { command }) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::cluster::handle_cluster_command(client, command, format).await?;
            Ok(true)
        }

        Some(Commands::Config { command }) => {
            commands::config::handle_config_command(command, format).await?;
            Ok(true)
        }

        Some(Commands::Mcp { command }) => {
            let client = AdminClient::new(&cli.url, cli.key);
            commands::mcp::handle_mcp_command(client, command, format).await?;
            Ok(true)
        }

        Some(Commands::Completions { shell }) => {
            let mut cmd = <Cli as clap::CommandFactory>::command();
            clap_complete::generate(shell, &mut cmd, "axiom", &mut std::io::stdout());
            Ok(true)
        }
    };

    dispatch_result
}
