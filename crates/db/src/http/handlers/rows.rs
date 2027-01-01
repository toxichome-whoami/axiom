/*
 * Row-level CRUD route handlers for Data API v1.
 * Owned by: crates/db
 */

use axum::http::StatusCode;
use serde_json::Value;
use std::sync::Arc;

use axiom_core::AuthContext;
use axiom_core::AxiomError;
use crate::DatabasePoolManager;
use axiom_policy::PolicyEngine;
use super::databases::get_db_config;
use super::pipeline::QueryExecutionPipeline;
use super::shared::*;

pub async fn insert_rows(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<crate::http::schemas::InsertRequest>,
) -> Result<axum::Json<Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "INSERT")?;
    let db_cfg = get_db_config(&db_name, &auth).await?;

    let mut rows_to_insert = if let Some(r) = payload.rows {
        r
    } else if let Some(single) = payload.row {
        vec![single]
    } else if let Some(d) = payload.data {
        if let Value::Array(arr) = d {
            arr.into_iter()
                .filter_map(|v| match v {
                    Value::Object(map) => Some(map.into_iter().collect()),
                    _ => None,
                })
                .collect()
        } else if let Value::Object(map) = d {
            vec![map.into_iter().collect()]
        } else {
            return Err(AxiomError::new(
                "BAD_REQUEST",
                "Invalid 'data' format: expected object or array of objects",
                StatusCode::BAD_REQUEST,
            ));
        }
    } else {
        return Err(AxiomError::new(
            "BAD_REQUEST",
            "No rows provided",
            StatusCode::BAD_REQUEST,
        ));
    };

    if rows_to_insert.is_empty() {
        return Err(AxiomError::new(
            "BAD_REQUEST",
            "No rows provided",
            StatusCode::BAD_REQUEST,
        ));
    }

    let engine = DatabasePoolManager::get_engine(&db_name).await;
    let table_cols = if let Some(ref eng) = engine {
        get_cached_table_columns(eng, &db_name, &table_name).await
    } else {
        None
    };

    if let Some(ref cols) = table_cols {
        for row in &mut rows_to_insert {
            crate::http::filter_builder::coerce_record_values(row, cols);
        }
    }

    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");
    let statements = build_batch_insert_statements(&table_name, &rows_to_insert, dialect);

    let mut total_affected: u64 = 0;
    for (sql, all_params) in statements {
        let (result, _) =
            QueryExecutionPipeline::run_query(&db_name, &sql, all_params, &auth, &db_cfg).await?;
        total_affected = total_affected.saturating_add(result.affected_rows.unwrap_or(0));
    }

    invalidate_query_cache(&db_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "affected_rows": Some(total_affected),
        "data": {
            "affected_rows": Some(total_affected)
        },
        "error": serde_json::Value::Null
    })))
}

