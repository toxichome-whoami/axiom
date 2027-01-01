/*
 * Admin API methods for status, keys, roles, databases, cache, metrics, auth, and users.
 * Owned by: crates/cli
 */

use serde_json::{json, Value};

use super::AdminClient;

impl AdminClient {
    /// Fetches server status and metadata telemetry.
    pub async fn get_status(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/status", None)
            .await
    }

    /// Checks basic server health endpoint.
    pub async fn get_health(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/health", None).await
    }

    pub async fn get_admin_health(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/health", None)
            .await
    }

    /// Lists registered API keys.
    pub async fn list_keys(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/keys", None)
            .await
    }

    /// Creates a new API key.
    pub async fn create_key(
        &self,
        name: &str,
        role: Option<&str>,
        secret: Option<&str>,
        rate_limit: Option<i64>,
        expires_at: Option<i64>,
    ) -> Result<Value, String> {
        let body = json!({
            "name": name,
            "role": role,
            "secret": secret,
            "rate_limit": rate_limit,
            "expires_at": expires_at,
        });
        self.request(reqwest::Method::POST, "/admin/v1/keys", Some(body))
            .await
    }

    /// Rotates the secret for an existing API key.
    pub async fn rotate_key(&self, name: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/keys/{}/rotate", name);
        self.request(reqwest::Method::POST, &endpoint, None).await
    }

    /// Deletes an API key identity.
    pub async fn delete_key(&self, name: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/keys/{}", name);
        self.request(reqwest::Method::DELETE, &endpoint, None).await
    }

    /// Updates an existing API key's role, rate limit, or expiration timestamp.
    pub async fn update_key(
        &self,
        name: &str,
        role: Option<&str>,
        rate_limit: Option<i64>,
        expires_at: Option<i64>,
    ) -> Result<Value, String> {
        let body = json!({
            "role": role,
            "rate_limit": rate_limit,
            "expires_at": expires_at,
        });
        let endpoint = format!("/admin/v1/keys/{}", name);
        self.request(reqwest::Method::PATCH, &endpoint, Some(body))
            .await
    }

    /// Lists configured RBAC roles.
    pub async fn list_roles(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/roles", None)
            .await
    }

    /// Creates an RBAC role with permission grants.
    pub async fn create_role(
        &self,
        name: &str,
        description: Option<&str>,
        permissions: Value,
    ) -> Result<Value, String> {
        let body = json!({
            "name": name,
            "description": description,
            "permissions": permissions,
        });
        self.request(reqwest::Method::POST, "/admin/v1/roles", Some(body))
            .await
    }

