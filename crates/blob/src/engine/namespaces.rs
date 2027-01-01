/*
 * Namespace-level blob engine operations: creation, metadata, quotas, CORS, and deletion.
 * Owned by: crates/blob
 */

use super::*;

impl BlobEngine {
    /// Lists all distinct namespaces containing stored objects.
    pub fn list_namespaces(&self) -> Result<Vec<String>, BlobError> {
        self.index.list_namespaces()
    }

    /// Registers a new namespace with an optional quota limit and public status.
    pub fn create_namespace(
        &self,
        name: &str,
        max_bytes: Option<u64>,
        is_public: bool,
    ) -> Result<NamespaceInfo, BlobError> {
        validate_namespace(name)?;
        self.index.create_namespace(name, max_bytes, is_public)
    }

    /// Checks whether the specified namespace allows unauthenticated public reads.
    pub fn is_namespace_public(&self, namespace: &str) -> Result<bool, BlobError> {
        self.index.is_namespace_public(namespace)
    }

    /// Retrieves CORS allowed origins for the specified namespace.
    pub fn get_namespace_cors(&self, namespace: &str) -> Result<Vec<String>, BlobError> {
        self.index.get_namespace_cors(namespace)
    }

    /// Retrieves detailed info and live metrics for a single namespace.
    pub fn get_namespace(&self, name: &str) -> Result<Option<NamespaceInfo>, BlobError> {
        validate_namespace(name)?;
        self.index.get_namespace_info(name)
    }

    /// Lists all namespaces with their metadata and storage usage metrics.
    pub fn list_namespaces_info(&self) -> Result<Vec<NamespaceInfo>, BlobError> {
        self.index.list_namespaces_info()
    }

    /// Updates quota, visibility (is_public), CORS, or renames a namespace.
    #[allow(clippy::too_many_arguments)]
    pub fn update_namespace(
        &self,
        name: &str,
        new_name: Option<&str>,
        max_bytes: Option<Option<u64>>,
        is_public: Option<bool>,
        cors_origins: Option<Vec<String>>,
        versioning: Option<bool>,
    ) -> Result<NamespaceInfo, BlobError> {
        validate_namespace(name)?;
        if let Some(nn) = new_name {
            validate_namespace(nn)?;
        }
        self.index.update_namespace(
            name,
            new_name,
            max_bytes,
            is_public,
            cors_origins,
            versioning,
        )
    }

    /// Permanently deletes all archived versions and delete markers in a namespace.
    /// Current objects are kept. Returns `(purged_versions, freed_bytes)`.
    pub async fn purge_versions(&self, namespace: &str) -> Result<(u64, u64), BlobError> {
        validate_namespace(namespace)?;
        let before = self
            .index
            .get_namespace_info(namespace)?
            .ok_or_else(|| BlobError::NamespaceNotFound(namespace.to_string()))?
            .total_bytes;
        let (purged, hashes) = self.index.purge_versions_for_namespace(namespace)?;
        let mut hashes = hashes;
        hashes.sort();
        hashes.dedup();
        for hash in hashes {
            let _lock = self.store.lock_hash(&hash).await;
            if self.index.is_zero_refcount(&hash)? {
                let _ = self.store.remove(&hash).await;
                let _ = self.index.finalize_gc_hash(&hash);
            }
        }
        let after = self
            .index
            .get_namespace_info(namespace)?
            .map(|i| i.total_bytes)
            .unwrap_or(0);
        Ok((purged, before.saturating_sub(after)))
    }

    /// Deletes a namespace and purges all objects inside it.
    pub async fn delete_namespace(&self, namespace: &str) -> Result<u64, BlobError> {
        validate_namespace(namespace)?;
        let mut deleted_count = 0u64;
        let mut hashes = Vec::new();
        loop {
            let (items, _) = self.index.list(namespace, None, None, 1000)?;
            if items.is_empty() {
                break;
            }
            let mut deleted_any = false;
            for entry in items {
                if !entry.metadata.hash.is_empty() {
                    hashes.push(entry.metadata.hash.clone());
                }
                if self.delete(namespace, &entry.key).await? {
                    deleted_count += 1;
                    deleted_any = true;
                }
            }
            if !deleted_any {
                break;
            }
        }
        // Purge archived versions (delete markers and old revisions) for the namespace.
        let (_purged, version_hashes) = self.index.purge_versions_for_namespace(namespace)?;
        hashes.extend(version_hashes);
        self.index.remove_namespace_record(namespace)?;

        // Remove physical files now if no other namespace/version still references them.
        hashes.sort();
        hashes.dedup();
        for hash in hashes {
            let _lock = self.store.lock_hash(&hash).await;
            if self.index.is_zero_refcount(&hash)? {
                let _ = self.store.remove(&hash).await;
                let _ = self.index.finalize_gc_hash(&hash);
            }
        }
        Ok(deleted_count)
    }
}
