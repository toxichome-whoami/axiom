/*
 * Index operations for object metadata, content deduplication, refcounts, listing, and stats.
 * Owned by: crates/blob
 */

use super::*;

impl BlobIndex {
    /// Retrieves metadata for an object key in a namespace.
    pub fn get_metadata(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<Option<BlobMetadata>, BlobError> {
        let mk = Self::meta_key(namespace, key);
        if let Some(slice) = self.meta_keyspace.get(&mk)? {
            let meta: BlobMetadata = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt metadata record: {}", e)))?;
            Ok(Some(meta))
        } else {
            Ok(None)
        }
    }

    /// Retrieves an inline small blob payload from the LSM keyspace.
    pub fn get_inline_payload(&self, hash: &str) -> Result<Option<Vec<u8>>, BlobError> {
        if let Some(slice) = self.inline_keyspace.get(hash.as_bytes())? {
            Ok(Some(slice.to_vec()))
        } else {
            Ok(None)
        }
    }

    /// Stores an inline small blob payload into the LSM keyspace.
    pub fn put_inline_payload(&self, hash: &str, payload: &[u8]) -> Result<(), BlobError> {
        self.inline_keyspace.insert(hash.as_bytes(), payload)?;
        Ok(())
    }

    /// Atomically records or replaces object metadata and increments the content refcount.
    /// Returns the updated `ContentRef` and an optional orphaned hash if the previous content
    /// refcount dropped to zero (already enqueued in `gc_pending` for non-inline blobs).
    pub fn commit_put(
        &self,
        namespace: &str,
        key: &str,
        metadata: &BlobMetadata,
    ) -> Result<(ContentRef, Option<String>), BlobError> {
        self.commit_put_conditional(namespace, key, metadata, &PutCondition::None)
    }

    /// Atomically records or replaces object metadata subject to a `PutCondition` inside a single Fjall `WriteBatch`.
    pub fn commit_put_conditional(
        &self,
        namespace: &str,
        key: &str,
        metadata: &BlobMetadata,
        condition: &PutCondition,
    ) -> Result<(ContentRef, Option<String>), BlobError> {
        let mk = Self::meta_key(namespace, key);
        let existing_meta = if let Some(old_slice) = self.meta_keyspace.get(&mk)? {
            serde_json::from_slice::<BlobMetadata>(&old_slice).ok()
        } else {
            None
        };

        match condition {
            PutCondition::None => {}
            PutCondition::IfMatch(expected) => {
                let norm = expected.trim().trim_matches('"');
                match existing_meta.as_ref() {
                    Some(m) if m.hash == norm => {}
                    _ => {
                        return Err(BlobError::PreconditionFailed(
                            "If-Match ETag precondition failed".to_string(),
                        ));
                    }
                }
            }
            PutCondition::IfNoneMatchAny => {
                if existing_meta.is_some() {
                    return Err(BlobError::PreconditionFailed(
                        "If-None-Match: * precondition failed (object already exists)".to_string(),
                    ));
                }
            }
            PutCondition::IfNoneMatch(disallowed) => {
                let norm = disallowed.trim().trim_matches('"');
                if let Some(m) = existing_meta.as_ref() {
                    if m.hash == norm {
                        return Err(BlobError::PreconditionFailed(
                            "If-None-Match ETag precondition failed".to_string(),
                        ));
                    }
                }
            }
        }

        let mut batch = self.db.batch();
        let mut orphaned_hash: Option<String> = None;
        let now = Self::now_unix();

        let old_size_opt = if let Some(old_meta) = existing_meta {
            if let Some(old_exp) = old_meta.expires_at {
                batch.remove(&self.ttl_keyspace, Self::ttl_key(old_exp, namespace, key));
            }
            if old_meta.hash != metadata.hash {
                let should_delete = match self.decrement_refcount_in_batch(
                    &mut batch,
                    &old_meta.hash,
                    old_meta.inline,
                    now,
                )? {
                    Some(r) => r.refcount == 0,
                    None => true,
                };
                if should_delete {
                    if old_meta.inline {
                        batch.remove(&self.inline_keyspace, old_meta.hash.as_bytes());
                    } else {
                        orphaned_hash = Some(old_meta.hash);
                    }
                }
            }
            Some(old_meta.size)
        } else {
            None
        };

        // Increment content refcount in the same batch (handling same-hash self-update cleanly)
        let content_ref = self.increment_refcount_in_batch(
            &mut batch,
            &metadata.hash,
            metadata.size,
            metadata.created_at,
        )?;

        // Write new metadata record & TTL index entry
        let meta_json = serde_json::to_vec(metadata)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize metadata: {}", e)))?;
        batch.insert(&self.meta_keyspace, &mk, meta_json);
        if let Some(exp) = metadata.expires_at {
            batch.insert(&self.ttl_keyspace, Self::ttl_key(exp, namespace, key), b"");
        }

        // Update namespace counters atomically in the same batch
        let is_dir_marker = key.ends_with("/.axiom_dir") || key == ".axiom_dir";
        if !is_dir_marker {
            self.adjust_namespace_counters_in_batch(
                &mut batch,
                namespace,
                old_size_opt,
                Some(metadata.size),
            )?;
        } else {
            self.ensure_namespace_in_batch(&mut batch, namespace)?;
        }

        batch.commit()?;
        Ok((content_ref, orphaned_hash))
    }

    /// Removes an object metadata record and decrements its content refcount atomically via `WriteBatch`.
    /// Returns `(Option<BlobMetadata>, should_delete_physical_blob: bool)`.
    pub fn commit_delete(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<(Option<BlobMetadata>, bool), BlobError> {
        let mk = Self::meta_key(namespace, key);
        if let Some(slice) = self.meta_keyspace.get(&mk)? {
            let meta: BlobMetadata = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt metadata record: {}", e)))?;

            let mut batch = self.db.batch();
            let now = Self::now_unix();

            batch.remove(&self.meta_keyspace, &mk);
            if let Some(exp) = meta.expires_at {
                batch.remove(&self.ttl_keyspace, Self::ttl_key(exp, namespace, key));
            }

            let should_delete =
                match self.decrement_refcount_in_batch(&mut batch, &meta.hash, meta.inline, now)? {
                    Some(r) => r.refcount == 0,
                    None => true,
                };

            if should_delete && meta.inline {
                batch.remove(&self.inline_keyspace, meta.hash.as_bytes());
            }

            let is_dir_marker = key.ends_with("/.axiom_dir") || key == ".axiom_dir";
            if !is_dir_marker {
                self.adjust_namespace_counters_in_batch(
                    &mut batch,
                    namespace,
                    Some(meta.size),
                    None,
                )?;
            }

            batch.commit()?;
            Ok((Some(meta), should_delete))
        } else {
            Ok((None, false))
        }
    }

    /// Increments content refcount inside an active `OwnedWriteBatch`, clearing any pending GC marker.
    fn increment_refcount_in_batch(
        &self,
        batch: &mut OwnedWriteBatch,
        hash: &str,
        size: u64,
        now: i64,
    ) -> Result<ContentRef, BlobError> {
        let hk = hash.as_bytes();
        let updated = if let Some(slice) = self.content_keyspace.get(hk)? {
            let mut r: ContentRef = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt content ref: {}", e)))?;
            if let Some(old_gc) = r.deletable_after.take() {
                batch.remove(&self.gc_pending_keyspace, Self::gc_key(old_gc, hash));
            }
            r.refcount += 1;
            r
        } else {
            ContentRef {
                refcount: 1,
                size,
                created_at: now,
                deletable_after: None,
            }
        };

        let bytes = serde_json::to_vec(&updated)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize content ref: {}", e)))?;
        batch.insert(&self.content_keyspace, hk, bytes);
        Ok(updated)
    }

    /// Decrements content refcount inside an active `OwnedWriteBatch`.
    /// Non-inline blobs hitting 0 are marked with `deletable_after` and queued in `gc_pending`.
    fn decrement_refcount_in_batch(
        &self,
        batch: &mut OwnedWriteBatch,
        hash: &str,
        is_inline: bool,
        now: i64,
    ) -> Result<Option<ContentRef>, BlobError> {
        let hk = hash.as_bytes();
        if let Some(slice) = self.content_keyspace.get(hk)? {
            let mut r: ContentRef = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt content ref: {}", e)))?;
            if r.refcount > 1 {
                r.refcount -= 1;
                let bytes = serde_json::to_vec(&r)
                    .map_err(|e| BlobError::Engine(format!("Serialize error: {}", e)))?;
                batch.insert(&self.content_keyspace, hk, bytes);
                Ok(Some(r))
            } else {
                r.refcount = 0;
                if is_inline {
                    batch.remove(&self.content_keyspace, hk);
                } else {
                    let del_at = now.saturating_add(DEFAULT_GC_GRACE_SECS);
                    r.deletable_after = Some(del_at);
                    let bytes = serde_json::to_vec(&r)
                        .map_err(|e| BlobError::Engine(format!("Serialize error: {}", e)))?;
                    batch.insert(&self.content_keyspace, hk, bytes);
                    batch.insert(&self.gc_pending_keyspace, Self::gc_key(del_at, hash), b"");
                }
                Ok(Some(r))
            }
        } else {
            Ok(None)
        }
    }

    /// Checks whether a content hash currently has zero references (or no record).
    pub fn is_zero_refcount(&self, hash: &str) -> Result<bool, BlobError> {
        if let Some(slice) = self.content_keyspace.get(hash.as_bytes())? {
            let r: ContentRef = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt content ref: {}", e)))?;
            Ok(r.refcount == 0)
        } else {
            Ok(true)
        }
    }

    /// Returns up to `limit` hashes whose GC grace window has elapsed (`deletable_after <= now`).
    pub fn claim_expired_gc_hashes(
        &self,
        now: i64,
        limit: usize,
    ) -> Result<Vec<String>, BlobError> {
        let mut hashes = Vec::new();
        for guard in self.gc_pending_keyspace.iter() {
            let (raw_key, _) = guard.into_inner()?;
            if raw_key.len() < 8 {
                continue;
            }
            let ts = i64::from_be_bytes(raw_key[..8].try_into().unwrap_or([0; 8]));
            if ts > now {
                break;
            }
            if let Ok(hash) = std::str::from_utf8(&raw_key[8..]) {
                hashes.push(hash.to_string());
                if hashes.len() >= limit {
                    break;
                }
            }
        }
        Ok(hashes)
    }

    /// Removes a hash's `content` and `gc_pending` entries after physical file removal.
    pub fn finalize_gc_hash(&self, hash: &str) -> Result<(), BlobError> {
        let hk = hash.as_bytes();
        let mut batch = self.db.batch();
        if let Some(slice) = self.content_keyspace.get(hk)? {
            if let Ok(r) = serde_json::from_slice::<ContentRef>(&slice) {
                if r.refcount > 0 {
                    return Ok(());
                }
                if let Some(del_at) = r.deletable_after {
                    batch.remove(&self.gc_pending_keyspace, Self::gc_key(del_at, hash));
                }
            }
        }
        batch.remove(&self.content_keyspace, hk);
        batch.commit()?;
        Ok(())
    }

    /// Lists objects within a namespace with optional prefix matching and cursor pagination.
    pub fn list(
        &self,
        namespace: &str,
        prefix: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<BlobEntry>, Option<String>), BlobError> {
        // Construct prefix byte query
        let mut base_prefix = namespace.as_bytes().to_vec();
        base_prefix.push(0);
        if let Some(p) = prefix {
            base_prefix.extend_from_slice(p.as_bytes());
        }

        let mut items = Vec::new();
        let mut next_cursor = None;
        let limit = limit.clamp(1, 1000);

        // Iterate through prefix matches in meta keyspace
        for guard in self.meta_keyspace.prefix(&base_prefix) {
            let (raw_key, raw_val) = guard.into_inner()?;
            let (ns, key) = match Self::parse_meta_key(&raw_key) {
                Some(parsed) => parsed,
                None => continue,
            };

            // Skip entries up to and including cursor for keyset pagination
            if let Some(cur) = cursor {
                if key.as_str() <= cur {
                    continue;
                }
            }

            if let Ok(metadata) = serde_json::from_slice::<BlobMetadata>(&raw_val) {
                if items.len() < limit {
                    items.push(BlobEntry {
                        namespace: ns,
                        key,
                        metadata,
                    });
                } else {
                    // Set next_cursor to current key and break
                    next_cursor = Some(key);
                    break;
                }
            }
        }

        Ok((items, next_cursor))
    }

    /// Collects storage statistics across the meta and content keyspaces.
    pub fn compute_stats(&self) -> Result<crate::models::BlobStats, BlobError> {
        let mut stats = crate::models::BlobStats::default();

        for guard in self.meta_keyspace.iter() {
            let (raw_key, raw_val) = guard.into_inner()?;
            if let Some((_, key)) = Self::parse_meta_key(&raw_key) {
                if key.ends_with("/.axiom_dir") || key == ".axiom_dir" {
                    continue;
                }
            }
            if let Ok(meta) = serde_json::from_slice::<BlobMetadata>(&raw_val) {
                stats.total_objects += 1;
                stats.total_logical_bytes += meta.size;
                if meta.inline {
                    stats.inline_objects += 1;
                } else {
                    stats.file_objects += 1;
                }
            }
        }

        for guard in self.content_keyspace.iter() {
            let (_, raw_val) = guard.into_inner()?;
            if let Ok(content) = serde_json::from_slice::<ContentRef>(&raw_val) {
                stats.unique_blobs += 1;
                stats.total_physical_bytes += content.size;
            }
        }

        if stats.total_logical_bytes > stats.total_physical_bytes {
            stats.dedup_saved_bytes = stats.total_logical_bytes - stats.total_physical_bytes;
        }

        Ok(stats)
    }
}
