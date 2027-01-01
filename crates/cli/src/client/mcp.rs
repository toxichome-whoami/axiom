/*
 * Model Context Protocol (MCP) client methods.
 * Owned by: crates/cli
 */

use serde_json::{json, Value};

use super::AdminClient;

impl AdminClient {
    /// Dispatches a raw JSON-RPC 2.0 payload to the Axiom MCP server.
    pub async fn mcp_dispatch(&self, payload: Value) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/mcp", Some(payload))
            .await
    }

    /// Lists all tools exposed by the Axiom MCP server.
    pub async fn mcp_list_tools(&self) -> Result<Value, String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        });
        self.mcp_dispatch(payload).await
    }

    /// Calls an Axiom MCP tool with structured JSON arguments.
    pub async fn mcp_call_tool(
        &self,
        name: &str,
        arguments: Option<Value>,
    ) -> Result<Value, String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments.unwrap_or_else(|| json!({}))
            }
        });
        self.mcp_dispatch(payload).await
    }

    /// Lists all context resources exposed by the Axiom MCP server.
    pub async fn mcp_list_resources(&self) -> Result<Value, String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "resources/list",
            "params": {}
        });
        self.mcp_dispatch(payload).await
    }
}
