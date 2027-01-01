/*
 * MCP relational database tool implementations.
 * Owned by: crates/mcp
 */

use super::*;

// â”€â”€â”€ Concrete Tool Implementations â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

pub(crate) async fn exec_list_services(auth: &AuthContext) -> Result<Value, String> {
    let snapshot = axiom_metadata::snapshot::get_snapshot();

    let mut sorted_aliases: Vec<String> = snapshot.databases.keys().cloned().collect();
    sorted_aliases.sort();

    let authorized_dbs = PolicyEngine::filter_databases(auth, &sorted_aliases);

    let futures = authorized_dbs.into_iter().filter_map(|name| {
        let engine_str = snapshot.databases.get(&name)?.engine.clone();
        Some(async move {
            let mut status = "down";
            let mut tables_count = 0;
            if let Some(engine) = DatabasePoolManager::get_engine(&name).await {
                let healthy =
                    tokio::time::timeout(std::time::Duration::from_secs(3), engine.health_check())
                        .await
                        .unwrap_or(false);
                if healthy {
                    status = "connected";
                    if let Ok(Ok(count)) = tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        engine.count_tables(),
                    )
                    .await
                    {
                        tables_count = count;
                    }
                }
            }
            json!({
                "service": name,
                "engine": engine_str,
                "mode": "readwrite",
                "status": status,
                "tables_count": tables_count,
            })
        })
    });

    let services = futures::future::join_all(futures).await;

    Ok(json!({ "services": services }))
}

pub(crate) async fn exec_list_tables(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let db = args
        .get("database")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'database'".to_string())?;

    PolicyEngine::evaluate(auth, db, "*", "SELECT").map_err(|e| e.to_string())?;

    let cursor = args
        .get("cursor")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(100)
        .clamp(1, 500) as usize;

    let engine = DatabasePoolManager::get_engine(db)
        .await
        .ok_or_else(|| format!("Database service '{}' not found or pool unavailable", db))?;

    let tables = engine
        .list_tables(cursor, limit)
        .await
        .map_err(|e| format!("Failed to list tables: {}", e))?;

    // Filter tables through RBAC policy
    let filtered_tables: Vec<_> = tables
        .into_iter()
        .filter(|t| PolicyEngine::evaluate(auth, db, &t.name, "SELECT").is_ok())
        .collect();

    Ok(json!({ "database": db, "tables": filtered_tables }))
}

pub(crate) async fn exec_describe_table(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let db = args
        .get("database")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'database'".to_string())?;
    let table = args
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'table'".to_string())?;

    PolicyEngine::evaluate(auth, db, table, "SELECT").map_err(|e| e.to_string())?;

    let engine = DatabasePoolManager::get_engine(db)
        .await
        .ok_or_else(|| format!("Database service '{}' not found", db))?;

    let columns =
        match axiom_db::http::handlers::get_cached_table_columns(&engine, db, table).await {
            Some(cols) => cols.as_ref().clone(),
            None => engine
                .describe_table(table)
                .await
                .map_err(|e| format!("Failed to describe table: {}", e))?,
        };
    let foreign_keys = engine.get_foreign_keys(table).await.unwrap_or_default();

    Ok(json!({
        "database": db,
        "table": table,
        "columns": columns,
        "foreign_keys": foreign_keys
    }))
}

