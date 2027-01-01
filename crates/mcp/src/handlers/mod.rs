/*
 * Model Context Protocol (MCP) JSON-RPC 2.0 handler and tool execution pipeline.
 * Owned by: crates/mcp
 * Key deps: axum, serde_json, base64, axiom_db::http::handlers, axiom_blob, axiom_policy::PolicyEngine, axiom_db::pool
 * Invariants: Every tool call checks PolicyEngine RBAC; JSON-RPC errors follow the 2024-11-05 spec; blob read guardrails prevent context buffer exhaustion.
 * Last structural change: Integrated Native Blob Storage tools and context resources into the MCP engine.
 */

use axum::extract::Extension;
use axum::Json;
use base64::prelude::*;
use serde_json::{json, Value};
use std::collections::HashMap;

use axiom_db::http::filter_builder;
use axiom_db::http::handlers::{get_db_config, QueryExecutionPipeline};
use crate::schema::{
    JsonRpcRequest, JsonRpcResponse, McpCapabilities, McpInitializeResult, McpResource,
    McpResourcesCapability, McpServerInfo, McpTool, McpToolsCapability,
};
use axiom_core::AuthContext;
use axiom_core::AxiomError;
use axiom_db::DatabasePoolManager;
use axiom_policy::PolicyEngine;

// â”€â”€â”€ JSON-RPC Entrypoint Dispatcher â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
// Parses inbound JSON-RPC 2.0 requests, dispatches methods, and formats envelopes.

/// Dispatches JSON-RPC 2.0 requests for the Model Context Protocol endpoint.
/// CONTRACT:
///  - Precondition: Caller authenticated via `auth_middleware` (AuthContext in extensions).
///  - Precondition: `payload` contains valid JSON matching `JsonRpcRequest`.
///  - Returns `Ok(Json<Value>)` containing standard JSON-RPC 2.0 response.
///  - Side effects: May execute database reads/writes depending on tool called.
///  - Idempotent: Depends on dispatched method (discovery is idempotent; mutation is not).
pub async fn handle_mcp(
    Extension(auth): Extension<AuthContext>,
    body: axum::body::Bytes,
) -> Result<Json<JsonRpcResponse>, AxiomError> {
    let req: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return Ok(Json(JsonRpcResponse::error(
                None,
                -32600,
                format!("Invalid Request: {}", e),
                None,
            )));
        }
    };

    let id = req.id.clone();

    let response = match req.method.as_str() {
        "initialize" => handle_initialize(id),
        "ping" => JsonRpcResponse::success(id, json!({})),
        "tools/list" => handle_tools_list(id, &auth),
        "tools/call" => handle_tools_call(id, req.params, &auth).await,
        "resources/list" => handle_resources_list(id, &auth).await,
        "resources/read" => handle_resources_read(id, req.params, &auth).await,
        "resources/templates/list" => {
            JsonRpcResponse::success(id, json!({ "resourceTemplates": [] }))
        }
        "prompts/list" => JsonRpcResponse::success(id, json!({ "prompts": [] })),
        "logging/setLevel" => JsonRpcResponse::success(id, json!({})),
        "completion/complete" => {
            JsonRpcResponse::success(id, json!({ "completion": { "values": [] } }))
        }
        m if m.starts_with("notifications/") => JsonRpcResponse::success(id, json!({})),
        _ => JsonRpcResponse::error(
            id,
            -32601,
            format!("Method '{}' not found", req.method),
            None,
        ),
    };

    Ok(Json(response))
}

mod protocol;
mod resources;
mod tools;

