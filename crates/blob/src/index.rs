/*
 * Embedded Fjall LSM index managing object metadata, content deduplication, and inline payloads.
 * Owned by: blob
 * Key deps: fjall, serde_json
 * Invariants: Metadata commits must only occur after blob payload durability has been achieved.
 * Last structural change: Initial implementation of Phase 1 Blob Engine.
 */

use crate::error::BlobError;
use crate::models::{BlobEntry, BlobMetadata, ContentRef, NamespaceInfo, PutCondition};
use fjall::{Database, Keyspace, KeyspaceCreateOptions, OwnedWriteBatch};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

pub const DEFAULT_GC_GRACE_SECS: i64 = 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NamespaceRecord {
    pub name: String,
    pub created_at: i64,
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub is_public: bool,
    #[serde(default)]
    pub cors_origins: Vec<String>,
    #[serde(default)]
    pub total_objects: u64,
    #[serde(default)]
    pub total_bytes: u64,
}

pub struct BlobIndex {
    db: Database,
    /// Keyspace `meta`: key is `{namespace}\0{key}` -> JSON BlobMetadata
    meta_keyspace: Keyspace,
    /// Keyspace `content`: key is `{hash}` -> JSON ContentRef (refcount tracking)
    content_keyspace: Keyspace,
    /// Keyspace `inline`: key is `{hash}` -> raw bytes for small payloads
    inline_keyspace: Keyspace,
    /// Keyspace `namespaces`: key is `{namespace}` -> JSON NamespaceRecord
    namespaces_keyspace: Keyspace,
    /// Keyspace `uploads`: key is `{upload_id}` -> JSON UploadSession
    uploads_keyspace: Keyspace,
    /// Keyspace `gc_pending`: key is `{deletable_after_be:8}{hash}` -> empty
    gc_pending_keyspace: Keyspace,
    /// Keyspace `ttl_index`: key is `{expires_at_be:8}{namespace}\0{key}` -> empty
    ttl_keyspace: Keyspace,
    /// Keyspace `state`: key is e.g. `scrub_cursor` -> state bytes
    state_keyspace: Keyspace,
}

impl BlobIndex {
    /// Opens or creates the Fjall LSM keyspaces for blob metadata indexing.
    /// CONTRACT:
    ///  - Precondition: `path` must be a directory path with write permissions.
    ///  - Returns `BlobIndex` with `meta`, `content`, `inline`, `namespaces`, `uploads`, `gc_pending`, `ttl_index`, and `state` keyspaces ready.
    ///  - Idempotent: Yes.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, BlobError> {
        let db = Database::builder(path.as_ref())
            .cache_size(16 * 1024 * 1024)
            .worker_threads(1)
            .max_cached_files(Some(64))
            .open()?;

        let meta_keyspace = db.keyspace("meta", KeyspaceCreateOptions::default)?;
        let content_keyspace = db.keyspace("content", KeyspaceCreateOptions::default)?;
        let inline_keyspace = db.keyspace("inline", KeyspaceCreateOptions::default)?;
        let namespaces_keyspace = db.keyspace("namespaces", KeyspaceCreateOptions::default)?;
        let uploads_keyspace = db.keyspace("uploads", KeyspaceCreateOptions::default)?;
        let gc_pending_keyspace = db.keyspace("gc_pending", KeyspaceCreateOptions::default)?;
        let ttl_keyspace = db.keyspace("ttl_index", KeyspaceCreateOptions::default)?;
        let state_keyspace = db.keyspace("state", KeyspaceCreateOptions::default)?;

