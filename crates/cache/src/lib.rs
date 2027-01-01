/*
 * Unified caching subsystem root re-exporting engine, durability levels, and statistics.
 * Owned by: cache
 * Key deps: crate::engine
 * Invariants: Single entry point for all application and data-plane caching.
 * Last structural change: Split engine and runtime backends into feature folders.
 */

pub mod engine;
pub mod runtime;

pub use engine::{CacheEngine, CacheStatsSnapshot, Durability};
pub use runtime::{MemoryCache, TursoCache};
