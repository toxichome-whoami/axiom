/*
 * Database HTTP API route handlers, AST validation, and query execution pipeline.
 * Owned by: crates/db
 * Key deps: axum, sqlparser, crate::pool, crate::engines, axiom_policy::PolicyEngine
 * Invariants: Uncached queries parse through dialect AST parser; PolicyEngine evaluates table-level RBAC on every operation.
 */

pub mod databases;
pub mod pipeline;
pub mod rows;
pub mod schema;
pub mod shared;

pub use databases::{get_db_config, list_tables};
pub use pipeline::QueryExecutionPipeline;
pub use rows::{
    delete_row_by_id, delete_rows, fetch_row_by_id, fetch_rows, insert_rows, update_row_by_id,
    update_rows,
};
pub use schema::{add_column, describe_table, drop_column, modify_column, ModifyColumnPayload};
pub use shared::{
    build_batch_insert_statements, flush_database_caches, format_oracle_placeholders,
    format_postgres_placeholders, get_cached_table_columns, invalidate_table_schema,
    normalize_sqlite_pragmas, warm_cache_from_turso, CachedAstInfo,
};