pub async fn fetch_rows(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    headers: axum::http::HeaderMap,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::extract::Query(params): axum::extract::Query<crate::http::schemas::FetchRowsParams>,
) -> Result<axum::response::Response, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "SELECT")?;
    let db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name).await;
    let table_cols = if let Some(ref eng) = engine {
        get_cached_table_columns(eng, &db_name, &table_name).await
    } else {
        None
    };
    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");

    let mut values = Vec::new();
    let mut where_clauses = Vec::new();

    if let Some(filter_str) = &params.filter {
        if let Ok(mut filter_json) =
            serde_json::from_str::<std::collections::HashMap<String, Value>>(filter_str)
        {
            if let Some(ref cols) = table_cols {
                crate::http::filter_builder::coerce_filter_values(&mut filter_json, cols);
            }
            let (clause, mut vals) =
                crate::http::filter_builder::build_where_clause_dialect(&filter_json, dialect);
            if !clause.is_empty() {
                where_clauses.push(clause);
                values.append(&mut vals);
            }
        } else {
            return Err(AxiomError::new(
                "INVALID_FILTER",
                "Failed to parse filter JSON",
                StatusCode::BAD_REQUEST,
            ));
        }
    }

    let where_sql = if where_clauses.is_empty() {
        "".to_string()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };

    let limit = params.limit.clamp(1, 500);

    let mut final_where = where_sql.clone();

    let (order_by_sql, order_col_opt) = if let Some(ref sort_col) = params.sort {
        let quoted_col = crate::http::filter_builder::quote_ident_dialect(sort_col, dialect);
        let raw_col = crate::http::filter_builder::sanitize_ident(sort_col).into_owned();
        let order_dir = if params.order.eq_ignore_ascii_case("desc") {
            "DESC"
        } else {
            "ASC"
        };
        (
            format!("ORDER BY {} {}", quoted_col, order_dir),
            Some((raw_col, order_dir)),
        )
    } else {
        // Deterministic default ordering:
        // In PostgreSQL and MVCC relational databases, an UPDATE rewrites the tuple on disk.
        // Without an explicit ORDER BY, updated rows move to the bottom of the table heap.
        // We introspect the table columns to find the primary key, or fallback to "id" if present.
        let default_sort_col = if let Some(ref cols) = table_cols {
            cols.iter()
                .find(|c| c.primary_key)
                .map(|c| c.name.clone())
                .or_else(|| {
                    cols.iter()
                        .find(|c| c.name.eq_ignore_ascii_case("id"))
                        .map(|c| c.name.clone())
                })
        } else {
            None
        };

        let is_pk_equality =
            if let (Some(ref cols), Some(ref filter_str)) = (&table_cols, &params.filter) {
                if limit == 1 && params.cursor.is_none() {
                    if let Ok(filter_map) =
                        serde_json::from_str::<std::collections::HashMap<String, Value>>(filter_str)
                    {
                        if filter_map.len() == 1 {
                            let (k, v) = filter_map.iter().next().unwrap();
                            let is_pk = cols.iter().any(|c| {
                                (c.primary_key || c.name.eq_ignore_ascii_case("id"))
                                    && c.name.eq_ignore_ascii_case(k)
                            });
                            let is_eq = match v {
                                Value::Object(obj) => {
                                    obj.len() == 1
                                        && (obj.contains_key("eq") || obj.contains_key("$eq"))
                                }
                                _ => true,
                            };
                            is_pk && is_eq
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };

        if is_pk_equality {
            // Point lookup fast-path: primary key equality matches at most 1 row.
            // Omit ORDER BY to bypass Postgres/relational sorting planner overhead.
            ("".to_string(), None)
        } else if let Some(sort_col) = default_sort_col {
            let quoted_col =
                crate::http::filter_builder::quote_ident_dialect(&sort_col, dialect);
            let raw_col = crate::http::filter_builder::sanitize_ident(&sort_col).into_owned();
            let order_dir = if params.order.eq_ignore_ascii_case("desc") {
                "DESC"
            } else {
                "ASC"
            };
            (
                format!("ORDER BY {} {}", quoted_col, order_dir),
                Some((raw_col, order_dir)),
            )
        } else if params.cursor.is_some() {
            let quoted_col = crate::http::filter_builder::quote_ident_dialect("id", dialect);
            let raw_col = "id".to_string();
            let order_dir = if params.order.eq_ignore_ascii_case("desc") {
                "DESC"
            } else {
                "ASC"
            };
            (
                format!("ORDER BY {} {}", quoted_col, order_dir),
                Some((raw_col, order_dir)),
            )
        } else {
            ("".to_string(), None)
        }
    };

    if let Some(cursor) = &params.cursor {
        if let Some((ref raw_col, order_dir)) = order_col_opt {
            let quoted_col = crate::http::filter_builder::quote_ident_dialect(raw_col, dialect);
            let cursor_op = if order_dir == "DESC" { "<" } else { ">" };
            let cursor_cond = format!("{} {} ?", quoted_col, cursor_op);

            let is_numeric = table_cols
                .as_ref()
                .map(|cols| {
                    cols.iter().any(|c| {
                        c.name.eq_ignore_ascii_case(raw_col)
                            && (c.r#type.to_lowercase().contains("int")
                                || c.r#type.to_lowercase().contains("serial")
                                || c.r#type.to_lowercase().contains("num")
                                || c.r#type.to_lowercase().contains("dec")
                                || c.r#type.to_lowercase().contains("float")
                                || c.r#type.to_lowercase().contains("double"))
                    })
                })
                .unwrap_or(false);

            if is_numeric {
                if let Ok(i) = cursor.trim().parse::<i64>() {
                    values.push(Value::Number(i.into()));
                } else if let Ok(f) = cursor.trim().parse::<f64>() {
                    if let Some(num) = serde_json::Number::from_f64(f) {
                        values.push(Value::Number(num));
                    } else {
                        values.push(Value::String(cursor.clone()));
                    }
                } else {
                    values.push(Value::String(cursor.clone()));
                }
            } else {
                values.push(Value::String(cursor.clone()));
            }

            if final_where.trim().is_empty() {
                final_where = format!("WHERE {}", cursor_cond);
            } else {
                final_where = format!("{} AND {}", final_where, cursor_cond);
            }
        }
    }

    // Enforce Row-Level Security (RLS) predicate if active for this table
    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "SELECT")
    {
        if final_where.trim().is_empty() {
            final_where = format!("WHERE ({})", rls_pred);
        } else {
            final_where = format!("{} AND ({})", final_where, rls_pred);
        }
    }

    let quoted_table = crate::http::filter_builder::quote_ident_dialect(&table_name, dialect);
    let select_list = match params
        .fields
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let cols: Vec<String> = raw
                .split(',')
                .map(str::trim)
                .filter(|c| !crate::http::filter_builder::sanitize_ident(c).is_empty())
                .map(|c| crate::http::filter_builder::quote_ident_dialect(c, dialect))
                .collect();
            if cols.is_empty() {
                "*".to_string()
            } else {
                cols.join(", ")
            }
        }
        None => "*".to_string(),
    };
    let is_mssql = dialect == "mssql" || dialect == "sqlserver";
    let fetch_limit = limit.saturating_add(1);
    let offset = if params.cursor.is_none() && params.page > 1 {
        (params.page.saturating_sub(1) as i64).saturating_mul(limit as i64)
    } else {
        0
    };
    let sql = if is_mssql {
        let order = if order_by_sql.is_empty() {
            "ORDER BY (SELECT NULL)".to_string()
        } else {
            order_by_sql
        };
        format!(
            "SELECT {} FROM {} {} {} OFFSET {} ROWS FETCH NEXT {} ROWS ONLY",
            select_list, quoted_table, final_where, order, offset, fetch_limit
        )
    } else if order_by_sql.is_empty() {
        if offset > 0 {
            format!(
                "SELECT {} FROM {} {} LIMIT {} OFFSET {}",
                select_list, quoted_table, final_where, fetch_limit, offset
            )
        } else {
            format!(
                "SELECT {} FROM {} {} LIMIT {}",
                select_list, quoted_table, final_where, fetch_limit
            )
        }
    } else if offset > 0 {
        format!(
            "SELECT {} FROM {} {} {} LIMIT {} OFFSET {}",
            select_list, quoted_table, final_where, order_by_sql, fetch_limit, offset
        )
    } else {
        format!(
            "SELECT {} FROM {} {} {} LIMIT {}",
            select_list, quoted_table, final_where, order_by_sql, fetch_limit
        )
    };

    let (result_arc, _) =
        QueryExecutionPipeline::run_query(&db_name, &sql, values, &auth, &db_cfg).await?;
    let mut result = Arc::try_unwrap(result_arc).unwrap_or_else(|arc| (*arc).clone());

    let has_more = result
        .rows
        .as_ref()
        .is_some_and(|rows| rows.len() > limit as usize);
    if has_more {
        if let Some(ref mut rows) = result.rows {
            rows.truncate(limit as usize);
        }
    }

    let mut next_cursor = None;
    if has_more {
        if let Some(ref rows) = result.rows {
            if let Some(last_row) = rows.last() {
                if let Some((ref order_col, _)) = order_col_opt {
                    if let Some(val) = last_row.get(order_col.as_str()) {
                        next_cursor = match val {
                            Value::String(s) => Some(s.clone()),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        };
                    }
                }
            }
        }
    }

    let rows_len = result.rows.as_ref().map(|r| r.len()).unwrap_or(0);

    let is_ndjson = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("ndjson"))
        .unwrap_or(false);

    let pagination_meta = serde_json::json!({
        "limit": limit,
        "has_more": has_more,
        "next_cursor": next_cursor
    });

    if is_ndjson {
        let shared_rows = Arc::new(result.rows.take().unwrap_or_default());
        let stream = crate::http::streaming::stream_ndjson_rows_shared(shared_rows);
        let body = axum::body::Body::from_stream(stream);
        axum::response::Response::builder()
            .status(axum::http::StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "application/x-ndjson")
            .header(
                axum::http::header::CACHE_CONTROL,
                "private, no-cache, must-revalidate",
            )
            .body(body)
            .map_err(|e| {
                tracing::error!("Response build error: {}", e);
                AxiomError::new(
                    "INTERNAL_ERROR",
                    "Failed to build response",
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                )
            })
    } else if params.stream == Some(true) || rows_len > 100 {
        let shared_rows = Arc::new(result.rows.take().unwrap_or_default());
        let stream = crate::http::streaming::stream_json_array_envelope_shared(
            shared_rows,
            pagination_meta,
        );
        let body = axum::body::Body::from_stream(stream);
        axum::response::Response::builder()
            .status(axum::http::StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(
                axum::http::header::CACHE_CONTROL,
                "private, no-cache, must-revalidate",
            )
            .body(body)
            .map_err(|e| {
                tracing::error!("Response build error: {}", e);
                AxiomError::new(
                    "INTERNAL_ERROR",
                    "Failed to build response",
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                )
            })
    } else {
        let rows = result.rows.take().unwrap_or_default();
        let envelope = serde_json::json!({
            "success": true,
            "data": {
                "rows": rows,
                "pagination": pagination_meta
            },
            "pagination": pagination_meta,
            "error": serde_json::Value::Null
        });
        let bytes = serde_json::to_vec(&envelope).map_err(|e| {
            tracing::error!("Serialization error: {}", e);
            AxiomError::new(
                "SERIALIZATION_FAILED",
                "Failed to serialize response",
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

        // HTTP 304 conditional validation: fast BLAKE3 ETag check
        let etag_val = format!("\"{}\"", blake3::hash(&bytes).to_hex());
        if let Some(inm) = headers
            .get(axum::http::header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
        {
            if inm.trim() == etag_val || inm.trim() == "*" {
                return axum::response::Response::builder()
                    .status(axum::http::StatusCode::NOT_MODIFIED)
                    .header(axum::http::header::ETAG, &etag_val)
                    .header(
                        axum::http::header::CACHE_CONTROL,
                        "private, no-cache, must-revalidate",
                    )
                    .body(axum::body::Body::empty())
                    .map_err(|e| {
                        AxiomError::new(
                            "RESPONSE_BUILD_FAILED",
                            &e.to_string(),
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        )
                    });
            }
        }

        axum::response::Response::builder()
            .status(axum::http::StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(axum::http::header::CONTENT_LENGTH, bytes.len().to_string())
            .header(axum::http::header::ETAG, &etag_val)
            .header(
                axum::http::header::CACHE_CONTROL,
                "private, no-cache, must-revalidate",
            )
            .body(axum::body::Body::from(bytes))
            .map_err(|e| {
                tracing::error!("Response build error: {}", e);
                AxiomError::new(
                    "INTERNAL_ERROR",
                    "Failed to build response",
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                )
            })
    }
}

pub async fn fetch_row_by_id(
    axum::extract::Path((db_name, table_name, id)): axum::extract::Path<(String, String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
) -> Result<axum::response::Response, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "SELECT")?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database engine not available",
                StatusCode::SERVICE_UNAVAILABLE,
            )
        })?;
    let dialect = engine.dialect();

    let prep_cache_key = format!("{}:{}:{}", dialect, db_name, table_name);
    let (base_sql, is_numeric) = match POINT_LOOKUP_PREPARED_CACHE.get(&prep_cache_key) {
        Some(cached) => cached.clone(),
        None => {
            let table_cols = get_cached_table_columns(&engine, &db_name, &table_name).await;
            let pk_col = if let Some(ref cols) = table_cols {
                cols.iter()
                    .find(|c| c.primary_key)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "id".to_string())
            } else {
                "id".to_string()
            };

            let numeric = table_cols
                .as_ref()
                .map(|cols| {
                    cols.iter().any(|c| {
                        c.name.eq_ignore_ascii_case(&pk_col)
                            && (c.r#type.to_lowercase().contains("int")
                                || c.r#type.to_lowercase().contains("serial")
                                || c.r#type.to_lowercase().contains("num")
                                || c.r#type.to_lowercase().contains("dec")
                                || c.r#type.to_lowercase().contains("float")
                                || c.r#type.to_lowercase().contains("double"))
                    })
                })
                .unwrap_or(false);

            let quoted_table =
                crate::http::filter_builder::quote_ident_dialect(&table_name, dialect);
            let quoted_pk = crate::http::filter_builder::quote_ident_dialect(&pk_col, dialect);

            let formatted_placeholder = if dialect == "postgres" || dialect == "any" {
                "$1"
            } else if dialect == "oracle" {
                ":1"
            } else {
                "?"
            };

            let sql = if dialect == "oracle" {
                format!(
                    "SELECT * FROM {} WHERE {} = {} AND ROWNUM <= 1",
                    quoted_table, quoted_pk, formatted_placeholder
                )
            } else {
                format!(
                    "SELECT * FROM {} WHERE {} = {} LIMIT 1",
                    quoted_table, quoted_pk, formatted_placeholder
                )
            };

            POINT_LOOKUP_PREPARED_CACHE.insert(prep_cache_key, (sql.clone(), numeric));
            (sql, numeric)
        }
    };

    let val = if is_numeric {
        if let Ok(i) = id.trim().parse::<i64>() {
            Value::Number(i.into())
        } else if let Ok(f) = id.trim().parse::<f64>() {
            serde_json::Number::from_f64(f)
                .map(Value::Number)
                .unwrap_or_else(|| Value::String(id.clone()))
        } else {
            Value::String(id.clone())
        }
    } else {
        Value::String(id.clone())
    };

    let config = axiom_core::ConfigManager::get();
    let has_rls_policy = auth
        .permissions
        .iter()
        .any(|p| p.rls_filter.as_deref().is_some_and(|f| !f.trim().is_empty()));
    let cache_enabled = config.cache.enabled && config.cache.query_cache && !has_rls_policy;
    let cache_key = if cache_enabled {
        Some(format!(
            "qc:{}:{}:id:{}:{}",
            db_name, table_name, id, auth.api_key_name
        ))
    } else {
        None
    };

    if let Some(ref key) = cache_key {
        if let Some(bytes) = axiom_cache::CacheEngine::get(key).await {
            return axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .header(axum::http::header::CONTENT_LENGTH, bytes.len().to_string())
                .header(
                    axum::http::header::CACHE_CONTROL,
                    "private, no-cache, must-revalidate",
                )
                .body(axum::body::Body::from(bytes))
                .map_err(|e| {
                    AxiomError::new(
                        "RESPONSE_BUILD_FAILED",
                        &e.to_string(),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    )
                });
        }
    }

    let final_sql = if let Some(rls_pred) =
        PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "SELECT")
    {
        if base_sql.contains(" LIMIT 1") {
            base_sql.replace(" LIMIT 1", &format!(" AND ({}) LIMIT 1", rls_pred))
        } else {
            format!("{} AND ({})", base_sql, rls_pred)
        }
    } else {
        base_sql
    };

    let result = engine
        .execute(&final_sql, &[val])
        .await
        .map_err(|e| AxiomError::new("DB_QUERY_FAILED", &e.to_string(), StatusCode::BAD_REQUEST))?;

    let row = result.rows.as_ref().and_then(|r| r.first());
    match row {
        Some(r) => {
            let envelope = serde_json::json!({
                "success": true,
                "data": r,
                "error": serde_json::Value::Null
            });
            let bytes = serde_json::to_vec(&envelope).map_err(|e| {
                AxiomError::new(
                    "SERIALIZATION_FAILED",
                    &e.to_string(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            })?;

            if let Some(ref key) = cache_key {
                axiom_cache::CacheEngine::set(
                    key,
                    bytes.clone().into(),
                    config.cache.query_results_ttl as u64,
                    axiom_cache::Durability::MemoryOnly,
                )
                .await;
            }

            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .header(axum::http::header::CONTENT_LENGTH, bytes.len().to_string())
                .header(
                    axum::http::header::CACHE_CONTROL,
                    "private, no-cache, must-revalidate",
                )
                .body(axum::body::Body::from(bytes))
                .map_err(|e| {
                    AxiomError::new(
                        "RESPONSE_BUILD_FAILED",
                        &e.to_string(),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    )
                })
        }
        None => Err(AxiomError::new(
            "NOT_FOUND",
            "Row not found",
            StatusCode::NOT_FOUND,
        )),
    }
}

pub async fn update_row_by_id(
    axum::extract::Path((db_name, table_name, id)): axum::extract::Path<(String, String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<Value>,
) -> Result<axum::Json<Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "UPDATE")?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database engine not available",
                StatusCode::SERVICE_UNAVAILABLE,
            )
        })?;
    let table_cols = get_cached_table_columns(&engine, &db_name, &table_name).await;

    let mut update_data: std::collections::HashMap<String, Value> = match payload {
        Value::Object(map) => map.into_iter().collect(),
        _ => {
            return Err(AxiomError::new(
                "BAD_REQUEST",
                "Expected JSON object for update",
                StatusCode::BAD_REQUEST,
            ))
        }
    };

    if update_data.is_empty() {
        return Err(AxiomError::new(
            "BAD_REQUEST",
            "Update requires non-empty update fields",
            StatusCode::BAD_REQUEST,
        ));
    }

    if let Some(ref cols) = table_cols {
        crate::http::filter_builder::coerce_record_values(&mut update_data, cols);
    }

    let (pk_col, id_val) = resolve_pk_col_and_value(table_cols.as_ref().map(|v| v.as_slice()), &id);
    let filter = std::collections::HashMap::from([(pk_col, id_val)]);
    let dialect = engine.dialect();
    let (mut sql, values) = crate::http::filter_builder::construct_update_dialect(
        &table_name,
        &update_data,
        &filter,
        dialect,
    );

    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "UPDATE")
    {
        append_rls_where(&mut sql, &rls_pred);
    }

    let final_sql = format_sql_placeholders_for_dialect(&sql, dialect);

    let result = engine
        .execute(&final_sql, &values)
        .await
        .map_err(|e| AxiomError::new("DB_QUERY_FAILED", &e.to_string(), StatusCode::BAD_REQUEST))?;

    // Invalidate cached point lookup and table query caches
    let config = axiom_core::ConfigManager::get();
    if config.cache.enabled && config.cache.query_cache {
        axiom_cache::CacheEngine::delete(&format!(
            "qc:{}:{}:id:{}:{}",
            db_name, table_name, id, auth.api_key_name
        ))
        .await;
    }
    invalidate_query_cache(&db_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "affected_rows": result.affected_rows,
        "data": {
            "affected_rows": result.affected_rows
        },
        "error": serde_json::Value::Null
    })))
}

