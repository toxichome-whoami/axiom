/*
 * Index operations for namespace records, quota counters, and namespace metadata.
 * Owned by: crates/blob
 */

use super::*;

impl BlobIndex {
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
                        versioning: false,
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

    /// Adjusts object and byte counters independently inside an active `OwnedWriteBatch`.
    pub(super) fn adjust_namespace_totals_in_batch(
        &self,
        batch: &mut OwnedWriteBatch,
        namespace: &str,
        object_delta: i64,
        byte_delta: i64,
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
                versioning: false,
            }
        };
        record.total_objects = if object_delta >= 0 {
            record.total_objects.saturating_add(object_delta as u64)
        } else {
            record.total_objects.saturating_sub(object_delta.unsigned_abs())
        };
        record.total_bytes = if byte_delta >= 0 {
            record.total_bytes.saturating_add(byte_delta as u64)
        } else {
            record.total_bytes.saturating_sub(byte_delta.unsigned_abs())
        };
        let bytes = serde_json::to_vec(&record)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
        batch.insert(&self.namespaces_keyspace, namespace.as_bytes(), bytes);
        Ok(())
    }

    pub(super) fn adjust_namespace_counters_in_batch(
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
                versioning: false,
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

    pub(super) fn ensure_namespace_in_batch(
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
                versioning: false,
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
                versioning: false,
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
            versioning: false,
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
            versioning: false,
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
                versioning: r.versioning,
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
                    versioning: false,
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
            versioning: updated_rec.versioning,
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
                    versioning: rec.versioning,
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
                    versioning: false,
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

                // Re-key stored versions for the renamed namespace
                let mut old_ver_prefix = name.as_bytes().to_vec();
                old_ver_prefix.push(0);
                let mut versions_to_migrate = Vec::new();
                for guard in self.versions_keyspace.prefix(&old_ver_prefix) {
                    let (raw_key, raw_val) = guard.into_inner()?;
                    if let Some((_, key, vid)) = Self::parse_version_key(&raw_key) {
                        versions_to_migrate.push((raw_key, key, vid, raw_val));
                    }
                }
                for (old_key, key, vid, raw_val) in versions_to_migrate {
                    let new_vk = Self::version_key(nn, &key, &vid);
                    self.versions_keyspace.insert(&new_vk, &*raw_val)?;
                    self.versions_keyspace.remove(&*old_key)?;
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
        let new_versioning = versioning.unwrap_or(info.versioning);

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
            versioning: new_versioning,
        };

        let bytes = serde_json::to_vec(&record)
            .map_err(|e| BlobError::Engine(format!("Failed to serialize namespace: {}", e)))?;
        self.namespaces_keyspace
            .insert(target_name.as_bytes(), bytes)?;

        info.name = target_name.to_string();
        info.max_bytes = new_max_bytes;
        info.is_public = new_is_public;
        info.cors_origins = new_cors;
        info.versioning = new_versioning;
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
}
