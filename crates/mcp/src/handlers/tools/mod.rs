/*
 * MCP tool catalog, authorization filtering, and tool-call dispatch.
 * Owned by: crates/mcp
 */

use super::*;

mod blob;
mod database;

pub(crate) use blob::*;
pub(crate) use database::*;

static STATIC_TOOLS_LIST: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    let tools = vec![
        McpTool {
            name: "axiom_list_services".to_string(),
            description: "Lists all configured database services that the caller is authorized to access.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_list_tables".to_string(),
            description: "Lists tables in the target database, with pagination support. Filtered by RBAC policies.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Database service alias" },
                    "cursor": { "type": "string", "description": "Optional pagination cursor" },
                    "limit": { "type": "integer", "description": "Max tables to return (default: 100)" }
                },
                "required": ["database"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_describe_table".to_string(),
            description: "Returns schema metadata for a table including columns, types, nullability, primary keys, and foreign keys.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Database service alias" },
                    "table": { "type": "string", "description": "Table name to describe" }
                },
                "required": ["database", "table"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_query".to_string(),
            description: "Executes a structured, dialect-agnostic SELECT query with JSON filters and sorting. Avoids SQL quoting quirks.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Database service alias" },
                    "table": { "type": "string", "description": "Table name to query" },
                    "filter": { "type": "object", "description": "JSON filter criteria (e.g. {\"status\": {\"$eq\": \"active\"}})" },
                    "sort": { "type": "string", "description": "Column name to sort by" },
                    "order": { "type": "string", "enum": ["asc", "desc", "ASC", "DESC"], "description": "Sort direction" },
                    "limit": { "type": "integer", "description": "Max rows to return (default: 50, max: 500)" },
                    "cursor": { "type": "string", "description": "Pagination cursor" }
                },
                "required": ["database", "table"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_insert".to_string(),
            description: "Inserts one or more rows into a table using parameterized queries.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Database service alias" },
                    "table": { "type": "string", "description": "Table name to insert into" },
                    "rows": { "type": "array", "items": { "type": "object" }, "description": "Array of row objects to insert" },
                    "row": { "type": "object", "description": "Single row object to insert" }
                },
                "required": ["database", "table"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_update".to_string(),
            description: "Updates rows matching a required filter criteria. Guardrail: rejects unconstrained full-table updates.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Database service alias" },
                    "table": { "type": "string", "description": "Table name to update" },
                    "filter": { "type": "object", "description": "Filter criteria matching target rows (MUST NOT BE EMPTY)" },
                    "data": { "type": "object", "description": "Column key-values to set" }
                },
                "required": ["database", "table", "filter", "data"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_delete".to_string(),
            description: "Deletes rows matching a required filter criteria. Guardrail: rejects unconstrained full-table wipes.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Database service alias" },
                    "table": { "type": "string", "description": "Table name to delete from" },
                    "filter": { "type": "object", "description": "Filter criteria matching target rows (MUST NOT BE EMPTY)" }
                },
                "required": ["database", "table", "filter"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_raw_sql".to_string(),
            description: "Executes raw SQL query against a database. Subject to AST firewall validation and role permission enforcement.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Database service alias" },
                    "sql": { "type": "string", "description": "Raw SQL query string" },
                    "params": { "type": "array", "description": "Optional positional parameters" }
                },
                "required": ["database", "sql"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_list_blob_namespaces".to_string(),
            description: "Lists all blob storage namespaces that the caller is authorized to access under RBAC.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_list_blobs".to_string(),
            description: "Lists objects in a blob storage namespace with optional prefix filtering and pagination. Subject to RBAC READ policy.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Target blob namespace" },
                    "prefix": { "type": "string", "description": "Optional key prefix to filter items (e.g. 'docs/' or 'media/2026/')" },
                    "cursor": { "type": "string", "description": "Optional pagination cursor returned from a prior listing" },
                    "limit": { "type": "integer", "description": "Max items to return (default: 50, max: 500)" }
                },
                "required": ["namespace"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_get_blob_metadata".to_string(),
            description: "Retrieves metadata (size, MIME type, BLAKE3 hash, storage tier, creation timestamp) for a stored blob without downloading the body payload.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Target blob namespace" },
                    "key": { "type": "string", "description": "Exact object key to inspect" }
                },
                "required": ["namespace", "key"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_read_blob".to_string(),
            description: "Reads the content of a stored blob into the agent context. Guardrail: rejects files exceeding max_bytes (default 5MB) to protect LLM context windows.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Target blob namespace" },
                    "key": { "type": "string", "description": "Object key to read" },
                    "encoding": { "type": "string", "enum": ["utf8", "base64"], "description": "Payload encoding (default: 'utf8'). Binary files should use 'base64'." },
                    "max_bytes": { "type": "integer", "description": "Safety size limit in bytes (default: 5242880 = 5MB, max: 20971520 = 20MB)" }
                },
                "required": ["namespace", "key"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_write_blob".to_string(),
            description: "Stores or overwrites a blob object under the specified namespace and key using UTF-8 text or Base64 binary payload. Subject to RBAC WRITE policy.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Target blob namespace" },
                    "key": { "type": "string", "description": "Object key/path (e.g. 'reports/summary.md')" },
                    "content": { "type": "string", "description": "File payload as UTF-8 string or Base64 string depending on encoding" },
                    "encoding": { "type": "string", "enum": ["utf8", "base64"], "description": "Content encoding (default: 'utf8')" },
                    "content_type": { "type": "string", "description": "MIME type (default: 'application/octet-stream' or 'text/plain; charset=utf-8')" },
                    "ttl_seconds": { "type": "integer", "description": "Optional time-to-live in seconds for automatic expiration" }
                },
                "required": ["namespace", "key", "content"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_delete_blob".to_string(),
            description: "Deletes an object key from the specified namespace. Subject to RBAC DELETE policy.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Target blob namespace" },
                    "key": { "type": "string", "description": "Object key to delete" }
                },
                "required": ["namespace", "key"],
                "additionalProperties": false
            }),
        },
        McpTool {
            name: "axiom_create_download_ticket".to_string(),
            description: "Generates a time-bounded cryptographic pre-signed capability download ticket URL for human users or external clients to download large objects directly.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Target blob namespace" },
                    "key": { "type": "string", "description": "Object key to generate ticket for" },
                    "operation": { "type": "string", "enum": ["READ", "WRITE"], "description": "Authorized ticket operation (default: 'READ')" },
                    "ttl_seconds": { "type": "integer", "description": "Ticket validity duration in seconds (default: 3600, max: 86400)" }
                },
                "required": ["namespace", "key"],
                "additionalProperties": false
            }),
        },
    ];

    json!({ "tools": tools })
});

