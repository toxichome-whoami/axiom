static POINT_LOOKUP_PREPARED_CACHE: once_cell::sync::Lazy<
    dashmap::DashMap<String, (String, bool)>,
> = once_cell::sync::Lazy::new(dashmap::DashMap::new);
/*
 * Database HTTP API route handlers, AST validation, and query execution pipeline.
 * Owned by: api/database
 * Key deps: axum, sqlparser, axiom_db::pool, axiom_db::engines, axiom_policy::PolicyEngine
 * Invariants: Uncached queries parse through dialect AST parser; PolicyEngine evaluates table-level RBAC on every operation.
 * Last structural change: Phase 2 integrating PolicyEngine authorization across queries, tables, and CRUD endpoints.
 */

use axum::http::StatusCode;
use serde_json::Value;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axiom_core::config::schema::DatabaseDefConfig;
use axiom_core::AuthContext;
use axiom_core::AxiomError;
use axiom_core::QueryResult;
use axiom_db::DatabasePoolManager;
use axiom_policy::PolicyEngine;

// Consecutive execution failure counter per database alias for circuit breaker (Debt #4 fix).
static CIRCUIT_FAILURES: once_cell::sync::Lazy<dashmap::DashMap<String, u32>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

// Type alias for broadcast channel results to simplify complex nested types.
type InFlightResult = Result<(Arc<QueryResult>, bytes::Bytes), AxiomError>;
type InFlightQueriesMap = dashmap::DashMap<String, tokio::sync::broadcast::Sender<InFlightResult>>;

// Single-Flight in-flight query deduplication registry.
// WHY: Coalesces concurrent identical queries into one DB execution to prevent Cache Stampede and penetration storms.
static IN_FLIGHT_QUERIES: once_cell::sync::Lazy<InFlightQueriesMap> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

// Fast heuristic regex to skip cache key allocation on obvious mutation statements.
static MUTATION_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    regex::Regex::new(
        r"(?i)\b(INSERT|UPDATE|DELETE|DROP|CREATE|ALTER|TRUNCATE|REPLACE|GRANT|REVOKE|PRAGMA)\b",
    )
    .unwrap()
});

static PRAGMA_ON_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    regex::Regex::new(r"(?i)\bPRAGMA\s+([a-zA-Z0-9_]+)\s*=\s*(ON|YES)\b").unwrap()
});

static PRAGMA_OFF_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    regex::Regex::new(r"(?i)\bPRAGMA\s+([a-zA-Z0-9_]+)\s*=\s*(OFF|NO)\b").unwrap()
});

/// Normalizes SQLite PRAGMA statements with keyword values (e.g. `PRAGMA foreign_keys = OFF` / `ON`)
/// into standard numeric pragma assignments (`PRAGMA foreign_keys = 0` / `1`).
/// In SQLite grammar, ON/YES == 1 and OFF/NO == 0.
/// This prevents sqlparser-rs from rejecting ON/OFF keywords as "Expected: a concrete value".
pub fn normalize_sqlite_pragmas(sql: &str) -> String {
    let replaced_off = PRAGMA_OFF_RE.replace_all(sql, "PRAGMA $1 = 0");
    PRAGMA_ON_RE
        .replace_all(&replaced_off, "PRAGMA $1 = 1")
        .into_owned()
}

/// Precomputed AST analysis and formatted query statement for fast-path execution.
#[derive(Clone, Debug)]
pub struct CachedAstInfo {
    pub is_mutation: bool,
    pub operations: Vec<(&'static str, Vec<String>)>,
    pub formatted_sql: Option<String>,
    pub multiple_statements: Option<Vec<String>>,
}

/// Bounded AST metadata cache mapping "{dialect}:{sql}" -> CachedAstInfo.
/// Avoids repeated sqlparser allocations and AST tree traversals on frequent parameterized queries.
static AST_CACHE: once_cell::sync::Lazy<dashmap::DashMap<String, Arc<CachedAstInfo>>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

const MAX_AST_CACHE_ENTRIES: usize = 4096;

type CachedSchemaEntry = (Arc<Vec<axiom_core::ColumnInfo>>, i64);

/// In-memory schema catalog caching table column definitions: "{db_name}:{table_name}" -> (Arc<Vec<ColumnInfo>>, expires_at_unix)
/// Eliminates redundant database-level information_schema roundtrips and zero-copy schema reuse on CRUD hot-paths.
static SCHEMA_CATALOG: once_cell::sync::Lazy<dashmap::DashMap<String, CachedSchemaEntry>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

const SCHEMA_CACHE_TTL_SECS: i64 = 300; // 5-minute in-memory schema TTL

/// Retrieves cached column schema or introspects the database lazily.
pub async fn get_cached_table_columns(
    engine: &std::sync::Arc<dyn axiom_db::DatabaseEngine>,
    db_name: &str,
    table_name: &str,
) -> Option<Arc<Vec<axiom_core::ColumnInfo>>> {
    let key = format!("{}:{}", db_name, table_name);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    if let Some(entry) = SCHEMA_CATALOG.get(&key) {
        if entry.1 > now {
            return Some(entry.0.clone());
        }
    }

    if let Ok(cols) = engine.describe_table(table_name).await {
        const MAX_SCHEMA_ENTRIES: usize = 1024;
        if SCHEMA_CATALOG.len() >= MAX_SCHEMA_ENTRIES {
            let stale_keys: Vec<String> = SCHEMA_CATALOG
                .iter()
                .filter(|entry| entry.value().1 <= now)
                .take(128)
                .map(|e| e.key().clone())
                .collect();
            for k in stale_keys {
                SCHEMA_CATALOG.remove(&k);
            }
        }
        let arc_cols = Arc::new(cols);
        SCHEMA_CATALOG.insert(key, (arc_cols.clone(), now + SCHEMA_CACHE_TTL_SECS));
        Some(arc_cols)
    } else {
        None
    }
}

/// Evicts a table's schema from the in-memory catalog (e.g. after DDL alterations).
pub fn invalidate_table_schema(db_name: &str, table_name: &str) {
    let key = format!("{}:{}", db_name, table_name);
    SCHEMA_CATALOG.remove(&key);
}

/// Flushes all in-memory AST query plans and cached table schema definitions.
pub fn flush_database_caches() {
    AST_CACHE.clear();
    SCHEMA_CATALOG.clear();
}

pub async fn warm_cache_from_turso(entries: Vec<(String, bytes::Bytes, i64)>) {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    for (key, bytes, expires_at) in entries {
        let remaining = expires_at - now_unix;
        if remaining > 0 {
            axiom_cache::CacheEngine::set(
                &key,
                bytes,
                remaining as u64,
                axiom_cache::Durability::MemoryOnly,
            )
            .await;
        }
    }
}

pub struct QueryExecutionPipeline;

fn extract_table_name(raw: &str) -> String {
    let clean = raw
        .trim()
        .trim_matches('"')
        .trim_matches('`')
        .trim_matches('\'');
    if let Some((_, right)) = clean.rsplit_once('.') {
        right.trim_matches('"').trim_matches('`').to_string()
    } else {
        clean.to_string()
    }
}

fn collect_tables_from_factor(factor: &sqlparser::ast::TableFactor, tables: &mut Vec<String>) {
    match factor {
        sqlparser::ast::TableFactor::Table { name, .. } => {
            tables.push(extract_table_name(&name.to_string()));
        }
        sqlparser::ast::TableFactor::Derived { subquery, .. } => {
            collect_tables_from_query(subquery, tables);
        }
        sqlparser::ast::TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            collect_tables_from_table_with_joins(table_with_joins, tables);
        }
        _ => {}
    }
}

