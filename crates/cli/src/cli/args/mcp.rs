/*
 * McpCommands clap subcommand definitions.
 * Owned by: crates/cli
 */

use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum McpCommands {
    /// List all tools exposed by the Axiom MCP server
    Tools,
    /// Call an Axiom MCP tool with JSON arguments
    Call {
        #[arg(value_name = "TOOL", help = "Tool name (positional or via -t/--tool)")]
        tool: Option<String>,
        #[arg(
            short = 't',
            long = "tool",
            value_name = "TOOL",
            help = "Tool name (e.g. db_query, blob_list, db_schema)"
        )]
        tool_flag: Option<String>,
        #[arg(
            short = 'a',
            long = "args",
            help = r#"Arguments JSON object string, e.g. '{"database":"main","query":"SELECT 1"}'"#
        )]
        args: Option<String>,
    },
    /// List all resources exposed by the Axiom MCP server
    Resources,
    /// Run the stdio MCP bridge server for Claude Desktop, Cursor, or agent runtimes
    Serve {
        #[arg(
            short = 's',
            long = "stdio",
            help = "Run in stdio mode (default)",
            default_value = "true"
        )]
        stdio: bool,
    },
}
