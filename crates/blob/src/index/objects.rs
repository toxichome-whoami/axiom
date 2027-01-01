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
        let versioning = self.namespace_versioning_enabled(namespace)?;
        let mut new_meta = metadata.clone();
        if new_meta.version_id.is_none() {
            new_meta.version_id = Some(crate::models::generate_version_id());
        }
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
            if versioning {
                // Keep the previous revision in the versions keyspace.
                // Its content reference stays counted, so do not decrement it.
                let mut archived = old_meta.clone();
                if archived.version_id.is_none() {
                    archived.version_id = Some(crate::models::generate_version_id());
                }
                let vid = archived.version_id.clone().unwrap_or_default();
                let vk = Self::version_key(namespace, key, &vid);
                let vjson = serde_json::to_vec(&archived).map_err(|e| {
                    BlobError::Engine(format!("Failed to serialize version: {}", e))
                })?;
                batch.insert(&self.versions_keyspace, &vk, vjson);
            } else if old_meta.hash != new_meta.hash {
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
            Some(if versioning { 0 } else { old_meta.size })
        } else {
            None
        };

        // Increment content refcount in the same batch (handling same-hash self-update cleanly)
        let content_ref = self.increment_refcount_in_batch(
            &mut batch,
            &new_meta.hash,
            new_meta.size,
            new_meta.created_at,
        )?;

        // Write new metadata record & TTL index entry
        let meta_json = serde_json::to_vec(&new_meta)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize metadata: {}", e)))?;
        batch.insert(&self.meta_keyspace, &mk, meta_json);
        if let Some(exp) = new_meta.expires_at {
            batch.insert(&self.ttl_keyspace, Self::ttl_key(exp, namespace, key), b"");
        }

        // Update namespace counters atomically in the same batch
        let is_dir_marker = key.ends_with("/.axiom_dir") || key == ".axiom_dir";
        if !is_dir_marker {
            self.adjust_namespace_counters_in_batch(
                &mut batch,
                namespace,
                old_size_opt,
                Some(new_meta.size),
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
        let versioning = self.namespace_versioning_enabled(namespace)?;
        if let Some(slice) = self.meta_keyspace.get(&mk)? {
            let meta: BlobMetadata = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt metadata record: {}", e)))?;

            let mut batch = self.db.batch();
            let now = Self::now_unix();

            batch.remove(&self.meta_keyspace, &mk);
            if let Some(exp) = meta.expires_at {
                batch.remove(&self.ttl_keyspace, Self::ttl_key(exp, namespace, key));
            }

            if versioning {
                // Archive the current revision, then record a delete marker.
                let mut archived = meta.clone();
                if archived.version_id.is_none() {
                    archived.version_id = Some(crate::models::generate_version_id());
                }
                let vid = archived.version_id.clone().unwrap_or_default();
                let vjson = serde_json::to_vec(&archived).map_err(|e| {
                    BlobError::Engine(format!("Failed to serialize version: {}", e))
                })?;
                batch.insert(
                    &self.versions_keyspace,
                    Self::version_key(namespace, key, &vid),
                    vjson,
                );
                let marker = BlobMetadata {
                    hash: String::new(),
                    size: 0,
                    content_type: String::new(),
                    created_at: now,
                    inline: true,
                    expires_at: None,
                    metadata: std::collections::HashMap::new(),
                    version_id: Some(crate::models::generate_version_id()),
                    is_delete_marker: true,
                    tags: std::collections::HashMap::new(),
                };
                let marker_vid = marker.version_id.clone().unwrap_or_default();
                let marker_json = serde_json::to_vec(&marker)
                    .map_err(|e| BlobError::Engine(format!("Failed to serialize marker: {}", e)))?;
                batch.insert(
                    &self.versions_keyspace,
                    Self::version_key(namespace, key, &marker_vid),
                    marker_json,
                );
                let is_dir_marker = key.ends_with("/.axiom_dir") || key == ".axiom_dir";
                if !is_dir_marker {
                    // The archived revision keeps its bytes counted; only the current
                    // object count drops.
                    self.adjust_namespace_counters_in_batch(
                        &mut batch,
                        namespace,
                        Some(0),
                        None,
                    )?;
                }
                batch.commit()?;
                return Ok((Some(meta), false));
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

    /// Lists keys in a namespace that have no current head but still have archived versions.
    /// Supports case-insensitive substring search and cursor pagination.
    pub fn list_deleted_keys(
        &self,
        namespace: &str,
        search: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<String>, Option<String>, usize), BlobError> {
        let mut prefix = namespace.as_bytes().to_vec();
        prefix.push(0);
        let mut keys = std::collections::BTreeSet::new();
        for guard in self.versions_keyspace.prefix(&prefix) {
            let (raw_key, _) = guard.into_inner()?;
            if let Some((_, key, _)) = Self::parse_version_key(&raw_key) {
                if key == ".axiom_dir" || key.ends_with("/.axiom_dir") {
                    continue;
                }
                if self.meta_keyspace.get(Self::meta_key(namespace, &key))?.is_none() {
                    keys.insert(key);
                }
            }
        }
        let total = keys.len();
        let needle = search
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let filtered: Vec<String> = keys
            .into_iter()
            .filter(|k| {
                needle
                    .as_ref()
                    .map(|n| k.to_ascii_lowercase().contains(n.as_str()))
                    .unwrap_or(true)
            })
            .collect();
        let start = cursor
            .map(|c| filtered.partition_point(|k| k.as_str() <= c))
            .unwrap_or(0);
        let limit = limit.clamp(1, 100);
        let mut page: Vec<String> = filtered.into_iter().skip(start).take(limit + 1).collect();
        let next_cursor = if page.len() > limit {
            page.truncate(limit);
            page.last().cloned()
        } else {
            None
        };
        Ok((page, next_cursor, total))
    }

    /// Retrieves metadata for a specific version of an object.
    pub fn get_version_metadata(
        &self,
        namespace: &str,
        key: &str,
        version_id: &str,
    ) -> Result<Option<BlobMetadata>, BlobError> {
        if let Some(cur) = self.get_metadata(namespace, key)? {
            if cur.version_id.as_deref() == Some(version_id) {
                return Ok(Some(cur));
            }
        }
        let vk = Self::version_key(namespace, key, version_id);
        if let Some(slice) = self.versions_keyspace.get(&vk)? {
            let meta: BlobMetadata = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt version record: {}", e)))?;
            Ok(Some(meta))
        } else {
            Ok(None)
        }
    }

    /// Lists all versions of an object, newest first, including delete markers.
    pub fn list_versions(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<Vec<BlobVersionEntry>, BlobError> {
        let mut entries: Vec<BlobVersionEntry> = Vec::new();
        let current = self.get_metadata(namespace, key)?;
        let current_vid = current
            .as_ref()
            .and_then(|m| m.version_id.clone())
            .unwrap_or_default();

        let mut prefix = namespace.as_bytes().to_vec();
        prefix.push(0);
        prefix.extend_from_slice(key.as_bytes());
        prefix.push(0);
        for guard in self.versions_keyspace.prefix(&prefix) {
            let (_, raw_val) = guard.into_inner()?;
            if let Ok(meta) = serde_json::from_slice::<BlobMetadata>(&raw_val) {
                let vid = meta.version_id.clone().unwrap_or_default();
                if !current_vid.is_empty() && vid == current_vid {
                    continue;
                }
                entries.push(BlobVersionEntry {
                    version_id: vid,
                    is_current: false,
                    metadata: meta,
                });
            }
        }

        if let Some(meta) = current {
            entries.push(BlobVersionEntry {
                version_id: meta.version_id.clone().unwrap_or_default(),
                is_current: true,
                metadata: meta,
            });
        }

        entries.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then_with(|| b.metadata.created_at.cmp(&a.metadata.created_at))
                .then_with(|| b.version_id.cmp(&a.version_id))
        });
        Ok(entries)
    }

    /// Permanently deletes one version. If the current head is deleted, the newest
    /// remaining non-marker version is promoted to current.
    /// Returns `(removed_metadata, should_delete_physical)`.
    pub fn delete_version(
        &self,
        namespace: &str,
        key: &str,
        version_id: &str,
    ) -> Result<(Option<BlobMetadata>, bool), BlobError> {
        let mk = Self::meta_key(namespace, key);
        let now = Self::now_unix();
        let current = if let Some(slice) = self.meta_keyspace.get(&mk)? {
            serde_json::from_slice::<BlobMetadata>(&slice).ok()
        } else {
            None
        };

        if let Some(cur) = current {
            if cur.version_id.as_deref() == Some(version_id) {
                let mut batch = self.db.batch();
                batch.remove(&self.meta_keyspace, &mk);
                if let Some(exp) = cur.expires_at {
                    batch.remove(&self.ttl_keyspace, Self::ttl_key(exp, namespace, key));
                }
                let should_delete = if !cur.hash.is_empty() {
                    let del = match self
                        .decrement_refcount_in_batch(&mut batch, &cur.hash, cur.inline, now)?
                    {
                        Some(r) => r.refcount == 0,
                        None => true,
                    };
                    if del && cur.inline && !cur.hash.is_empty() {
                        batch.remove(&self.inline_keyspace, cur.hash.as_bytes());
                    }
                    del
                } else {
                    false
                };
                let is_dir_marker = key.ends_with("/.axiom_dir") || key == ".axiom_dir";
                if !is_dir_marker {
                    self.adjust_namespace_counters_in_batch(
                        &mut batch,
                        namespace,
                        Some(cur.size),
                        None,
                    )?;
                }

                // Promote the newest remaining non-marker version, if any.
                let mut candidates: Vec<BlobMetadata> = Vec::new();
                let mut prefix = namespace.as_bytes().to_vec();
                prefix.push(0);
                prefix.extend_from_slice(key.as_bytes());
                prefix.push(0);
                for guard in self.versions_keyspace.prefix(&prefix) {
                    let (raw_k, raw_val) = guard.into_inner()?;
                    if let Ok(meta) = serde_json::from_slice::<BlobMetadata>(&raw_val) {
                        if !meta.is_delete_marker {
                            candidates.push(meta);
                        } else {
                            let _ = raw_k;
                        }
                    }
                }
                candidates.sort_by(|a, b| {
                    b.created_at.cmp(&a.created_at).then_with(|| {
                        b.version_id
                            .as_deref()
                            .unwrap_or("")
                            .cmp(a.version_id.as_deref().unwrap_or(""))
                    })
                });
                if let Some(promoted) = candidates.into_iter().next() {
                    let pvid = promoted.version_id.clone().unwrap_or_default();
                    let vk = Self::version_key(namespace, key, &pvid);
                    batch.remove(&self.versions_keyspace, &vk);
                    let pjson = serde_json::to_vec(&promoted).map_err(|e| {
                        BlobError::Engine(format!("Failed to serialize version: {}", e))
                    })?;
                    batch.insert(&self.meta_keyspace, &mk, pjson);
                    if let Some(exp) = promoted.expires_at {
                        batch.insert(&self.ttl_keyspace, Self::ttl_key(exp, namespace, key), b"");
                    }
                    if !is_dir_marker {
                        // The promoted revision was already counted as archived bytes.
                        self.adjust_namespace_counters_in_batch(
                            &mut batch,
                            namespace,
                            None,
                            Some(0),
                        )?;
                    }
                }

                batch.commit()?;
                return Ok((Some(cur), should_delete));
            }
        }

        let vk = Self::version_key(namespace, key, version_id);
        if let Some(slice) = self.versions_keyspace.get(&vk)? {
            let meta: BlobMetadata = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt version record: {}", e)))?;
            let mut batch = self.db.batch();
            batch.remove(&self.versions_keyspace, &vk);
            let should_delete = if meta.is_delete_marker || meta.hash.is_empty() {
                false
            } else {
                let del = match self.decrement_refcount_in_batch(
                    &mut batch,
                    &meta.hash,
                    meta.inline,
                    now,
                )? {
                    Some(r) => r.refcount == 0,
                    None => true,
                };
                if del && meta.inline {
                    batch.remove(&self.inline_keyspace, meta.hash.as_bytes());
                }
                del
            };
            if !meta.is_delete_marker && !meta.hash.is_empty() {
                self.adjust_namespace_totals_in_batch(
                    &mut batch,
                    namespace,
                    0,
                    -(meta.size as i64),
                )?;
            }
            batch.commit()?;
            return Ok((Some(meta), should_delete));
        }

        Ok((None, false))
    }

    /// Removes every archived version record in a namespace and releases their content refs.
    /// Returns the removed record count and content hashes that may now have zero refs.
    pub fn purge_versions_for_namespace(
        &self,
        namespace: &str,
    ) -> Result<(u64, Vec<String>), BlobError> {
        let mut prefix = namespace.as_bytes().to_vec();
        prefix.push(0);
        let mut records: Vec<(Vec<u8>, BlobMetadata)> = Vec::new();
        for guard in self.versions_keyspace.prefix(&prefix) {
            let (raw_key, raw_val) = guard.into_inner()?;
            if let Ok(meta) = serde_json::from_slice::<BlobMetadata>(&raw_val) {
                records.push((raw_key.to_vec(), meta));
            } else {
                records.push((
                    raw_key.to_vec(),
                    BlobMetadata {
                        hash: String::new(),
                        size: 0,
                        content_type: String::new(),
                        created_at: 0,
                        inline: true,
                        expires_at: None,
                        metadata: std::collections::HashMap::new(),
                        version_id: None,
                        is_delete_marker: true,
                        tags: std::collections::HashMap::new(),
                    },
                ));
            }
        }
        let count = records.len() as u64;
        if records.is_empty() {
            return Ok((0, Vec::new()));
        }
        let mut batch = self.db.batch();
        let now = Self::now_unix();
        let mut hashes = Vec::new();
        let mut removed_bytes: i64 = 0;
        for (raw_key, meta) in records {
            batch.remove(&self.versions_keyspace, raw_key);
            if !meta.is_delete_marker && !meta.hash.is_empty() {
                hashes.push(meta.hash.clone());
                removed_bytes = removed_bytes.saturating_add(meta.size.min(i64::MAX as u64) as i64);
                let should_delete = match self.decrement_refcount_in_batch(
                    &mut batch,
                    &meta.hash,
                    meta.inline,
                    now,
                )? {
                    Some(r) => r.refcount == 0,
                    None => true,
                };
                if should_delete && meta.inline {
                    batch.remove(&self.inline_keyspace, meta.hash.as_bytes());
                }
            }
        }
        if removed_bytes > 0 {
            self.adjust_namespace_totals_in_batch(
                &mut batch,
                namespace,
                0,
                -removed_bytes,
            )?;
        }
        batch.commit()?;
        Ok((count, hashes))
    }

    /// Replaces the tags on the current object head without creating a new version.
    pub fn set_tags(
        &self,
        namespace: &str,
        key: &str,
        tags: std::collections::HashMap<String, String>,
    ) -> Result<Option<BlobMetadata>, BlobError> {
        let mk = Self::meta_key(namespace, key);
        if let Some(slice) = self.meta_keyspace.get(&mk)? {
            let mut meta: BlobMetadata = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt metadata record: {}", e)))?;
            meta.tags = tags;
            let json = serde_json::to_vec(&meta)
                .map_err(|e| BlobError::Engine(format!("Failed to serialize metadata: {}", e)))?;
            self.meta_keyspace.insert(&mk, json)?;
            Ok(Some(meta))
        } else {
            Ok(None)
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

        for guard in self.versions_keyspace.iter() {
            let (_, raw_val) = guard.into_inner()?;
            if let Ok(meta) = serde_json::from_slice::<BlobMetadata>(&raw_val) {
                if !meta.is_delete_marker && !meta.hash.is_empty() {
                    stats.total_logical_bytes += meta.size;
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
