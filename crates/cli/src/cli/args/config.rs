/*
 * ConfigCommands clap subcommand definitions.
 * Owned by: crates/cli
 */

use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum ConfigCommands {
    /// Initialize a new default config.toml file
    Init {
        #[arg(
            short,
            long,
            help = "Output path for the config file",
            default_value = "config.toml"
        )]
        path: String,

        #[arg(short, long, help = "Force overwrite if file already exists")]
        force: bool,

        #[arg(long, help = "Also generate a matching .env file")]
        to_env: bool,
    },

    /// Convert a config.toml file into an environment variable .env file
    ToEnv {
        #[arg(
            short,
            long,
            help = "Path to input TOML file",
            default_value = "config.toml"
        )]
        input: String,

        #[arg(short, long, help = "Path to output .env file", default_value = ".env")]
        output: String,

        #[arg(short, long, help = "Force overwrite if output file already exists")]
        force: bool,
    },

    /// Validate and display active configuration values
    Show {
        #[arg(
            short,
            long,
            help = "Path to config file",
            default_value = "config.toml"
        )]
        config: String,
    },
}
