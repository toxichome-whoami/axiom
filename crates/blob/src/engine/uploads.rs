/*
 * Resumable and chunked upload session engine operations.
 * Owned by: crates/blob
 */

use super::*;

impl BlobEngine {
    /// Initializes a new resumable upload session with optional declared total size, expected checksum, and owner.
    #[allow(clippy::too_many_arguments)]
    pub async fn init_resumable_upload(
        &self,
        namespace: &str,
        key: &str,
        content_type: Option<&str>,
        total_size: Option<u64>,
        checksum: Option<&str>,
        owner: Option<&str>,
        ttl_seconds: Option<u64>,
    ) -> Result<UploadSession, BlobError> {
        validate_namespace(namespace)?;
        validate_key(key)?;

        if let Some(total) = total_size {
            if total > self.max_object_bytes {
                return Err(BlobError::PayloadTooLarge {
                    size: total,
                    max: self.max_object_bytes,
                });
            }

            // Check namespace quota upfront if total_size is known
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
                    if net_bytes + total > max_quota {
                        return Err(BlobError::QuotaExceeded {
                            namespace: namespace.to_string(),
                            current: net_bytes,
                            requested: total,
                            max: max_quota,
                        });
                    }
                }
            }
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let expires_at = now + ttl_seconds.unwrap_or(86400) as i64;

        let upload_id = uuid::Uuid::new_v4().to_string();
        let session = UploadSession {
            upload_id,
            namespace: namespace.to_string(),
            key: key.to_string(),
            content_type: content_type
                .unwrap_or("application/octet-stream")
                .to_string(),
            created_at: now,
            expires_at,
            parts: Vec::new(),
            total_size,
            received_bytes: 0,
            checksum: checksum.map(|s| s.to_string()),
            owner: owner.map(|s| s.to_string()),
            ttl_seconds: None,
            metadata: std::collections::HashMap::new(),
            part_hashes: std::collections::BTreeMap::new(),
        };