fn collect_tables_from_table_with_joins(
    twj: &sqlparser::ast::TableWithJoins,
    tables: &mut Vec<String>,
) {
    collect_tables_from_factor(&twj.relation, tables);
    for join in &twj.joins {
        collect_tables_from_factor(&join.relation, tables);
    }
}

fn collect_tables_from_expr(expr: &sqlparser::ast::Expr, tables: &mut Vec<String>) {
    match expr {
        sqlparser::ast::Expr::Subquery(query) => {
            collect_tables_from_query(query, tables);
        }
        sqlparser::ast::Expr::InSubquery { subquery, expr, .. } => {
            collect_tables_from_expr(expr, tables);
            collect_tables_from_query(subquery, tables);
        }
        sqlparser::ast::Expr::Exists { subquery, .. } => {
            collect_tables_from_query(subquery, tables);
        }
        sqlparser::ast::Expr::BinaryOp { left, right, .. } => {
            collect_tables_from_expr(left, tables);
            collect_tables_from_expr(right, tables);
        }
        sqlparser::ast::Expr::UnaryOp { expr, .. } => {
            collect_tables_from_expr(expr, tables);
        }
        sqlparser::ast::Expr::Nested(inner) => {
            collect_tables_from_expr(inner, tables);
        }
        sqlparser::ast::Expr::InList { expr, list, .. } => {
            collect_tables_from_expr(expr, tables);
            for item in list {
                collect_tables_from_expr(item, tables);
            }
        }
        sqlparser::ast::Expr::Between {
            expr, low, high, ..
        } => {
            collect_tables_from_expr(expr, tables);
            collect_tables_from_expr(low, tables);
            collect_tables_from_expr(high, tables);
        }
        sqlparser::ast::Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            if let Some(op) = operand {
                collect_tables_from_expr(op, tables);
            }
            for cw in conditions {
                collect_tables_from_expr(&cw.condition, tables);
                collect_tables_from_expr(&cw.result, tables);
            }
            if let Some(el) = else_result {
                collect_tables_from_expr(el, tables);
            }
        }
        _ => {}
    }
}

fn collect_tables_from_set_expr(expr: &sqlparser::ast::SetExpr, tables: &mut Vec<String>) {
    match expr {
        sqlparser::ast::SetExpr::Select(select) => {
            for twj in &select.from {
                collect_tables_from_table_with_joins(twj, tables);
            }
            for item in &select.projection {
                match item {
                    sqlparser::ast::SelectItem::UnnamedExpr(e)
                    | sqlparser::ast::SelectItem::ExprWithAlias { expr: e, .. } => {
                        collect_tables_from_expr(e, tables);
                    }
                    _ => {}
                }
            }
            if let Some(selection) = &select.selection {
                collect_tables_from_expr(selection, tables);
            }
            if let Some(having) = &select.having {
                collect_tables_from_expr(having, tables);
            }
        }
        sqlparser::ast::SetExpr::Query(q) => {
            collect_tables_from_query(q, tables);
        }
        sqlparser::ast::SetExpr::SetOperation { left, right, .. } => {
            collect_tables_from_set_expr(left, tables);
            collect_tables_from_set_expr(right, tables);
        }
        _ => {}
    }
}

fn collect_tables_from_query(query: &sqlparser::ast::Query, tables: &mut Vec<String>) {
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            collect_tables_from_query(&cte.query, tables);
        }
    }
    collect_tables_from_set_expr(&query.body, tables);
}

fn sanitize_db_error(raw_err: &str) -> String {
    // SECURITY (M-5): never reflect driver internals (table/column/constraint,
    // dialect version) to clients/LLMs. Full error goes to tracing only.
    // In debug builds keep detail for developers; in prod return generic.
    #[cfg(debug_assertions)]
    {
        let mut msg = raw_err.trim();
        while let Some(rest) = msg
            .strip_prefix("Execution error: ")
            .or_else(|| msg.strip_prefix("error returned from database: "))
            .or_else(|| msg.strip_prefix("Database error: "))
        {
            msg = rest.trim();
        }
        if msg.is_empty() {
            "Database query execution failed".to_string()
        } else {
            msg.chars().take(300).collect()
        }
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = raw_err;
        "Database query execution failed".to_string()
    }
}

/// Replaces unquoted '?' parameter placeholders with '$1', '$2', ... for PostgreSQL grammar.
/// Invariant: Respects single-quoted strings ('...'), double-quoted identifiers ("..."),
/// dollar-quoted strings ($$...$$, $tag$...$tag$), line comments (-- ...), block comments (/* ... */),
/// and PostgreSQL JSONB operators (?|, ?&) to prevent corrupting literal text and operators.
/// Preserves multibyte UTF-8 characters without byte-level corruption or unsafe transmutation.
pub fn format_postgres_placeholders(sql: &str) -> String {
    if !sql.contains('?') {
        return sql.to_string();
    }
    use std::fmt::Write;
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 16);
    let mut param_idx = 1;
    let mut last_copied = 0;

    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut dollar_quote_tag: Option<&[u8]> = None;

    let mut i = 0;
    while i < len {
        let b = bytes[i];
        let next_b = if i + 1 < len {
            Some(bytes[i + 1])
        } else {
            None
        };

        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }

        if in_block_comment {
            if b == b'*' && next_b == Some(b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        if let Some(tag) = dollar_quote_tag {
            let tag_len = tag.len();
            if i + tag_len <= len && &bytes[i..i + tag_len] == tag {
                dollar_quote_tag = None;
                i += tag_len;
            } else {
                i += 1;
            }
            continue;
        }

        if in_single_quote {
            if b == b'\'' {
                if next_b == Some(b'\'') {
                    i += 2;
                    continue;
                } else {
                    in_single_quote = false;
                }
            }
            i += 1;
            continue;
        }

        if in_double_quote {
            if b == b'"' {
                if next_b == Some(b'"') {
                    i += 2;
                    continue;
                } else {
                    in_double_quote = false;
                }
            }
            i += 1;
            continue;
        }

        if b == b'-' && next_b == Some(b'-') {
            in_line_comment = true;
            i += 2;
            continue;
        }

        if b == b'/' && next_b == Some(b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }

        if b == b'$' {
            let mut j = i + 1;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j < len && bytes[j] == b'$' {
                let tag = &bytes[i..=j];
                dollar_quote_tag = Some(tag);
                i = j + 1;
                continue;
            }
        }

        if b == b'\'' {
            in_single_quote = true;
            i += 1;
            continue;
        }

        if b == b'"' {
            in_double_quote = true;
            i += 1;
            continue;
        }

        if b == b'?' {
            if next_b == Some(b'|') || next_b == Some(b'&') {
                i += 1;
                continue;
            }
            out.push_str(&sql[last_copied..i]);
            let _ = write!(out, "${}", param_idx);
            param_idx += 1;
            i += 1;
            last_copied = i;
            continue;
        }

        i += 1;
    }

    out.push_str(&sql[last_copied..len]);
    out
}

