/*
 * Native blob storage and capability ticket client methods.
 * Owned by: crates/cli
 */

use serde_json::{json, Value};

use super::http::urlencode;
use super::AdminClient;

impl AdminClient {
    // ─── Native Blob Storage API ───────────────────────────────────────────

    /// Retrieves cluster-wide blob storage telemetry and statistics.
    pub async fn get_blob_stats(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/blobs/stats", None)
            .await
    }

    /// Triggers an immediate storage-wide cryptographic scrub audit.
    pub async fn scrub_blobs(&self) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/admin/v1/blobs/scrub", None)
            .await
    }

    /// Triggers a cleanup sweep of expired TTL blobs.
    pub async fn sweep_blobs(&self) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/admin/v1/blobs/sweep", None)
            .await
    }

    /// Lists all storage namespaces and quotas.
    pub async fn list_blob_namespaces(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/blobs/namespaces", None)
            .await
    }

    /// Creates a new storage namespace with an optional quota and public visibility flag.
    pub async fn create_blob_namespace(
        &self,
        name: &str,
        max_bytes: Option<u64>,
        public: Option<bool>,
    ) -> Result<Value, String> {
        let mut body = json!({
            "name": name,
            "max_bytes": max_bytes,
        });
        if let Some(p) = public {
            body["public"] = json!(p);
        }
        self.request(
            reqwest::Method::POST,
            "/admin/v1/blobs/namespaces",
            Some(body),
        )
        .await
    }

    /// Updates an existing storage namespace name, quota, or public visibility.
    pub async fn update_blob_namespace(
        &self,
        name: &str,
        new_name: Option<&str>,
        max_bytes: Option<u64>,
        public: Option<bool>,
    ) -> Result<Value, String> {
        let mut body = json!({
            "new_name": new_name,
            "max_bytes": max_bytes,
        });
        if let Some(p) = public {
            body["public"] = json!(p);
        }
        let endpoint = format!("/admin/v1/blobs/namespaces/{}", name);
        self.request(reqwest::Method::PATCH, &endpoint, Some(body))
            .await
    }

    /// Retrieves metadata and configuration for a specific storage namespace.
    pub async fn get_blob_namespace(&self, name: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/blobs/namespaces/{}", name);
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    /// Retrieves live storage quota headroom and consumption statistics for a namespace.
    pub async fn get_blob_namespace_usage(&self, name: &str) -> Result<Value, String> {
        let endpoint = format!("/api/v1/blobs/namespaces/{}/usage", name);
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    /// Deletes a storage namespace and all contained objects.
    pub async fn delete_blob_namespace(&self, name: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/blobs/namespaces/{}", name);
        self.request(reqwest::Method::DELETE, &endpoint, None).await
    }

    /// Batch deletes multiple objects by key within a namespace.
    pub async fn batch_delete_blobs(
        &self,
        namespace: &str,
        keys: &[String],
    ) -> Result<Value, String> {
        let endpoint = format!("/api/v1/blobs/objects/{}/batch-delete", namespace);
        let body = json!({
            "keys": keys,
        });
        self.request(reqwest::Method::POST, &endpoint, Some(body))
            .await
    }

    /// Lists objects within a storage namespace.
    pub async fn list_blobs(
        &self,
        namespace: &str,
        prefix: Option<&str>,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value, String> {
        let mut endpoint = format!("/api/v1/blobs/{}", namespace);
        let mut params = Vec::new();
        if let Some(p) = prefix {
            params.push(format!("prefix={}", urlencode(p)));
        }
        if let Some(c) = cursor {
            params.push(format!("cursor={}", urlencode(c)));
        }
        if let Some(l) = limit {
            params.push(format!("limit={}", l));
        }
        if !params.is_empty() {
            endpoint = format!("{}?{}", endpoint, params.join("&"));
        }
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    /// Uploads an object payload to a storage namespace.
    pub async fn put_blob(
        &self,
        namespace: &str,
        key: &str,
        data: Vec<u8>,
        content_type: Option<&str>,
        ttl: Option<u64>,
    ) -> Result<Value, String> {
        let sanitized_key = key.trim_start_matches('/');
        let url = format!(
            "{}/api/v1/blobs/{}/{}",
            self.base_url, namespace, sanitized_key
        );
        let mut req = self.client.put(&url).body(data);

        if let Some(ref auth) = self.auth_key {
            req = req.header("X-Axiom-Key", auth);
            req = req.header("Authorization", format!("Bearer {}", auth));
        }

        if let Some(ct) = content_type {
            req = req.header("Content-Type", ct);
        } else {
            req = req.header("Content-Type", "application/octet-stream");
        }

        if let Some(t) = ttl {
            req = req.header("X-Axiom-TTL", t.to_string());
        }

        let res = req
            .send()
            .await
            .map_err(|e| format!("Upload request to '{}' failed: {}", url, e))?;

        let status = res.status();
        let json_resp: Value = res
            .json()
            .await
            .map_err(|e| format!("Failed to parse response from '{}': {}", url, e))?;

        if !status.is_success() {
            let error_msg = json_resp
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("Upload failed");
            return Err(format!(
                "Server returned HTTP {}: {}",
                status.as_u16(),
                error_msg
            ));
        }

        Ok(json_resp)
    }

    /// Downloads an object payload from a storage namespace.
    pub async fn get_blob(
        &self,
        namespace: &str,
        key: &str,
        ticket: Option<&str>,
    ) -> Result<(Vec<u8>, Option<String>), String> {
        let sanitized_key = key.trim_start_matches('/');
        let mut url = format!(
            "{}/api/v1/blobs/{}/{}",
            self.base_url, namespace, sanitized_key
        );
        if let Some(t) = ticket {
            if t.contains("ticket_sig=") {
                url = format!("{}?{}", url, t);
            } else {
                url = format!("{}?ticket_sig={}", url, t);
            }
        }

        let mut req = self.client.get(&url);
        if let Some(ref auth) = self.auth_key {
            req = req.header("X-Axiom-Key", auth);
            req = req.header("Authorization", format!("Bearer {}", auth));
        }

        let res = req
            .send()
            .await
            .map_err(|e| format!("Download request to '{}' failed: {}", url, e))?;

        let status = res.status();
        if !status.is_success() {
            let err_body = res.text().await.unwrap_or_default();
            return Err(format!(
                "Download failed with HTTP {}: {}",
                status.as_u16(),
                err_body
            ));
        }

        let content_type = res
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .map(|s| s.to_string());

        let bytes = res
            .bytes()
            .await
            .map_err(|e| format!("Failed to read response bytes: {}", e))?
            .to_vec();

        Ok((bytes, content_type))
    }

    /// Queries headers and metadata for a storage object.
    pub async fn head_blob(&self, namespace: &str, key: &str) -> Result<Value, String> {
        let sanitized_key = key.trim_start_matches('/');
        let url = format!(
            "{}/api/v1/blobs/{}/{}",
            self.base_url, namespace, sanitized_key
        );
        let mut req = self.client.head(&url);
        if let Some(ref auth) = self.auth_key {
            req = req.header("X-Axiom-Key", auth);
            req = req.header("Authorization", format!("Bearer {}", auth));
        }

        let res = req
            .send()
            .await
            .map_err(|e| format!("Head request to '{}' failed: {}", url, e))?;

        let status = res.status();
        if !status.is_success() {
            return Err(format!("Head request returned HTTP {}", status.as_u16()));
        }

        let mut headers_obj = serde_json::Map::new();
        for (k, v) in res.headers() {
            if let Ok(val) = v.to_str() {
                headers_obj.insert(k.as_str().to_string(), json!(val));
            }
        }

        Ok(json!({
            "status": status.as_u16(),
            "headers": headers_obj
        }))
    }

    /// Deletes an object from a storage namespace.
    pub async fn delete_blob(&self, namespace: &str, key: &str) -> Result<Value, String> {
        let sanitized_key = key.trim_start_matches('/');
        let endpoint = format!("/api/v1/blobs/{}/{}", namespace, sanitized_key);
        self.request(reqwest::Method::DELETE, &endpoint, None).await
    }

    /// Copies an object or directory prefix to a destination.
    pub async fn copy_blob(
        &self,
        src_ns: &str,
        src_key: &str,
        dest_key: &str,
        dest_ns: Option<&str>,
        is_prefix: bool,
    ) -> Result<Value, String> {
        let body = json!({
            "src_namespace": src_ns,
            "src_key": src_key,
            "dest_namespace": dest_ns.unwrap_or(src_ns),
            "dest_key": dest_key,
            "is_prefix": is_prefix,
        });
        self.request(
            reqwest::Method::POST,
            "/api/v1/blobs/objects/copy",
            Some(body),
        )
        .await
    }

    /// Moves or renames an object or directory prefix.
    pub async fn move_blob(
        &self,
        src_ns: &str,
        src_key: &str,
        dest_key: &str,
        dest_ns: Option<&str>,
        is_prefix: bool,
    ) -> Result<Value, String> {
        let body = json!({
            "src_namespace": src_ns,
            "src_key": src_key,
            "dest_namespace": dest_ns.unwrap_or(src_ns),
            "dest_key": dest_key,
            "is_prefix": is_prefix,
        });
        self.request(
            reqwest::Method::POST,
            "/api/v1/blobs/objects/move",
            Some(body),
        )
        .await
    }

    /// Deletes all objects matching a prefix within a namespace.
    pub async fn delete_blob_prefix(&self, namespace: &str, prefix: &str) -> Result<Value, String> {
        let endpoint = format!("/api/v1/blobs/objects/{}/batch-delete", namespace);
        let body = json!({
            "prefix": prefix,
        });
        self.request(reqwest::Method::POST, &endpoint, Some(body))
            .await
    }

    /// Verifies cryptographic BLAKE3 integrity of an object on disk.
    pub async fn verify_blob(&self, namespace: &str, key: &str) -> Result<Value, String> {
        let sanitized_key = key.trim_start_matches('/');
        let endpoint = format!(
            "/api/v1/blobs/objects/{}/verify/{}",
            namespace, sanitized_key
        );
        self.request(reqwest::Method::POST, &endpoint, None).await
    }

    /// Generates a cryptographic capability download ticket.
    pub async fn create_blob_ticket(
        &self,
        namespace: &str,
        key: &str,
        operation: Option<&str>,
        ttl: Option<u64>,
    ) -> Result<Value, String> {
        let endpoint = format!("/api/v1/blobs/{}/ticket", namespace);
        let body = json!({
            "key": key,
            "operation": operation,
            "ttl_seconds": ttl,
        });
        self.request(reqwest::Method::POST, &endpoint, Some(body))
            .await
    }


    pub async fn list_blob_tickets(
        &self,
        namespace: Option<&str>,
        key: Option<&str>,
        all: bool,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Value, String> {
        let mut endpoint = if let Some(ns) = namespace {
            format!("/api/v1/blobs/tickets/{}", urlencode(ns))
        } else {
            "/admin/v1/blobs/tickets".to_string()
        };
        let mut params = Vec::new();
        if let Some(k) = key {
            params.push(format!("key={}", urlencode(k)));
        }
        params.push(format!("all={}", all));
        if let Some(c) = cursor {
            params.push(format!("cursor={}", urlencode(c)));
        }
        if let Some(l) = limit {
            params.push(format!("limit={}", l));
        }
        if !params.is_empty() {
            endpoint = format!("{}?{}", endpoint, params.join("&"));
        }
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    pub async fn revoke_blob_ticket(&self, signature: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/blobs/tickets/{}/revoke", urlencode(signature));
        self.request(reqwest::Method::POST, &endpoint, None).await
    }

    /// Re-enables a revoked capability ticket.
    pub async fn enable_blob_ticket(&self, signature: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/blobs/tickets/{}/enable", urlencode(signature));
        self.request(reqwest::Method::POST, &endpoint, None).await
    }

    /// Permanently deletes a capability ticket.
    pub async fn delete_blob_ticket(&self, signature: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/blobs/tickets/{}", urlencode(signature));
        self.request(reqwest::Method::DELETE, &endpoint, None).await
    }
}
