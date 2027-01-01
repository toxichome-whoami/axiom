/*
 * Approximate LRU eviction policy for the L1 memory cache.
 * Owned by: cache (engine)
 * Key deps: crate::engine::l1, crate::engine::stats
 * Invariants: Eviction inspects at most 64 candidates and runs in bounded time.
 */

use std::sync::atomic::Ordering;

use super::l1::{L1_CACHE, SAMPLE_HEAD, SAMPLE_RING, SAMPLE_RING_SIZE};
use super::stats::{APPROX_MEMORY_BYTES, MAX_L1_ENTRIES, MAX_MEMORY_BYTES, STATS};

/// Enforces approximate LRU eviction in O(1) constant time without global table locking.
/// ALGORITHM:
///  1. Checks if current table length >= max permitted entries.
///  2. If table is small (<= 64), collects all entries to find exact oldest entry.
///  3. If table is large, samples candidate keys uniformly from the circular sample ring
///     and checks their `last_accessed` timestamp in O(1) time.
///  4. Evicts the candidate with the oldest timestamp.
///  5. Atomically increments eviction counter in CacheStats.
pub(crate) fn evict_if_needed() {
    let max = MAX_L1_ENTRIES.load(Ordering::Relaxed) as usize;
    let max_bytes = MAX_MEMORY_BYTES.load(Ordering::Relaxed);
    let current_len = L1_CACHE.len();
    let current_bytes = APPROX_MEMORY_BYTES.load(Ordering::Relaxed);
    if current_len >= max || current_bytes >= max_bytes {
        let mut sample: Vec<(String, u64)> = Vec::with_capacity(64);

        if current_len <= 64 {
            // Exact LRU path for small capacities
            for entry in L1_CACHE.iter().take(64) {
                sample.push((
                    entry.key().clone(),
                    entry.value().last_accessed.load(Ordering::Relaxed),
                ));
            }
        } else {
            // Uniform sampled LRU path: inspect rotating candidates from circular sample ring
            let start_idx = (SAMPLE_HEAD.load(Ordering::Relaxed) as usize) % SAMPLE_RING_SIZE;
            for i in 0..32 {
                let idx = (start_idx + i * 7) % SAMPLE_RING_SIZE;
                if let Ok(guard) = SAMPLE_RING[idx].read() {
                    if let Some(ref candidate_key) = *guard {
                        if let Some(entry) = L1_CACHE.get(candidate_key) {
                            sample.push((
                                candidate_key.clone(),
                                entry.value().last_accessed.load(Ordering::Relaxed),
                            ));
                        }
                    }
                }
            }

            if sample.len() < 8 {
                for entry in L1_CACHE.iter().take(32) {
                    sample.push((
                        entry.key().clone(),
                        entry.value().last_accessed.load(Ordering::Relaxed),
                    ));
                }
            }
        }

        if !sample.is_empty() {
            sample.sort_unstable_by_key(|(_, ts)| *ts);
            let target_evictions =
                (current_len.saturating_sub(max) + 1).max(if max > 64 { 8 } else { 1 });
            let to_evict = target_evictions.min(sample.len()).min(current_len);
            for (k, _) in sample.into_iter().take(to_evict) {
                if let Some((_, entry)) = L1_CACHE.remove(&k) {
                    let sz =
                        (k.len() + entry.value.len() + std::mem::size_of::<super::l1::L1Entry>())
                            as u64;
                    APPROX_MEMORY_BYTES.fetch_sub(
                        sz.min(APPROX_MEMORY_BYTES.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                    STATS.evictions.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}