/// Converts positional '?' placeholders into Oracle-style positional bind markers (:1, :2, ...)
/// Invariant: Respects single-quoted strings ('...'), double-quoted identifiers ("..."),
/// line comments (-- ...), and block comments (/* ... */).
/// Preserves multibyte UTF-8 characters without byte-level corruption.
pub fn format_oracle_placeholders(sql: &str) -> String {
    if !sql.contains('?') {
        return sql.to_string();
    }
    use std::fmt::Write;
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 16);
    let mut param_idx = 1;
    let mut last_copied = 0;

    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    let mut i = 0;
    while i < len {
        let b = bytes[i];
        let next_b = if i + 1 < len {
            Some(bytes[i + 1])
        } else {
            None
        };

        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }

        if in_block_comment {
            if b == b'*' && next_b == Some(b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        if in_single_quote {
            if b == b'\'' {
                if next_b == Some(b'\'') {
                    i += 2;
                    continue;
                } else {
                    in_single_quote = false;
                }
            }
            i += 1;
            continue;
        }

        if in_double_quote {
            if b == b'"' {
                if next_b == Some(b'"') {
                    i += 2;
                    continue;
                } else {
                    in_double_quote = false;
                }
            }
            i += 1;
            continue;
        }

        if b == b'-' && next_b == Some(b'-') {
            in_line_comment = true;
            i += 2;
            continue;
        }

        if b == b'/' && next_b == Some(b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }

        if b == b'\'' {
            in_single_quote = true;
            i += 1;
            continue;
        }

        if b == b'"' {
            in_double_quote = true;
            i += 1;
            continue;
        }

        if b == b'?' {
            out.push_str(&sql[last_copied..i]);
            let _ = write!(out, ":{}", param_idx);
            param_idx += 1;
            i += 1;
            last_copied = i;
            continue;
        }

        i += 1;
    }

    out.push_str(&sql[last_copied..len]);
    out
}