pub(crate) async fn exec_query(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let db = args
        .get("database")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'database'".to_string())?;
    let table = args
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'table'".to_string())?;

    PolicyEngine::evaluate(auth, db, table, "SELECT").map_err(|e| e.to_string())?;

    let db_cfg = get_db_config(db, auth).await.map_err(|e| e.to_string())?;

    let engine = DatabasePoolManager::get_engine(db).await;
    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");

    let mut values = Vec::new();
    let mut where_clauses = Vec::new();

    if let Some(filter_map) = parse_json_object(args.get("filter")) {
        let (clause, mut vals) = filter_builder::build_where_clause_dialect(&filter_map, dialect);
        if !clause.is_empty() {
            where_clauses.push(clause);
            values.append(&mut vals);
        }
    }

    let where_sql = if where_clauses.is_empty() {
        "".to_string()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };

    let sort_col = args.get("sort").and_then(|v| v.as_str()).unwrap_or("id");
    let order_dir = match args
        .get("order")
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_uppercase())
        .as_deref()
    {
        Some("DESC") => "DESC",
        _ => "ASC",
    };
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(50)
        .clamp(1, 500);

    let quoted_table = filter_builder::quote_ident_dialect(table, dialect);
    let quoted_sort = filter_builder::quote_ident_dialect(sort_col, dialect);

    let mut final_where = where_sql;
    if let Some(cursor) = args.get("cursor").and_then(|v| v.as_str()) {
        let cursor_op = if order_dir == "DESC" { "<" } else { ">" };
        let cursor_cond = format!("{} {} ?", quoted_sort, cursor_op);
        values.push(Value::String(cursor.to_string()));
        if final_where.trim().is_empty() {
            final_where = format!("WHERE {}", cursor_cond);
        } else {
            final_where = format!("{} AND {}", final_where, cursor_cond);
        }
    }

    let is_mssql = dialect == "mssql" || dialect == "sqlserver";
    let sql = if is_mssql {
        format!(
            "SELECT * FROM {} {} ORDER BY {} {} OFFSET 0 ROWS FETCH NEXT {} ROWS ONLY",
            quoted_table, final_where, quoted_sort, order_dir, limit
        )
    } else {
        format!(
            "SELECT * FROM {} {} ORDER BY {} {} LIMIT {}",
            quoted_table, final_where, quoted_sort, order_dir, limit
        )
    };

    let (result, _) = QueryExecutionPipeline::run_query(db, &sql, values, auth, &db_cfg)
        .await
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "database": db,
        "table": table,
        "columns": &result.columns,
        "rows": result.rows.as_deref().unwrap_or(&[]),
    }))
}

pub(crate) async fn exec_insert(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let db = args
        .get("database")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'database'".to_string())?;
    let table = args
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'table'".to_string())?;

    PolicyEngine::evaluate(auth, db, table, "INSERT").map_err(|e| e.to_string())?;

    let db_cfg = get_db_config(db, auth).await.map_err(|e| e.to_string())?;

    let rows_to_insert: Vec<HashMap<String, Value>> =
        if let Some(arr) = args.get("rows").and_then(|v| v.as_array()) {
            arr.iter()
                .enumerate()
                .map(|(idx, r)| {
                    serde_json::from_value::<HashMap<String, Value>>(r.clone())
                        .map_err(|e| format!("Invalid row object at rows[{}]: {}", idx, e))
                })
                .collect::<Result<Vec<_>, _>>()?
        } else if let Some(single) = args.get("row").and_then(|v| v.as_object()) {
            vec![single.iter().map(|(k, v)| (k.clone(), v.clone())).collect()]
        } else if let Some(data_val) = args.get("data") {
            if let Some(arr) = data_val.as_array() {
                arr.iter()
                    .enumerate()
                    .map(|(idx, r)| {
                        serde_json::from_value::<HashMap<String, Value>>(r.clone())
                            .map_err(|e| format!("Invalid row object at data[{}]: {}", idx, e))
                    })
                    .collect::<Result<Vec<_>, _>>()?
            } else if let Some(single) = data_val.as_object() {
                vec![single.iter().map(|(k, v)| (k.clone(), v.clone())).collect()]
            } else if let Some(s) = data_val.as_str() {
                if let Ok(arr) = serde_json::from_str::<Vec<HashMap<String, Value>>>(s) {
                    arr
                } else if let Ok(single) = serde_json::from_str::<HashMap<String, Value>>(s) {
                    vec![single]
                } else {
                    return Err("Failed to parse JSON string in 'data'".to_string());
                }
            } else {
                return Err("Invalid 'data' format: expected object or array".to_string());
            }
        } else if let Some(s) = args.get("rows").and_then(|v| v.as_str()) {
            serde_json::from_str(s).map_err(|e| format!("Invalid JSON string in 'rows': {}", e))?
        } else if let Some(s) = args.get("row").and_then(|v| v.as_str()) {
            let single: HashMap<String, Value> = serde_json::from_str(s)
                .map_err(|e| format!("Invalid JSON string in 'row': {}", e))?;
            vec![single]
        } else {
            return Err("Missing 'rows' array or 'row' object to insert".to_string());
        };

    if rows_to_insert.is_empty() {
        return Err("Rows list to insert cannot be empty".to_string());
    }

    let engine = DatabasePoolManager::get_engine(db).await;
    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");
    let statements =
        axiom_db::http::handlers::build_batch_insert_statements(table, &rows_to_insert, dialect);

    let mut total_affected: u64 = 0;
    for (sql, all_params) in statements {
        let (result, _) = QueryExecutionPipeline::run_query(db, &sql, all_params, auth, &db_cfg)
            .await
            .map_err(|e| e.to_string())?;
        total_affected = total_affected.saturating_add(result.affected_rows.unwrap_or(0));
    }

    Ok(json!({
        "success": true,
        "affected_rows": total_affected,
    }))
}

