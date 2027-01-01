/*
 * KeyCommands clap subcommand definitions.
 * Owned by: crates/cli
 */

use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum KeyCommands {
    /// Create a new API key
    #[command(alias = "add")]
    Create {
        #[arg(value_name = "NAME", help = "Key name (positional or via -n/--name)")]
        name: Option<String>,
        #[arg(short = 'n', long = "name", value_name = "NAME", help = "Key name")]
        name_flag: Option<String>,
        #[arg(short = 'r', long = "role", help = "Attached role name")]
        role: Option<String>,
        #[arg(
            short = 's',
            long = "secret",
            help = "Custom secret (if omitted, high-entropy secret is generated)"
        )]
        secret: Option<String>,
        #[arg(
            short = 'l',
            long = "limit",
            alias = "rate-limit",
            help = "Rate limit per minute (0 = default)"
        )]
        rate_limit: Option<i64>,
        #[arg(
            short = 'e',
            long = "expires",
            alias = "expires-at",
            help = "Expiration Unix timestamp"
        )]
        expires_at: Option<i64>,
    },
    /// Update an existing API key's role, rate limit, or expiration
    Update {
        #[arg(value_name = "NAME", help = "Key name (positional or via -n/--name)")]
        name: Option<String>,
        #[arg(short = 'n', long = "name", value_name = "NAME", help = "Key name")]
        name_flag: Option<String>,
        #[arg(short = 'r', long = "role", help = "Updated role name")]
        role: Option<String>,
        #[arg(
            short = 'l',
            long = "limit",
            alias = "rate-limit",
            help = "Updated rate limit per minute (0 = unconstrained)"
        )]
        rate_limit: Option<i64>,
        #[arg(
            short = 'e',
            long = "expires",
            alias = "expires-at",
            help = "Updated expiration Unix timestamp"
        )]
        expires_at: Option<i64>,
    },
    /// Rotate the secret for an existing API key
    Rotate {
        #[arg(value_name = "NAME", help = "Key name (positional or via -n/--name)")]
        name: Option<String>,
        #[arg(short = 'n', long = "name", value_name = "NAME", help = "Key name")]
        name_flag: Option<String>,
    },
    /// List all API keys
    #[command(alias = "ls")]
    List,
    /// Delete/remove an API key
    #[command(alias = "delete", alias = "rm", alias = "revoke")]
    Remove {
        #[arg(value_name = "NAME", help = "Key name (positional or via -n/--name)")]
        name: Option<String>,
        #[arg(short = 'n', long = "name", value_name = "NAME", help = "Key name")]
        name_flag: Option<String>,
    },
}
