/*
 * Index maintenance operations: TTL sweeps, scrub cursor state, and reconciliation.
 * Owned by: crates/blob
 */

use super::*;

impl BlobIndex {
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

        // Archived versions also hold content references and count toward namespace bytes.
        // They do not count toward the current object count.
        for guard in self.versions_keyspace.iter() {
            let (raw_key, raw_val) = guard.into_inner()?;
            let Ok(meta) = serde_json::from_slice::<BlobMetadata>(&raw_val) else {
                continue;
            };
            if let Some((ns, _, _)) = Self::parse_version_key(&raw_key) {
                let ns_entry = expected_ns.entry(ns).or_insert((0, 0));
                if !meta.is_delete_marker && !meta.hash.is_empty() {
                    ns_entry.1 += meta.size;
                }
            }
            if meta.is_delete_marker || meta.hash.is_empty() {
                continue;
            }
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