fn parse_sql_with_dialect(
    dialect_name: &str,
    sql: &str,
) -> Result<Vec<sqlparser::ast::Statement>, sqlparser::parser::ParserError> {
    if dialect_name == "postgres" {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, sql)
    } else if dialect_name == "clickhouse" {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::ClickHouseDialect {}, sql)
    } else if dialect_name == "mssql" {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::MsSqlDialect {}, sql)
    } else if dialect_name == "mysql" {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::MySqlDialect {}, sql)
    } else if dialect_name == "sqlite" {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::SQLiteDialect {}, sql)
    } else if dialect_name == "snowflake" {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::SnowflakeDialect {}, sql)
    } else {
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::GenericDialect {}, sql)
    }
}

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

        let cache_enabled = config.cache.enabled && config.cache.query_cache;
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
                if let Ok(p_str) = serde_json::to_string(&params) {
                    h.update(p_str.as_bytes());
                }
            }
            Some(format!("qc:{}:{}", db_name, h.finalize().to_hex()))
        } else {
            None
        };

        // Cache miss or mutation. Check AST Cache before falling back to full sqlparser.
        let dialect_name = engine.dialect();
        let trimmed_sql = sql.trim();
        let ast_cache_key = format!("{}:{}", dialect_name, trimmed_sql);

        let (is_mutation, formatted_sql, multiple_statements) = if let Some(cached) =
            AST_CACHE.get(&ast_cache_key)
        {
            for (op, tables) in &cached.operations {
                if tables.is_empty() {
                    PolicyEngine::evaluate(auth, db_name, "*", op)?;
                } else {
                    for tbl in tables {
                        PolicyEngine::evaluate(auth, db_name, tbl, op)?;
                    }
                }
            }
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
            // (`SELECT …; DROP …`) bypass per-statement param binding and widen blast radius.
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

            // ─── Row-Level Security (RLS) AST Predicate Pushdown ───────────
            // If the authenticated caller has row-level filter expressions configured
            // for any referenced table, rewrite the AST in-place to enforce row boundaries.
            // INVARIANT (SEC-1): If an RLS predicate is defined but fails to parse or extract,
            // the operation MUST fail closed with 403 Forbidden to prevent unauthorized row leakage.
            let mut rls_rewritten = false;
            for stmt in &mut statements {
                match stmt {
                    sqlparser::ast::Statement::Query(query) => {
                        if let sqlparser::ast::SetExpr::Select(select) = &mut *query.body {
                            for twj in &select.from {
                                let tbl = extract_table_name(&twj.relation.to_string());
                                if let Some(rls_pred) =
                                    PolicyEngine::get_rls_predicate(auth, db_name, &tbl, "SELECT")
                                {
                                    let mut rls_stmts = parse_sql_with_dialect(
                                        dialect_name,
                                        &format!("SELECT 1 WHERE ({})", rls_pred),
                                    ).map_err(|e| {
                                        AxiomError::new(
                                            "AUTH_FORBIDDEN",
                                            &format!("Invalid Row-Level Security predicate for table '{}': {}", tbl, e),
                                            StatusCode::FORBIDDEN,
                                        )
                                    })?;
                                    if let Some(sqlparser::ast::Statement::Query(rls_q)) =
                                        rls_stmts.pop()
                                    {
                                        if let sqlparser::ast::SetExpr::Select(rls_sel) =
                                            *rls_q.body
                                        {
                                            if let Some(rls_expr) = rls_sel.selection {
                                                select.selection = match select.selection.take() {
                                                    Some(existing) => {
                                                        Some(sqlparser::ast::Expr::BinaryOp {
                                                            left: Box::new(existing),
                                                            op: sqlparser::ast::BinaryOperator::And,
                                                            right: Box::new(rls_expr),
                                                        })
                                                    }
                                                    None => Some(rls_expr),
                                                };
                                                rls_rewritten = true;
                                            }
                                        }
                                    } else {
                                        return Err(AxiomError::new(
                                            "AUTH_FORBIDDEN",
                                            &format!("Malformed Row-Level Security predicate for table '{}'", tbl),
                                            StatusCode::FORBIDDEN,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    sqlparser::ast::Statement::Update(update) => {
                        let tbl = extract_table_name(&update.table.to_string());
                        if let Some(rls_pred) =
                            PolicyEngine::get_rls_predicate(auth, db_name, &tbl, "UPDATE")
                        {
                            let mut rls_stmts = parse_sql_with_dialect(
                                dialect_name,
                                &format!("SELECT 1 WHERE ({})", rls_pred),
                            )
                            .map_err(|e| {
                                AxiomError::new(
                                    "AUTH_FORBIDDEN",
                                    &format!(
                                        "Invalid Row-Level Security predicate for table '{}': {}",
                                        tbl, e
                                    ),
                                    StatusCode::FORBIDDEN,
                                )
                            })?;
                            if let Some(sqlparser::ast::Statement::Query(rls_q)) = rls_stmts.pop() {
                                if let sqlparser::ast::SetExpr::Select(rls_sel) = *rls_q.body {
                                    if let Some(rls_expr) = rls_sel.selection {
                                        update.selection = match update.selection.take() {
                                            Some(existing) => {
                                                Some(sqlparser::ast::Expr::BinaryOp {
                                                    left: Box::new(existing),
                                                    op: sqlparser::ast::BinaryOperator::And,
                                                    right: Box::new(rls_expr),
                                                })
                                            }
                                            None => Some(rls_expr),
                                        };
                                        rls_rewritten = true;
                                    }
                                }
                            } else {
                                return Err(AxiomError::new(
                                    "AUTH_FORBIDDEN",
                                    &format!(
                                        "Malformed Row-Level Security predicate for table '{}'",
                                        tbl
                                    ),
                                    StatusCode::FORBIDDEN,
                                ));
                            }
                        }
                    }
                    sqlparser::ast::Statement::Delete(delete) => {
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
                        }
                        for tbl in &tbls {
                            if let Some(rls_pred) =
                                PolicyEngine::get_rls_predicate(auth, db_name, tbl, "DELETE")
                            {
                                let mut rls_stmts = parse_sql_with_dialect(
                                    dialect_name,
                                    &format!("SELECT 1 WHERE ({})", rls_pred),
                                ).map_err(|e| {
                                    AxiomError::new(
                                        "AUTH_FORBIDDEN",
                                        &format!("Invalid Row-Level Security predicate for table '{}': {}", tbl, e),
                                        StatusCode::FORBIDDEN,
                                    )
                                })?;
                                if let Some(sqlparser::ast::Statement::Query(rls_q)) =
                                    rls_stmts.pop()
                                {
                                    if let sqlparser::ast::SetExpr::Select(rls_sel) = *rls_q.body {
                                        if let Some(rls_expr) = rls_sel.selection {
                                            delete.selection = match delete.selection.take() {
                                                Some(existing) => {
                                                    Some(sqlparser::ast::Expr::BinaryOp {
                                                        left: Box::new(existing),
                                                        op: sqlparser::ast::BinaryOperator::And,
                                                        right: Box::new(rls_expr),
                                                    })
                                                }
                                                None => Some(rls_expr),
                                            };
                                            rls_rewritten = true;
                                        }
                                    }
                                } else {
                                    return Err(AxiomError::new(
                                        "AUTH_FORBIDDEN",
                                        &format!(
                                            "Malformed Row-Level Security predicate for table '{}'",
                                            tbl
                                        ),
                                        StatusCode::FORBIDDEN,
                                    ));
                                }
                            }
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
            let opt_formatted_sql = if (dialect_name == "postgres" || dialect_name == "any")
                && sql_for_format.contains('?')
            {
                Some(format_postgres_placeholders(&sql_for_format))
            } else if dialect_name == "oracle" && sql_for_format.contains('?') {
                Some(format_oracle_placeholders(&sql_for_format))
            } else if dialect_name == "sqlite"
                && sql_for_format.to_ascii_uppercase().contains("PRAGMA")
            {
                Some(normalize_sqlite_pragmas(&sql_for_format))
            } else if rls_rewritten {
                Some(sql_for_format)
            } else {
                None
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
        let mut in_flight_tx = None;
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
                let stmt_formatted = if (dialect_name == "postgres" || dialect_name == "any")
                    && stmt_str.contains('?')
                {
                    format_postgres_placeholders(stmt_str)
                } else if dialect_name == "oracle" && stmt_str.contains('?') {
                    format_oracle_placeholders(stmt_str)
                } else {
                    stmt_str.clone()
                };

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
        crate::metrics::MetricsEngine::record_db_query(db_name, op_label, duration_secs);

        let outcome: Result<(Arc<QueryResult>, bytes::Bytes), AxiomError> = match exec_result {
            Ok(res) => {
                if config.circuit_breaker.enabled {
                    CIRCUIT_FAILURES.remove(db_name);
                }
                if is_mutation {
                    axiom_cache::CacheEngine::invalidate_prefix(&format!("qc:{}:", db_name));
                    axiom_cache::CacheEngine::invalidate_prefix("qc:");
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
        if let Some(ref key) = cache_key {
            IN_FLIGHT_QUERIES.remove(key);
            if let Some(tx) = in_flight_tx {
                if tx.receiver_count() > 0 {
                    let _ = tx.send(outcome.clone());
                }
            }
        }

        outcome
    }
}

pub async fn get_db_config(
    db_name: &str,
    auth: &AuthContext,
) -> Result<DatabaseDefConfig, AxiomError> {
    let allowed = if auth.is_session && auth.role.as_deref() != Some("custom") {
        true
    } else if !auth.permissions.is_empty() {
        auth.permissions
            .iter()
            .any(|p| p.database == "*" || p.database.eq_ignore_ascii_case(db_name))
    } else if auth.is_session {
        false
    } else {
        auth.db_scope
            .iter()
            .any(|s| s == "*" || s.eq_ignore_ascii_case(db_name))
    };

    if !allowed {
        return Err(AxiomError::new(
            "AUTH_SCOPE_DENIED",
            &format!("API key does not have access to database '{}'", db_name),
            StatusCode::FORBIDDEN,
        ));
    }

    if let Some(snap_db) = axiom_metadata::snapshot::get_snapshot()
        .databases
        .get(db_name)
    {
        Ok(DatabaseDefConfig {
            url: snap_db.url.clone(),
            pool_min: snap_db.pool_min as i32,
            pool_max: snap_db.pool_max as i32,
            ..Default::default()
        })
    } else {
        Err(AxiomError::new(
            "DB_NOT_FOUND",
            "Database not found",
            StatusCode::NOT_FOUND,
        ))
    }
}

pub async fn list_tables(
    axum::extract::Path(db_name): axum::extract::Path<String>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::extract::Query(params): axum::extract::Query<crate::database::schemas::ListTablesParams>,
) -> Result<axum::Json<Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, "*", "SELECT")?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new("DB_NOT_FOUND", "Database not found", StatusCode::NOT_FOUND)
        })?;

    let limit = params.limit.clamp(1, 500) as usize;
    match engine.list_tables(params.cursor, limit).await {
        Ok(tables) => {
            let mut next_cursor = None;
            if !tables.is_empty() && tables.len() == limit {
                if let Some(last_table) = tables.last() {
                    next_cursor = Some(last_table.name.clone());
                }
            }

            let filtered_tables: Vec<_> = tables
                .into_iter()
                .filter(|t| PolicyEngine::can_access_table(&auth, &db_name, &t.name))
                .collect();

            let pagination = serde_json::json!({
                "limit": limit,
                "has_more": next_cursor.is_some(),
                "next_cursor": next_cursor
            });

            Ok(axum::Json(serde_json::json!({
                "success": true,
                "data": {
                    "database": db_name,
                    "tables": filtered_tables,
                    "pagination": pagination,
                },
                "pagination": pagination,
                "error": serde_json::Value::Null
            })))
        }
        Err(e) => {
            tracing::error!("Database list tables failed: {}", e);
            Err(AxiomError::new(
                "DB_QUERY_FAILED",
                "Database query execution failed",
                StatusCode::INTERNAL_SERVER_ERROR,
            ))
        }
    }
}

pub async fn insert_rows(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<crate::database::schemas::InsertRequest>,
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
            crate::database::filter_builder::coerce_record_values(row, cols);
        }
    }

    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");

    // Dynamically build a parameterized multi-insert query from the provided rows.
    let first_row = &rows_to_insert[0];
    let column_pairs: Vec<(&String, String)> = first_row
        .keys()
        .map(|k| {
            (
                k,
                crate::database::filter_builder::quote_ident_dialect(k, dialect),
            )
        })
        .collect();
    let cols_str = column_pairs
        .iter()
        .map(|(_, col)| col.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    let quoted_table = crate::database::filter_builder::quote_ident_dialect(&table_name, dialect);

    let (sql, all_params) = if column_pairs.is_empty() || cols_str.is_empty() {
        let sql = match dialect {
            "mysql" => format!("INSERT INTO {} () VALUES ()", quoted_table),
            _ => format!("INSERT INTO {} DEFAULT VALUES", quoted_table),
        };
        (sql, Vec::new())
    } else {
        let mut all_params = Vec::new();
        let mut values_strings = Vec::new();

        for row in &rows_to_insert {
            let mut row_placeholders = Vec::new();
            for (raw_k, _) in &column_pairs {
                let val = row.get(*raw_k).unwrap_or(&Value::Null);
                all_params.push(val.clone());
                row_placeholders.push("?");
            }
            values_strings.push(format!("({})", row_placeholders.join(", ")));
        }

        let sql = format!(
            "INSERT INTO {} ({}) VALUES {}",
            quoted_table,
            cols_str,
            values_strings.join(", ")
        );
        (sql, all_params)
    };

    let (result, _) =
        QueryExecutionPipeline::run_query(&db_name, &sql, all_params, &auth, &db_cfg).await?;

    axiom_cache::CacheEngine::invalidate_prefix(&format!("qc:{}:", db_name));
    axiom_cache::CacheEngine::invalidate_prefix("qc:");

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "affected_rows": result.affected_rows,
        "data": {
            "affected_rows": result.affected_rows
        },
        "error": serde_json::Value::Null
    })))
}

pub async fn fetch_rows(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    headers: axum::http::HeaderMap,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::extract::Query(params): axum::extract::Query<crate::database::schemas::FetchRowsParams>,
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
                crate::database::filter_builder::coerce_filter_values(&mut filter_json, cols);
            }
            let (clause, mut vals) =
                crate::database::filter_builder::build_where_clause_dialect(&filter_json, dialect);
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
        let quoted_col = crate::database::filter_builder::quote_ident_dialect(sort_col, dialect);
        let raw_col = crate::database::filter_builder::sanitize_ident(sort_col).into_owned();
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
                crate::database::filter_builder::quote_ident_dialect(&sort_col, dialect);
            let raw_col = crate::database::filter_builder::sanitize_ident(&sort_col).into_owned();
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
            let quoted_col = crate::database::filter_builder::quote_ident_dialect("id", dialect);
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
            let quoted_col = crate::database::filter_builder::quote_ident_dialect(raw_col, dialect);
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

    let quoted_table = crate::database::filter_builder::quote_ident_dialect(&table_name, dialect);
    let is_mssql = dialect == "mssql" || dialect == "sqlserver";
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
            "SELECT * FROM {} {} {} OFFSET {} ROWS FETCH NEXT {} ROWS ONLY",
            quoted_table, final_where, order, offset, limit
        )
    } else if order_by_sql.is_empty() {
        if offset > 0 {
            format!(
                "SELECT * FROM {} {} LIMIT {} OFFSET {}",
                quoted_table, final_where, limit, offset
            )
        } else {
            format!(
                "SELECT * FROM {} {} LIMIT {}",
                quoted_table, final_where, limit
            )
        }
    } else if offset > 0 {
        format!(
            "SELECT * FROM {} {} {} LIMIT {} OFFSET {}",
            quoted_table, final_where, order_by_sql, limit, offset
        )
    } else {
        format!(
            "SELECT * FROM {} {} {} LIMIT {}",
            quoted_table, final_where, order_by_sql, limit
        )
    };

    let (result_arc, _) =
        QueryExecutionPipeline::run_query(&db_name, &sql, values, &auth, &db_cfg).await?;
    let mut result = Arc::try_unwrap(result_arc).unwrap_or_else(|arc| (*arc).clone());

    let mut next_cursor = None;
    if let Some(ref rows) = result.rows {
        if !rows.is_empty() && rows.len() == limit as usize {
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
        "has_more": next_cursor.is_some(),
        "next_cursor": next_cursor
    });

    if is_ndjson {
        let shared_rows = Arc::new(result.rows.take().unwrap_or_default());
        let stream = crate::database::streaming::stream_ndjson_rows_shared(shared_rows);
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
        let stream = crate::database::streaming::stream_json_array_envelope_shared(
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
                crate::database::filter_builder::quote_ident_dialect(&table_name, dialect);
            let quoted_pk = crate::database::filter_builder::quote_ident_dialect(&pk_col, dialect);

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
    let cache_enabled = config.cache.enabled && config.cache.query_cache;
    let cache_key = if cache_enabled {
        Some(format!(
            "qc:{}:{}:{}:id:{}",
            auth.api_key_name, db_name, table_name, id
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

    let pk_col = if let Some(ref cols) = table_cols {
        cols.iter()
            .find(|c| c.primary_key)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "id".to_string())
    } else {
        "id".to_string()
    };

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
        crate::database::filter_builder::coerce_record_values(&mut update_data, cols);
    }

    let is_numeric = table_cols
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

    let id_val = if is_numeric {
        if let Ok(i) = id.trim().parse::<i64>() {
            Value::Number(i.into())
        } else {
            Value::String(id.clone())
        }
    } else {
        Value::String(id.clone())
    };

    let filter = std::collections::HashMap::from([(pk_col, id_val)]);
    let dialect = engine.dialect();
    let (mut sql, values) = crate::database::filter_builder::construct_update_dialect(
        &table_name,
        &update_data,
        &filter,
        dialect,
    );

    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "UPDATE")
    {
        if sql.contains(" WHERE ") {
            sql = format!("{} AND ({})", sql, rls_pred);
        } else {
            sql = format!("{} WHERE ({})", sql, rls_pred);
        }
    }

    let final_sql = if (dialect == "postgres" || dialect == "any") && sql.contains('?') {
        format_postgres_placeholders(&sql)
    } else if dialect == "oracle" && sql.contains('?') {
        format_oracle_placeholders(&sql)
    } else {
        sql
    };

    let result = engine
        .execute(&final_sql, &values)
        .await
        .map_err(|e| AxiomError::new("DB_QUERY_FAILED", &e.to_string(), StatusCode::BAD_REQUEST))?;

    // Invalidate cached point lookup and table query caches
    let config = axiom_core::ConfigManager::get();
    if config.cache.enabled && config.cache.query_cache {
        axiom_cache::CacheEngine::delete(&format!(
            "qc:{}:{}:{}:id:{}",
            auth.api_key_name, db_name, table_name, id
        ))
        .await;
    }
    axiom_cache::CacheEngine::invalidate_prefix(&format!("qc:{}:", db_name));
    axiom_cache::CacheEngine::invalidate_prefix("qc:");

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

    let pk_col = if let Some(ref cols) = table_cols {
        cols.iter()
            .find(|c| c.primary_key)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "id".to_string())
    } else {
        "id".to_string()
    };

    let is_numeric = table_cols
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

    let id_val = if is_numeric {
        if let Ok(i) = id.trim().parse::<i64>() {
            Value::Number(i.into())
        } else {
            Value::String(id.clone())
        }
    } else {
        Value::String(id.clone())
    };

    let filter = std::collections::HashMap::from([(pk_col, id_val)]);
    let dialect = engine.dialect();
    let (mut sql, values) =
        crate::database::filter_builder::construct_delete_dialect(&table_name, &filter, dialect);

    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "DELETE")
    {
        if sql.contains(" WHERE ") {
            sql = format!("{} AND ({})", sql, rls_pred);
        } else {
            sql = format!("{} WHERE ({})", sql, rls_pred);
        }
    }

    let final_sql = if (dialect == "postgres" || dialect == "any") && sql.contains('?') {
        format_postgres_placeholders(&sql)
    } else if dialect == "oracle" && sql.contains('?') {
        format_oracle_placeholders(&sql)
    } else {
        sql
    };

    let result = engine
        .execute(&final_sql, &values)
        .await
        .map_err(|e| AxiomError::new("DB_QUERY_FAILED", &e.to_string(), StatusCode::BAD_REQUEST))?;

    // Invalidate cached point lookup and table query caches
    let config = axiom_core::ConfigManager::get();
    if config.cache.enabled && config.cache.query_cache {
        axiom_cache::CacheEngine::delete(&format!(
            "qc:{}:{}:{}:id:{}",
            auth.api_key_name, db_name, table_name, id
        ))
        .await;
    }
    axiom_cache::CacheEngine::invalidate_prefix(&format!("qc:{}:", db_name));
    axiom_cache::CacheEngine::invalidate_prefix("qc:");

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
    axum::Json(payload): axum::Json<crate::database::schemas::UpdateRequest>,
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
        crate::database::filter_builder::coerce_filter_values(&mut filter, cols);
        crate::database::filter_builder::coerce_record_values(&mut update_data, cols);
    }

    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");
    let (mut sql, values) = crate::database::filter_builder::construct_update_dialect(
        &table_name,
        &update_data,
        &filter,
        dialect,
    );

    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "UPDATE")
    {
        if sql.contains(" WHERE ") {
            sql = format!("{} AND ({})", sql, rls_pred);
        } else {
            sql = format!("{} WHERE ({})", sql, rls_pred);
        }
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

    axiom_cache::CacheEngine::invalidate_prefix(&format!("qc:{}:", db_name));
    axiom_cache::CacheEngine::invalidate_prefix("qc:");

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
    axum::Json(payload): axum::Json<crate::database::schemas::DeleteRequest>,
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
        crate::database::filter_builder::coerce_filter_values(&mut filter, cols);
    }

    let dialect = engine.as_ref().map(|e| e.dialect()).unwrap_or("postgres");
    let (mut sql, values) =
        crate::database::filter_builder::construct_delete_dialect(&table_name, &filter, dialect);

    if let Some(rls_pred) = PolicyEngine::get_rls_predicate(&auth, &db_name, &table_name, "DELETE")
    {
        if sql.contains(" WHERE ") {
            sql = format!("{} AND ({})", sql, rls_pred);
        } else {
            sql = format!("{} WHERE ({})", sql, rls_pred);
        }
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

    axiom_cache::CacheEngine::invalidate_prefix(&format!("qc:{}:", db_name));
    axiom_cache::CacheEngine::invalidate_prefix("qc:");

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "affected_rows": result.affected_rows,
        "data": {
            "affected_rows": result.affected_rows
        },
        "error": serde_json::Value::Null
    })))
}

