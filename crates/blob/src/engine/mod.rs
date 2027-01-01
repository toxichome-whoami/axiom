/*
 * Unified Blob Engine facade coordinating metadata indexing, inline storage, and file storage.
 * Owned by: blob
 * Key deps: crate::index::BlobIndex, crate::store::FileStore, crate::hash, crate::validation
 * Invariants: Validation occurs first; content hash governs deduplication; metadata commits after storage write.
 * Last structural change: Initial implementation of Phase 1 Blob Engine.
 */

use crate::error::BlobError;
use crate::hash::{constant_time_eq, hash_bytes};
use crate::index::BlobIndex;
use crate::models::{BlobMetadata, BlobStats, ByteRange, ListResult, NamespaceInfo, UploadSession};
use crate::store::FileStore;
use crate::validation::{validate_key, validate_namespace};
use bytes::Bytes;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

/// Retrieved blob payload content representation.
pub enum BlobData {
    /// Small object stored directly in memory from the LSM index partition.
    Inline(Bytes),
    /// Large object streamed from an asynchronous disk file handle along with its length.
    File(tokio::fs::File, u64),
}

/// Native embedded blob storage engine.
pub struct BlobEngine {
    index: Arc<BlobIndex>,
    store: Arc<FileStore>,
    inline_max_bytes: u64,
    max_object_bytes: u64,
    verify_reads: bool,
    session_locks: dashmap::DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    session_hashers:
        dashmap::DashMap<String, Arc<tokio::sync::Mutex<crate::hash::Blake3StreamHasher>>>,
}

impl BlobEngine {
    /// Returns true when the namespace keeps archived object versions.
    pub fn is_versioning_enabled(&self, namespace: &str) -> Result<bool, BlobError> {
        validate_namespace(namespace)?;
        self.index.namespace_versioning_enabled(namespace)
    }

    /// Initializes a new BlobEngine instance rooted in `base_dir`.
    /// CONTRACT:
    ///  - Precondition: `base_dir` must be writable.
    ///  - Side effects: Initializes Fjall LSM in `<base_dir>/index` and FileStore in `<base_dir>`.
    ///  - Idempotent: Yes.
    pub async fn new<P: AsRef<Path>>(
        base_dir: P,
        inline_max_bytes: u64,
        max_object_bytes: u64,
        verify_reads: bool,
    ) -> Result<Self, BlobError> {
        let base = base_dir.as_ref();
        let index_dir = base.join("index");
        tokio::fs::create_dir_all(&index_dir).await?;

        let index = Arc::new(BlobIndex::open(&index_dir)?);
        let store = Arc::new(FileStore::new(base).await?);

        Ok(Self {
            index,
            store,
            inline_max_bytes,
            max_object_bytes,
            verify_reads,
            session_locks: dashmap::DashMap::new(),
            session_hashers: dashmap::DashMap::new(),
        })
    }

    /// Obtains an isolated concurrency lock for an upload session.
    fn get_session_lock(&self, upload_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.session_locks
            .entry(upload_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Obtains or initializes the running streaming BLAKE3 hasher for an active upload session.
    fn get_session_hasher(
        &self,
        upload_id: &str,
    ) -> Arc<tokio::sync::Mutex<crate::hash::Blake3StreamHasher>> {
        self.session_hashers
            .entry(upload_id.to_string())
            .or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(
                    crate::hash::Blake3StreamHasher::new(),
                ))
            })
            .clone()
    }

    /// Returns the maximum allowed single object size in bytes.
    pub fn max_object_bytes(&self) -> u64 {
        self.max_object_bytes
    }

    /// Returns the maximum threshold in bytes for inlining payloads directly into LSM.
    pub fn inline_max_bytes(&self) -> u64 {
        self.inline_max_bytes
    }
}

mod maintenance;
mod namespaces;
mod objects;
mod transfers;
mod uploads;

#[cfg(test)]
mod tests;
