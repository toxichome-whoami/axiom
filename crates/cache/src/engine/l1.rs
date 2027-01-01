/*
 * In-memory L1 cache entry model and DashMap storage.
 * Owned by: cache (engine)
 * Key deps: bytes, dashmap, once_cell
 * Invariants: Hot-path L1 reads complete in sub-microsecond with zero locks.
 */

use bytes::Bytes;
use dashmap::DashMap;
use once_cell::sync::Lazy;
use std::sync::atomic::{AtomicU64, Ordering};

use super::stats::Durability;

pub(crate) struct L1Entry {
    pub(crate) value: Bytes,
    pub(crate) expires_at: u64,
    pub(crate) last_accessed: AtomicU64,
    #[allow(dead_code)]
    pub(crate) durability: Durability,
}

impl Clone for L1Entry {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
            expires_at: self.expires_at,
            last_accessed: AtomicU64::new(self.last_accessed.load(Ordering::Relaxed)),
            durability: self.durability,
        }
    }
}

pub(crate) static L1_CACHE: Lazy<DashMap<String, L1Entry>> = Lazy::new(DashMap::new);

pub(crate) const SAMPLE_RING_SIZE: usize = 256;
pub(crate) static SAMPLE_RING: Lazy<Vec<std::sync::RwLock<Option<String>>>> = Lazy::new(|| {
    (0..SAMPLE_RING_SIZE)
        .map(|_| std::sync::RwLock::new(None))
        .collect()
});
pub(crate) static SAMPLE_HEAD: AtomicU64 = AtomicU64::new(0);

pub(crate) fn record_sample_key(key: &str) {
    let idx = (SAMPLE_HEAD.fetch_add(1, Ordering::Relaxed) as usize) % SAMPLE_RING_SIZE;
    if let Ok(mut slot) = SAMPLE_RING[idx].write() {
        *slot = Some(key.to_string());
    }
}