    /// Updates an existing RBAC role description or permissions.
    pub async fn update_role(
        &self,
        name: &str,
        description: Option<&str>,
        permissions: Option<Value>,
    ) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/roles/{}", name);
        let mut body = serde_json::Map::new();
        if let Some(desc) = description {
            body.insert("description".to_string(), json!(desc));
        }
        if let Some(perms) = permissions {
            body.insert("permissions".to_string(), perms);
        }
        self.request(reqwest::Method::PATCH, &endpoint, Some(Value::Object(body)))
            .await
    }

    /// Deletes an RBAC role.
    pub async fn delete_role(&self, name: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/roles/{}", name);
        self.request(reqwest::Method::DELETE, &endpoint, None).await
    }

    /// Lists registered database connections.
    pub async fn list_databases(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/databases", None)
            .await
    }

    /// Registers a new upstream database connection.
    pub async fn add_database(
        &self,
        alias: &str,
        url: &str,
        engine: Option<&str>,
        pool_min: Option<i64>,
        pool_max: Option<i64>,
    ) -> Result<Value, String> {
        let body = json!({
            "alias": alias,
            "url": url,
            "engine": engine,
            "pool_min": pool_min,
            "pool_max": pool_max,
        });
        self.request(reqwest::Method::POST, "/admin/v1/databases", Some(body))
            .await
    }

    /// Tests connectivity and health for an upstream database connection.
    pub async fn test_database(&self, alias: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/databases/{}/test", alias);
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    /// Removes an upstream database connection.
    pub async fn delete_database(&self, alias: &str) -> Result<Value, String> {
        let endpoint = format!("/admin/v1/databases/{}", alias);
        self.request(reqwest::Method::DELETE, &endpoint, None).await
    }

    /// Updates an existing upstream database connection configuration.
    pub async fn update_database(
        &self,
        alias: &str,
        new_alias: Option<&str>,
        conn_url: Option<&str>,
        engine: Option<&str>,
        pool_min: Option<i64>,
        pool_max: Option<i64>,
    ) -> Result<Value, String> {
        let body = json!({
            "new_alias": new_alias,
            "url": conn_url,
            "engine": engine,
            "pool_min": pool_min,
            "pool_max": pool_max,
        });
        let endpoint = format!("/admin/v1/databases/{}", alias);
        self.request(reqwest::Method::PATCH, &endpoint, Some(body))
            .await
    }

    /// Fetches cache performance metrics and memory usage.
    pub async fn get_cache_stats(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/cache/stats", None)
            .await
    }

    /// Flushes all entries from L1 RAM and L2 persistent cache.
    pub async fn flush_cache(&self) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/admin/v1/cache/flush", None)
            .await
    }

    /// Fetches Prometheus exposition format metrics text.
    pub async fn get_metrics(&self) -> Result<String, String> {
        let url = format!("{}/metrics", self.base_url);
        let mut req = self.client.get(&url);
        if let Some(ref key) = self.auth_key {
            req = req.header("X-Axiom-Key", key);
        }
        let res = req
            .send()
            .await
            .map_err(|e| format!("Network request to '{}' failed: {}", url, e))?;

        if !res.status().is_success() {
            return Err(format!("Server returned HTTP {}", res.status().as_u16()));
        }

        res.text()
            .await
            .map_err(|e| format!("Failed to read metrics response from '{}': {}", url, e))
    }

    /// Triggers an immediate reload of the dynamic metadata store and ArcSwap snapshot.
    pub async fn reload_metadata(&self) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/admin/v1/reload", None)
            .await
    }

    /// Fetches audit log records with optional pagination.
    pub async fn get_audit_log(
        &self,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<Value, String> {
        let mut endpoint = "/admin/v1/audit".to_string();
        let mut params = Vec::new();
        if let Some(l) = limit {
            params.push(format!("limit={}", l));
        }
        if let Some(o) = offset {
            params.push(format!("offset={}", o));
        }
        if !params.is_empty() {
            endpoint = format!("{}?{}", endpoint, params.join("&"));
        }
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    /// Tests connectivity against a raw database URL without registering it.
    pub async fn test_database_url(&self, url: &str, alias: Option<&str>) -> Result<Value, String> {
        let body = json!({
            "url": url,
            "alias": alias,
        });
        self.request(
            reqwest::Method::POST,
            "/admin/v1/databases/test-url",
            Some(body),
        )
        .await
    }


    // ─── Authentication & Setup Wizard API ─────────────────────────────────

    /// Authenticates administrative credentials and issues a session token.
    pub async fn login(&self, username: &str, password: &str) -> Result<Value, String> {
        let body = json!({
            "username": username,
            "password": password,
        });
        self.request(reqwest::Method::POST, "/admin/v1/auth/login", Some(body))
            .await
    }

    /// Revokes the active administrative session.
    pub async fn logout(&self) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/admin/v1/auth/logout", None)
            .await
    }

    /// Checks if initial setup is required.
    pub async fn setup_begin(&self) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/admin/v1/setup/begin", None)
            .await
    }

    /// Creates the initial administrative account during setup.
    pub async fn setup_account(
        &self,
        username: &str,
        email: Option<&str>,
        password: &str,
    ) -> Result<Value, String> {
        let mut body = json!({
            "username": username,
            "password": password,
        });
        if let Some(e) = email {
            body["email"] = json!(e);
        }
        self.request(reqwest::Method::POST, "/admin/v1/setup/account", Some(body))
            .await
    }

    /// Connects and registers the first database during setup.
    pub async fn setup_database(
        &self,
        alias: &str,
        url: &str,
        engine: Option<&str>,
    ) -> Result<Value, String> {
        let body = json!({
            "alias": alias,
            "url": url,
            "engine": engine,
        });
        self.request(
            reqwest::Method::POST,
            "/admin/v1/setup/database",
            Some(body),
        )
        .await
    }

    /// Finalizes and locks the setup wizard permanently.
    pub async fn setup_complete(&self) -> Result<Value, String> {
        self.request(reqwest::Method::POST, "/admin/v1/setup/complete", None)
            .await
    }

    /// Lists administrative users via the Admin API.
    pub async fn list_users(&self) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/admin/v1/users", None)
            .await
    }
}
