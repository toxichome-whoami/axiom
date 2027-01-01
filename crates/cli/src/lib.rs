/*
 * Axiom CLI library — modular command-line parser, subcommands, and Admin API client.
 * Owned by: crates/cli
 * Key deps: clap, rpassword, reqwest, axiom-core, axiom-metadata
 * Invariants: Self-contained CLI suite; easily testable and embeddable into the single binary.
 * Last structural change: Split cli, commands, and client into feature folders.
 */

pub mod cli;
pub mod client;
pub mod commands;

pub use cli::args::{
    cli_styles, BlobCommands, BlobNsCommands, CacheCommands, Cli, ClusterCommands, Commands,
    ConfigCommands, DbCommands, KeyCommands, McpCommands, RoleCommands, ServerArgs, UserCommands,
    ROOT_HELP_TEMPLATE,
};
pub use cli::run;
pub use client::AdminClient;
pub use commands::*;
