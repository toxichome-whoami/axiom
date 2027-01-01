/*
 * Index operations for upload session persistence and content hash enumeration.
 * Owned by: crates/blob
 */

use super::*;

impl BlobIndex {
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
}
