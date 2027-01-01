/*
 * Replay-attack nonce registry for internal cluster packets.
 * Owned by: crates/cluster (signing)
 * Key deps: dashmap, once_cell
 * Invariants: Seen nonces are retained for 60 seconds; pruning runs at most every 10 seconds.
 */

use dashmap::DashMap;
use once_cell::sync::Lazy;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// ─── Replay Attack Prevention ────────────────────────────────────────────────
// Stores recently seen nonces mapped to their expiration timestamp (Unix seconds).
// Any repeated nonce within the replay window is instantly rejected.
pub(crate) static SEEN_NONCES: Lazy<DashMap<String, i64>> = Lazy::new(DashMap::new);
static LAST_NONCE_PRUNE: AtomicI64 = AtomicI64::new(0);

/// Evicts expired nonces at most once every 10 seconds to bound hot-path scan cost.
pub(crate) fn prune_expired_nonces(now_unix: i64) {
    if SEEN_NONCES.len() > 1000 {
        let last = LAST_NONCE_PRUNE.load(Ordering::Relaxed);
        if now_unix - last >= 10
            && LAST_NONCE_PRUNE
                .compare_exchange(last, now_unix, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            SEEN_NONCES.retain(|_, &mut exp| exp > now_unix);
        }
    }
}

/// Evicts expired cluster nonces (invoked by background maintenance sweep).
pub fn prune_nonces_now() {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    LAST_NONCE_PRUNE.store(now_unix, Ordering::Relaxed);
    SEEN_NONCES.retain(|_, &mut exp| exp > now_unix);
}
