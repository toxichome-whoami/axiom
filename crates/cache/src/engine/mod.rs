/*
 * Unified two-tier caching engine with L1 RAM (DashMap + LRU) and L2 disk persistence (libsql/SQLite).
 * Owned by: cache
 * Key deps: bytes::Bytes, dashmap::DashMap, libsql, once_cell
 * Invariants: Hot-path L1 reads complete in sub-microsecond with zero locks; LRU tracks access timestamps.
 * Last structural change: Split L1, L2, eviction, and stats into engine submodules.
 */

pub mod eviction;
pub mod l1;
pub mod l2;
pub mod stats;

pub use stats::{CacheStatsSnapshot, Durability};

use bytes::Bytes;
use std::sync::atomic::{AtomicU64, Ordering};

use eviction::evict_if_needed;
use l1::{record_sample_key, L1Entry, L1_CACHE};
use stats::{
    current_unix_nanos, current_unix_secs, APPROX_MEMORY_BYTES, MAX_L1_ENTRIES, MAX_MEMORY_BYTES,
    STATS,
};

// ─── CacheEngine Public Interface ──────────────────────────────────────────

pub struct CacheEngine;

impl CacheEngine {
    /// Sets the maximum approximate memory bytes allowed for the L1 RAM cache.
    pub fn set_max_memory(bytes: u64) {
        MAX_MEMORY_BYTES.store(bytes.max(1024 * 1024), Ordering::Relaxed);
    }

    /// Initializes the caching engine, creates persistent SQLite tables, and configures limits.
    /// CONTRACT:
    ///  - Precondition: `l2_url` must be a valid SQLite file path or remote Turso endpoint.
    ///  - Precondition: `max_entries` > 0.
    ///  - Side effects: Initializes L2 SQLite schema if uninitialized; configures L1 bounds.
    ///  - Idempotent: Yes.
    pub async fn init(l2_url: &str, l2_token: &str, max_entries: usize) -> Result<(), String> {
        MAX_L1_ENTRIES.store(max_entries.max(100) as u64, Ordering::Relaxed);
        l2::init_l2(l2_url, l2_token).await
    }

