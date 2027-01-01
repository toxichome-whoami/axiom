/*
 * Server command arguments.
 * Owned by: crates/cli
 */

use clap::Args;

#[derive(Args, Debug, Default, Clone)]
pub struct ServerArgs {
    #[arg(value_name = "ACTION", help = "Optional server action (e.g. 'run')")]
    pub action: Option<String>,

    #[arg(
        short,
        long,
        help = "Path to config file",
        default_value = "config.toml"
    )]
    pub config: String,
}
