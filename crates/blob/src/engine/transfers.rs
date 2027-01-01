/*
 * Blob copy, move, prefix transfer, and prefix deletion operations.
 * Owned by: crates/blob
 */

use super::*;

impl BlobEngine {
    /// Duplicates an existing object into a target key/namespace at zero physical I/O cost (content-addressed refcount increment).
    /// CONTRACT:
    ///  - Precondition: Source object must exist.
    ///  - Precondition: Target namespace must have sufficient quota headroom.
    ///  - Side effects: Increments BLAKE3 hash refcount; writes new metadata record.
    pub async fn copy_blob(
        &self,
        src_ns: &str,
        src_key: &str,
        dest_ns: &str,
        dest_key: &str,
    ) -> Result<BlobMetadata, BlobError> {
        validate_namespace(src_ns)?;
        validate_key(src_key)?;
        validate_namespace(dest_ns)?;
        validate_key(dest_key)?;

        let src_meta =
            self.index
                .get_metadata(src_ns, src_key)?
                .ok_or_else(|| BlobError::NotFound {
                    namespace: src_ns.to_string(),
                    key: src_key.to_string(),
                })?;

        // Enforce destination quota ceiling
        if let Some(info) = self.index.get_namespace_info(dest_ns)? {
            if let Some(max_quota) = info.max_bytes {
                let existing_size = if self.index.namespace_versioning_enabled(dest_ns)? {
                    0
                } else {
                    self.index
                        .get_metadata(dest_ns, dest_key)?
                        .map(|m| m.size)
                        .unwrap_or(0)
                };
                let net_bytes = info.total_bytes.saturating_sub(existing_size);
                if net_bytes + src_meta.size > max_quota {
                    return Err(BlobError::QuotaExceeded {
                        namespace: dest_ns.to_string(),
                        current: net_bytes,
                        requested: src_meta.size,
                        max: max_quota,
                    });
                }
            }
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let dest_meta = BlobMetadata {
            hash: src_meta.hash.clone(),
            size: src_meta.size,
            content_type: src_meta.content_type.clone(),
            created_at: now,
            inline: src_meta.inline,
            expires_at: src_meta.expires_at,
            metadata: src_meta.metadata.clone(),
            version_id: Some(crate::models::generate_version_id()),
            is_delete_marker: false,
            tags: src_meta.tags.clone(),
        };

        let (_ref, orphaned) = self.index.commit_put(dest_ns, dest_key, &dest_meta)?;
        if let Some(old_hash) = orphaned {
            let _ = self.store.remove(&old_hash).await;
        }
        Ok(dest_meta)
    }

    /// Moves or renames an existing object to a target key or namespace.
    /// CONTRACT:
    ///  - Precondition: Source object must exist.
    ///  - Side effects: Performs zero-cost copy then deletes source key.
    pub async fn move_blob(
        &self,
        src_ns: &str,
        src_key: &str,
        dest_ns: &str,
        dest_key: &str,
    ) -> Result<BlobMetadata, BlobError> {
        if src_ns == dest_ns && src_key == dest_key {
            return self.head(src_ns, src_key);
        }
        let meta = self.copy_blob(src_ns, src_key, dest_ns, dest_key).await?;
        let _ = self.delete(src_ns, src_key).await?;
        Ok(meta)
    }

    /// Recursively copies all objects matching a prefix into a destination prefix.
    pub async fn copy_prefix(
        &self,
        src_ns: &str,
        src_prefix: &str,
        dest_ns: &str,
        dest_prefix: &str,
    ) -> Result<u64, BlobError> {
        validate_namespace(src_ns)?;
        validate_namespace(dest_ns)?;

        if src_ns == dest_ns {
            if src_prefix == dest_prefix {
                return Err(BlobError::InvalidKey(
                    "Source and destination prefixes cannot be identical".to_string(),
                ));
            }
            if dest_prefix.starts_with(src_prefix) {
                return Err(BlobError::InvalidKey(
                    "Cannot copy a prefix into itself or a sub-prefix of itself".to_string(),
                ));
            }
        }

        let mut count = 0u64;
        let mut cursor = None;
        loop {
            let (items, next_cursor) =
                self.index
                    .list(src_ns, Some(src_prefix), cursor.as_deref(), 1000)?;
            if items.is_empty() {
                break;
            }
            for entry in items {
                let rel = &entry.key[src_prefix.len()..];
                let new_key = format!("{}{}", dest_prefix, rel);
                self.copy_blob(src_ns, &entry.key, dest_ns, &new_key)
                    .await?;
                count += 1;
            }
            if next_cursor.is_none() {
                break;
            }
            cursor = next_cursor;
        }
        Ok(count)
    }

    /// Recursively moves all objects matching a prefix into a destination prefix.
    pub async fn move_prefix(
        &self,
        src_ns: &str,
        src_prefix: &str,
        dest_ns: &str,
        dest_prefix: &str,
    ) -> Result<u64, BlobError> {
        validate_namespace(src_ns)?;
        validate_namespace(dest_ns)?;

        if src_ns == dest_ns {
            if src_prefix == dest_prefix {
                return Err(BlobError::InvalidKey(
                    "Source and destination prefixes cannot be identical".to_string(),
                ));
            }
            if dest_prefix.starts_with(src_prefix) {
                return Err(BlobError::InvalidKey(
                    "Cannot move a prefix into itself or a sub-prefix of itself".to_string(),
                ));
            }
        }

        let mut count = 0u64;
        loop {
            let (items, _) = self.index.list(src_ns, Some(src_prefix), None, 1000)?;
            if items.is_empty() {
                break;
            }
            let mut moved_any = false;
            for entry in items {
                let rel = &entry.key[src_prefix.len()..];
                let new_key = format!("{}{}", dest_prefix, rel);
                self.move_blob(src_ns, &entry.key, dest_ns, &new_key)
                    .await?;
                count += 1;
                moved_any = true;
            }
            if !moved_any {
                break;
            }
        }
        Ok(count)
    }

    /// Recursively deletes all objects matching a prefix.
    pub async fn delete_prefix(&self, ns: &str, prefix: &str) -> Result<u64, BlobError> {
        validate_namespace(ns)?;
        let mut count = 0u64;
        let clean_prefix = prefix.trim();

        // Calculate parent prefix if this is a subfolder (e.g., "parent/sub/" -> "parent/")
        let parent_prefix = {
            let stripped = clean_prefix.strip_suffix('/').unwrap_or(clean_prefix);
            stripped.rsplit_once('/').map(|(p, _)| format!("{}/", p))
        };

        loop {
            let (items, _) = self.index.list(ns, Some(clean_prefix), None, 1000)?;
            if items.is_empty() {
                break;
            }
            let mut deleted_any = false;
            for entry in items {
                if self.delete(ns, &entry.key).await? {
                    count += 1;
                    deleted_any = true;
                }
            }
            if !deleted_any {
                break;
            }
        }

        // If a subfolder was deleted, ensure the parent directory is not inadvertently removed
        // if no sibling objects remain.
        if let Some(ref parent_pfx) = parent_prefix {
            let (remaining, _) = self.index.list(ns, Some(parent_pfx), None, 1)?;
            if remaining.is_empty() {
                let marker_key = format!("{}.axiom_dir", parent_pfx);
                let _ = self
                    .put(ns, &marker_key, Some("application/x-directory"), &[])
                    .await;
            }
        }

        Ok(count)
    }
}
