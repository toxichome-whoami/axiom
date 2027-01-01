/*
 * UserCommands clap subcommand definitions.
 * Owned by: crates/cli
 */

use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum UserCommands {
    /// Show super administrator account details (username, email, creation time)
    #[command(
        alias = "info",
        alias = "get",
        alias = "status",
        alias = "details",
        alias = "ls",
        alias = "list"
    )]
    Show {
        #[arg(short = 'c', long = "config", help = "Path to config file")]
        config: Option<String>,
    },
    /// Update super administrator account credentials (username, email, or password)
    Update {
        #[arg(
            value_name = "NEW_USERNAME",
            help = "New super administrator username (positional or via -u/--username)"
        )]
        new_username: Option<String>,
        #[arg(
            short = 'u',
            long = "username",
            alias = "user",
            help = "New super administrator username"
        )]
        username: Option<String>,
        #[arg(
            short = 'e',
            long = "email",
            help = "New super administrator email address"
        )]
        email: Option<String>,
        #[arg(
            short = 'p',
            long = "password",
            alias = "pass",
            help = "New super administrator password (interactive prompt if omitted)"
        )]
        password: Option<String>,
        #[arg(short = 'c', long = "config", help = "Path to config file")]
        config: Option<String>,
    },
}