        Ok(Self {
            db,
            meta_keyspace,
            content_keyspace,
            inline_keyspace,
            namespaces_keyspace,
            uploads_keyspace,
            gc_pending_keyspace,
            ttl_keyspace,
            state_keyspace,
        })
    }

    fn gc_key(deletable_after: i64, hash: &str) -> Vec<u8> {
        let mut k = Vec::with_capacity(8 + hash.len());
        k.extend_from_slice(&deletable_after.to_be_bytes());
        k.extend_from_slice(hash.as_bytes());
        k
    }

    fn ttl_key(expires_at: i64, namespace: &str, key: &str) -> Vec<u8> {
        let mut k = Vec::with_capacity(8 + namespace.len() + 1 + key.len());
        k.extend_from_slice(&expires_at.to_be_bytes());
        k.extend_from_slice(namespace.as_bytes());
        k.push(0);
        k.extend_from_slice(key.as_bytes());
        k
    }

    fn now_unix() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    }

    /// Formats compound key for the metadata keyspace: `{namespace}\0{key}`.
    fn meta_key(namespace: &str, key: &str) -> Vec<u8> {
        let mut k = Vec::with_capacity(namespace.len() + 1 + key.len());
        k.extend_from_slice(namespace.as_bytes());
        k.push(0); // NUL byte delimiter guarantees namespace boundary cannot collide with key
        k.extend_from_slice(key.as_bytes());
        k
    }

    /// Parses compound key back into (namespace, key) tuple.
    fn parse_meta_key(bytes: &[u8]) -> Option<(String, String)> {
        let pos = bytes.iter().position(|&b| b == 0)?;
        let ns = std::str::from_utf8(&bytes[..pos]).ok()?.to_string();
        let key = std::str::from_utf8(&bytes[pos + 1..]).ok()?.to_string();
        Some((ns, key))
    }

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

    /// Atomically updates a namespace's running object count and cumulative byte size.
    pub fn adjust_namespace_counters(
        &self,
        namespace: &str,
        old_size: Option<u64>,
        new_size: Option<u64>,
    ) -> Result<(), BlobError> {
        let (mut record, created_now) =
            if let Some(slice) = self.namespaces_keyspace.get(namespace.as_bytes())? {
                let r: NamespaceRecord = serde_json::from_slice(&slice)
                    .map_err(|e| BlobError::Engine(format!("Corrupt namespace record: {}", e)))?;
                (r, false)
            } else {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                (
                    NamespaceRecord {
                        name: namespace.to_string(),
                        created_at: now,
                        max_bytes: None,
                        is_public: false,
                        cors_origins: Vec::new(),
                        total_objects: 0,
                        total_bytes: 0,
                    },
                    true,
                )
            };

        match (old_size, new_size) {
            (None, Some(add)) => {
                // New object created
                record.total_objects = record.total_objects.saturating_add(1);
                record.total_bytes = record.total_bytes.saturating_add(add);
            }
            (Some(sub), None) => {
                // Object deleted
                record.total_objects = record.total_objects.saturating_sub(1);
                record.total_bytes = record.total_bytes.saturating_sub(sub);
            }
            (Some(sub), Some(add)) => {
                // Object overwritten with different size
                record.total_bytes = record.total_bytes.saturating_sub(sub).saturating_add(add);
            }
            (None, None) => {}
        }

        let bytes = serde_json::to_vec(&record)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
        self.namespaces_keyspace
            .insert(namespace.as_bytes(), bytes)?;
        let _ = created_now;
        Ok(())
    }

    fn adjust_namespace_counters_in_batch(
        &self,
        batch: &mut OwnedWriteBatch,
        namespace: &str,
        old_size: Option<u64>,
        new_size: Option<u64>,
    ) -> Result<(), BlobError> {
        let mut record = if let Some(slice) = self.namespaces_keyspace.get(namespace.as_bytes())? {
            serde_json::from_slice::<NamespaceRecord>(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt namespace record: {}", e)))?
        } else {
            NamespaceRecord {
                name: namespace.to_string(),
                created_at: Self::now_unix(),
                max_bytes: None,
                is_public: false,
                cors_origins: Vec::new(),
                total_objects: 0,
                total_bytes: 0,
            }
        };

        match (old_size, new_size) {
            (None, Some(add)) => {
                record.total_objects = record.total_objects.saturating_add(1);
                record.total_bytes = record.total_bytes.saturating_add(add);
            }
            (Some(sub), None) => {
                record.total_objects = record.total_objects.saturating_sub(1);
                record.total_bytes = record.total_bytes.saturating_sub(sub);
            }
            (Some(sub), Some(add)) => {
                record.total_bytes = record.total_bytes.saturating_sub(sub).saturating_add(add);
            }
            (None, None) => {}
        }

        let bytes = serde_json::to_vec(&record)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
        batch.insert(&self.namespaces_keyspace, namespace.as_bytes(), bytes);
        Ok(())
    }

    fn ensure_namespace_in_batch(
        &self,
        batch: &mut OwnedWriteBatch,
        namespace: &str,
    ) -> Result<(), BlobError> {
        if self
            .namespaces_keyspace
            .get(namespace.as_bytes())?
            .is_none()
        {
            let record = NamespaceRecord {
                name: namespace.to_string(),
                created_at: Self::now_unix(),
                max_bytes: None,
                is_public: false,
                cors_origins: Vec::new(),
                total_objects: 0,
                total_bytes: 0,
            };
            let bytes = serde_json::to_vec(&record)
                .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
            batch.insert(&self.namespaces_keyspace, namespace.as_bytes(), bytes);
        }
        Ok(())
    }

    /// Ensures that an explicit namespace record exists in the index.
    pub fn ensure_namespace(&self, namespace: &str) -> Result<(), BlobError> {
        if self
            .namespaces_keyspace
            .get(namespace.as_bytes())?
            .is_none()
        {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let record = NamespaceRecord {
                name: namespace.to_string(),
                created_at: now,
                max_bytes: None,
                is_public: false,
                cors_origins: Vec::new(),
                total_objects: 0,
                total_bytes: 0,
            };
            let bytes = serde_json::to_vec(&record)
                .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
            self.namespaces_keyspace
                .insert(namespace.as_bytes(), bytes)?;
        }
        Ok(())
    }

    /// Registers a new namespace with an optional quota limit and public status.
    pub fn create_namespace(
        &self,
        name: &str,
        max_bytes: Option<u64>,
        is_public: bool,
    ) -> Result<NamespaceInfo, BlobError> {
        if self.namespaces_keyspace.get(name.as_bytes())?.is_some() {
            return Err(BlobError::Engine(format!(
                "Namespace '{}' already exists",
                name
            )));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let record = NamespaceRecord {
            name: name.to_string(),
            created_at: now,
            max_bytes,
            is_public,
            cors_origins: Vec::new(),
            total_objects: 0,
            total_bytes: 0,
        };
        let bytes = serde_json::to_vec(&record)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
        self.namespaces_keyspace.insert(name.as_bytes(), bytes)?;
        Ok(NamespaceInfo {
            name: name.to_string(),
            created_at: now,
            max_bytes,
            total_objects: 0,
            total_bytes: 0,
            is_public,
            cors_origins: Vec::new(),
        })
    }

    /// Retrieves detailed info and current storage usage for a single namespace.
    /// Uses O(1) atomic counters stored in the namespace record.
    pub fn get_namespace_info(&self, name: &str) -> Result<Option<NamespaceInfo>, BlobError> {
        if let Some(slice) = self.namespaces_keyspace.get(name.as_bytes())? {
            let r: NamespaceRecord = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt namespace record: {}", e)))?;
            Ok(Some(NamespaceInfo {
                name: r.name,
                created_at: r.created_at,
                max_bytes: r.max_bytes,
                total_objects: r.total_objects,
                total_bytes: r.total_bytes,
                is_public: r.is_public,
                cors_origins: r.cors_origins,
            }))
        } else {
            // Check if any legacy objects exist under this namespace prefix
            let mut base_prefix = name.as_bytes().to_vec();
            base_prefix.push(0);
            let mut legacy_iter = self.meta_keyspace.prefix(&base_prefix);
            if legacy_iter.next().is_some() {
                // Self-heal: ensure namespace record exists and recalculate
                self.recalculate_namespace_counters(name)
            } else {
                Ok(None)
            }
        }
    }

    /// Recalculates namespace atomic counters from scratch and saves the record.
    pub fn recalculate_namespace_counters(
        &self,
        name: &str,
    ) -> Result<Option<NamespaceInfo>, BlobError> {
        let (record, exists) = if let Some(slice) = self.namespaces_keyspace.get(name.as_bytes())? {
            let r: NamespaceRecord = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt namespace record: {}", e)))?;
            (r, true)
        } else {
            (
                NamespaceRecord {
                    name: name.to_string(),
                    created_at: 0,
                    max_bytes: None,
                    is_public: false,
                    cors_origins: Vec::new(),
                    total_objects: 0,
                    total_bytes: 0,
                },
                false,
            )
        };

        let mut base_prefix = name.as_bytes().to_vec();
        base_prefix.push(0);
        let mut total_objects = 0u64;
        let mut total_bytes = 0u64;
        let mut found_objects = false;

        for guard in self.meta_keyspace.prefix(&base_prefix) {
            let (raw_key, raw_val) = guard.into_inner()?;
            if let Some((_, key)) = Self::parse_meta_key(&raw_key) {
                if key.ends_with("/.axiom_dir") || key == ".axiom_dir" {
                    continue;
                }
            }
            if let Ok(meta) = serde_json::from_slice::<BlobMetadata>(&raw_val) {
                total_objects += 1;
                total_bytes += meta.size;
                found_objects = true;
            }
        }

        if !exists && !found_objects {
            return Ok(None);
        }

        let mut updated_rec = record;
        updated_rec.total_objects = total_objects;
        updated_rec.total_bytes = total_bytes;

        let bytes = serde_json::to_vec(&updated_rec)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
        self.namespaces_keyspace.insert(name.as_bytes(), bytes)?;

        Ok(Some(NamespaceInfo {
            name: updated_rec.name,
            created_at: updated_rec.created_at,
            max_bytes: updated_rec.max_bytes,
            total_objects,
            total_bytes,
            is_public: updated_rec.is_public,
            cors_origins: updated_rec.cors_origins,
        }))
    }

    /// Lists all namespaces with their metadata and live storage metrics.
    /// Fast O(1) per-namespace read without scanning all object metadata keys.
    pub fn list_namespaces_info(&self) -> Result<Vec<NamespaceInfo>, BlobError> {
        let mut result = Vec::new();

        for guard in self.namespaces_keyspace.iter() {
            let (raw_key, raw_val) = guard.into_inner()?;
            if let Ok(rec) = serde_json::from_slice::<NamespaceRecord>(&raw_val) {
                result.push(NamespaceInfo {
                    name: rec.name,
                    created_at: rec.created_at,
                    max_bytes: rec.max_bytes,
                    total_objects: rec.total_objects,
                    total_bytes: rec.total_bytes,
                    is_public: rec.is_public,
                    cors_origins: rec.cors_origins,
                });
            } else if let Ok(name) = std::str::from_utf8(&raw_key) {
                result.push(NamespaceInfo {
                    name: name.to_string(),
                    created_at: 0,
                    max_bytes: None,
                    total_objects: 0,
                    total_bytes: 0,
                    is_public: false,
                    cors_origins: Vec::new(),
                });
            }
        }

        result.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(result)
    }

    /// Checks whether the specified namespace allows unauthenticated public reads.
    pub fn is_namespace_public(&self, namespace: &str) -> Result<bool, BlobError> {
        if let Some(slice) = self.namespaces_keyspace.get(namespace.as_bytes())? {
            if let Ok(record) = serde_json::from_slice::<NamespaceRecord>(&slice) {
                return Ok(record.is_public);
            }
        }
        Ok(false)
    }

    /// Retrieves CORS allowed origins for the specified namespace.
    pub fn get_namespace_cors(&self, namespace: &str) -> Result<Vec<String>, BlobError> {
        if let Some(slice) = self.namespaces_keyspace.get(namespace.as_bytes())? {
            if let Ok(record) = serde_json::from_slice::<NamespaceRecord>(&slice) {
                return Ok(record.cors_origins);
            }
        }
        Ok(Vec::new())
    }

    /// Updates namespace quota, visibility (is_public), CORS, or renames namespace.
    pub fn update_namespace(
        &self,
        name: &str,
        new_name: Option<&str>,
        max_bytes: Option<Option<u64>>,
        is_public: Option<bool>,
        cors_origins: Option<Vec<String>>,
    ) -> Result<NamespaceInfo, BlobError> {
        let mut info = self
            .get_namespace_info(name)?
            .ok_or_else(|| BlobError::NamespaceNotFound(name.to_string()))?;

        let target_name = if let Some(nn) = new_name {
            if nn != name {
                // Check if target name already exists
                if self.namespaces_keyspace.get(nn.as_bytes())?.is_some() {
                    return Err(BlobError::Engine(format!(
                        "Target namespace '{}' already exists",
                        nn
                    )));
                }

                // Re-key all objects in meta_keyspace from {name}\0{key} to {nn}\0{key}
                let mut old_prefix = name.as_bytes().to_vec();
                old_prefix.push(0);

                let mut to_migrate = Vec::new();
                for guard in self.meta_keyspace.prefix(&old_prefix) {
                    let (raw_key, raw_val) = guard.into_inner()?;
                    if let Some((_, key)) = Self::parse_meta_key(&raw_key) {
                        to_migrate.push((raw_key, key, raw_val));
                    }
                }

                for (old_key, key, raw_val) in to_migrate {
                    let new_meta_k = Self::meta_key(nn, &key);
                    self.meta_keyspace.insert(&new_meta_k, &*raw_val)?;
                    self.meta_keyspace.remove(&*old_key)?;
                }

                // Remove old namespace record
                self.namespaces_keyspace.remove(name.as_bytes())?;
                nn
            } else {
                name
            }
        } else {
            name
        };

        let new_max_bytes = match max_bytes {
            Some(quota) => quota,
            None => info.max_bytes,
        };

        let new_is_public = is_public.unwrap_or(info.is_public);
        let new_cors = cors_origins.unwrap_or(info.cors_origins);

        let record = NamespaceRecord {
            name: target_name.to_string(),
            created_at: if info.created_at > 0 {
                info.created_at
            } else {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64
            },
            max_bytes: new_max_bytes,
            is_public: new_is_public,
            cors_origins: new_cors.clone(),
            total_objects: info.total_objects,
            total_bytes: info.total_bytes,
        };

        let bytes = serde_json::to_vec(&record)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
        self.namespaces_keyspace
            .insert(target_name.as_bytes(), bytes)?;

        info.name = target_name.to_string();
        info.max_bytes = new_max_bytes;
        info.is_public = new_is_public;
        info.cors_origins = new_cors;
        Ok(info)
    }

    /// Removes a namespace record from the keyspace.
    pub fn remove_namespace_record(&self, name: &str) -> Result<(), BlobError> {
        self.namespaces_keyspace.remove(name.as_bytes())?;
        Ok(())
    }

    /// Lists all distinct namespace names currently registered or containing objects.
    pub fn list_namespaces(&self) -> Result<Vec<String>, BlobError> {
        let infos = self.list_namespaces_info()?;
        Ok(infos.into_iter().map(|i| i.name).collect())
    }

    /// Persists an active chunked upload session descriptor.
    pub fn save_upload_session(
        &self,
        session: &crate::models::UploadSession,
    ) -> Result<(), BlobError> {
        let bytes = serde_json::to_vec(session)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize upload session: {}", e)))?;
        self.uploads_keyspace
            .insert(session.upload_id.as_bytes(), bytes)?;
        Ok(())
    }

    /// Retrieves an active upload session by its upload_id.
    pub fn get_upload_session(
        &self,
        upload_id: &str,
    ) -> Result<Option<crate::models::UploadSession>, BlobError> {
        if let Some(slice) = self.uploads_keyspace.get(upload_id.as_bytes())? {
            let session: crate::models::UploadSession = serde_json::from_slice(&slice)
                .map_err(|e| BlobError::Engine(format!("Corrupt upload session record: {}", e)))?;
            Ok(Some(session))
        } else {
            Ok(None)
        }
    }

    /// Deletes an upload session from the index.
    pub fn delete_upload_session(&self, upload_id: &str) -> Result<bool, BlobError> {
        let exists = self.uploads_keyspace.get(upload_id.as_bytes())?.is_some();
        if exists {
            self.uploads_keyspace.remove(upload_id.as_bytes())?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Lists all active upload sessions stored in the index.
    pub fn list_upload_sessions(&self) -> Result<Vec<crate::models::UploadSession>, BlobError> {
        let mut sessions = Vec::new();
        for guard in self.uploads_keyspace.iter() {
            let (_, raw_val) = guard.into_inner()?;
            if let Ok(session) = serde_json::from_slice::<crate::models::UploadSession>(&raw_val) {
                sessions.push(session);
            }
        }
        Ok(sessions)
    }

    /// Returns a list of all distinct content hashes stored across the index for integrity scrubbing.
    pub fn list_content_hashes(&self) -> Result<Vec<String>, BlobError> {
        let mut hashes = Vec::new();
        for guard in self.content_keyspace.iter() {
            let (raw_key, _) = guard.into_inner()?;
            if let Ok(hash_str) = std::str::from_utf8(&raw_key) {
                hashes.push(hash_str.to_string());
            }
        }
        Ok(hashes)
    }

    /// Identifies and purges expired blobs via `ttl_index` (O(expired) instead of full table scan).
    /// Returns a list of `(namespace, key, hash, should_delete_physical_file)`.
    pub fn sweep_expired_blobs(
        &self,
        now: i64,
    ) -> Result<Vec<(String, String, String, bool)>, BlobError> {
        let mut expired = Vec::new();
        let mut stale_ttl_keys = Vec::new();

        for guard in self.ttl_keyspace.iter() {
            let (raw_key, _) = guard.into_inner()?;
            if raw_key.len() < 8 {
                continue;
            }
            let exp = i64::from_be_bytes(raw_key[..8].try_into().unwrap_or([0; 8]));
            if exp > now {
                break;
            }
            if let Some((ns, key)) = Self::parse_meta_key(&raw_key[8..]) {
                expired.push((ns, key));
            } else {
                stale_ttl_keys.push(raw_key.to_vec());
            }
        }

        if !stale_ttl_keys.is_empty() {
            let mut batch = self.db.batch();
            for k in stale_ttl_keys {
                batch.remove(&self.ttl_keyspace, k);
            }
            let _ = batch.commit();
        }

        let mut deleted = Vec::with_capacity(expired.len());
        for (ns, key) in expired {
            if let Ok((Some(meta), should_delete)) = self.commit_delete(&ns, &key) {
                deleted.push((ns, key, meta.hash, should_delete));
            }
        }

        Ok(deleted)
    }

    /// Reads the persisted scrub cursor hash (if any).
    pub fn get_scrub_cursor(&self) -> Result<Option<String>, BlobError> {
        if let Some(slice) = self.state_keyspace.get(b"scrub_cursor")? {
            Ok(std::str::from_utf8(&slice).ok().map(|s| s.to_string()))
        } else {
            Ok(None)
        }
    }

    /// Persists or clears the scrub cursor hash.
    pub fn set_scrub_cursor(&self, cursor: Option<&str>) -> Result<(), BlobError> {
        match cursor {
            Some(c) => self.state_keyspace.insert(b"scrub_cursor", c.as_bytes())?,
            None => self.state_keyspace.remove(b"scrub_cursor")?,
        }
        Ok(())
    }

    /// Phase 1 reconciler: scans `meta` to verify/repair `content` refcounts, `namespaces` counters, and `ttl_index`.
    /// Returns `(repaired_content_refs, repaired_namespaces)`.
    pub fn reconcile_index(&self, grace_secs: i64) -> Result<(usize, usize), BlobError> {
        let mut expected_refs: HashMap<String, (u64, u64, i64, bool)> = HashMap::new();
        let mut expected_ns: HashMap<String, (u64, u64)> = HashMap::new();
        let mut ttl_entries: Vec<Vec<u8>> = Vec::new();
        let now = Self::now_unix();

        for guard in self.meta_keyspace.iter() {
            let (raw_key, raw_val) = guard.into_inner()?;
            let Some((ns, key)) = Self::parse_meta_key(&raw_key) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<BlobMetadata>(&raw_val) else {
                continue;
            };

            let entry = expected_refs.entry(meta.hash.clone()).or_insert((
                0,
                meta.size,
                meta.created_at,
                meta.inline,
            ));
            entry.0 += 1;
            if !meta.inline {
                entry.3 = false;
            }

            let is_dir_marker = key.ends_with("/.axiom_dir") || key == ".axiom_dir";
            if !is_dir_marker {
                let ns_entry = expected_ns.entry(ns.clone()).or_insert((0, 0));
                ns_entry.0 += 1;
                ns_entry.1 += meta.size;
            } else {
                expected_ns.entry(ns.clone()).or_insert((0, 0));
            }

            if let Some(exp) = meta.expires_at {
                ttl_entries.push(Self::ttl_key(exp, &ns, &key));
            }
        }

        let mut batch = self.db.batch();
        let mut repaired_refs = 0usize;
        let mut repaired_ns = 0usize;

        // Reconcile existing content records
        let mut seen_hashes = std::collections::HashSet::new();
        for guard in self.content_keyspace.iter() {
            let (raw_key, raw_val) = guard.into_inner()?;
            let Ok(hash) = std::str::from_utf8(&raw_key).map(|s| s.to_string()) else {
                continue;
            };
            seen_hashes.insert(hash.clone());
            let Ok(mut cur) = serde_json::from_slice::<ContentRef>(&raw_val) else {
                continue;
            };
            match expected_refs.get(&hash) {
                Some(&(exp_count, _, _, _)) => {
                    if cur.refcount != exp_count || cur.deletable_after.is_some() {
                        if let Some(del_at) = cur.deletable_after.take() {
                            batch.remove(&self.gc_pending_keyspace, Self::gc_key(del_at, &hash));
                        }
                        cur.refcount = exp_count;
                        if let Ok(bytes) = serde_json::to_vec(&cur) {
                            batch.insert(&self.content_keyspace, hash.as_bytes(), bytes);
                        }
                        repaired_refs += 1;
                    }
                }
                None => {
                    if cur.refcount != 0 || cur.deletable_after.is_none() {
                        let del_at = cur
                            .deletable_after
                            .unwrap_or(now.saturating_add(grace_secs));
                        cur.refcount = 0;
                        cur.deletable_after = Some(del_at);
                        if let Ok(bytes) = serde_json::to_vec(&cur) {
                            batch.insert(&self.content_keyspace, hash.as_bytes(), bytes);
                        }
                        batch.insert(&self.gc_pending_keyspace, Self::gc_key(del_at, &hash), b"");
                        repaired_refs += 1;
                    }
                }
            }
        }

        // Insert missing content refs
        for (hash, (exp_count, size, created_at, _)) in expected_refs {
            if !seen_hashes.contains(&hash) {
                let rec = ContentRef {
                    refcount: exp_count,
                    size,
                    created_at,
                    deletable_after: None,
                };
                if let Ok(bytes) = serde_json::to_vec(&rec) {
                    batch.insert(&self.content_keyspace, hash.as_bytes(), bytes);
                }
                repaired_refs += 1;
            }
        }

        // Reconcile namespace counters
        for (ns, (exp_objs, exp_bytes)) in expected_ns {
            if let Some(slice) = self.namespaces_keyspace.get(ns.as_bytes())? {
                if let Ok(mut rec) = serde_json::from_slice::<NamespaceRecord>(&slice) {
                    if rec.total_objects != exp_objs || rec.total_bytes != exp_bytes {
                        rec.total_objects = exp_objs;
                        rec.total_bytes = exp_bytes;
                        if let Ok(bytes) = serde_json::to_vec(&rec) {
                            batch.insert(&self.namespaces_keyspace, ns.as_bytes(), bytes);
                        }
                        repaired_ns += 1;
                    }
                }
            }
        }

        // Ensure TTL index entries exist
        for tk in ttl_entries {
            batch.insert(&self.ttl_keyspace, tk, b"");
        }

        batch.commit()?;
        Ok((repaired_refs, repaired_ns))
    }
}
