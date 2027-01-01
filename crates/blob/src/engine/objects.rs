/*
 * Object-level blob engine operations: put, fetch, head, delete, list, verify, and stats.
 * Owned by: crates/blob
 */

use super::*;

impl BlobEngine {
    /// Stores a streamed binary payload under the specified namespace and key.
    /// CONTRACT:
    ///  - Single-pass hashing during receipt.
    ///  - Inlined into LSM directly in memory if <= inline_max_bytes (zero disk I/O).
    ///  - Spilled to temporary CAS file without blocking fsync if > inline_max_bytes.
    ///  - O(1) memory footprint with 128 KB streaming chunks.
    pub async fn put_stream<R: tokio::io::AsyncRead + Unpin>(
        &self,
        namespace: &str,
        key: &str,
        content_type: Option<&str>,
        reader: &mut R,
        ttl_seconds: Option<u64>,
        metadata: Option<std::collections::HashMap<String, String>>,
    ) -> Result<BlobMetadata, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;

        let mut hasher = crate::hash::Blake3StreamHasher::new();
        let mut hashing_reader = crate::hash::HashingAsyncReader::new(reader, &mut hasher);

        let mut inline_buffer: Vec<u8> = Vec::new();
        let mut temp_file: Option<(
            tokio::fs::File,
            std::path::PathBuf,
            crate::store::DeleteOnDrop,
        )> = None;
        let mut buffer = vec![0u8; 128 * 1024];
        let mut size = 0u64;

        loop {
            use tokio::io::AsyncReadExt;
            let n = hashing_reader.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            let new_size = size + (n as u64);
            if new_size > self.max_object_bytes {
                return Err(BlobError::PayloadTooLarge {
                    size: new_size,
                    max: self.max_object_bytes,
                });
            }

            if let Some((ref mut file, _, _)) = temp_file {
                file.write_all(&buffer[..n]).await?;
            } else if new_size <= self.inline_max_bytes {
                inline_buffer.extend_from_slice(&buffer[..n]);
            } else {
                // Exceeded inline threshold: spill over to temporary staging file on disk
                let temp_filename = format!("upload_stream_{}.tmp", uuid::Uuid::new_v4());
                let temp_path = self.store.base_dir().join("tmp").join(temp_filename);
                if let Some(parent) = temp_path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                let guard = crate::store::DeleteOnDrop::new(temp_path.clone());
                let mut file = tokio::fs::File::create(&temp_path).await?;
                if !inline_buffer.is_empty() {
                    file.write_all(&inline_buffer).await?;
                    inline_buffer.clear();
                    inline_buffer.shrink_to_fit();
                }
                file.write_all(&buffer[..n]).await?;
                temp_file = Some((file, temp_path, guard));
            }
            size = new_size;
        }

        // Flush data to disk and release file handle before rename/commit
        let mut temp_opt = if let Some((file, path, guard)) = temp_file {
            file.sync_data().await?;
            drop(file);
            Some((path, guard))
        } else {
            None
        };

        let hash = hasher.finalize_hex();