pub async fn delete_row_by_id(
    axum::extract::Path((db_name, table_name, id)): axum::extract::Path<(String, String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
) -> Result<axum::Json<Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "DELETE")?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database engine not available",
                StatusCode::SERVICE_UNAVAILABLE,
            )
        })?;
    let table_cols = get_cached_table_columns(&engine, &db_name, &table_name).await;

    let (pk_col, id_val) = resolve_pk_col_and_value(table_cols.as_ref().map(|v| v.as_slice()), &id);
    let filter = std::collections::HashMap::from([(pk_col, id_val)]);
    let dialect = engine.dialect();
    let (mut sql, values) =
        crate::http::filter_builder::construct_delete_dialect(&table_name, &filter, dialect);

    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "DELETE")
    {
        append_rls_where(&mut sql, &rls_pred);
    }

    let final_sql = format_sql_placeholders_for_dialect(&sql, dialect);

    let result = engine
        .execute(&final_sql, &values)
        .await
        .map_err(|e| AxiomError::new("DB_QUERY_FAILED", &e.to_string(), StatusCode::BAD_REQUEST))?;

    // Invalidate cached point lookup and table query caches
    let config = axiom_core::ConfigManager::get();
    if config.cache.enabled && config.cache.query_cache {
        axiom_cache::CacheEngine::delete(&format!(
            "qc:{}:{}:id:{}:{}",
            db_name, table_name, id, auth.api_key_name
        ))
        .await;
    }
    invalidate_query_cache(&db_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "affected_rows": result.affected_rows,
        "data": {
            "affected_rows": result.affected_rows
        },
        "error": serde_json::Value::Null
    })))
}