static EMPTY_ARGS: once_cell::sync::Lazy<serde_json::Map<String, Value>> =
    once_cell::sync::Lazy::new(serde_json::Map::new);

fn tool_allowed_for_auth(name: &str, auth: &AuthContext) -> bool {
    if auth.role.as_deref() == Some("admin") {
        return true;
    }
    let has_db = |op: &str| {
        auth.permissions.iter().any(|p| {
            !p.database.starts_with("blob:")
                && p.operations
                    .iter()
                    .any(|o| o == "*" || o.eq_ignore_ascii_case(op))
        })
    };
    let has_blob = |op: &str| {
        auth.permissions.iter().any(|p| {
            (p.database == "*" || p.database.starts_with("blob:"))
                && p.operations
                    .iter()
                    .any(|o| o == "*" || o.eq_ignore_ascii_case(op))
        })
    };
    match name {
        "axiom_list_services" | "axiom_list_tables" | "axiom_describe_table" | "axiom_query" => {
            has_db("SELECT")
        }
        "axiom_insert" => has_db("INSERT"),
        "axiom_update" => has_db("UPDATE"),
        "axiom_delete" => has_db("DELETE"),
        "axiom_raw_sql" => !auth.permissions.is_empty(),
        "axiom_list_blob_namespaces"
        | "axiom_list_blobs"
        | "axiom_get_blob_metadata"
        | "axiom_read_blob"
        | "axiom_create_download_ticket" => has_blob("READ"),
        "axiom_write_blob" => has_blob("WRITE"),
        "axiom_delete_blob" => has_blob("DELETE"),
        _ => true,
    }
}

pub(crate) fn handle_tools_list(id: Option<Value>, auth: &AuthContext) -> JsonRpcResponse {
    if auth.role.as_deref() == Some("admin") || auth.permissions.is_empty() {
        return JsonRpcResponse::success(id, STATIC_TOOLS_LIST.clone());
    }
    if let Some(tools) = STATIC_TOOLS_LIST.get("tools").and_then(|t| t.as_array()) {
        let filtered: Vec<Value> = tools
            .iter()
            .filter(|t| {
                t.get("name")
                    .and_then(|n| n.as_str())
                    .is_some_and(|name| tool_allowed_for_auth(name, auth))
            })
            .cloned()
            .collect();
        return JsonRpcResponse::success(id, json!({ "tools": filtered }));
    }
    JsonRpcResponse::success(id, STATIC_TOOLS_LIST.clone())
}

