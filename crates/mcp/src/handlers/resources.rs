/*
 * MCP resource discovery and read handlers.
 * Owned by: crates/mcp
 */

use super::*;

// â”€â”€â”€ Resource Handlers â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

pub(crate) async fn handle_resources_list(id: Option<Value>, auth: &AuthContext) -> JsonRpcResponse {
    let snapshot = axiom_metadata::snapshot::get_snapshot();

    let mut sorted_aliases: Vec<String> = snapshot.databases.keys().cloned().collect();
    sorted_aliases.sort();

    let authorized_dbs = PolicyEngine::filter_databases(auth, &sorted_aliases);
    let mut resources = vec![McpResource {
        uri: "axiom://services".to_string(),
        name: "Active Database Services".to_string(),
        description: "Catalog of active database connections and operational health".to_string(),
        mime_type: "application/json".to_string(),
    }];

    for name in authorized_dbs {
        resources.push(McpResource {
            uri: format!("axiom://schema/{}", name),
            name: format!("Schema for {}", name),
            description: format!(
                "Table definitions and schema metadata for database '{}'",
                name
            ),
            mime_type: "application/json".to_string(),
        });
    }

    // Include Native Blob Storage resources if blob subsystem is online
    if let Ok(engine) = axiom_blob::get_blob_engine() {
        if let Ok(all_ns) = engine.list_namespaces() {
            let authorized_ns = PolicyEngine::filter_blob_namespaces(auth, &all_ns);
            resources.push(McpResource {
                uri: "axiom://blobs".to_string(),
                name: "Active Blob Storage Namespaces".to_string(),
                description: "Catalog of active object namespaces and storage telemetry"
                    .to_string(),
                mime_type: "application/json".to_string(),
            });

            for ns in authorized_ns {
                resources.push(McpResource {
                    uri: format!("axiom://blobs/{}", ns),
                    name: format!("Blob Namespace '{}'", ns),
                    description: format!(
                        "Listing of stored objects and virtual directories in namespace '{}'",
                        ns
                    ),
                    mime_type: "application/json".to_string(),
                });
            }
        }
    }

    JsonRpcResponse::success(id, json!({ "resources": resources }))
}

pub(crate) async fn handle_resources_read(
    id: Option<Value>,
    params: Option<Value>,
    auth: &AuthContext,
) -> JsonRpcResponse {
    let uri =
        match params.and_then(|p| p.get("uri").and_then(|u| u.as_str()).map(|s| s.to_string())) {
            Some(u) => u,
            None => {
                return JsonRpcResponse::error(id, -32602, "Missing 'uri' parameter", None);
            }
        };

    if uri == "axiom://services" {
        match exec_list_services(auth).await {
            Ok(val) => {
                let text = serde_json::to_string(&val).unwrap_or_default();
                JsonRpcResponse::success(
                    id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": text
                        }]
                    }),
                )
            }
            Err(e) => {
                JsonRpcResponse::error(id, -32603, format!("Failed to read services: {}", e), None)
            }
        }
    } else if let Some(service) = uri.strip_prefix("axiom://schema/") {
        let mut map = serde_json::Map::new();
        map.insert("database".to_string(), Value::String(service.to_string()));
        match exec_list_tables(auth, &map).await {
            Ok(tables_val) => {
                let text = serde_json::to_string(&tables_val).unwrap_or_default();
                JsonRpcResponse::success(
                    id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": text
                        }]
                    }),
                )
            }
            Err(e) => {
                JsonRpcResponse::error(id, -32603, format!("Failed to read schema: {}", e), None)
            }
        }
    } else if uri == "axiom://blobs" {
        match exec_list_blob_namespaces(auth).await {
            Ok(val) => {
                let text = serde_json::to_string(&val).unwrap_or_default();
                JsonRpcResponse::success(
                    id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": text
                        }]
                    }),
                )
            }
            Err(e) => JsonRpcResponse::error(
                id,
                -32603,
                format!("Failed to read blob namespaces: {}", e),
                None,
            ),
        }
    } else if let Some(path) = uri
        .strip_prefix("axiom://blobs/")
        .or_else(|| uri.strip_prefix("axiom://blob/"))
    {
        if let Some((ns, key)) = path.split_once('/') {
            // Read specific blob payload
            let mut map = serde_json::Map::new();
            map.insert("namespace".to_string(), Value::String(ns.to_string()));
            map.insert("key".to_string(), Value::String(key.to_string()));
            match exec_read_blob(auth, &map).await {
                Ok(val) => {
                    let content_type = val
                        .get("content_type")
                        .and_then(|ct| ct.as_str())
                        .unwrap_or("text/plain")
                        .to_string();
                    let text = val
                        .get("data")
                        .and_then(|d| d.as_str())
                        .unwrap_or_default()
                        .to_string();
                    JsonRpcResponse::success(
                        id,
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": content_type,
                                "text": text
                            }]
                        }),
                    )
                }
                Err(e) => JsonRpcResponse::error(
                    id,
                    -32603,
                    format!("Failed to read blob '{}': {}", path, e),
                    None,
                ),
            }
        } else {
            // List namespace contents
            let mut map = serde_json::Map::new();
            map.insert("namespace".to_string(), Value::String(path.to_string()));
            match exec_list_blobs(auth, &map).await {
                Ok(val) => {
                    let text = serde_json::to_string(&val).unwrap_or_default();
                    JsonRpcResponse::success(
                        id,
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "application/json",
                                "text": text
                            }]
                        }),
                    )
                }
                Err(e) => JsonRpcResponse::error(
                    id,
                    -32603,
                    format!("Failed to read blob namespace '{}': {}", path, e),
                    None,
                ),
            }
        }
    } else {
        JsonRpcResponse::error(
            id,
            -32602,
            format!("Resource URI '{}' not found", uri),
            None,
        )
    }
}