pub async fn update_rows(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<crate::http::schemas::UpdateRequest>,
) -> Result<axum::Json<Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "UPDATE")?;
    let db_cfg = get_db_config(&db_name, &auth).await?;

    if payload.filter.is_empty() {
        return Err(AxiomError::new(
            "BAD_REQUEST",
            "Update requires a non-empty filter",
            StatusCode::BAD_REQUEST,
        ));
    }

    if payload.update.is_empty() {
        return Err(AxiomError::new(
            "BAD_REQUEST",
            "Update requires non-empty update fields",
            StatusCode::BAD_REQUEST,
        ));
    }

    let engine = DatabasePoolManager::get_engine(&db_name).await;
    let table_cols = if let Some(ref eng) = engine {
        get_cached_table_columns(eng, &db_name, &table_name).await
    } else {
        None
    };

    let mut filter = payload.filter;
    let mut update_data = payload.update;
    if let Some(ref cols) = table_cols {
        crate::http::filter_builder::coerce_filter_values(&mut filter, cols);
        crate::http::filter_builder::coerce_record_values(&mut update_data, cols);
    }

    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");
    let (mut sql, values) = crate::http::filter_builder::construct_update_dialect(
        &table_name,
        &update_data,
        &filter,
        dialect,
    );

    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "UPDATE")
    {
        append_rls_where(&mut sql, &rls_pred);
    }

    if sql.is_empty() || sql.ends_with("WHERE ") || sql.contains("SET  WHERE") {
        return Err(AxiomError::new(
            "BAD_REQUEST",
            "Invalid update or filter criteria",
            StatusCode::BAD_REQUEST,
        ));
    }

    let (result, _) =
        QueryExecutionPipeline::run_query(&db_name, &sql, values, &auth, &db_cfg).await?;

    invalidate_query_cache(&db_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "affected_rows": result.affected_rows,
        "data": {
            "affected_rows": result.affected_rows
        },
        "error": serde_json::Value::Null
    })))
}

