/*
 * Axiom Core — Foundational types, errors, configurations, and logging infrastructure.
 * Owned by: core
 * Key deps: serde, axum, figment, tracing
 * Invariants: Zero dependencies on sibling crates; strictly leaf dependency.
 * Last structural change: Grouped shared types and utilities into feature folders.
 */

pub mod config;
pub mod error;
pub mod logging;
pub mod types;
pub mod utils;

pub use config::loader::ConfigManager;
pub use config::schema::{AxiomConfig, BlobConfig};
pub use error::AxiomError;
pub use types::db_types::{
    extract_next_cursor, ColumnInfo, CreateColumnRequest, DropColumnRequest, EngineError,
    ForeignKeyDef, ForeignKeyInfo, ModifyColumnRequest, QueryResult, TableInfo,
    DEFAULT_MAX_QUERY_ROWS,
};
pub use types::{AuthContext, DbEngineType, PermissionSnapshot, ServerMode};
pub use utils::size_parser::{format_size, normalize_size, parse_size};
pub use utils::uuid_util::uuid7;