use protocol::handle_initialize;
use resources::{handle_resources_list, handle_resources_read};
use tools::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mcp_initialize_response_format() {
        let resp = handle_initialize(Some(json!(1)));
        assert_eq!(resp.jsonrpc, "2.0");
        assert_eq!(resp.id, Some(json!(1)));
        assert!(resp.result.is_some());
        assert!(resp.error.is_none());

        let res = resp.result.unwrap();
        assert_eq!(res["protocolVersion"], "2024-11-05");
        assert_eq!(res["serverInfo"]["name"], "axiom");
    }

    #[test]
    fn test_mcp_tools_list_contains_all_15_tools() {
        let ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            is_session: true,
            ..Default::default()
        };
        let resp = handle_tools_list(Some(json!(2)), &ctx);
        let res = resp.result.unwrap();
        let tools = res["tools"].as_array().unwrap();

        // 8 relational DB tools + 7 native blob storage tools = 15 tools total
        assert_eq!(tools.len(), 15);
        let tool_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(tool_names.contains(&"axiom_list_services"));
        assert!(tool_names.contains(&"axiom_list_tables"));
        assert!(tool_names.contains(&"axiom_describe_table"));
        assert!(tool_names.contains(&"axiom_query"));
        assert!(tool_names.contains(&"axiom_insert"));
        assert!(tool_names.contains(&"axiom_update"));
        assert!(tool_names.contains(&"axiom_delete"));
        assert!(tool_names.contains(&"axiom_raw_sql"));

        // Verify all 7 Native Blob Storage tools are registered in catalog
        assert!(tool_names.contains(&"axiom_list_blob_namespaces"));
        assert!(tool_names.contains(&"axiom_list_blobs"));
        assert!(tool_names.contains(&"axiom_get_blob_metadata"));
        assert!(tool_names.contains(&"axiom_read_blob"));
        assert!(tool_names.contains(&"axiom_write_blob"));
        assert!(tool_names.contains(&"axiom_delete_blob"));
        assert!(tool_names.contains(&"axiom_create_download_ticket"));
    }

    #[tokio::test]
    async fn test_mcp_unknown_tool_returns_is_error() {
        let ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            is_session: true,
            ..Default::default()
        };
        let params = json!({
            "name": "non_existent_tool",
            "arguments": {}
        });
        let resp = handle_tools_call(Some(json!(3)), Some(params), &ctx).await;
        assert_eq!(resp.jsonrpc, "2.0");
        let res = resp.result.unwrap();
        assert_eq!(res["isError"], true);
        assert!(res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Unknown tool"));
    }

    #[tokio::test]
    async fn test_mcp_update_empty_filter_guardrail_rejected() {
        let ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            is_session: true,
            ..Default::default()
        };
        let mut args = serde_json::Map::new();
        args.insert("database".to_string(), json!("main_db"));
        args.insert("table".to_string(), json!("users"));
        args.insert("filter".to_string(), json!({}));
        args.insert("data".to_string(), json!({"name": "Bob"}));

        let err = exec_update(&ctx, &args).await.unwrap_err();
        assert!(err.contains("Safety guardrail"));
    }

    #[tokio::test]
    async fn test_mcp_delete_empty_filter_guardrail_rejected() {
        let ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            is_session: true,
            ..Default::default()
        };
        let mut args = serde_json::Map::new();
        args.insert("database".to_string(), json!("main_db"));
        args.insert("table".to_string(), json!("users"));
        args.insert("filter".to_string(), json!({}));

        let err = exec_delete(&ctx, &args).await.unwrap_err();
        assert!(err.contains("Safety guardrail"));
    }

    #[tokio::test]
    async fn test_mcp_resources_list_contains_services_catalog() {
        let ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            is_session: true,
            ..Default::default()
        };
        let resp = handle_resources_list(Some(json!(4)), &ctx).await;
        let res = resp.result.unwrap();
        let resources = res["resources"].as_array().unwrap();
        assert!(resources.iter().any(|r| r["uri"] == "axiom://services"));
    }

    #[tokio::test]
    async fn test_mcp_blob_tools_require_parameters() {
        let ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            is_session: true,
            ..Default::default()
        };
        let empty_args = serde_json::Map::new();

        // exec_list_blobs requires 'namespace'
        let err = exec_list_blobs(&ctx, &empty_args).await.unwrap_err();
        assert!(err.contains("Missing required parameter 'namespace'"));

        // exec_get_blob_metadata requires 'namespace' and 'key'
        let err = exec_get_blob_metadata(&ctx, &empty_args).await.unwrap_err();
        assert!(err.contains("Missing required parameter 'namespace'"));

        // exec_read_blob requires 'namespace' and 'key'
        let err = exec_read_blob(&ctx, &empty_args).await.unwrap_err();
        assert!(err.contains("Missing required parameter 'namespace'"));

        // exec_write_blob requires 'namespace', 'key', and data
        let err = exec_write_blob(&ctx, &empty_args).await.unwrap_err();
        assert!(err.contains("Missing required parameter 'namespace'"));

        // exec_delete_blob requires 'namespace' and 'key'
        let err = exec_delete_blob(&ctx, &empty_args).await.unwrap_err();
        assert!(err.contains("Missing required parameter 'namespace'"));

        // exec_create_download_ticket requires 'namespace' and 'key'
        let err = exec_create_download_ticket(&ctx, &empty_args)
            .await
            .unwrap_err();
        assert!(err.contains("Missing required parameter 'namespace'"));
    }

    #[tokio::test]
    async fn test_mcp_blob_read_max_bytes_guardrail() {
        let ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            is_session: true,
            ..Default::default()
        };
        let mut args = serde_json::Map::new();
        args.insert("namespace".to_string(), json!("media"));
        args.insert("key".to_string(), json!("photo.png"));
        // Exceeding the 20MB limit
        args.insert("max_bytes".to_string(), json!(25 * 1024 * 1024));

        let err = exec_read_blob(&ctx, &args).await.unwrap_err();
        assert!(err.contains("Safety guardrail: requested max_bytes exceeds 20MB limit"));
    }

    #[test]
    fn test_parse_json_object_resilience() {
        let obj = json!({ "status": "active", "age": 25 });
        let parsed_obj = parse_json_object(Some(&obj)).unwrap();
        assert_eq!(parsed_obj.get("status").unwrap(), "active");

        // Stringified JSON from LLMs
        let str_json = json!("{\"status\": \"active\", \"age\": 25}");
        let parsed_str = parse_json_object(Some(&str_json)).unwrap();
        assert_eq!(parsed_str.get("status").unwrap(), "active");

        // Invalid JSON string
        let invalid_str = json!("not valid json");
        assert!(parse_json_object(Some(&invalid_str)).is_none());

        // Null / Array
        let arr = json!([1, 2, 3]);
        assert!(parse_json_object(Some(&arr)).is_none());
        assert!(parse_json_object(None).is_none());
    }

    #[tokio::test]
    async fn test_mcp_lifecycle_and_discovery_methods() {
        let test_methods = vec![
            "notifications/initialized",
            "notifications/cancelled",
            "resources/templates/list",
            "prompts/list",
            "logging/setLevel",
            "completion/complete",
        ];

        for method in test_methods {
            let rpc = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": {}
            });

            let resp = handle_mcp(
                axum::extract::Extension(AuthContext {
                    api_key_name: "test_key".to_string(),
                    is_session: true,
                    ..Default::default()
                }),
                axum::body::Bytes::from(serde_json::to_vec(&rpc).unwrap()),
            )
            .await;

            let body = resp.expect("handle_mcp should succeed").0;
            assert!(
                body.error.is_none(),
                "Method '{}' returned error: {:?}",
                method,
                body.error
            );
            assert!(
                body.result.is_some(),
                "Method '{}' returned no result",
                method
            );
        }
    }

    #[tokio::test]
    async fn test_mcp_invalid_json_rpc_request_returns_32600() {
        let resp = handle_mcp(
            axum::extract::Extension(AuthContext {
                api_key_name: "test_key".to_string(),
                is_session: true,
                ..Default::default()
            }),
            axum::body::Bytes::from("invalid-json{]"),
        )
        .await;

        let body = resp.expect("handle_mcp should succeed").0;
        assert!(body.result.is_none());
        let err = body.error.expect("expected error object");
        assert_eq!(err.code, -32600);
        assert!(err.message.contains("Invalid Request"));
    }

    #[tokio::test]
    async fn test_mcp_raw_sql_accepts_query_alias() {
        let ctx = AuthContext {
            api_key_name: "test_key".to_string(),
            is_session: true,
            ..Default::default()
        };

        // Missing both sql and query
        let mut args = serde_json::Map::new();
        args.insert("database".to_string(), json!("main_db"));
        let err = exec_raw_sql(&ctx, &args).await.unwrap_err();
        assert!(err.contains("Missing required parameter 'sql'"));

        // Providing 'query' instead of 'sql' succeeds parameter extraction
        args.insert("query".to_string(), json!("SELECT 1"));
        let err = exec_raw_sql(&ctx, &args).await.unwrap_err();
        // Fails at db lookup, NOT at parameter extraction!
        assert!(!err.contains("Missing required parameter 'sql'"));
    }
}
