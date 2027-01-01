pub(super) static POINT_LOOKUP_PREPARED_CACHE: once_cell::sync::Lazy<
    dashmap::DashMap<String, (String, bool)>,
> = once_cell::sync::Lazy::new(dashmap::DashMap::new);
/*
 * Database HTTP API route handlers, AST validation, and query execution pipeline.
 * Owned by: crates/db
 * Key deps: axum, sqlparser, crate::pool, crate::engines, axiom_policy::PolicyEngine
 * Invariants: Uncached queries parse through dialect AST parser; PolicyEngine evaluates table-level RBAC on every operation.
 * Last structural change: Phase 2 integrating PolicyEngine authorization across queries, tables, and CRUD endpoints.
 */

use axum::http::StatusCode;
use serde_json::Value;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axiom_core::AxiomError;
use axiom_core::QueryResult;

// Consecutive execution failure counter per database alias for circuit breaker (Debt #4 fix).
pub(super) static CIRCUIT_FAILURES: once_cell::sync::Lazy<dashmap::DashMap<String, u32>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

// Type alias for broadcast channel results to simplify complex nested types.
type InFlightResult = Result<(Arc<QueryResult>, bytes::Bytes), AxiomError>;
type InFlightQueriesMap = dashmap::DashMap<String, tokio::sync::broadcast::Sender<InFlightResult>>;

// Single-Flight in-flight query deduplication registry.
// WHY: Coalesces concurrent identical queries into one DB execution to prevent Cache Stampede and penetration storms.
pub(super) static IN_FLIGHT_QUERIES: once_cell::sync::Lazy<InFlightQueriesMap> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

// Fast heuristic regex to skip cache key allocation on obvious mutation statements.
pub(super) static MUTATION_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    regex::Regex::new(
        r"(?i)\b(INSERT|UPDATE|DELETE|DROP|CREATE|ALTER|TRUNCATE|REPLACE|GRANT|REVOKE|PRAGMA)\b",
    )
    .unwrap()
});

pub(super) static PRAGMA_ON_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    regex::Regex::new(r"(?i)\bPRAGMA\s+([a-zA-Z0-9_]+)\s*=\s*(ON|YES)\b").unwrap()
});

pub(super) static PRAGMA_OFF_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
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
pub(super) static AST_CACHE: once_cell::sync::Lazy<dashmap::DashMap<String, Arc<CachedAstInfo>>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

pub(super) const MAX_AST_CACHE_ENTRIES: usize = 4096;

type CachedSchemaEntry = (Arc<Vec<axiom_core::ColumnInfo>>, i64);

/// In-memory schema catalog caching table column definitions: "{db_name}:{table_name}" -> (Arc<Vec<ColumnInfo>>, expires_at_unix)
/// Eliminates redundant database-level information_schema roundtrips and zero-copy schema reuse on CRUD hot-paths.
pub(super) static SCHEMA_CATALOG: once_cell::sync::Lazy<dashmap::DashMap<String, CachedSchemaEntry>> =
    once_cell::sync::Lazy::new(dashmap::DashMap::new);

pub(super) const SCHEMA_CACHE_TTL_SECS: i64 = 300; // 5-minute in-memory schema TTL