    /// Retrieves an entry from cache, querying L1 then L2 on miss.
    /// CONTRACT:
    ///  - Returns `Some(Bytes)` if active and not expired.
    ///  - Returns `None` on cache miss or expiration.
    ///  - Side effects: On L1 hit, updates LRU access timestamp; on L2 hit, promotes entry to L1.
    ///  - Idempotent: Yes (pure read with access timestamp update).
    pub async fn get(key: &str) -> Option<Bytes> {
        let now = current_unix_secs();

        // 1. Check L1 RAM cache (ultra-fast sub-microsecond shared read lock)
        if let Some(entry) = L1_CACHE.get(key) {
            if entry.expires_at > now {
                entry
                    .last_accessed
                    .store(current_unix_nanos(), Ordering::Relaxed);
                STATS.hits_l1.fetch_add(1, Ordering::Relaxed);
                return Some(entry.value.clone());
            }
        }

        // 2. Check L2 persistent store (disk / Turso)
        // Optimization: Query results ("qc:*") and transient sessions ("sess:*") belong purely in L1 memory.
        // Bypassing L2 SQLite disk lookups on misses prevents connection lock contention and disk I/O.
        if !key.starts_with("qc:") && !key.starts_with("sess:") {
            if let Some((val_bytes, expires_at, durability)) = l2::get_l2(key, now).await {
                // Promote L2 entry to L1
                evict_if_needed();
                L1_CACHE.insert(
                    key.to_string(),
                    L1Entry {
                        value: val_bytes.clone(),
                        expires_at,
                        last_accessed: AtomicU64::new(current_unix_nanos()),
                        durability,
                    },
                );

                STATS.hits_l2.fetch_add(1, Ordering::Relaxed);
                return Some(val_bytes);
            }
        }

        STATS.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Stores a key-value entry across L1 and L2 tiers according to durability policy.
    /// CONTRACT:
    ///  - Precondition: `ttl_secs` > 0.
    ///  - Side effects: Inserts into L1; evicts oldest if limit reached; writes to L2 if Journaled.
    ///  - Idempotent: Yes.
    pub async fn set(key: &str, value: Bytes, ttl_secs: u64, durability: Durability) {
        let now = current_unix_secs();
        let expires_at = now.saturating_add(ttl_secs);

        evict_if_needed();

        record_sample_key(key);
        let entry_sz = (key.len() + value.len() + std::mem::size_of::<L1Entry>()) as u64;
        APPROX_MEMORY_BYTES.fetch_add(entry_sz, Ordering::Relaxed);
        L1_CACHE.insert(
            key.to_string(),
            L1Entry {
                value: value.clone(),
                expires_at,
                last_accessed: AtomicU64::new(current_unix_nanos()),
                durability,
            },
        );

        // Write to L2 disk storage if durability level requires persistence (and not transient query cache or sessions)
        if !key.starts_with("qc:") && !key.starts_with("sess:") && l2::durable(durability) {
            l2::put_l2(key, &value, expires_at, durability).await;
        }
    }

    /// Deletes a key from both L1 and L2 caches.
    /// CONTRACT:
    ///  - Side effects: Removes entry from DashMap and executes SQLite DELETE.
    ///  - Idempotent: Yes.
    pub async fn delete(key: &str) {
        if let Some((_, entry)) = L1_CACHE.remove(key) {
            let sz = (key.len() + entry.value.len() + std::mem::size_of::<L1Entry>()) as u64;
            APPROX_MEMORY_BYTES.fetch_sub(
                sz.min(APPROX_MEMORY_BYTES.load(Ordering::Relaxed)),
                Ordering::Relaxed,
            );
        }
        l2::delete_l2(key).await;
    }

    /// Clears cached data records from both memory L1 and persistent L2.
    /// Security invariant: Preserves active rate-limiting counters (`rl:*`),
    /// revoked capability ticket tombstones (`ticket:revoked:*`), and active bans (`ban:*`).
    pub async fn flush() {
        L1_CACHE.retain(|k, _| {
            k.starts_with("rl:") || k.starts_with("ticket:revoked:") || k.starts_with("ban:")
        });
        let mut rem_bytes = 0u64;
        for entry in L1_CACHE.iter() {
            rem_bytes += (entry.key().len()
                + entry.value().value.len()
                + std::mem::size_of::<L1Entry>()) as u64;
        }
        APPROX_MEMORY_BYTES.store(rem_bytes, Ordering::Relaxed);
        l2::flush_l2().await;
    }

    /// Resets rate-limiting and penalty counters for a specific IP address in L1 memory.
    pub fn reset_ip_rate_limit(ip: &str) {
        if let Some((_, entry)) = L1_CACHE.remove(&format!("rl:ip:{}", ip)) {
            let sz = (format!("rl:ip:{}", ip).len()
                + entry.value.len()
                + std::mem::size_of::<L1Entry>()) as u64;
            APPROX_MEMORY_BYTES.fetch_sub(
                sz.min(APPROX_MEMORY_BYTES.load(Ordering::Relaxed)),
                Ordering::Relaxed,
            );
        }
        if let Some((_, entry)) = L1_CACHE.remove(&format!("penalty:{}", ip)) {
            let sz = (format!("penalty:{}", ip).len()
                + entry.value.len()
                + std::mem::size_of::<L1Entry>()) as u64;
            APPROX_MEMORY_BYTES.fetch_sub(
                sz.min(APPROX_MEMORY_BYTES.load(Ordering::Relaxed)),
                Ordering::Relaxed,
            );
        }
    }

    /// Resets all active request rate-limiting and penalty counters from L1 memory.
    /// Preserves account-level lockout states across concurrent test setup runs.
    pub fn reset_rate_limits() {
        L1_CACHE.retain(|k, _| {
            !k.starts_with("rl:ip:") && !k.starts_with("rl:key:") && !k.starts_with("penalty:")
        });
    }

    /// Invalidates all entries matching a specific prefix from L1 memory.
    pub fn invalidate_prefix(prefix: &str) {
        let mut freed_bytes = 0u64;
        L1_CACHE.retain(|k, entry| {
            if k.starts_with(prefix) {
                freed_bytes +=
                    (k.len() + entry.value.len() + std::mem::size_of::<L1Entry>()) as u64;
                false
            } else {
                true
            }
        });
        if freed_bytes > 0 {
            APPROX_MEMORY_BYTES.fetch_sub(
                freed_bytes.min(APPROX_MEMORY_BYTES.load(Ordering::Relaxed)),
                Ordering::Relaxed,
            );
        }
    }

    /// Hard wipe of all entries across L1 and L2 regardless of namespace.
    pub async fn flush_all() {
        L1_CACHE.clear();
        APPROX_MEMORY_BYTES.store(0, Ordering::Relaxed);
        l2::flush_all_l2().await;
    }

    /// Gathers atomic performance counters and memory estimates in O(1).
    pub fn stats() -> CacheStatsSnapshot {
        let entries_count = L1_CACHE.len();
        let memory_bytes = APPROX_MEMORY_BYTES.load(Ordering::Relaxed) as usize;
        STATS.snapshot(entries_count, memory_bytes)
    }

    /// Sweeps expired records from both L1 RAM and L2 disk.
    /// CONTRACT:
    ///  - Side effects: Retains only unexpired items in DashMap and executes batch DELETE on SQLite.
    pub async fn sweep_expired() {
        if L1_CACHE.is_empty() && !l2::has_l2() {
            return;
        }
        let now = current_unix_secs();
        if !L1_CACHE.is_empty() {
            let mut freed_bytes = 0u64;
            L1_CACHE.retain(|k, entry| {
                if entry.expires_at > now {
                    true
                } else {
                    freed_bytes +=
                        (k.len() + entry.value.len() + std::mem::size_of::<L1Entry>()) as u64;
                    false
                }
            });
            if freed_bytes > 0 {
                APPROX_MEMORY_BYTES.fetch_sub(
                    freed_bytes.min(APPROX_MEMORY_BYTES.load(Ordering::Relaxed)),
                    Ordering::Relaxed,
                );
            }
        }

        l2::sweep_l2(now).await;
    }

    /// Evaluates rate-limit buckets and updates penalty records using unified cache primitives.
    /// CONTRACT:
    ///  - Precondition: `limits_key` and `penalty_key` uniquely namespaced.
    ///  - Returns `(is_banned, current_count)`.
    ///  - Side effects: Updates rate-limit counter in L1; logs violations to penalty bucket.
    ///  - Concurrency: Thread-safe via DashMap atomic entry mutations.
    pub fn check_rate_limit(
        limits_key: &str,
        window_secs: u32,
        limit: u32,
        penalty_key: &str,
        penalty_cooldown: u32,
        penalty_threshold: u32,
    ) -> (bool, u32) {
        let now = current_unix_secs();

        // ── Step 1: Check penalty ban state ────────────────────────────────
        // If client IP/key has accumulated consecutive violations >= threshold,
        // reject immediately without incrementing window counter.
        if let Some(entry) = L1_CACHE.get(penalty_key) {
            if entry.expires_at > now {
                if let Ok(violations) =
                    std::str::from_utf8(&entry.value).map(|s| s.parse::<u32>().unwrap_or(0))
                {
                    if violations >= penalty_threshold {
                        return (true, 0); // Banned
                    }
                }
            }
        }

        // ── Step 2: Evaluate sliding window counter ─────────────────────────
        // Stored format: "{prev_count}:{curr_count}:{window_start_secs}"
        // Eliminates 2x boundary burst vulnerabilities by calculating weighted rolling traffic.
        let estimated_count;
        let window_span = window_secs as u64;

        if let Some(mut entry) = L1_CACHE.get_mut(limits_key) {
            let (mut prev_count, mut curr_count, mut window_start) = (0u32, 0u32, now);
            if let Ok(s) = std::str::from_utf8(&entry.value) {
                let parts: Vec<&str> = s.split(':').collect();
                if parts.len() == 3 {
                    prev_count = parts[0].parse::<u32>().unwrap_or(0);
                    curr_count = parts[1].parse::<u32>().unwrap_or(0);
                    window_start = parts[2].parse::<u64>().unwrap_or(now);
                } else if let Ok(single) = s.parse::<u32>() {
                    // Backward-compatible fallback for legacy single integer representation
                    curr_count = single;
                    window_start = entry.expires_at.saturating_sub(window_span * 2);
                }
            }

            if now < window_start.saturating_add(window_span) {
                // In active window: increment current bucket and calculate weighted rolling estimate
                curr_count = curr_count.saturating_add(1);
                let elapsed = now.saturating_sub(window_start);
                let weight =
                    (window_span.saturating_sub(elapsed)) as f64 / (window_span.max(1) as f64);
                estimated_count =
                    curr_count.saturating_add((prev_count as f64 * weight).round() as u32);
            } else if now < window_start.saturating_add(window_span * 2) {
                // One window rolled over: rotate current to previous and start new bucket
                prev_count = curr_count;
                curr_count = 1;
                window_start = window_start.saturating_add(window_span);
                let elapsed = now.saturating_sub(window_start);
                let weight =
                    (window_span.saturating_sub(elapsed)) as f64 / (window_span.max(1) as f64);
                estimated_count =
                    curr_count.saturating_add((prev_count as f64 * weight).round() as u32);
            } else {
                // Multiple windows elapsed: reset completely
                prev_count = 0;
                curr_count = 1;
                window_start = now;
                estimated_count = 1;
            }

            entry.value = Bytes::from(format!("{}:{}:{}", prev_count, curr_count, window_start));
            entry.expires_at = now + (window_span * 2);
            entry
                .last_accessed
                .store(current_unix_nanos(), Ordering::Relaxed);
        } else {
            evict_if_needed();
            record_sample_key(limits_key);
            L1_CACHE.insert(
                limits_key.to_string(),
                L1Entry {
                    value: Bytes::from(format!("0:1:{}", now)),
                    expires_at: now + (window_span * 2),
                    last_accessed: AtomicU64::new(current_unix_nanos()),
                    durability: Durability::Ephemeral,
                },
            );
            estimated_count = 1;
        }

        // ── Step 3: Handle limit breach and register penalty ────────────────
        if estimated_count > limit {
            if let Some(mut entry) = L1_CACHE.get_mut(penalty_key) {
                if entry.expires_at > now {
                    let penalty_count = std::str::from_utf8(&entry.value)
                        .ok()
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0)
                        + 1;
                    entry.value = Bytes::from(penalty_count.to_string());
                    entry
                        .last_accessed
                        .store(current_unix_nanos(), Ordering::Relaxed);
                } else {
                    entry.value = Bytes::from("1");
                    entry.expires_at = now + penalty_cooldown as u64;
                    entry
                        .last_accessed
                        .store(current_unix_nanos(), Ordering::Relaxed);
                }
            } else {
                evict_if_needed();
                record_sample_key(penalty_key);
                L1_CACHE.insert(
                    penalty_key.to_string(),
                    L1Entry {
                        value: Bytes::from("1"),
                        expires_at: now + penalty_cooldown as u64,
                        last_accessed: AtomicU64::new(current_unix_nanos()),
                        durability: Durability::Ephemeral,
                    },
                );
            }
            return (true, estimated_count);
        }

        (false, estimated_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use once_cell::sync::Lazy;
    use std::time::Duration;

    static TEST_LOCK: Lazy<tokio::sync::Mutex<()>> = Lazy::new(|| tokio::sync::Mutex::new(()));

    #[tokio::test]
    async fn test_l1_set_and_get() {
        let _guard = TEST_LOCK.lock().await;
        let key = "test:l1:item";
        let val = Bytes::from("hello_cache");
        CacheEngine::set(key, val.clone(), 60, Durability::MemoryOnly).await;

        let retrieved = CacheEngine::get(key).await;
        assert_eq!(retrieved, Some(val));
    }

    #[tokio::test]
    async fn test_expired_entry_returns_none() {
        let _guard = TEST_LOCK.lock().await;
        let key = "test:expired:item";
        let val = Bytes::from("expired_soon");
        // Insert with 0 TTL so it immediately expires
        CacheEngine::set(key, val, 0, Durability::MemoryOnly).await;

        let retrieved = CacheEngine::get(key).await;
        assert_eq!(retrieved, None);
    }

    /// RAII guard ensuring `MAX_L1_ENTRIES` is always reset to its previous value upon test completion or panic.
    struct LruLimitGuard(u64);
    impl Drop for LruLimitGuard {
        fn drop(&mut self) {
            MAX_L1_ENTRIES.store(self.0, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn test_true_lru_eviction() {
        let _guard = TEST_LOCK.lock().await;
        let prev_limit = MAX_L1_ENTRIES.load(Ordering::Relaxed);
        let _limit_guard = LruLimitGuard(prev_limit);

        // Set small limit
        MAX_L1_ENTRIES.store(2, Ordering::Relaxed);
        CacheEngine::flush().await;

        CacheEngine::set("item_1", Bytes::from("1"), 100, Durability::MemoryOnly).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        CacheEngine::set("item_2", Bytes::from("2"), 100, Durability::MemoryOnly).await;
        tokio::time::sleep(Duration::from_millis(5)).await;

        // Access item_1 so item_2 becomes the least recently used
        let _ = CacheEngine::get("item_1").await;
        tokio::time::sleep(Duration::from_millis(5)).await;

        // Insert item_3 to trigger LRU eviction of item_2
        CacheEngine::set("item_3", Bytes::from("3"), 100, Durability::MemoryOnly).await;

        assert_eq!(CacheEngine::get("item_1").await, Some(Bytes::from("1")));
        assert_eq!(CacheEngine::get("item_3").await, Some(Bytes::from("3")));
        assert_eq!(CacheEngine::get("item_2").await, None); // Evicted!

        CacheEngine::flush().await;
    }

    #[tokio::test]
    async fn test_flush_clears_all() {
        let _guard = TEST_LOCK.lock().await;
        CacheEngine::flush().await;
        CacheEngine::set("flush:1", Bytes::from("val1"), 60, Durability::MemoryOnly).await;
        CacheEngine::set("flush:2", Bytes::from("val2"), 60, Durability::MemoryOnly).await;
        assert!(CacheEngine::get("flush:1").await.is_some());

        CacheEngine::flush().await;
        assert_eq!(CacheEngine::get("flush:1").await, None);
        assert_eq!(CacheEngine::get("flush:2").await, None);
    }

    #[tokio::test]
    async fn test_rate_limit_checking() {
        let _guard = TEST_LOCK.lock().await;
        CacheEngine::flush().await;
        let key = "rl:test:ip_unique";
        let pen = "pen:test:ip_unique";

        // Limit = 2, within limit
        let (violated, count) = CacheEngine::check_rate_limit(key, 60, 2, pen, 300, 5);
        assert!(!violated);
        assert_eq!(count, 1);

        let (violated, count) = CacheEngine::check_rate_limit(key, 60, 2, pen, 300, 5);
        assert!(!violated);
        assert_eq!(count, 2);

        // Third request exceeds limit of 2
        let (violated, count) = CacheEngine::check_rate_limit(key, 60, 2, pen, 300, 5);
        assert!(violated);
        assert_eq!(count, 3);

        CacheEngine::flush().await;
    }

    #[tokio::test]
    async fn test_sliding_window_burst_prevention() {
        let _guard = TEST_LOCK.lock().await;
        CacheEngine::flush().await;
        let key = "rl:test:sliding_window";
        let pen = "pen:test:sliding_window";
        let now = current_unix_secs();

        // Simulate 10 requests recorded in previous window that just expired 5 seconds ago
        let window_secs = 60;
        let window_start = now - window_secs - 5;
        L1_CACHE.insert(
            key.to_string(),
            L1Entry {
                value: Bytes::from(format!("0:10:{}", window_start)),
                expires_at: now + 120,
                last_accessed: AtomicU64::new(current_unix_nanos()),
                durability: Durability::Ephemeral,
            },
        );

        // Limit = 10. In a fixed window system, a new request now would reset count to 1.
        // In our sliding window, previous 10 requests carry over ~92% weight ((60-5)/60),
        // so estimated count = 1 + round(10 * 0.916) = 1 + 9 = 10 (or 11 if weight > 0.95).
        // Sending 2 more requests will breach the limit of 10.
        let (_, count1) = CacheEngine::check_rate_limit(key, window_secs as u32, 10, pen, 300, 5);
        assert!(count1 >= 10);

        let (violated, count2) =
            CacheEngine::check_rate_limit(key, window_secs as u32, 10, pen, 300, 5);
        assert!(
            violated,
            "Sliding window must prevent boundary burst; count was {}",
            count2
        );

        CacheEngine::flush().await;
    }
}