        // Enforce namespace storage quota ceiling
        if let Some(info) = self.index.get_namespace_info(namespace)? {
            if let Some(max_quota) = info.max_bytes {
                let existing_size = if self.index.namespace_versioning_enabled(namespace)? {
                    0
                } else {
                    self.index
                        .get_metadata(namespace, key)?
                        .map(|m| m.size)
                        .unwrap_or(0)
                };
                let net_bytes = info.total_bytes.saturating_sub(existing_size);
                if net_bytes + size > max_quota {
                    return Err(BlobError::QuotaExceeded {
                        namespace: namespace.to_string(),
                        current: net_bytes,
                        requested: size,
                        max: max_quota,
                    });
                }
            }
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let is_inline = temp_opt.is_none();

        let _hash_lock = self.store.lock_hash(&hash).await;
        match temp_opt.take() {
            None => {
                self.index.put_inline_payload(&hash, &inline_buffer)?;
            }
            Some((temp_path, mut guard)) => {
                let target_path = self.store.content_path(&hash)?;
                if !tokio::fs::try_exists(&target_path).await.unwrap_or(false) {
                    if let Some(parent) = target_path.parent() {
                        tokio::fs::create_dir_all(parent).await?;
                    }
                    if let Err(e) = tokio::fs::rename(&temp_path, &target_path).await {
                        if !tokio::fs::try_exists(&target_path).await.unwrap_or(false) {
                            return Err(BlobError::Io(format!(
                                "Failed to commit streamed blob: {}",
                                e
                            )));
                        }
                    } else {
                        guard.disarm();
                    }
                }
            }
        }

        let expires_at = ttl_seconds.map(|ttl| now + ttl as i64);

        let meta = BlobMetadata {
            hash,
            size,
            content_type: content_type
                .unwrap_or("application/octet-stream")
                .to_string(),
            created_at: now,
            inline: is_inline,
            expires_at,
            metadata: metadata.unwrap_or_default(),
            version_id: Some(crate::models::generate_version_id()),
            is_delete_marker: false,
            tags: std::collections::HashMap::new(),
        };

        let (_ref, _orphaned) = self.index.commit_put(namespace, key, &meta)?;
        Ok(meta)
    }

    /// Stores a binary payload under the specified namespace and key.
    /// CONTRACT:
    ///  - Validates namespace and key.
    ///  - Computes BLAKE3 cryptographic hash.
    ///  - Checks inline vs large payload threshold:
    ///    - Small (<= inline_max): stored directly in LSM index.
    ///    - Large (> inline_max): written to content-addressed file store with fsync.
    ///  - Atomically records metadata and updates refcounts.
    ///  - Idempotent on identical data.
    pub async fn put(
        &self,
        namespace: &str,
        key: &str,
        content_type: Option<&str>,
        data: &[u8],
    ) -> Result<BlobMetadata, BlobError> {
        self.put_with_options(namespace, key, content_type, data, None, None)
            .await
    }

    /// Stores a binary payload with optional TTL lifecycle expiration and custom user metadata tags.
    pub async fn put_with_options(
        &self,
        namespace: &str,
        key: &str,
        content_type: Option<&str>,
        data: &[u8],
        ttl_seconds: Option<u64>,
        metadata: Option<std::collections::HashMap<String, String>>,
    ) -> Result<BlobMetadata, BlobError> {
        self.put_with_condition(
            namespace,
            key,
            content_type,
            data,
            ttl_seconds,
            metadata,
            &crate::models::PutCondition::None,
        )
        .await
    }

    /// Stores a binary payload with atomic `PutCondition` (`If-Match`, `If-None-Match`) enforcement.
    #[allow(clippy::too_many_arguments)]
    pub async fn put_with_condition(
        &self,
        namespace: &str,
        key: &str,
        content_type: Option<&str>,
        data: &[u8],
        ttl_seconds: Option<u64>,
        metadata: Option<std::collections::HashMap<String, String>>,
        condition: &crate::models::PutCondition,
    ) -> Result<BlobMetadata, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;

        let size = data.len() as u64;
        if size > self.max_object_bytes {
            return Err(BlobError::PayloadTooLarge {
                size,
                max: self.max_object_bytes,
            });
        }

        // Enforce namespace storage quota ceiling if configured
        if let Some(info) = self.index.get_namespace_info(namespace)? {
            if let Some(max_quota) = info.max_bytes {
                let existing_size = if self.index.namespace_versioning_enabled(namespace)? {
                    0
                } else {
                    self.index
                        .get_metadata(namespace, key)?
                        .map(|m| m.size)
                        .unwrap_or(0)
                };
                let net_bytes = info.total_bytes.saturating_sub(existing_size);
                if net_bytes + size > max_quota {
                    return Err(BlobError::QuotaExceeded {
                        namespace: namespace.to_string(),
                        current: net_bytes,
                        requested: size,
                        max: max_quota,
                    });
                }
            }
        }