pub async fn describe_table(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
) -> Result<axum::Json<serde_json::Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "SELECT")?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database not found",
                axum::http::StatusCode::NOT_FOUND,
            )
        })?;

    let columns = if let Some(cols) = get_cached_table_columns(&engine, &db_name, &table_name).await
    {
        cols
    } else {
        Arc::new(engine.describe_table(&table_name).await.map_err(|e| {
            tracing::error!("Describe failed: {}", e);
            AxiomError::new(
                "DESCRIBE_FAILED",
                "Failed to retrieve table schema",
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?)
    };

    let foreign_keys = engine.get_foreign_keys(&table_name).await.map_err(|e| {
        tracing::error!("FK fetch failed: {}", e);
        AxiomError::new(
            "FK_FETCH_FAILED",
            "Failed to retrieve foreign keys",
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "data": {
            "database": db_name,
            "table": table_name,
            "columns": columns,
            "foreign_keys": foreign_keys
        },
        "error": serde_json::Value::Null
    })))
}

const MAX_DATA_TYPE_LEN: usize = 64;
const MAX_DEFAULT_VALUE_LEN: usize = 128;
const MAX_CHECK_EXPR_LEN: usize = 512;

/// SECURITY (H-4b): validate `add_column` free-text DDL fragments before they reach
/// engine string interpolation. Column names are sanitized downstream; these are not.
fn validate_add_column_payload(
    payload: &axiom_core::CreateColumnRequest,
) -> Result<(), AxiomError> {
    let bad = |msg: &str| AxiomError::new("BAD_COLUMN_DEF", msg, StatusCode::BAD_REQUEST);
    // data_type allowlist: base type + optional (N[,M]) / length. No statement chars.
    let dt = payload.data_type.trim();
    if dt.is_empty() || dt.len() > MAX_DATA_TYPE_LEN {
        return Err(bad("Invalid data_type"));
    }
    let dt_up = dt.to_ascii_uppercase();
    const BASES: &[&str] = &[
        "TEXT",
        "VARCHAR",
        "CHAR",
        "NVARCHAR",
        "NCHAR",
        "INT",
        "INTEGER",
        "BIGINT",
        "SMALLINT",
        "TINYINT",
        "BOOLEAN",
        "BOOL",
        "BIT",
        "FLOAT",
        "REAL",
        "DOUBLE",
        "DECIMAL",
        "NUMERIC",
        "DATE",
        "TIME",
        "TIMESTAMP",
        "DATETIME",
        "DATETIME2",
        "BLOB",
        "BYTEA",
        "JSON",
        "JSONB",
        "UUID",
        "SERIAL",
        "BIGSERIAL",
    ];
    let base_ok = BASES
        .iter()
        .any(|b| dt_up == *b || dt_up.starts_with(&format!("{}(", b)));
    // Allow e.g. VARCHAR(255), DECIMAL(10,2), CHAR(1)
    let paren_ok = if dt.contains('(') {
        let mut chars = dt.chars();
        chars.all(|c| {
            c.is_alphanumeric() || c == '(' || c == ')' || c == ',' || c == ' ' || c == '.'
        }) && dt.ends_with(')')
            && !dt.contains(';')
    } else {
        true
    };
    if !base_ok || !paren_ok || dt.contains(';') || dt.contains("--") || dt.contains("/*") {
        return Err(bad("Invalid data_type"));
    }
    // default_value: literals only (numbers, bools, quoted strings, CURRENT_*).
    if let Some(def) = payload.default_value.as_deref() {
        let d = def.trim();
        if d.len() > MAX_DEFAULT_VALUE_LEN
            || d.contains(';')
            || d.contains("--")
            || d.contains("/*")
        {
            return Err(bad("Invalid default_value"));
        }
        let du = d.to_ascii_uppercase();
        let literal_ok = du == "NULL"
            || du == "TRUE"
            || du == "FALSE"
            || du == "CURRENT_TIMESTAMP"
            || du == "CURRENT_DATE"
            || du == "CURRENT_TIME"
            || du == "NOW()"
            || d.parse::<f64>().is_ok()
            || (d.starts_with('\'') && d.ends_with('\'') && d.len() >= 2);
        if !literal_ok {
            return Err(bad("Invalid default_value"));
        }
    }
    if let Some(check) = payload.check_expression.as_deref() {
        if check.len() > MAX_CHECK_EXPR_LEN
            || check.contains(';')
            || check.contains("--")
            || check.contains("/*")
        {
            return Err(bad("Invalid check_expression"));
        }
    }
    if let Some(fk) = payload.foreign_key.as_ref() {
        for action in [&fk.on_update, &fk.on_delete].into_iter().flatten() {
            let a = action.trim().to_ascii_uppercase();
            if !matches!(
                a.as_str(),
                "CASCADE" | "SET NULL" | "SET DEFAULT" | "RESTRICT" | "NO ACTION"
            ) {
                return Err(bad("Invalid foreign key action"));
            }
        }
    }
    Ok(())
}

pub async fn add_column(
    axum::extract::Path((db_name, table_name)): axum::extract::Path<(String, String)>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<axiom_core::CreateColumnRequest>,
) -> Result<axum::Json<serde_json::Value>, AxiomError> {
    // Check DDL permissions for role
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "DDL")?;
    validate_add_column_payload(&payload)?;
    let _db_cfg = get_db_config(&db_name, &auth).await?;

    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database not found",
                axum::http::StatusCode::NOT_FOUND,
            )
        })?;

    engine
        .add_column(&table_name, &payload)
        .await
        .map_err(|e| {
            tracing::error!("Add column failed: {}", e);
            AxiomError::new(
                "ADD_COLUMN_FAILED",
                "Failed to add column",
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    // Invalidate cached schema so subsequent queries observe the new column definition
    invalidate_table_schema(&db_name, &table_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "data": {
            "database": db_name,
            "table": table_name,
            "column": payload.name
        },
        "error": serde_json::Value::Null
    })))
}