        self.index.save_upload_session(&session)?;
        Ok(session)
    }

    /// Initializes a new multipart / chunked upload session (legacy compatibility).
    pub async fn init_chunked_upload(
        &self,
        namespace: &str,
        key: &str,
        content_type: Option<&str>,
        ttl_seconds: Option<u64>,
    ) -> Result<UploadSession, BlobError> {
        self.init_resumable_upload(namespace, key, content_type, None, None, None, ttl_seconds)
            .await
    }

    /// Retrieves an active upload session by its upload_id.
    pub fn get_upload_session(&self, upload_id: &str) -> Result<Option<UploadSession>, BlobError> {
        self.index.get_upload_session(upload_id)
    }

    /// Queries the authoritative number of bytes successfully persisted on disk for an upload session.
    pub async fn get_upload_offset(&self, upload_id: &str) -> Result<u64, BlobError> {
        let mut session = self
            .index
            .get_upload_session(upload_id)?
            .ok_or_else(|| BlobError::UploadSessionNotFound(upload_id.to_string()))?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        if now > session.expires_at {
            let _ = self.abort_chunked_upload(upload_id).await;
            return Err(BlobError::UploadSessionNotFound(
                "Upload session expired".to_string(),
            ));
        }

        // Authoritative check: physical bytes persisted to disk
        let disk_bytes = self.store.get_staging_size(upload_id).await?;
        if disk_bytes != session.received_bytes {
            session.received_bytes = disk_bytes;
            self.index.save_upload_session(&session)?;
        }

        Ok(disk_bytes)
    }

    /// Streams an incoming byte range directly into the upload staging file starting at `offset`.
    /// Handles concurrency via per-session mutex, enforces payload ceilings and quotas,
    /// persists data using fsync, and updates confirmed offset in the LSM index.
    pub async fn write_resumable_stream<R: tokio::io::AsyncRead + Unpin>(
        &self,
        upload_id: &str,
        offset: u64,
        reader: &mut R,
        max_bytes: Option<u64>,
    ) -> Result<u64, BlobError> {
        let lock = self.get_session_lock(upload_id);
        let _guard = lock.lock().await;

        let mut session = self
            .index
            .get_upload_session(upload_id)?
            .ok_or_else(|| BlobError::UploadSessionNotFound(upload_id.to_string()))?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        if now > session.expires_at {
            let _ = self.abort_chunked_upload(upload_id).await;
            return Err(BlobError::UploadSessionNotFound(
                "Upload session expired".to_string(),
            ));
        }

        if let Some(total) = session.total_size {
            if let Some(len) = max_bytes {
                if offset + len > total {
                    return Err(BlobError::InvalidRange(format!(
                        "Range offset {} + length {} exceeds declared total size {}",
                        offset, len, total
                    )));
                }
            }
        }

        if let Some(len) = max_bytes {
            if offset + len > self.max_object_bytes {
                return Err(BlobError::PayloadTooLarge {
                    size: offset + len,
                    max: self.max_object_bytes,
                });
            }
        }

        let bytes_written = {
            let hasher_arc = self.get_session_hasher(upload_id);
            let mut hasher_guard = hasher_arc.lock().await;

            // If offset rewound or reset, rebuild hasher to stay consistent
            if offset == 0 {
                *hasher_guard = crate::hash::Blake3StreamHasher::new();
            }

            let mut hashing_reader =
                crate::hash::HashingAsyncReader::new(reader, &mut hasher_guard);
            self.store
                .write_resumable_stream(upload_id, offset, &mut hashing_reader, max_bytes)
                .await?
        };

        let new_offset = offset + bytes_written;
        session.received_bytes = new_offset;
        self.index.save_upload_session(&session)?;

        Ok(bytes_written)
    }

    /// Writes raw byte slice at `offset` for resumable upload sessions.
    pub async fn write_resumable_bytes(
        &self,
        upload_id: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<u64, BlobError> {
        let mut cursor = std::io::Cursor::new(data);
        self.write_resumable_stream(upload_id, offset, &mut cursor, Some(data.len() as u64))
            .await
    }

    /// Writes an individual chunk/part to upload staging storage (legacy multipart).
    pub async fn write_chunk(
        &self,
        upload_id: &str,
        part_number: u32,
        data: &[u8],
    ) -> Result<(), BlobError> {
        if part_number == 0 {
            return Err(BlobError::InvalidKey(
                "Part number must be >= 1".to_string(),
            ));
        }

        let lock = self.get_session_lock(upload_id);
        let _guard = lock.lock().await;

        let mut session = self
            .index
            .get_upload_session(upload_id)?
            .ok_or_else(|| BlobError::UploadSessionNotFound(upload_id.to_string()))?;

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        if now > session.expires_at {
            let _ = self.abort_chunked_upload(upload_id).await;
            return Err(BlobError::UploadSessionNotFound(
                "Upload session expired".to_string(),
            ));
        }

        self.store
            .write_upload_part(upload_id, part_number, data)
            .await?;

        if !session.parts.contains(&part_number) {
            session.parts.push(part_number);
            session.parts.sort_unstable();
            self.index.save_upload_session(&session)?;
        }

        Ok(())
    }

    /// Finalizes a resumable or chunked upload: computes BLAKE3 hash incrementally,
    /// verifies checksum and total size invariants, commits metadata to the index,
    /// and purges staging artifacts.
    pub async fn finalize_resumable_upload(
        &self,
        upload_id: &str,
    ) -> Result<BlobMetadata, BlobError> {
        let lock = self.get_session_lock(upload_id);
        let _guard = lock.lock().await;

        let session = self
            .index
            .get_upload_session(upload_id)?
            .ok_or_else(|| BlobError::UploadSessionNotFound(upload_id.to_string()))?;

        let precomputed_hash =
            if let Some((_, hasher_lock)) = self.session_hashers.remove(upload_id) {
                let h = hasher_lock.lock().await;
                if h.bytes_read() == session.received_bytes && session.received_bytes > 0 {
                    Some(h.finalize_hex())
                } else {
                    None
                }
            } else {
                None
            };

        let (hash, size) = self
            .store
            .finalize_resumable_upload_with_hash(upload_id, precomputed_hash)
            .await?;

        if let Some(total) = session.total_size {
            if size != total {
                let _ = self.store.remove(&hash).await;
                return Err(BlobError::InvalidRange(format!(
                    "Finalized blob size {} does not match declared total size {}",
                    size, total
                )));
            }
        }

        if size > self.max_object_bytes {
            let _ = self.store.remove(&hash).await;
            return Err(BlobError::PayloadTooLarge {
                size,
                max: self.max_object_bytes,
            });
        }

        if let Some(ref expected_checksum) = session.checksum {
            if !constant_time_eq(&hash, expected_checksum) {
                let _ = self.store.remove(&hash).await;
                return Err(BlobError::ChecksumMismatch {
                    expected: expected_checksum.clone(),
                    actual: hash,
                });
            }
        }

        // Check namespace quota
        if let Some(info) = self.index.get_namespace_info(&session.namespace)? {
            if let Some(max_quota) = info.max_bytes {
                let existing_size = if self
                    .index
                    .namespace_versioning_enabled(&session.namespace)?
                {
                    0
                } else {
                    self.index
                        .get_metadata(&session.namespace, &session.key)?
                        .map(|m| m.size)
                        .unwrap_or(0)
                };
                let net_bytes = info.total_bytes.saturating_sub(existing_size);
                if net_bytes + size > max_quota {
                    let _ = self.store.remove(&hash).await;
                    return Err(BlobError::QuotaExceeded {
                        namespace: session.namespace.clone(),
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

        let _hash_lock = self.store.lock_hash(&hash).await;
        let is_inline = if size <= self.inline_max_bytes {
            if let Ok(bytes) = self.store.read_bytes(&hash).await {
                self.index.put_inline_payload(&hash, &bytes)?;
                if self.index.is_zero_refcount(&hash).unwrap_or(false) {
                    let _ = self.store.remove(&hash).await;
                }
                true
            } else {
                false
            }
        } else {
            false
        };

        let expires_at = session.ttl_seconds.map(|ttl| now + ttl as i64);

        let meta = BlobMetadata {
            hash,
            size,
            content_type: session.content_type,
            created_at: now,
            inline: is_inline,
            expires_at,
            metadata: session.metadata,
            version_id: Some(crate::models::generate_version_id()),
            is_delete_marker: false,
            tags: std::collections::HashMap::new(),
        };

        let (_ref, _orphaned) = self
            .index
            .commit_put(&session.namespace, &session.key, &meta)?;
        let _ = self.index.delete_upload_session(upload_id);
        self.session_locks.remove(upload_id);
        self.session_hashers.remove(upload_id);

        Ok(meta)
    }

    /// Completes a chunked upload by assembling parts and committing object metadata.
    pub async fn complete_chunked_upload(
        &self,
        upload_id: &str,
    ) -> Result<BlobMetadata, BlobError> {
        self.finalize_resumable_upload(upload_id).await
    }

    /// Aborts an active chunked upload session and purges staging data.
    pub async fn abort_chunked_upload(&self, upload_id: &str) -> Result<(), BlobError> {
        self.store.abort_upload_staging(upload_id).await?;
        self.index.delete_upload_session(upload_id)?;
        self.session_locks.remove(upload_id);
        self.session_hashers.remove(upload_id);
        Ok(())
    }

    /// Sets staging file length for testing sparse files without real disk allocation.
    pub async fn set_staging_len_for_test(
        &self,
        upload_id: &str,
        len: u64,
    ) -> Result<(), BlobError> {
        self.store.set_staging_len_for_test(upload_id, len).await
    }

    /// Sweeps all expired upload sessions and removes their temporary staging files.
    pub async fn sweep_expired_upload_sessions(&self) -> Result<usize, BlobError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let sessions = self.index.list_upload_sessions()?;
        let mut swept = 0;
        let mut active_ids = std::collections::HashSet::new();

        for session in sessions {
            if now >= session.expires_at {
                let _ = self.store.abort_upload_staging(&session.upload_id).await;
                let _ = self.index.delete_upload_session(&session.upload_id);
                self.session_locks.remove(&session.upload_id);
                self.session_hashers.remove(&session.upload_id);
                swept += 1;
            } else {
                active_ids.insert(session.upload_id);
            }
        }

        let orphaned = self
            .store
            .sweep_orphaned_staging(&active_ids)
            .await
            .unwrap_or(0);
        Ok(swept + orphaned)
    }
}
