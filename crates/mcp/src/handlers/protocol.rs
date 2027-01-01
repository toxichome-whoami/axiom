/*
 * MCP protocol discovery and initialize response handlers.
 * Owned by: crates/mcp
 */

use super::*;

// â”€â”€â”€ Protocol Discovery Handlers â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

static STATIC_INITIALIZE_RESULT: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    let result = McpInitializeResult {
        protocol_version: "2024-11-05".to_string(),
        capabilities: McpCapabilities {
            tools: McpToolsCapability {
                list_changed: false,
            },
            resources: McpResourcesCapability {
                subscribe: false,
                list_changed: false,
            },
        },
        server_info: McpServerInfo {
            name: "axiom".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
    };
    serde_json::to_value(result).unwrap_or_default()
});

pub(crate) fn handle_initialize(id: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse::success(id, STATIC_INITIALIZE_RESULT.clone())
}
