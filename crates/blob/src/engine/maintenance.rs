/*
 * Blob maintenance operations: scrubbing, expiry sweeps, GC, and reconciliation.
 * Owned by: crates/blob
 */

use super::*;

impl BlobEngine {
    /// Scrubs an individual stored blob file against its expected BLAKE3 checksum.
    pub async fn scrub_blob(&self, hash: &str) -> Result<bool, BlobError> {
        self.store.scrub_file(hash).await
    }

    /// Performs a full storage integrity audit, returning `(verified_count, corrupted_count)`.
    pub async fn scrub_all(&self) -> Result<(u64, u64), BlobError> {
        let hashes = self.index.list_content_hashes()?;
        let mut verified = 0u64;
        let mut corrupted = 0u64;

        for hash in hashes {
            match self.scrub_blob(&hash).await {
                Ok(true) => verified += 1,
                _ => corrupted += 1,
            }
        }

        Ok((verified, corrupted))
    }

    /// Identifies and removes expired blobs, and reclaims zero-refcount disk blobs past the GC grace window.
    pub async fn sweep_expired(&self) -> Result<usize, BlobError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let deleted = self.index.sweep_expired_blobs(now)?;
        let count = deleted.len();
        let gc_swept = self.sweep_gc_pending(256).await.unwrap_or(0);
        let upload_swept = self.sweep_expired_upload_sessions().await.unwrap_or(0);

        Ok(count + gc_swept + upload_swept)
    }

    /// Safely unlinks zero-refcount disk blobs whose GC grace period has elapsed.
    pub async fn sweep_gc_pending(&self, limit: usize) -> Result<usize, BlobError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let candidates = self.index.claim_expired_gc_hashes(now, limit)?;
        let mut removed = 0usize;

        for hash in candidates {
            let _lock = self.store.lock_hash(&hash).await;
            if self.index.is_zero_refcount(&hash).unwrap_or(false) {
                let _ = self.store.remove(&hash).await;
                let _ = self.index.finalize_gc_hash(&hash);
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Checkpointed background scrub batch: verifies up to `batch_size` content hashes, quarantining corrupt files.
    /// Returns `(verified, corrupted, completed_cycle)`.
    pub async fn scrub_batch(&self, batch_size: usize) -> Result<(u64, u64, bool), BlobError> {
        let mut hashes = self.index.list_content_hashes()?;
        hashes.sort();
        if hashes.is_empty() {
            let _ = self.index.set_scrub_cursor(None);
            return Ok((0, 0, true));
        }

        let cursor = self.index.get_scrub_cursor()?;
        let start_idx = match cursor.as_deref() {
            Some(c) => match hashes.binary_search_by(|h| h.as_str().cmp(c)) {
                Ok(idx) => idx + 1,
                Err(idx) => idx,
            },
            None => 0,
        };

        if start_idx >= hashes.len() {
            let _ = self.index.set_scrub_cursor(None);
            return Ok((0, 0, true));
        }

        let end_idx = (start_idx + batch_size.max(1)).min(hashes.len());
        let mut verified = 0u64;
        let mut corrupted = 0u64;

        for hash in &hashes[start_idx..end_idx] {
            match self.scrub_blob(hash).await {
                Ok(true) => verified += 1,
                Ok(false) => {
                    corrupted += 1;
                    let _lock = self.store.lock_hash(hash).await;
                    let _ = self.store.quarantine_corrupted(hash).await;
                }
                Err(_) => corrupted += 1,
            }
        }

        let completed = end_idx >= hashes.len();
        let next_cursor = if completed {
            None
        } else {
            hashes.get(end_idx - 1).map(|s| s.as_str())
        };
        let _ = self.index.set_scrub_cursor(next_cursor);

        Ok((verified, corrupted, completed))
    }

    /// Two-phase reconciler: repairs index refcounts/counters and removes orphaned disk blobs past GC grace.
    /// Returns `(repaired_refs, repaired_namespaces, unlinked_orphans)`.
    pub async fn reconcile(&self) -> Result<(usize, usize, usize), BlobError> {
        let (repaired_refs, repaired_ns) = self
            .index
            .reconcile_index(crate::index::DEFAULT_GC_GRACE_SECS)?;
        let disk_hashes = self.store.list_stored_hashes().await?;
        let mut unlinked = 0usize;

        for hash in disk_hashes {
            let _lock = self.store.lock_hash(&hash).await;
            if self.index.is_zero_refcount(&hash).unwrap_or(false) {
                let _ = self.store.remove(&hash).await;
                let _ = self.index.finalize_gc_hash(&hash);
                unlinked += 1;
            }
        }

        Ok((repaired_refs, repaired_ns, unlinked))
    }
}