/// Drops a column from a table using a RESTful path parameter.
/// CONTRACT:
///  - Precondition: Valid AuthContext with DDL permission; valid database, table, and column names.
///  - Sanitizes column name to [a-zA-Z0-9_].
///  - Side effects: Invalidates cached schema for the table.
pub async fn drop_column(
    axum::extract::Path((db_name, table_name, column_name)): axum::extract::Path<(
        String,
        String,
        String,
    )>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
) -> Result<axum::Json<serde_json::Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "DDL")?;

    let clean: String = column_name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if clean.is_empty() || clean != column_name {
        return Err(AxiomError::new(
            "INVALID_COLUMN_NAME",
            "Column name must contain only alphanumeric characters and underscores",
            axum::http::StatusCode::BAD_REQUEST,
        ));
    }

    let _db_cfg = get_db_config(&db_name, &auth).await?;
    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database not found",
                axum::http::StatusCode::NOT_FOUND,
            )
        })?;

    engine.drop_column(&table_name, &clean).await.map_err(|e| {
        tracing::error!("Drop column failed: {}", e);
        AxiomError::new(
            "DROP_COLUMN_FAILED",
            "Failed to drop column",
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    invalidate_table_schema(&db_name, &table_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "data": {
            "database": db_name,
            "table": table_name,
            "column": clean
        },
        "error": serde_json::Value::Null
    })))
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ModifyColumnPayload {
    #[serde(default)]
    pub new_name: Option<String>,
    #[serde(default)]
    pub data_type: Option<String>,
}

