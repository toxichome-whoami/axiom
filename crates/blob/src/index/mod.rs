/*
 * Embedded Fjall LSM index managing object metadata, content deduplication, and inline payloads.
 * Owned by: blob
 * Key deps: fjall, serde_json
 * Invariants: Metadata commits must only occur after blob payload durability has been achieved.
 * Last structural change: Initial implementation of Phase 1 Blob Engine.
 */

use crate::error::BlobError;
use crate::models::{BlobEntry, BlobMetadata, BlobVersionEntry, ContentRef, NamespaceInfo, PutCondition};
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
    #[serde(default)]
    pub versioning: bool,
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
    /// Keyspace `versions`: key is `{namespace}\0{key}\0{version_id}` -> JSON BlobMetadata
    versions_keyspace: Keyspace,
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
        let versions_keyspace = db.keyspace("versions", KeyspaceCreateOptions::default)?;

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
            versions_keyspace,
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

    /// Formats compound key for the versions keyspace: `{namespace}\0{key}\0{version_id}`.
    fn version_key(namespace: &str, key: &str, version_id: &str) -> Vec<u8> {
        let mut k = Vec::with_capacity(namespace.len() + key.len() + version_id.len() + 2);
        k.extend_from_slice(namespace.as_bytes());
        k.push(0);
        k.extend_from_slice(key.as_bytes());
        k.push(0);
        k.extend_from_slice(version_id.as_bytes());
        k
    }

    /// Parses a versions keyspace key into `(namespace, key, version_id)`.
    fn parse_version_key(bytes: &[u8]) -> Option<(String, String, String)> {
        let first = bytes.iter().position(|&b| b == 0)?;
        let rest = &bytes[first + 1..];
        let second = rest.iter().position(|&b| b == 0)?;
        let ns = std::str::from_utf8(&bytes[..first]).ok()?.to_string();
        let key = std::str::from_utf8(&rest[..second]).ok()?.to_string();
        let version_id = std::str::from_utf8(&rest[second + 1..]).ok()?.to_string();
        Some((ns, key, version_id))
    }

    fn namespace_versioning_enabled(&self, namespace: &str) -> Result<bool, BlobError> {
        if let Some(slice) = self.namespaces_keyspace.get(namespace.as_bytes())? {
            if let Ok(rec) = serde_json::from_slice::<NamespaceRecord>(&slice) {
                return Ok(rec.versioning);
            }
        }
        Ok(false)
    }
}

mod maintenance;
mod namespaces;
mod objects;
mod uploads;
