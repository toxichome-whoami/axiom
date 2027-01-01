/*
 * Query execution pipeline with AST validation, policy enforcement, caching, and single-flight deduplication.
 * Owned by: crates/db
 */

use axum::http::StatusCode;
use serde_json::Value;
use std::sync::Arc;

use axiom_core::config::schema::DatabaseDefConfig;
use axiom_core::AuthContext;
use axiom_core::AxiomError;
use axiom_core::QueryResult;
use crate::DatabasePoolManager;
use axiom_policy::PolicyEngine;
use super::shared::*;

pub struct QueryExecutionPipeline;

impl QueryExecutionPipeline {
    /// Executes a database query through the complete pipeline: circuit breaker, cache, blacklist, AST, and engine.
    /// CONTRACT:
    ///  - Precondition: Caller holds valid AuthContext with database permissions.
    ///  - Returns `Ok((Arc<QueryResult>, Bytes))` on success.
    ///  - Throws `AxiomError` on timeout, circuit open, parse failure, or engine error.
    ///  - Side effects: Writes to cache on cacheable queries; increments circuit breaker on engine failure.
    pub async fn run_query(
        db_name: &str,
        sql: &str,
        params: Vec<Value>,
        auth: &AuthContext,
        _db_cfg: &DatabaseDefConfig,
    ) -> Result<(Arc<QueryResult>, bytes::Bytes), AxiomError> {
        // Debt #1: Fetch configuration once per request pipeline run
        let config = axiom_core::ConfigManager::get();
        if config.circuit_breaker.enabled {
            if let Some(failures) = CIRCUIT_FAILURES.get(db_name) {
                if *failures.value() as i32 >= config.circuit_breaker.failure_threshold {
                    return Err(AxiomError::new(
                        "CIRCUIT_BREAKER_OPEN",
                        "Database connection temporarily blocked due to repeated failures",
                        StatusCode::SERVICE_UNAVAILABLE,
                    ));
                }
            }
        }

        let engine = match DatabasePoolManager::get_engine(db_name).await {
            Some(eng) => eng,
            None => {
                if DatabasePoolManager::is_db_configured(db_name) {
                    if config.circuit_breaker.enabled {
                        let mut count = CIRCUIT_FAILURES.entry(db_name.to_string()).or_insert(0);
                        *count += 1;
                    }
                    return Err(AxiomError::new(
                        "DATABASE_CONNECTION_FAILED",
                        &format!("Failed to connect to database '{}'", db_name),
                        StatusCode::SERVICE_UNAVAILABLE,
                    ));
                } else {
                    return Err(AxiomError::new(
                        "DB_NOT_FOUND",
                        "Database not found",
                        StatusCode::NOT_FOUND,
                    ));
                }
            }
        };

        let is_mutation_regex = MUTATION_RE.is_match(sql);

        // Row-Level Security predicates are evaluated per request. Do not serve cached
        // results for callers with an RLS policy, because a policy change must apply at once.
        let has_rls_policy = auth
            .permissions
            .iter()
            .any(|p| p.rls_filter.as_deref().is_some_and(|f| !f.trim().is_empty()));
        let cache_enabled = config.cache.enabled && config.cache.query_cache && !has_rls_policy;
        let cache_ttl = config.cache.query_results_ttl as u64;

        // Cache key computed now using BLAKE3 to prevent dynamic heap string formatting,
        // but lookup is deferred until AFTER RBAC passes.
        // WHY: returning bytes before PolicyEngine::evaluate would silently bypass
        // permission revocations for the duration of the TTL.
        let cache_key = if cache_enabled && !is_mutation_regex {
            let mut h = blake3::Hasher::new();
            h.update(auth.api_key_name.as_bytes());
            h.update(b":");
            h.update(db_name.as_bytes());
            h.update(b":");
            h.update(sql.as_bytes());
            if !params.is_empty() {
                h.update(b":");
                let _ = serde_json::to_writer(&mut h, &params);
            }
            Some(format!("qc:{}:{}", db_name, h.finalize().to_hex()))
        } else {
            None
        };

        // Cache miss or mutation. Check AST Cache before falling back to full sqlparser.
        let dialect_name = engine.dialect();
        let trimmed_sql = sql.trim();
        let ast_cache_key = format!("{}:{}", dialect_name, trimmed_sql);

        let cached_entry = AST_CACHE.get(&ast_cache_key).map(|c| c.clone());
        let mut cached_usable = false;
        if let Some(ref cached) = cached_entry {
            for (op, tables) in &cached.operations {
                if tables.is_empty() {
                    PolicyEngine::evaluate(auth, db_name, "*", op)?;
                } else {
                    for tbl in tables {
                        PolicyEngine::evaluate(auth, db_name, tbl, op)?;
                    }
                }
            }
            // A cached SQL string has no caller-specific RLS predicates. If RLS is now active
            // for a table in this query, force a fresh parse and rewrite.
            let touches_rls = cached.operations.iter().any(|(op, tables)| {
                if tables.is_empty() {
                    PolicyEngine::get_rls_predicate(auth, db_name, "*", op).is_some()
                } else {
                    tables
                        .iter()
                        .any(|tbl| PolicyEngine::get_rls_predicate(auth, db_name, tbl, op).is_some())
                }
            });
            cached_usable = !touches_rls;
        }

        let (is_mutation, formatted_sql, multiple_statements) = if cached_usable {
            let cached = cached_entry.expect("cached entry checked as usable");
            let cow = cached
                .formatted_sql
                .clone()
                .map(std::borrow::Cow::Owned)
                .unwrap_or_else(|| std::borrow::Cow::Borrowed(sql));
            (cached.is_mutation, cow, cached.multiple_statements.clone())
        } else {
            // SECURITY: reject null bytes to prevent C/C++ driver null-termination injection
            if sql.contains('\0') {
                return Err(AxiomError::new(
                    "MALFORMED_SQL",
                    "Null bytes are not permitted in SQL statements",
                    StatusCode::BAD_REQUEST,
                ));
            }

            // For PostgreSQL dialect, replace '?' with '$1', '$2', ... placeholders before AST parsing,
            // because PostgreSQL grammar rejects raw '?' parameter placeholders.
            let parse_target_sql: std::borrow::Cow<'_, str> =
                if (dialect_name == "postgres" || dialect_name == "any") && sql.contains('?') {
                    std::borrow::Cow::Owned(format_postgres_placeholders(sql))
                } else if dialect_name == "sqlite" && sql.to_ascii_uppercase().contains("PRAGMA") {
                    std::borrow::Cow::Owned(normalize_sqlite_pragmas(sql))
                } else {
                    std::borrow::Cow::Borrowed(sql)
                };

            let ast_result = parse_sql_with_dialect(dialect_name, &parse_target_sql);

            let mut statements = ast_result.map_err(|e| {
                tracing::error!("SQL parse error: {}", e);
                AxiomError::new(
                    "SQL_PARSE_ERROR",
                    "SQL parsing failed",
                    StatusCode::BAD_REQUEST,
                )
            })?;

            // SECURITY (H-4a): single-statement only via /query. Stacked statements
            // (`SELECT â€¦; DROP â€¦`) bypass per-statement param binding and widen blast radius.
            if statements.len() > 1 {
                return Err(AxiomError::new(
                    "MULTI_STATEMENT_DENIED",
                    "Multiple SQL statements in one request are not allowed",
                    StatusCode::BAD_REQUEST,
                ));
            }

            let mut is_mutation = false;
            let mut operations = Vec::with_capacity(statements.len());

            for stmt in &statements {
                let (op, tables) = match stmt {
                    sqlparser::ast::Statement::Query(query) => {
                        let mut tbls = Vec::new();
                        collect_tables_from_query(query, &mut tbls);
                        ("SELECT", tbls)
                    }
                    sqlparser::ast::Statement::Explain { .. }
                    | sqlparser::ast::Statement::ShowVariable { .. }
                    | sqlparser::ast::Statement::ShowColumns { .. } => ("SELECT", Vec::new()),
                    sqlparser::ast::Statement::Insert(insert) => {
                        is_mutation = true;
                        let mut tbls = vec![extract_table_name(&insert.table.to_string())];
                        if let Some(source) = &insert.source {
                            let mut source_tbls = Vec::new();
                            collect_tables_from_query(source, &mut source_tbls);
                            source_tbls.sort();
                            source_tbls.dedup();
                            for s_tbl in &source_tbls {
                                PolicyEngine::evaluate(auth, db_name, s_tbl, "SELECT")?;
                            }
                            tbls.extend(source_tbls);
                        }
                        ("INSERT", tbls)
                    }
                    sqlparser::ast::Statement::Update(update) => {
                        is_mutation = true;
                        let mut tbls = Vec::new();
                        collect_tables_from_table_with_joins(&update.table, &mut tbls);
                        if tbls.is_empty() {
                            tbls.push(extract_table_name(&update.table.to_string()));
                        }
                        if let Some(selection) = &update.selection {
                            let mut subquery_tbls = Vec::new();
                            collect_tables_from_expr(selection, &mut subquery_tbls);
                            subquery_tbls.sort();
                            subquery_tbls.dedup();
                            for s_tbl in &subquery_tbls {
                                PolicyEngine::evaluate(auth, db_name, s_tbl, "SELECT")?;
                            }
                            tbls.extend(subquery_tbls);
                        }
                        ("UPDATE", tbls)
                    }
                    sqlparser::ast::Statement::Delete(delete) => {
                        is_mutation = true;
                        let mut tbls = Vec::new();
                        if let sqlparser::ast::FromTable::WithFromKeyword(from_tables) =
                            &delete.from
                        {
                            for twj in from_tables {
                                collect_tables_from_table_with_joins(twj, &mut tbls);
                            }
                        } else {
                            for name in &delete.tables {
                                tbls.push(extract_table_name(&name.to_string()));
                            }
                        };
                        if let Some(selection) = &delete.selection {
                            let mut subquery_tbls = Vec::new();
                            collect_tables_from_expr(selection, &mut subquery_tbls);
                            subquery_tbls.sort();
                            subquery_tbls.dedup();
                            for s_tbl in &subquery_tbls {
                                PolicyEngine::evaluate(auth, db_name, s_tbl, "SELECT")?;
                            }
                            tbls.extend(subquery_tbls);
                        }
                        ("DELETE", tbls)
                    }
                    sqlparser::ast::Statement::CreateTable { .. }
                    | sqlparser::ast::Statement::CreateIndex { .. }
                    | sqlparser::ast::Statement::CreateView { .. }
                    | sqlparser::ast::Statement::CreateDatabase { .. }
                    | sqlparser::ast::Statement::Drop { .. }
                    | sqlparser::ast::Statement::AlterTable { .. }
                    | sqlparser::ast::Statement::AlterIndex { .. }
                    | sqlparser::ast::Statement::AlterView { .. }
                    | sqlparser::ast::Statement::Truncate { .. }
                    | sqlparser::ast::Statement::Set(..)
                    | sqlparser::ast::Statement::Pragma { .. } => {
                        is_mutation = true;
                        ("DDL", Vec::new())
                    }
                    _ => {
                        is_mutation = true;
                        ("DENY", Vec::new())
                    }
                };

                let mut tables = tables;
                tables.sort();
                tables.dedup();

                if tables.is_empty() {
                    PolicyEngine::evaluate(auth, db_name, "*", op)?;
                } else {
                    for tbl in &tables {
                        PolicyEngine::evaluate(auth, db_name, tbl, op)?;
                    }
                }
                operations.push((op, tables));
            }

            // â”€â”€â”€ Row-Level Security (RLS) AST Predicate Pushdown â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
            // If the authenticated caller has row-level filter expressions configured
            // for any referenced table, rewrite the AST in-place to enforce row boundaries.
            // INVARIANT (SEC-1): If an RLS predicate is defined but fails to parse or extract,
            // the operation MUST fail closed with 403 Forbidden to prevent unauthorized row leakage.
            let mut rls_rewritten = false;
            for stmt in &mut statements {
                match stmt {
                    sqlparser::ast::Statement::Query(query) => {
                        let mut all_tbls = Vec::new();
                        collect_tables_from_query(query, &mut all_tbls);
                        let touches_rls = all_tbls.iter().any(|t| {
                            PolicyEngine::get_rls_predicate(auth, db_name, t, "SELECT").is_some()
                        });
                        if !touches_rls {
                            continue;
                        }
                        let rendered = query.to_string();
                        let simple = query.with.is_none()
                            && count_sql_keyword(&rendered, "SELECT") == 1
                            && match &*query.body {
                                sqlparser::ast::SetExpr::Select(sel) => {
                                    sel.from.len() == 1
                                        && sel.from[0].joins.is_empty()
                                        && matches!(
                                            sel.from[0].relation,
                                            sqlparser::ast::TableFactor::Table { .. }
                                        )
                                        && all_tbls.len() == 1
                                }
                                _ => false,
                            };
                        if !simple {
                            return Err(AxiomError::new(
                                "AUTH_FORBIDDEN",
                                "Row-level security does not allow joins, subqueries, CTEs, or multiple tables in one query",
                                StatusCode::FORBIDDEN,
                            ));
                        }
                        let tbl = match &*query.body {
                            sqlparser::ast::SetExpr::Select(sel) => {
                                table_factor_name(&sel.from[0].relation)
                            }
                            _ => None,
                        }
                        .ok_or_else(|| {
                            AxiomError::new(
                                "AUTH_FORBIDDEN",
                                "Row-level security requires a simple table query",
                                StatusCode::FORBIDDEN,
                            )
                        })?;
                        if let Some(rls_pred) =
                            PolicyEngine::get_rls_predicate(auth, db_name, &tbl, "SELECT")
                        {
                            if let sqlparser::ast::SetExpr::Select(select) = &mut *query.body {
                                let rls_expr =
                                    parse_rls_predicate_expr(dialect_name, &tbl, &rls_pred)?;
                                merge_and_selection(&mut select.selection, rls_expr);
                                rls_rewritten = true;
                            }
                        }
                    }
                    sqlparser::ast::Statement::Insert(insert) => {
                        let target = extract_table_name(&insert.table.to_string());
                        if PolicyEngine::get_rls_predicate(auth, db_name, &target, "INSERT").is_some() {
                            return Err(AxiomError::new(
                                "AUTH_FORBIDDEN",
                                "Row-level security does not allow INSERT on this table",
                                StatusCode::FORBIDDEN,
                            ));
                        }
                        if let Some(source) = &insert.source {
                            let mut source_tbls = Vec::new();
                            collect_tables_from_query(source, &mut source_tbls);
                            if source_tbls.iter().any(|t| {
                                PolicyEngine::get_rls_predicate(auth, db_name, t, "SELECT").is_some()
                            }) {
                                return Err(AxiomError::new(
                                    "AUTH_FORBIDDEN",
                                    "Row-level security does not allow INSERT from a protected table",
                                    StatusCode::FORBIDDEN,
                                ));
                            }
                        }
                    }
                    sqlparser::ast::Statement::Update(update) => {
                        let mut all_tbls = Vec::new();
                        collect_tables_from_table_with_joins(&update.table, &mut all_tbls);
                        if let Some(selection) = &update.selection {
                            collect_tables_from_expr(selection, &mut all_tbls);
                        }
                        let touches_rls = all_tbls.iter().any(|t| {
                            PolicyEngine::get_rls_predicate(auth, db_name, t, "UPDATE").is_some()
                                || PolicyEngine::get_rls_predicate(auth, db_name, t, "SELECT")
                                    .is_some()
                        });
                        if !touches_rls {
                            continue;
                        }
                        let rendered = update.to_string();
                        let simple = update.table.joins.is_empty()
                            && matches!(
                                update.table.relation,
                                sqlparser::ast::TableFactor::Table { .. }
                            )
                            && all_tbls.len() == 1
                            && count_sql_keyword(&rendered, "SELECT") == 0;
                        if !simple {
                            return Err(AxiomError::new(
                                "AUTH_FORBIDDEN",
                                "Row-level security does not allow joins, subqueries, CTEs, or multiple tables in one query",
                                StatusCode::FORBIDDEN,
                            ));
                        }
                        let tbl = table_factor_name(&update.table.relation).ok_or_else(|| {
                            AxiomError::new(
                                "AUTH_FORBIDDEN",
                                "Row-level security requires a simple table query",
                                StatusCode::FORBIDDEN,
                            )
                        })?;
                        if let Some(rls_pred) =
                            PolicyEngine::get_rls_predicate(auth, db_name, &tbl, "UPDATE")
                        {
                            let rls_expr =
                                parse_rls_predicate_expr(dialect_name, &tbl, &rls_pred)?;
                            merge_and_selection(&mut update.selection, rls_expr);
                            rls_rewritten = true;
                        }
                    }
                    sqlparser::ast::Statement::Delete(delete) => {
                        let mut all_tbls = Vec::new();
                        if let sqlparser::ast::FromTable::WithFromKeyword(from_tables) =
                            &delete.from
                        {
                            for twj in from_tables {
                                collect_tables_from_table_with_joins(twj, &mut all_tbls);
                            }
                        } else {
                            for name in &delete.tables {
                                all_tbls.push(extract_table_name(&name.to_string()));
                            }
                        }
                        if let Some(selection) = &delete.selection {
                            collect_tables_from_expr(selection, &mut all_tbls);
                        }
                        let touches_rls = all_tbls.iter().any(|t| {
                            PolicyEngine::get_rls_predicate(auth, db_name, t, "DELETE").is_some()
                                || PolicyEngine::get_rls_predicate(auth, db_name, t, "SELECT")
                                    .is_some()
                        });
                        if !touches_rls {
                            continue;
                        }
                        let rendered = delete.to_string();
                        let simple = match &delete.from {
                            sqlparser::ast::FromTable::WithFromKeyword(from_tables) => {
                                from_tables.len() == 1
                                    && from_tables[0].joins.is_empty()
                                    && matches!(
                                        from_tables[0].relation,
                                        sqlparser::ast::TableFactor::Table { .. }
                                    )
                                    && all_tbls.len() == 1
                            }
                            _ => false,
                        } && count_sql_keyword(&rendered, "SELECT") == 0;
                        if !simple {
                            return Err(AxiomError::new(
                                "AUTH_FORBIDDEN",
                                "Row-level security does not allow joins, subqueries, CTEs, or multiple tables in one query",
                                StatusCode::FORBIDDEN,
                            ));
                        }
                        let tbl = match &delete.from {
                            sqlparser::ast::FromTable::WithFromKeyword(from_tables) => {
                                table_factor_name(&from_tables[0].relation)
                            }
                            _ => None,
                        }
                        .ok_or_else(|| {
                            AxiomError::new(
                                "AUTH_FORBIDDEN",
                                "Row-level security requires a simple table query",
                                StatusCode::FORBIDDEN,
                            )
                        })?;
                        if let Some(rls_pred) =
                            PolicyEngine::get_rls_predicate(auth, db_name, &tbl, "DELETE")
                        {
                            let rls_expr =
                                parse_rls_predicate_expr(dialect_name, &tbl, &rls_pred)?;
                            merge_and_selection(&mut delete.selection, rls_expr);
                            rls_rewritten = true;
                        }
                    }
                    _ => {}
                }
            }

            let sql_for_format = if rls_rewritten && !statements.is_empty() {
                statements[0].to_string()
            } else {
                sql.to_string()
            };

            // Format placeholders based on engine dialect
            let opt_formatted_sql = if dialect_name == "sqlite"
                && sql_for_format.to_ascii_uppercase().contains("PRAGMA")
            {
                Some(normalize_sqlite_pragmas(&sql_for_format))
            } else {
                match format_sql_placeholders_for_dialect(&sql_for_format, dialect_name) {
                    std::borrow::Cow::Owned(formatted) => Some(formatted),
                    std::borrow::Cow::Borrowed(_) if rls_rewritten => Some(sql_for_format),
                    std::borrow::Cow::Borrowed(_) => None,
                }
            };

            let mult_stmts = if statements.len() > 1 {
                Some(statements.iter().map(|s| s.to_string()).collect())
            } else {
                None
            };

            let max_ast_entries = {
                let cfg = axiom_core::ConfigManager::get();
                if cfg.performance.transpiler_cache_size > 0 {
                    cfg.performance.transpiler_cache_size as usize
                } else {
                    MAX_AST_CACHE_ENTRIES
                }
            };

            // Only cache in global AST cache if not rewritten with caller-specific RLS predicates
            if !rls_rewritten {
                if AST_CACHE.len() >= max_ast_entries {
                    // Prevent permanent cache freeze: when capacity is reached, prune the oldest 25% of entries
                    let prune_count = (max_ast_entries / 4).max(1);
                    let to_remove: Vec<String> = AST_CACHE
                        .iter()
                        .take(prune_count)
                        .map(|entry| entry.key().clone())
                        .collect();
                    for k in to_remove {
                        AST_CACHE.remove(&k);
                    }
                }
                AST_CACHE.insert(
                    ast_cache_key,
                    Arc::new(CachedAstInfo {
                        is_mutation,
                        operations,
                        formatted_sql: opt_formatted_sql.clone(),
                        multiple_statements: mult_stmts.clone(),
                    }),
                );
            }

            let cow = opt_formatted_sql
                .map(std::borrow::Cow::Owned)
                .unwrap_or_else(|| std::borrow::Cow::Borrowed(sql));
            (is_mutation, cow, mult_stmts)
        };

        // Result cache lookup: only reached after PolicyEngine::evaluate passes above.
        // WHY deferred: permission revocations must take effect immediately, not after TTL.
        struct InFlightGuard<'a>(&'a str);
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                IN_FLIGHT_QUERIES.remove(self.0);
            }
        }

        let mut in_flight_tx = None;
        let mut _in_flight_guard: Option<InFlightGuard<'_>> = None;
        if !is_mutation {
            if let Some(ref key) = cache_key {
                // 1. Check L1/L2 cache first
                if let Some(bytes) = axiom_cache::CacheEngine::get(key).await {
                    // WHY: Deserializing the cached QueryResult restores the actual rows, columns, and
                    // metadata needed by callers like fetch_rows. Returning an empty dummy QueryResult
                    // caused cached queries to return 0 rows to clients.
                    let qr: QueryResult = match serde_json::from_slice(&bytes) {
                        Ok(res) => res,
                        Err(e) => {
                            tracing::warn!(
                                "Failed to deserialize cached QueryResult from bytes: {}",
                                e
                            );
                            QueryResult {
                                affected_rows: Some(0),
                                ..Default::default()
                            }
                        }
                    };
                    return Ok((Arc::new(qr), bytes));
                }

                // 2. Single-Flight coalescing: if identical query is already executing, wait for its result
                let mut follower_rx = None;
                match IN_FLIGHT_QUERIES.entry(key.clone()) {
                    dashmap::mapref::entry::Entry::Occupied(occ) => {
                        follower_rx = Some(occ.get().subscribe());
                    }
                    dashmap::mapref::entry::Entry::Vacant(vac) => {
                        let (tx, _) = tokio::sync::broadcast::channel(1);
                        vac.insert(tx.clone());
                        in_flight_tx = Some(tx);
                        _in_flight_guard = Some(InFlightGuard(key.as_str()));
                    }
                }

                if let Some(mut rx) = follower_rx {
                    if let Ok(res) = rx.recv().await {
                        return res;
                    }
                }
            }
        }

        let start_time = std::time::Instant::now();
        let exec_result: Result<QueryResult, String> = if let Some(stmt_strs) = multiple_statements
        {
            let mut last_res = None;
            let mut exec_err = None;
            for (idx, stmt_str) in stmt_strs.iter().enumerate() {
                let stmt_formatted = format_sql_placeholders_for_dialect(stmt_str, dialect_name);

                let is_last = idx == stmt_strs.len() - 1;
                let stmt_params = if is_last { params.as_slice() } else { &[] };
                match engine.execute(&stmt_formatted, stmt_params).await {
                    Ok(r) => {
                        last_res = Some(r);
                    }
                    Err(e) => {
                        exec_err = Some(e.to_string());
                        break;
                    }
                }
            }
            if let Some(err) = exec_err {
                Err(err)
            } else {
                Ok(last_res.unwrap_or_else(|| QueryResult {
                    affected_rows: Some(0),
                    ..Default::default()
                }))
            }
        } else {
            engine
                .execute(&formatted_sql, &params)
                .await
                .map_err(|e| e.to_string())
        };
        let duration_secs = start_time.elapsed().as_secs_f64();
        let op_label = if is_mutation { "MUTATION" } else { "SELECT" };
        axiom_metrics::MetricsEngine::record_db_query(db_name, op_label, duration_secs);

        let outcome: Result<(Arc<QueryResult>, bytes::Bytes), AxiomError> = match exec_result {
            Ok(res) => {
                if config.circuit_breaker.enabled {
                    CIRCUIT_FAILURES.remove(db_name);
                }
                if is_mutation {
                    axiom_cache::CacheEngine::invalidate_prefix(&format!("qc:{}:", db_name));
                }
                if res.truncated == Some(true) {
                    tracing::warn!(
                        "Database query on '{}' exceeded max row limit ({}). Results were truncated to protect server memory.",
                        db_name,
                        axiom_core::DEFAULT_MAX_QUERY_ROWS
                    );
                }
                let arc_res = Arc::new(res);
                match serde_json::to_vec(&*arc_res) {
                    Ok(b) => {
                        let json_bytes = bytes::Bytes::from(b);
                        if !is_mutation {
                            if let Some(ref key) = cache_key {
                                let durability = axiom_cache::Durability::MemoryOnly;
                                // Differentiated Negative Caching TTL:
                                // Empty results (0 rows) use negative_cache_ttl (default 5s) to absorb
                                // bursts on missing keys without polluting the bounded L1 LRU cache.
                                let is_empty = arc_res.rows.as_ref().is_none_or(|r| r.is_empty());
                                let effective_ttl = if is_empty {
                                    (config.cache.negative_cache_ttl as u64).max(1)
                                } else {
                                    cache_ttl
                                };
                                axiom_cache::CacheEngine::set(
                                    key,
                                    json_bytes.clone(),
                                    effective_ttl,
                                    durability,
                                )
                                .await;
                            }
                        }
                        Ok((arc_res, json_bytes))
                    }
                    Err(e) => {
                        tracing::error!("Serialization error: {}", e);
                        Err(AxiomError::new(
                            "SERIALIZATION_FAILED",
                            "Failed to serialize response",
                            StatusCode::INTERNAL_SERVER_ERROR,
                        ))
                    }
                }
            }
            Err(e) => {
                let err_lower = e.to_lowercase();
                let is_connection_failure = err_lower.contains("connection")
                    || err_lower.contains("refused")
                    || err_lower.contains("timed out")
                    || err_lower.contains("broken pipe")
                    || err_lower.contains("closed pool");

                if config.circuit_breaker.enabled && is_connection_failure {
                    let mut count = CIRCUIT_FAILURES.entry(db_name.to_string()).or_insert(0);
                    *count += 1;
                }
                tracing::error!("Database query failed on '{}': {}", db_name, e);

                let (status, err_code, client_msg) = if is_connection_failure {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "DB_CONNECTION_FAILED",
                        format!("Upstream database unavailable: {}", sanitize_db_error(&e)),
                    )
                } else {
                    (
                        StatusCode::BAD_REQUEST,
                        "DB_QUERY_FAILED",
                        sanitize_db_error(&e),
                    )
                };

                Err(AxiomError::new(err_code, &client_msg, status))
            }
        };

        // Complete Single-Flight by broadcasting to followers and removing entry
        drop(_in_flight_guard);
        if let Some(tx) = in_flight_tx {
            if tx.receiver_count() > 0 {
                let _ = tx.send(outcome.clone());
            }
        }

        outcome
    }
}