/// Retrieves cached column schema or introspects the database lazily.
pub async fn get_cached_table_columns(
    engine: &std::sync::Arc<dyn crate::DatabaseEngine>,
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
            let mut stale_keys: Vec<String> = SCHEMA_CATALOG
                .iter()
                .filter(|entry| entry.value().1 <= now)
                .take(128)
                .map(|e| e.key().clone())
                .collect();
            if stale_keys.is_empty() {
                stale_keys = SCHEMA_CATALOG
                    .iter()
                    .take(128)
                    .map(|e| e.key().clone())
                    .collect();
            }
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
    let prep_prefix = format!("{}:{}:", db_name, table_name);
    POINT_LOOKUP_PREPARED_CACHE.retain(|k, _| !k.starts_with(&prep_prefix));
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



pub(super) fn extract_table_name(raw: &str) -> String {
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

/// Returns the table name for a plain table factor, ignoring any alias.
pub(super) fn table_factor_name(factor: &sqlparser::ast::TableFactor) -> Option<String> {
    match factor {
        sqlparser::ast::TableFactor::Table { name, .. } => {
            Some(extract_table_name(&name.to_string()))
        }
        _ => None,
    }
}

/// Counts whole-word occurrences of a SQL keyword in a rendered statement.
/// Used to fail closed when an RLS-protected statement contains nested SELECTs.
pub(super) fn count_sql_keyword(sql: &str, keyword: &str) -> usize {
    let upper = sql.to_ascii_uppercase();
    let needle = keyword.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let mut count = 0usize;
    let mut start = 0usize;
    while let Some(pos) = upper[start..].find(&needle) {
        let idx = start + pos;
        let end = idx + needle.len();
        let before_ok = idx == 0 || !(bytes[idx - 1].is_ascii_alphanumeric() || bytes[idx - 1] == b'_');
        let after_ok = end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            count += 1;
        }
        start = end.max(idx + 1);
    }
    count
}

pub(super) fn collect_tables_from_factor(factor: &sqlparser::ast::TableFactor, tables: &mut Vec<String>) {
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

pub(super) fn collect_tables_from_table_with_joins(
    twj: &sqlparser::ast::TableWithJoins,
    tables: &mut Vec<String>,
) {
    collect_tables_from_factor(&twj.relation, tables);
    for join in &twj.joins {
        collect_tables_from_factor(&join.relation, tables);
    }
}

pub(super) fn collect_tables_from_expr(expr: &sqlparser::ast::Expr, tables: &mut Vec<String>) {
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

pub(super) fn collect_tables_from_set_expr(expr: &sqlparser::ast::SetExpr, tables: &mut Vec<String>) {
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

pub(super) fn collect_tables_from_query(query: &sqlparser::ast::Query, tables: &mut Vec<String>) {
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            collect_tables_from_query(&cte.query, tables);
        }
    }
    collect_tables_from_set_expr(&query.body, tables);
}

pub(super) fn sanitize_db_error(raw_err: &str) -> String {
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
/// Converts positional '?' placeholders into dialect-specific positional bind markers (`$1` or `:1`).
/// Respects single-quoted strings, double-quoted identifiers, line/block comments, and optional dollar-quoted strings.
pub(super) fn format_positional_placeholders(
    sql: &str,
    prefix: char,
    handle_dollar_quotes: bool,
    preserve_pg_jsonb_ops: bool,
) -> String {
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
        let next_b = bytes.get(i + 1).copied();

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
                }
                in_single_quote = false;
            }
            i += 1;
            continue;
        }

        if in_double_quote {
            if b == b'"' {
                if next_b == Some(b'"') {
                    i += 2;
                    continue;
                }
                in_double_quote = false;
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

        if handle_dollar_quotes && b == b'$' {
            let mut j = i + 1;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j < len && bytes[j] == b'$' {
                dollar_quote_tag = Some(&bytes[i..=j]);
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
            if preserve_pg_jsonb_ops && (next_b == Some(b'|') || next_b == Some(b'&')) {
                i += 1;
                continue;
            }
            out.push_str(&sql[last_copied..i]);
            let _ = write!(out, "{}{}", prefix, param_idx);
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

/// Converts positional '?' placeholders into PostgreSQL-style positional parameters ($1, $2, ...).
pub fn format_postgres_placeholders(sql: &str) -> String {
    format_positional_placeholders(sql, '$', true, true)
}

/// Converts positional '?' placeholders into Oracle-style positional bind markers (:1, :2, ...).
pub fn format_oracle_placeholders(sql: &str) -> String {
    format_positional_placeholders(sql, ':', false, false)
}

/// Formats `?` placeholders in SQL for the target database dialect, borrowing when no rewrite is needed.
pub(super) fn format_sql_placeholders_for_dialect<'a>(
    sql: &'a str,
    dialect: &str,
) -> std::borrow::Cow<'a, str> {
    if !sql.contains('?') {
        return std::borrow::Cow::Borrowed(sql);
    }
    if dialect == "postgres" || dialect == "any" {
        std::borrow::Cow::Owned(format_postgres_placeholders(sql))
    } else if dialect == "oracle" {
        std::borrow::Cow::Owned(format_oracle_placeholders(sql))
    } else {
        std::borrow::Cow::Borrowed(sql)
    }
}

/// Parses a Row-Level Security predicate into an AST expression, failing closed with 403 on malformed predicates.
pub(super) fn parse_rls_predicate_expr(
    dialect_name: &str,
    tbl: &str,
    rls_pred: &str,
) -> Result<sqlparser::ast::Expr, AxiomError> {
    let mut rls_stmts =
        parse_sql_with_dialect(dialect_name, &format!("SELECT 1 WHERE ({})", rls_pred)).map_err(
            |e| {
                AxiomError::new(
                    "AUTH_FORBIDDEN",
                    &format!(
                        "Invalid Row-Level Security predicate for table '{}': {}",
                        tbl, e
                    ),
                    StatusCode::FORBIDDEN,
                )
            },
        )?;
    if let Some(sqlparser::ast::Statement::Query(rls_q)) = rls_stmts.pop() {
        if let sqlparser::ast::SetExpr::Select(rls_sel) = *rls_q.body {
            if let Some(rls_expr) = rls_sel.selection {
                return Ok(rls_expr);
            }
        }
    }
    Err(AxiomError::new(
        "AUTH_FORBIDDEN",
        &format!("Malformed Row-Level Security predicate for table '{}'", tbl),
        StatusCode::FORBIDDEN,
    ))
}

/// Conjoins an RLS AST expression onto an optional WHERE selection expression.
pub(super) fn merge_and_selection(
    selection: &mut Option<sqlparser::ast::Expr>,
    rls_expr: sqlparser::ast::Expr,
) {
    *selection = Some(match selection.take() {
        Some(existing) => sqlparser::ast::Expr::BinaryOp {
            left: Box::new(existing),
            op: sqlparser::ast::BinaryOperator::And,
            right: Box::new(rls_expr),
        },
        None => rls_expr,
    });
}

/// Appends an RLS predicate onto a SQL statement's WHERE clause.
pub(super) fn append_rls_where(sql: &mut String, rls_pred: &str) {
    if sql.contains(" WHERE ") {
        *sql = format!("{} AND ({})", sql, rls_pred);
    } else {
        *sql = format!("{} WHERE ({})", sql, rls_pred);
    }
}

/// Resolves the primary key column name (falling back to `"id"`) and coerces `id` to numeric when the column is numeric.
pub(super) fn resolve_pk_col_and_value(
    table_cols: Option<&[axiom_core::ColumnInfo]>,
    id: &str,
) -> (String, Value) {
    let pk_col = table_cols
        .and_then(|cols| cols.iter().find(|c| c.primary_key).map(|c| c.name.clone()))
        .unwrap_or_else(|| "id".to_string());

    let is_numeric = table_cols
        .map(|cols| {
            cols.iter().any(|c| {
                c.name.eq_ignore_ascii_case(&pk_col) && {
                    let ty = c.r#type.to_lowercase();
                    ty.contains("int")
                        || ty.contains("serial")
                        || ty.contains("num")
                        || ty.contains("dec")
                        || ty.contains("float")
                        || ty.contains("double")
                }
            })
        })
        .unwrap_or(false);

    let val = if is_numeric {
        if let Ok(i) = id.trim().parse::<i64>() {
            Value::Number(i.into())
        } else if let Ok(f) = id.trim().parse::<f64>() {
            serde_json::Number::from_f64(f)
                .map(Value::Number)
                .unwrap_or_else(|| Value::String(id.to_string()))
        } else {
            Value::String(id.to_string())
        }
    } else {
        Value::String(id.to_string())
    };

    (pk_col, val)
}

/// Invalidates cached query results for a single database after a mutation.
pub(super) fn invalidate_query_cache(db_name: &str) {
    axiom_cache::CacheEngine::invalidate_prefix(&format!("qc:{}:", db_name));
}

/// Groups rows by sorted column key sets and builds parameterized multi-row INSERT statements.
/// Preserves SQL `DEFAULT` semantics for omitted columns and avoids silently dropping extra keys.
pub fn build_batch_insert_statements(
    table_name: &str,
    rows: &[std::collections::HashMap<String, Value>],
    dialect: &str,
) -> Vec<(String, Vec<Value>)> {
    let quoted_table = crate::http::filter_builder::quote_ident_dialect(table_name, dialect);
    let mut group_keys: Vec<Vec<String>> = Vec::new();
    let mut group_rows: Vec<Vec<&std::collections::HashMap<String, Value>>> = Vec::new();

    for row in rows {
        let mut sorted_keys: Vec<String> = row
            .keys()
            .filter(|k| !crate::http::filter_builder::sanitize_ident(k).is_empty())
            .cloned()
            .collect();
        sorted_keys.sort();

        if let Some(pos) = group_keys.iter().position(|g| g == &sorted_keys) {
            group_rows[pos].push(row);
        } else {
            group_keys.push(sorted_keys);
            group_rows.push(vec![row]);
        }
    }

    let mut statements = Vec::with_capacity(group_keys.len());
    for (keys, grp_rows) in group_keys.into_iter().zip(group_rows) {
        if keys.is_empty() {
            let default_sql = match dialect {
                "mysql" => format!("INSERT INTO {} () VALUES ()", quoted_table),
                _ => format!("INSERT INTO {} DEFAULT VALUES", quoted_table),
            };
            for _ in grp_rows {
                statements.push((default_sql.clone(), Vec::new()));
            }
            continue;
        }

        let quoted_cols: Vec<String> = keys
            .iter()
            .map(|k| crate::http::filter_builder::quote_ident_dialect(k, dialect))
            .collect();
        let cols_str = quoted_cols.join(", ");
        let placeholders_row = format!("({})", vec!["?"; keys.len()].join(", "));
        let max_params = match dialect {
            "mssql" | "sqlserver" => 2000usize,
            "sqlite" | "libsql" => 900usize,
            _ => 30_000usize,
        };
        let chunk_rows = (max_params / keys.len()).max(1);

        for chunk in grp_rows.chunks(chunk_rows) {
            let values_clause = vec![placeholders_row.as_str(); chunk.len()].join(", ");
            let mut all_params = Vec::with_capacity(keys.len() * chunk.len());
            for row in chunk {
                for k in &keys {
                    all_params.push(row.get(k).cloned().unwrap_or(Value::Null));
                }
            }

            let sql = format!(
                "INSERT INTO {} ({}) VALUES {}",
                quoted_table, cols_str, values_clause
            );
            statements.push((sql, all_params));
        }
    }

    statements
}

pub(super) fn parse_sql_with_dialect(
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
        let utf8_sql = "SELECT 'CafÃ©', 'æ—¥æœ¬èªž', 'ðŸš€' WHERE name = 'MÃ¼nchen' AND id = ?;";
        assert_eq!(
            format_postgres_placeholders(utf8_sql),
            "SELECT 'CafÃ©', 'æ—¥æœ¬èªž', 'ðŸš€' WHERE name = 'MÃ¼nchen' AND id = $1;"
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
        let utf8_sql = "SELECT 'CafÃ©', 'æ—¥æœ¬èªž' FROM dual WHERE name = 'MÃ¼nchen' AND id = ?";
        assert_eq!(
            format_oracle_placeholders(utf8_sql),
            "SELECT 'CafÃ©', 'æ—¥æœ¬èªž' FROM dual WHERE name = 'MÃ¼nchen' AND id = :1"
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

    #[test]
    fn test_rls_keyword_and_alias_helpers() {
        assert_eq!(super::count_sql_keyword("SELECT * FROM orders", "SELECT"), 1);
        assert_eq!(
            super::count_sql_keyword("SELECT * FROM (SELECT id FROM orders) x", "SELECT"),
            2
        );
        assert_eq!(
            super::count_sql_keyword("UPDATE orders SET a = 1", "SELECT"),
            0
        );
        let stmts = sqlparser::parser::Parser::parse_sql(
            &sqlparser::dialect::PostgreSqlDialect {},
            "SELECT * FROM public.orders AS o",
        )
        .unwrap();
        if let sqlparser::ast::Statement::Query(q) = &stmts[0] {
            if let sqlparser::ast::SetExpr::Select(sel) = &*q.body {
                assert_eq!(
                    super::table_factor_name(&sel.from[0].relation).as_deref(),
                    Some("orders")
                );
            } else {
                panic!("expected select");
            }
        } else {
            panic!("expected query");
        }
    }

    #[test]
    fn test_build_batch_insert_statements_heterogeneous_keys() {
        use serde_json::json;
        use std::collections::HashMap;

        let r1 = HashMap::from([("name".to_string(), json!("alice"))]);
        let r2 = HashMap::from([
            ("name".to_string(), json!("bob")),
            ("age".to_string(), json!(30)),
        ]);
        let r3 = HashMap::from([("name".to_string(), json!("carol"))]);

        let stmts = super::build_batch_insert_statements("users", &[r1, r2, r3], "sqlite");
        assert_eq!(stmts.len(), 2);
        assert_eq!(
            stmts[0].0,
            "INSERT INTO \"users\" (\"name\") VALUES (?), (?)"
        );
        assert_eq!(stmts[0].1, vec![json!("alice"), json!("carol")]);
        assert_eq!(
            stmts[1].0,
            "INSERT INTO \"users\" (\"age\", \"name\") VALUES (?, ?)"
        );
        assert_eq!(stmts[1].1, vec![json!(30), json!("bob")]);
    }
}