// â”€â”€â”€ Tool Call Execution Dispatcher â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

pub(crate) async fn handle_tools_call(
    id: Option<Value>,
    params: Option<Value>,
    auth: &AuthContext,
) -> JsonRpcResponse {
    let params_val = match params {
        Some(p) => p,
        None => {
            return JsonRpcResponse::error(
                id,
                -32602,
                "Invalid params: missing parameters object",
                None,
            );
        }
    };
    let params_obj = match params_val.as_object() {
        Some(p) => p,
        None => {
            return JsonRpcResponse::error(
                id,
                -32602,
                "Invalid params: missing parameters object",
                None,
            );
        }
    };

    let tool_name = match params_obj.get("name").and_then(|n| n.as_str()) {
        Some(n) => n,
        None => {
            return JsonRpcResponse::error(
                id,
                -32602,
                "Invalid params: missing 'name' field",
                None,
            );
        }
    };

    let arguments = params_obj
        .get("arguments")
        .and_then(|a| a.as_object())
        .unwrap_or(&EMPTY_ARGS);

    // Map both prefixed (axiom_*) and unprefixed tool calls seamlessly
    let result = match tool_name {
        "axiom_list_services" | "list_services" | "axiom_list_databases" | "list_databases" => {
            exec_list_services(auth).await
        }
        "axiom_list_tables" | "list_tables" => exec_list_tables(auth, arguments).await,
        "axiom_describe_table" | "describe_table" => exec_describe_table(auth, arguments).await,
        "axiom_query" | "query" => exec_query(auth, arguments).await,
        "axiom_insert" | "insert" => exec_insert(auth, arguments).await,
        "axiom_update" | "update" => exec_update(auth, arguments).await,
        "axiom_delete" | "delete" => exec_delete(auth, arguments).await,
        "axiom_raw_sql" | "raw_sql" => exec_raw_sql(auth, arguments).await,
        "axiom_list_blob_namespaces"
        | "list_blob_namespaces"
        | "axiom_list_namespaces"
        | "list_namespaces" => exec_list_blob_namespaces(auth).await,
        "axiom_list_blobs" | "list_blobs" => exec_list_blobs(auth, arguments).await,
        "axiom_get_blob_metadata" | "get_blob_metadata" | "head_blob" | "axiom_head_blob" => {
            exec_get_blob_metadata(auth, arguments).await
        }
        "axiom_read_blob" | "read_blob" => exec_read_blob(auth, arguments).await,
        "axiom_write_blob" | "write_blob" | "put_blob" | "axiom_put_blob" => {
            exec_write_blob(auth, arguments).await
        }
        "axiom_delete_blob" | "delete_blob" => exec_delete_blob(auth, arguments).await,
        "axiom_create_download_ticket"
        | "create_download_ticket"
        | "generate_download_ticket"
        | "axiom_generate_blob_ticket" => exec_create_download_ticket(auth, arguments).await,
        _ => Err(format!("Unknown tool: '{}'", tool_name)),
    };

    match result {
        Ok(val) => {
            let text = if let Some(s) = val.as_str() {
                s.to_string()
            } else {
                serde_json::to_string(&val).unwrap_or_default()
            };
            JsonRpcResponse::success(
                id,
                json!({
                    "content": [{
                        "type": "text",
                        "text": text
                    }],
                    "isError": false
                }),
            )
        }
        Err(err_msg) => JsonRpcResponse::success(
            id,
            json!({
                "content": [{
                    "type": "text",
                    "text": err_msg
                }],
                "isError": true
            }),
        ),
    }
}

// â”€â”€â”€ AI Parameter Parsing Resilience â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
// LLMs (Claude, GPT-4, Cursor, Windsurf) frequently serialize nested objects
// as stringified JSON rather than native JSON objects. This helper parses both.
pub(crate) fn parse_json_object(val: Option<&Value>) -> Option<HashMap<String, Value>> {
    match val {
        Some(Value::Object(map)) => Some(map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        Some(Value::String(s)) => serde_json::from_str(s).ok(),
        _ => None,
    }
}