        let hash = hash_bytes(data);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let is_inline = size <= self.inline_max_bytes;

        let _hash_lock = self.store.lock_hash(&hash).await;
        if is_inline {
            self.index.put_inline_payload(&hash, data)?;
        } else {
            self.store.write_bytes(&hash, data).await?;
        }

        let expires_at = ttl_seconds.map(|ttl| now + ttl as i64);

        let meta = BlobMetadata {
            hash: hash.clone(),
            size,
            content_type: content_type
                .unwrap_or("application/octet-stream")
                .to_string(),
            created_at: now,
            inline: is_inline,
            expires_at,
            metadata: metadata.unwrap_or_default(),
            version_id: Some(crate::models::generate_version_id()),
            is_delete_marker: false,
            tags: std::collections::HashMap::new(),
        };

        let (_ref, _orphaned) = self
            .index
            .commit_put_conditional(namespace, key, &meta, condition)?;
        Ok(meta)
    }

    /// Retrieves an arbitrary sub-slice of an object (HTTP 206 Partial Content).
    /// CONTRACT:
    ///  - Precondition: `start < meta.size`.
    ///  - Zero-copy slicing for inlined blobs in RAM.
    ///  - Asynchronous file seeking for disk blobs.
    ///  - Returns `(BlobMetadata, ByteRange, BlobData)` with bounded length.
    pub async fn get_range(
        &self,
        namespace: &str,
        key: &str,
        start: u64,
        end: Option<u64>,
    ) -> Result<(BlobMetadata, ByteRange, BlobData), BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;

        let meta = self
            .index
            .get_metadata(namespace, key)?
            .ok_or_else(|| BlobError::NotFound {
                namespace: namespace.to_string(),
                key: key.to_string(),
            })?;

        if meta.size == 0 {
            return Err(BlobError::InvalidRange(
                "Cannot slice empty blob".to_string(),
            ));
        }

        if start >= meta.size {
            return Err(BlobError::InvalidRange(format!(
                "Range start {} exceeds blob size {}",
                start, meta.size
            )));
        }

        let end = end.unwrap_or(meta.size - 1).min(meta.size - 1);
        if start > end {
            return Err(BlobError::InvalidRange(format!(
                "Range start {} cannot exceed end {}",
                start, end
            )));
        }

        let range = ByteRange {
            start,
            end,
            total: meta.size,
        };
        let slice_len = range.length();

        if meta.inline {
            let bytes_vec =
                self.index
                    .get_inline_payload(&meta.hash)?
                    .ok_or_else(|| BlobError::NotFound {
                        namespace: namespace.to_string(),
                        key: key.to_string(),
                    })?;

            let bytes = Bytes::from(bytes_vec);
            let sliced = bytes.slice((start as usize)..=(end as usize));
            Ok((meta, range, BlobData::Inline(sliced)))
        } else {
            use tokio::io::AsyncSeekExt;
            let mut file = self.store.open(&meta.hash).await?;
            file.seek(std::io::SeekFrom::Start(start)).await?;
            Ok((meta, range, BlobData::File(file, slice_len)))
        }
    }

    /// Retrieves payload data for an already-resolved BlobMetadata, avoiding redundant index lookups.
    /// CONTRACT:
    ///  - Precondition: `meta` must point to valid inline payload or physical blob file.
    ///  - Returns `BlobError::NotFound` if missing.
    ///  - If `verify_reads` is enabled, validates BLAKE3 hash for inline payload before returning.
    pub async fn get_data_for_meta(&self, meta: &BlobMetadata) -> Result<BlobData, BlobError> {
        if meta.inline {
            let bytes_vec =
                self.index
                    .get_inline_payload(&meta.hash)?
                    .ok_or_else(|| BlobError::NotFound {
                        namespace: String::new(),
                        key: String::new(),
                    })?;

            if self.verify_reads {
                let actual = hash_bytes(&bytes_vec);
                if !constant_time_eq(&actual, &meta.hash) {
                    return Err(BlobError::ChecksumMismatch {
                        expected: meta.hash.clone(),
                        actual,
                    });
                }
            }

            Ok(BlobData::Inline(Bytes::from(bytes_vec)))
        } else {
            let file = self.store.open(&meta.hash).await?;
            Ok(BlobData::File(file, meta.size))
        }
    }

    /// Retrieves an object's metadata and data stream.
    /// CONTRACT:
    ///  - Precondition: `namespace` and `key` must be valid.
    ///  - Returns `BlobError::NotFound` if missing.
    ///  - If `verify_reads` is enabled, validates BLAKE3 hash for inline payload before returning.
    pub async fn get(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<(BlobMetadata, BlobData), BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;

        let meta = self
            .index
            .get_metadata(namespace, key)?
            .ok_or_else(|| BlobError::NotFound {
                namespace: namespace.to_string(),
                key: key.to_string(),
            })?;

        let data = self.get_data_for_meta(&meta).await?;
        Ok((meta, data))
    }

    /// Reads an entire object into memory.
    pub async fn get_bytes(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<(BlobMetadata, Vec<u8>), BlobError> {
        let (meta, data) = self.get(namespace, key).await?;
        match data {
            BlobData::Inline(bytes) => Ok((meta, bytes.to_vec())),
            BlobData::File(_, _) => {
                let file_bytes = self.store.read_bytes(&meta.hash).await?;
                if self.verify_reads {
                    let actual = hash_bytes(&file_bytes);
                    if !constant_time_eq(&actual, &meta.hash) {
                        return Err(BlobError::ChecksumMismatch {
                            expected: meta.hash,
                            actual,
                        });
                    }
                }
                Ok((meta, file_bytes))
            }
        }
    }

    /// Retrieves metadata for a specific object version.
    pub fn head_version(
        &self,
        namespace: &str,
        key: &str,
        version_id: &str,
    ) -> Result<BlobMetadata, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;
        let meta = self
            .index
            .get_version_metadata(namespace, key, version_id)?
            .ok_or_else(|| BlobError::NotFound {
                namespace: namespace.to_string(),
                key: format!("{} (version {})", key, version_id),
            })?;
        if meta.is_delete_marker {
            return Err(BlobError::NotFound {
                namespace: namespace.to_string(),
                key: format!("{} (delete marker {})", key, version_id),
            });
        }
        Ok(meta)
    }

    /// Lists keys in a namespace that have no current head but still have archived versions.
    pub fn list_deleted_keys(
        &self,
        namespace: &str,
        search: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<String>, Option<String>, usize), BlobError> {
        validate_namespace(namespace)?;
        self.index
            .list_deleted_keys(namespace, search, cursor, limit)
    }

    /// Restores an old version as a new current revision. History is kept.
    pub async fn restore_version(
        &self,
        namespace: &str,
        key: &str,
        version_id: &str,
    ) -> Result<BlobMetadata, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;
        let meta = self
            .index
            .get_version_metadata(namespace, key, version_id)?
            .ok_or_else(|| BlobError::NotFound {
                namespace: namespace.to_string(),
                key: format!("{} (version {})", key, version_id),
            })?;
        if meta.is_delete_marker {
            return Err(BlobError::PreconditionFailed(
                "Cannot restore a delete marker".to_string(),
            ));
        }
        let data = self.get_data_for_meta(&meta).await?;
        let bytes = match data {
            BlobData::Inline(buf) => buf.to_vec(),
            BlobData::File(_, _) => self.store.read_bytes(&meta.hash).await?,
        };
        let restored = self
            .put_with_options(
                namespace,
                key,
                Some(&meta.content_type),
                &bytes,
                None,
                Some(meta.metadata.clone()),
            )
            .await?;
        if !meta.tags.is_empty() {
            if let Some(updated) = self.index.set_tags(namespace, key, meta.tags)? {
                return Ok(updated);
            }
        }
        Ok(restored)
    }

    /// Lists all versions of an object, newest first.
    pub fn list_versions(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<Vec<crate::models::BlobVersionEntry>, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;
        self.index.list_versions(namespace, key)
    }

    /// Permanently deletes a specific version of an object.
    pub async fn delete_version(
        &self,
        namespace: &str,
        key: &str,
        version_id: &str,
    ) -> Result<bool, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;
        let (removed, _should_delete) = self.index.delete_version(namespace, key, version_id)?;
        Ok(removed.is_some())
    }

    /// Returns the tags of the current object head.
    pub fn get_tags(
        &self,
        namespace: &str,
        key: &str,
    ) -> Result<std::collections::HashMap<String, String>, BlobError> {
        Ok(self.head(namespace, key)?.tags)
    }

    /// Replaces the tags of the current object head without creating a new version.
    pub fn set_tags(
        &self,
        namespace: &str,
        key: &str,
        tags: std::collections::HashMap<String, String>,
    ) -> Result<BlobMetadata, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;
        self.index
            .set_tags(namespace, key, tags)?
            .ok_or_else(|| BlobError::NotFound {
                namespace: namespace.to_string(),
                key: key.to_string(),
            })
    }

    /// Retrieves metadata only for an object key.
    pub fn head(&self, namespace: &str, key: &str) -> Result<BlobMetadata, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;

        self.index
            .get_metadata(namespace, key)?
            .ok_or_else(|| BlobError::NotFound {
                namespace: namespace.to_string(),
                key: key.to_string(),
            })
    }

    /// Deletes an object key from the specified namespace.
    /// CONTRACT:
    ///  - If the refcount reaches zero, cleans up underlying storage (inline LSM or file).
    ///  - Returns `true` if key existed and was deleted, `false` otherwise.
    pub async fn delete(&self, namespace: &str, key: &str) -> Result<bool, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;

        let (meta_opt, _should_delete_physical) = self.index.commit_delete(namespace, key)?;
        Ok(meta_opt.is_some())
    }

    /// Deletes multiple objects in a batch operation (S3 Multi-Object Delete).
    /// CONTRACT:
    ///  - Iterates keys, validating and deleting each.
    ///  - S3 idempotent semantics: non-existent keys are reported as deleted.
    ///  - Returns `DeleteObjectsResult` detailing successes and failures.
    pub async fn delete_objects(
        &self,
        namespace: &str,
        keys: &[String],
    ) -> Result<crate::models::DeleteObjectsResult, BlobError> {
        validate_namespace(namespace)?;
        let mut result = crate::models::DeleteObjectsResult::default();
        for key in keys {
            if let Err(e) = validate_key(key) {
                result.errors.push((key.clone(), e.to_string()));
                continue;
            }
            match self.delete(namespace, key).await {
                Ok(_) => result.deleted.push(key.clone()),
                Err(BlobError::NotFound { .. }) => {
                    result.deleted.push(key.clone());
                }
                Err(e) => result.errors.push((key.clone(), e.to_string())),
            }
        }
        Ok(result)
    }

    /// Lists object keys in a namespace matching an optional prefix.
    pub fn list(
        &self,
        namespace: &str,
        prefix: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<ListResult, BlobError> {
        validate_namespace(namespace)?;
        let (items, next_cursor) = self.index.list(namespace, prefix, cursor, limit)?;
        Ok(ListResult { items, next_cursor })
    }

    /// Explicitly verifies cryptographic integrity of an object against its recorded BLAKE3 hash.
    pub async fn verify_integrity(&self, namespace: &str, key: &str) -> Result<bool, BlobError> {
        let (meta, bytes) = self.get_bytes(namespace, key).await?;
        let computed = hash_bytes(&bytes);
        Ok(constant_time_eq(&computed, &meta.hash))
    }

    /// Computes aggregated metrics and deduplication stats.
    pub fn stats(&self) -> Result<BlobStats, BlobError> {
        self.index.compute_stats()
    }
}