pub(crate) async fn exec_update(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let db = args
        .get("database")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'database'".to_string())?;
    let table = args
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'table'".to_string())?;

    let filter = parse_json_object(args.get("filter"))
        .ok_or_else(|| "Missing required 'filter' object".to_string())?;

    if filter.is_empty() {
        return Err("Safety guardrail: 'filter' object must not be empty".to_string());
    }

    let data = parse_json_object(args.get("data"))
        .ok_or_else(|| "Missing required 'data' object".to_string())?;

    if data.is_empty() {
        return Err("'data' object must not be empty".to_string());
    }

    PolicyEngine::evaluate(auth, db, table, "UPDATE").map_err(|e| e.to_string())?;

    let db_cfg = get_db_config(db, auth).await.map_err(|e| e.to_string())?;

    let engine = DatabasePoolManager::get_engine(db).await;
    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");

    let (sql, values) = filter_builder::construct_update_dialect(table, &data, &filter, dialect);
    let (result, _) = QueryExecutionPipeline::run_query(db, &sql, values, auth, &db_cfg)
        .await
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "success": true,
        "affected_rows": result.affected_rows.unwrap_or(0),
    }))
}

pub(crate) async fn exec_delete(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let db = args
        .get("database")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'database'".to_string())?;
    let table = args
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'table'".to_string())?;

    let filter = parse_json_object(args.get("filter"))
        .ok_or_else(|| "Missing required 'filter' object".to_string())?;

    if filter.is_empty() {
        return Err("Safety guardrail: 'filter' object must not be empty".to_string());
    }

    PolicyEngine::evaluate(auth, db, table, "DELETE").map_err(|e| e.to_string())?;

    let db_cfg = get_db_config(db, auth).await.map_err(|e| e.to_string())?;

    let engine = DatabasePoolManager::get_engine(db).await;
    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");

    let (sql, values) = filter_builder::construct_delete_dialect(table, &filter, dialect);
    let (result, _) = QueryExecutionPipeline::run_query(db, &sql, values, auth, &db_cfg)
        .await
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "success": true,
        "affected_rows": result.affected_rows.unwrap_or(0),
    }))
}

pub(crate) async fn exec_raw_sql(
    auth: &AuthContext,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let db = args
        .get("database")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'database'".to_string())?;
    let sql = args
        .get("sql")
        .or_else(|| args.get("query"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'sql'".to_string())?;

    let db_cfg = get_db_config(db, auth).await.map_err(|e| e.to_string())?;

    let params: Vec<Value> = args
        .get("params")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();

    let (result, _) = QueryExecutionPipeline::run_query(db, sql, params, auth, &db_cfg)
        .await
        .map_err(|e| e.to_string())?;

    Ok(json!({
        "columns": &result.columns,
        "rows": result.rows.as_deref().unwrap_or(&[]),
        "affected_rows": result.affected_rows,
    }))
}
