/*
 * DbCommands clap subcommand definitions.
 * Owned by: crates/cli
 */

use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum DbCommands {
    /// Register a new upstream database connection
    #[command(alias = "create")]
    Add {
        #[arg(
            value_name = "ALIAS",
            help = "Database alias (positional or via -a/--alias)"
        )]
        alias: Option<String>,
        #[arg(
            short = 'a',
            long = "alias",
            value_name = "ALIAS",
            help = "Database alias"
        )]
        alias_flag: Option<String>,
        #[arg(
            short = 'c',
            long = "conn",
            alias = "connection-url",
            value_name = "URL",
            help = "Database connection URL (e.g. postgres://..., sqlite://...)"
        )]
        connection_url: String,
        #[arg(
            short = 'e',
            long = "engine",
            alias = "dialect",
            value_name = "ENGINE",
            value_parser = ["postgres", "mysql", "mariadb", "sqlite", "libsql", "mssql", "clickhouse", "snowflake", "oracle"],
            help = "Dialect/engine (e.g. postgres, mysql, sqlite, mssql, clickhouse, snowflake, oracle)"
        )]
        engine: Option<String>,
        #[arg(
            short = 'm',
            long = "min",
            alias = "pool-min",
            help = "Minimum connection pool size"
        )]
        pool_min: Option<i64>,
        #[arg(
            short = 'M',
            long = "max",
            alias = "pool-max",
            help = "Maximum connection pool size"
        )]
        pool_max: Option<i64>,
    },
    /// Update an existing upstream database connection configuration
    Update {
        #[arg(
            value_name = "ALIAS",
            help = "Database alias to update (positional or via -a/--alias)"
        )]
        alias: Option<String>,
        #[arg(
            short = 'a',
            long = "alias",
            value_name = "ALIAS",
            help = "Database alias to update"
        )]
        alias_flag: Option<String>,
        #[arg(
            short = 'n',
            long = "new-alias",
            alias = "rename",
            value_name = "NEW_ALIAS",
            help = "Rename database alias"
        )]
        new_alias: Option<String>,
        #[arg(
            short = 'c',
            long = "conn",
            alias = "connection-url",
            value_name = "URL",
            help = "Updated database connection URL"
        )]
        connection_url: Option<String>,
        #[arg(
            short = 'e',
            long = "engine",
            alias = "dialect",
            value_name = "ENGINE",
            value_parser = ["postgres", "mysql", "mariadb", "sqlite", "libsql", "mssql", "clickhouse", "snowflake", "oracle"],
            help = "Updated dialect/engine"
        )]
        engine: Option<String>,
        #[arg(
            short = 'm',
            long = "min",
            alias = "pool-min",
            help = "Updated minimum connection pool size"
        )]
        pool_min: Option<i64>,
        #[arg(
            short = 'M',
            long = "max",
            alias = "pool-max",
            help = "Updated maximum connection pool size"
        )]
        pool_max: Option<i64>,
    },
    /// Test connection to an upstream database
    Test {
        #[arg(
            value_name = "ALIAS",
            help = "Database alias (positional or via -a/--alias)"
        )]
        alias: Option<String>,
        #[arg(
            short = 'a',
            long = "alias",
            value_name = "ALIAS",
            help = "Database alias"
        )]
        alias_flag: Option<String>,
    },
    /// Test connection to a raw database URL before registering
    TestUrl {
        #[arg(
            value_name = "URL",
            help = "Database connection URL to probe (positional or via -c/--conn)"
        )]
        url: Option<String>,
        #[arg(
            short = 'c',
            long = "conn",
            alias = "connection-url",
            value_name = "URL",
            help = "Database connection URL to probe"
        )]
        url_flag: Option<String>,
        #[arg(
            short = 'a',
            long = "alias",
            value_name = "ALIAS",
            help = "Optional existing alias to exclude from duplicate checks"
        )]
        alias: Option<String>,
    },
    /// List all registered database connections
    #[command(alias = "ls")]
    List,
    /// Remove an upstream database connection
    #[command(alias = "delete", alias = "rm")]
    Remove {
        #[arg(
            value_name = "ALIAS",
            help = "Database alias (positional or via -a/--alias)"
        )]
        alias: Option<String>,
        #[arg(
            short = 'a',
            long = "alias",
            value_name = "ALIAS",
            help = "Database alias"
        )]
        alias_flag: Option<String>,
    },
}
