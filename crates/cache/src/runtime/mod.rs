/*
 * Runtime caching backends for rate limiting, penalties, and query caching.
 * Owned by: cache (runtime)
 * Key deps: dashmap, libsql, once_cell
 * Invariants: Backend is switchable between in-memory and Turso storage.
 */

pub mod memory;
pub mod turso;

pub use memory::MemoryCache;
pub use turso::TursoCache;

use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