pub async fn delete_rows(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<crate::http::schemas::DeleteRequest>,
) -> Result<axum::Json<Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "DELETE")?;
    let db_cfg = get_db_config(&db_name, &auth).await?;

    if payload.filter.is_empty() {
        return Err(AxiomError::new(
            "BAD_REQUEST",
            "Delete requires a non-empty filter",
            StatusCode::BAD_REQUEST,
        ));
    }

    let engine = DatabasePoolManager::get_engine(&db_name).await;
    let table_cols = if let Some(ref eng) = engine {
        get_cached_table_columns(eng, &db_name, &table_name).await
    } else {
        None
    };

    let mut filter = payload.filter;
    if let Some(ref cols) = table_cols {
        crate::http::filter_builder::coerce_filter_values(&mut filter, cols);
    }

    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");
    let (mut sql, values) =
        crate::http::filter_builder::construct_delete_dialect(&table_name, &filter, dialect);

    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "DELETE")
    {
        append_rls_where(&mut sql, &rls_pred);
    }

    if sql.ends_with("WHERE ") {
        return Err(AxiomError::new(
            "BAD_REQUEST",
            "Invalid delete filter criteria",
            StatusCode::BAD_REQUEST,
        ));
    }

    let (result, _) =
        QueryExecutionPipeline::run_query(&db_name, &sql, values, &auth, &db_cfg).await?;

    invalidate_query_cache(&db_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "affected_rows": result.affected_rows,
        "data": {
            "affected_rows": result.affected_rows
        },
        "error": serde_json::Value::Null
    })))
}