/// Modifies a column's name or datatype using a canonical RESTful path parameter.
/// CONTRACT:
///  - Precondition: Valid AuthContext with DDL permission; valid database, table, and column names.
///  - Target column is identified by path `:column_name`.
///  - Sanitizes existing and new column names to [a-zA-Z0-9_].
///  - Side effects: Invalidates cached schema for the table.
pub async fn modify_column(
    axum::extract::Path((db_name, table_name, column_name)): axum::extract::Path<(
        String,
        String,
        String,
    )>,
    axum::extract::Extension(auth): axum::extract::Extension<AuthContext>,
    axum::Json(payload): axum::Json<ModifyColumnPayload>,
) -> Result<axum::Json<serde_json::Value>, AxiomError> {
    PolicyEngine::evaluate(&auth, &db_name, &table_name, "DDL")?;

    let clean_name: String = column_name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if clean_name.is_empty() || clean_name != column_name {
        return Err(AxiomError::new(
            "INVALID_COLUMN_NAME",
            "Column name must contain only alphanumeric characters and underscores",
            axum::http::StatusCode::BAD_REQUEST,
        ));
    }

    let mut clean_new_opt = None;
    if let Some(ref new_name) = payload.new_name {
        let clean_new: String = new_name
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if clean_new.is_empty() || clean_new != *new_name {
            return Err(AxiomError::new(
                "INVALID_COLUMN_NAME",
                "New column name must contain only alphanumeric characters and underscores",
                axum::http::StatusCode::BAD_REQUEST,
            ));
        }
        clean_new_opt = Some(clean_new);
    }

    if clean_new_opt.is_none() && payload.data_type.is_none() {
        return Err(AxiomError::new(
            "INVALID_PAYLOAD",
            "Either new_name or data_type must be specified to modify a column",
            axum::http::StatusCode::BAD_REQUEST,
        ));
    }

    let req = axiom_core::ModifyColumnRequest {
        name: clean_name.clone(),
        new_name: clean_new_opt.clone(),
        data_type: payload.data_type.clone(),
    };

    let _db_cfg = get_db_config(&db_name, &auth).await?;
    let engine = DatabasePoolManager::get_engine(&db_name)
        .await
        .ok_or_else(|| {
            AxiomError::new(
                "DB_NOT_FOUND",
                "Database not found",
                axum::http::StatusCode::NOT_FOUND,
            )
        })?;

    engine.modify_column(&table_name, &req).await.map_err(|e| {
        tracing::error!("Modify column failed: {}", e);
        AxiomError::new(
            "MODIFY_COLUMN_FAILED",
            "Failed to modify column",
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    invalidate_table_schema(&db_name, &table_name);

    Ok(axum::Json(serde_json::json!({
        "success": true,
        "data": {
            "database": db_name,
            "table": table_name,
            "column": clean_name,
            "new_name": clean_new_opt,
            "data_type": payload.data_type
        },
        "error": serde_json::Value::Null
    })))
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_multi_statement_sqlparser() {
        let sql = "CREATE TABLE customers (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(100) NOT NULL); INSERT INTO customers (name) VALUES ('Alice'); SELECT * FROM customers;";
        let stmts = sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::MySqlDialect {}, sql)
            .unwrap();
        assert_eq!(stmts.len(), 3);
        assert_eq!(stmts[0].to_string(), "CREATE TABLE customers (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(100) NOT NULL)");
        assert_eq!(
            stmts[1].to_string(),
            "INSERT INTO customers (name) VALUES ('Alice')"
        );
        assert_eq!(stmts[2].to_string(), "SELECT * FROM customers");
    }

    #[test]
    fn test_drop_and_set_parse() {
        let sql1 = "SET FOREIGN_KEY_CHECKS = 0;\nDROP TABLE foo;";
        let res1 = sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::MySqlDialect {}, sql1);
        assert!(res1.is_ok());
        assert_eq!(res1.unwrap().len(), 2);

        let sql2 = "DROP TABLE IF EXISTS a, b;\nDROP TABLE c;";
        let res2 = sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::MySqlDialect {}, sql2);
        assert!(res2.is_ok());
        assert_eq!(res2.unwrap().len(), 2);

        let sql3 =
            "PRAGMA foreign_keys = OFF;\nDROP TABLE IF EXISTS payments;\nPRAGMA foreign_keys = ON;";
        let normalized3 = super::normalize_sqlite_pragmas(sql3);
        assert_eq!(
            normalized3,
            "PRAGMA foreign_keys = 0;\nDROP TABLE IF EXISTS payments;\nPRAGMA foreign_keys = 1;"
        );
        let res3 = sqlparser::parser::Parser::parse_sql(
            &sqlparser::dialect::SQLiteDialect {},
            &normalized3,
        );
        assert!(
            res3.is_ok(),
            "PRAGMA normalization should parse successfully: {:?}",
            res3.err()
        );
        assert_eq!(res3.unwrap().len(), 3);
    }

    #[test]
    fn test_ast_cache_hit_and_consistency() {
        let sql = "SELECT id, name, email FROM users WHERE status = ? AND active = true";
        let cache_key = format!("postgres:{}", sql);

        let info = std::sync::Arc::new(super::CachedAstInfo {
            is_mutation: false,
            operations: vec![("SELECT", vec!["users".to_string()])],
            formatted_sql: Some(
                "SELECT id, name, email FROM users WHERE status = $1 AND active = true".to_string(),
            ),
            multiple_statements: None,
        });

        super::AST_CACHE.insert(cache_key.clone(), info);
        let cached = super::AST_CACHE
            .get(&cache_key)
            .expect("cached AST entry should exist");
        assert!(!cached.is_mutation);
        assert_eq!(cached.operations[0].0, "SELECT");
        assert_eq!(cached.operations[0].1, vec!["users".to_string()]);
        assert_eq!(
            cached.formatted_sql.as_deref(),
            Some("SELECT id, name, email FROM users WHERE status = $1 AND active = true")
        );
    }

    #[tokio::test]
    async fn test_in_flight_queries_deduplication() {
        use std::sync::Arc;
        let test_key = "test_user:test_db:SELECT 1:[]".to_string();

        // 1. First caller becomes leader and registers in IN_FLIGHT_QUERIES
        let (tx, _) = tokio::sync::broadcast::channel(1);
        super::IN_FLIGHT_QUERIES.insert(test_key.clone(), tx.clone());

        // 2. Second concurrent caller subscribes as follower
        let mut follower_rx = super::IN_FLIGHT_QUERIES.get(&test_key).unwrap().subscribe();

        // 3. Leader completes DB execution and broadcasts result
        let mock_result: Result<
            (Arc<axiom_core::QueryResult>, bytes::Bytes),
            axiom_core::AxiomError,
        > = Ok((
            Arc::new(axiom_core::QueryResult::default()),
            bytes::Bytes::from("{\"rows\":[]}"),
        ));

        let _ = tx.send(mock_result);
        super::IN_FLIGHT_QUERIES.remove(&test_key);

        // 4. Follower receives exact leader outcome without duplicate execution
        let received = follower_rx
            .recv()
            .await
            .expect("follower should receive broadcast");
        assert!(received.is_ok());
        let (_, bytes) = received.unwrap();
        assert_eq!(bytes, bytes::Bytes::from("{\"rows\":[]}"));
        assert!(super::IN_FLIGHT_QUERIES.get(&test_key).is_none());
    }

    #[test]
    fn test_negative_caching_ttl_differentiation() {
        let empty_result = axiom_core::QueryResult {
            rows: Some(vec![]),
            ..Default::default()
        };
        let populated_result = axiom_core::QueryResult {
            rows: Some(vec![serde_json::json!({"id": 1})]),
            ..Default::default()
        };

        let normal_ttl = 60u64;
        let negative_ttl = 5u64;

        let is_empty_1 = empty_result.rows.as_ref().is_none_or(|r| r.is_empty());
        let effective_ttl_1 = if is_empty_1 { negative_ttl } else { normal_ttl };
        assert_eq!(effective_ttl_1, 5);

        let is_empty_2 = populated_result.rows.as_ref().is_none_or(|r| r.is_empty());
        let effective_ttl_2 = if is_empty_2 { negative_ttl } else { normal_ttl };
        assert_eq!(effective_ttl_2, 60);
    }

    #[test]
    fn test_parse_update_reproduction() {
        let sql = "UPDATE customers SET email = ? WHERE id = ?";
        use std::fmt::Write;
        let mut formatted = String::new();
        let mut idx = 1;
        for c in sql.chars() {
            if c == '?' {
                let _ = write!(formatted, "${}", idx);
                idx += 1;
            } else {
                formatted.push(c);
            }
        }
        let res = sqlparser::parser::Parser::parse_sql(
            &sqlparser::dialect::PostgreSqlDialect {},
            &formatted,
        );
        assert!(res.is_ok(), "Failed to parse: {:?}", res.err());
    }

    #[test]
    fn test_format_postgres_placeholders_advanced() {
        use super::format_postgres_placeholders;

        // 1. Basic replacement
        let basic = "SELECT * FROM users WHERE id = ? AND email = ?";
        assert_eq!(
            format_postgres_placeholders(basic),
            "SELECT * FROM users WHERE id = $1 AND email = $2"
        );

        // 2. Preserves single quotes and double quotes with question marks
        let quotes = "SELECT 'Is this a question?' AS \"col?\" WHERE val = ?";
        assert_eq!(
            format_postgres_placeholders(quotes),
            "SELECT 'Is this a question?' AS \"col?\" WHERE val = $1"
        );

        // 3. Preserves line and block comments with question marks
        let comments = "SELECT 1 -- Comment with ?\n/* Block with ? */ WHERE id = ?";
        assert_eq!(
            format_postgres_placeholders(comments),
            "SELECT 1 -- Comment with ?\n/* Block with ? */ WHERE id = $1"
        );

        // 4. Preserves dollar-quoted strings ($$ and $tag$)
        let dollar = "SELECT $$Why? Because!$$, $fn$function body with ? mark$fn$ WHERE x = ?";
        assert_eq!(
            format_postgres_placeholders(dollar),
            "SELECT $$Why? Because!$$, $fn$function body with ? mark$fn$ WHERE x = $1"
        );

        // 5. Preserves PostgreSQL JSONB operators (?| and ?&)
        let jsonb = "SELECT * FROM logs WHERE data ?| array['a', 'b'] AND data ?& array['c'] AND status = ?";
        assert_eq!(format_postgres_placeholders(jsonb), "SELECT * FROM logs WHERE data ?| array['a', 'b'] AND data ?& array['c'] AND status = $1");

        // 6. Preserves multibyte UTF-8 characters without byte-level corruption
        let utf8_sql = "SELECT 'Café', '日本語', '🚀' WHERE name = 'München' AND id = ?;";
        assert_eq!(
            format_postgres_placeholders(utf8_sql),
            "SELECT 'Café', '日本語', '🚀' WHERE name = 'München' AND id = $1;"
        );
    }

    #[test]
    fn test_format_oracle_placeholders_advanced() {
        use super::format_oracle_placeholders;

        // 1. Basic positional binds
        let basic = "SELECT * FROM employees WHERE id = ? AND department_id = ?";
        assert_eq!(
            format_oracle_placeholders(basic),
            "SELECT * FROM employees WHERE id = :1 AND department_id = :2"
        );

        // 2. Preserves literal quotes and comments
        let quotes = "SELECT 'Is this ?' AS \"q?\" FROM dual WHERE x = ?";
        assert_eq!(
            format_oracle_placeholders(quotes),
            "SELECT 'Is this ?' AS \"q?\" FROM dual WHERE x = :1"
        );

        // 3. Preserves multibyte UTF-8 characters without byte-level corruption
        let utf8_sql = "SELECT 'Café', '日本語' FROM dual WHERE name = 'München' AND id = ?";
        assert_eq!(
            format_oracle_placeholders(utf8_sql),
            "SELECT 'Café', '日本語' FROM dual WHERE name = 'München' AND id = :1"
        );
    }

    #[test]
    fn test_parse_snowflake_and_oracle_dialects() {
        use super::parse_sql_with_dialect;

        let sf_sql = "SELECT id, payload:user:name::string FROM events WHERE id > 10";
        let sf_res = parse_sql_with_dialect("snowflake", sf_sql);
        assert!(
            sf_res.is_ok(),
            "Snowflake SQL failed to parse: {:?}",
            sf_res.err()
        );

        let ora_sql = "SELECT table_name FROM user_tables WHERE table_name = 'TEST'";
        let ora_res = parse_sql_with_dialect("oracle", ora_sql);
        assert!(
            ora_res.is_ok(),
            "Oracle SQL failed to parse: {:?}",
            ora_res.err()
        );
    }

    #[test]
    fn test_subquery_table_extraction() {
        use super::collect_tables_from_query;

        let sql = "SELECT u.id, (SELECT count(*) FROM orders o WHERE o.user_id = u.id) as cnt FROM users u WHERE u.id IN (SELECT user_id FROM audit_log WHERE level = 'admin') AND EXISTS (SELECT 1 FROM permissions p WHERE p.user_id = u.id)";
        let stmts =
            sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::GenericDialect {}, sql)
                .unwrap();
        if let sqlparser::ast::Statement::Query(q) = &stmts[0] {
            let mut tables = Vec::new();
            collect_tables_from_query(q, &mut tables);
            tables.sort();
            tables.dedup();
            assert_eq!(tables, vec!["audit_log", "orders", "permissions", "users"]);
        } else {
            panic!("Expected query");
        }
    }
}
