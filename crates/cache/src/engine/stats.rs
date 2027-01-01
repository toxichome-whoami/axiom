/*
 * Cache durability models, statistics counter storage, and shared time helpers.
 * Owned by: cache (engine)
 * Key deps: serde, std::sync::atomic
 * Invariants: Counters are lock-free atomics; durability defaults to Ephemeral.
 */

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Durability {
    #[default]
    Ephemeral,
    MemoryOnly,
    Journaled,
    Snapshot,
    JournaledAndSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheStatsSnapshot {
    pub hits_l1: u64,
    pub hits_l2: u64,
    pub misses: u64,
    pub evictions: u64,
    pub entries_count: usize,
    pub hit_rate_pct: f64,
    pub memory_bytes_approx: usize,
}

pub(crate) struct CacheStats {
    pub(crate) hits_l1: AtomicU64,
    pub(crate) hits_l2: AtomicU64,
    pub(crate) misses: AtomicU64,
    pub(crate) evictions: AtomicU64,
}

impl CacheStats {
    const fn new() -> Self {
        Self {
            hits_l1: AtomicU64::new(0),
            hits_l2: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    pub(crate) fn snapshot(&self, entries_count: usize, memory_bytes: usize) -> CacheStatsSnapshot {
        let h1 = self.hits_l1.load(Ordering::Relaxed);
        let h2 = self.hits_l2.load(Ordering::Relaxed);
        let m = self.misses.load(Ordering::Relaxed);
        let e = self.evictions.load(Ordering::Relaxed);

        let total_requests = h1 + h2 + m;
        let hit_rate_pct = if total_requests > 0 {
            ((h1 + h2) as f64 / total_requests as f64) * 100.0
        } else {
            0.0
        };

        CacheStatsSnapshot {
            hits_l1: h1,
            hits_l2: h2,
            misses: m,
            evictions: e,
            entries_count,
            hit_rate_pct,
            memory_bytes_approx: memory_bytes,
        }
    }
}

pub(crate) static STATS: CacheStats = CacheStats::new();
pub(crate) static MAX_L1_ENTRIES: AtomicU64 = AtomicU64::new(10_000);
pub(crate) static APPROX_MEMORY_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static MAX_MEMORY_BYTES: AtomicU64 = AtomicU64::new(50 * 1024 * 1024);

pub(crate) fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn current_unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}
