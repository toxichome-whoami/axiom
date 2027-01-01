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

    /// Deletes a namespace and purges all objects inside it.
    pub async fn delete_namespace(&self, namespace: &str) -> Result<u64, BlobError> {
        validate_namespace(namespace)?;
        let mut deleted_count = 0u64;
        loop {
            let (items, _) = self.index.list(namespace, None, None, 1000)?;
            if items.is_empty() {
                break;
            }
            let mut deleted_any = false;
            for entry in items {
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
        let _ = self.index.purge_versions_for_namespace(namespace)?;
        self.index.remove_namespace_record(namespace)?;
        Ok(deleted_count)
    }
}
