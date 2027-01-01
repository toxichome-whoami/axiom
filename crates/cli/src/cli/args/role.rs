/*
 * RoleCommands clap subcommand definitions.
 * Owned by: crates/cli
 */

use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum RoleCommands {
    /// Create a new RBAC role with permissions JSON
    #[command(alias = "add")]
    Create {
        #[arg(value_name = "NAME", help = "Role name (positional or via -n/--name)")]
        name: Option<String>,
        #[arg(short = 'n', long = "name", value_name = "NAME", help = "Role name")]
        name_flag: Option<String>,
        #[arg(
            short = 'd',
            long = "description",
            alias = "desc",
            help = "Role description"
        )]
        description: Option<String>,
        #[arg(
            short = 'p',
            long = "permissions",
            alias = "perms",
            help = r#"Permissions JSON array, e.g. '[{"database":"*","table_name":"*","operations":["SELECT"]}]'"#
        )]
        permissions: Option<String>,
    },
    /// Update an existing RBAC role description or permissions
    Update {
        #[arg(value_name = "NAME", help = "Role name (positional or via -n/--name)")]
        name: Option<String>,
        #[arg(short = 'n', long = "name", value_name = "NAME", help = "Role name")]
        name_flag: Option<String>,
        #[arg(
            short = 'd',
            long = "description",
            alias = "desc",
            help = "Role description"
        )]
        description: Option<String>,
        #[arg(
            short = 'p',
            long = "permissions",
            alias = "perms",
            help = r#"Permissions JSON array, e.g. '[{"database":"*","table_name":"*","operations":["SELECT"]}]'"#
        )]
        permissions: Option<String>,
    },
    /// List all RBAC roles and their permissions
    #[command(alias = "ls")]
    List,
    /// Delete/remove an RBAC role
    #[command(alias = "delete", alias = "rm")]
    Remove {
        #[arg(value_name = "NAME", help = "Role name (positional or via -n/--name)")]
        name: Option<String>,
        #[arg(short = 'n', long = "name", value_name = "NAME", help = "Role name")]
        name_flag: Option<String>,
    },
}
