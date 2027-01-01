/*
 * Database data and table API client methods.
 * Owned by: crates/cli
 */

use serde_json::{json, Value};

use super::http::urlencode;
use super::AdminClient;

impl AdminClient {
    // ─── Database Data & Table API ─────────────────────────────────────────

    /// Executes a SQL query against an upstream database alias.
    pub async fn query_database(
        &self,
        alias: &str,
        sql: &str,
        params: Option<Value>,
        timeout: Option<u64>,
    ) -> Result<Value, String> {
        let endpoint = format!("/api/v1/db/{}/query", alias);
        let body = json!({
            "sql": sql,
            "params": params,
            "timeout": timeout.unwrap_or(30),
        });
        self.request(reqwest::Method::POST, &endpoint, Some(body))
            .await
    }

    /// Lists tables in an upstream database alias.
    pub async fn list_database_tables(
        &self,
        alias: &str,
        cursor: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Value, String> {
        let mut endpoint = format!("/api/v1/db/{}/tables", alias);
        let mut params = Vec::new();
        if let Some(c) = cursor {
            params.push(format!("cursor={}", c));
        }
        if let Some(l) = limit {
            params.push(format!("limit={}", l));
        }
        if !params.is_empty() {
            endpoint = format!("{}?{}", endpoint, params.join("&"));
        }
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    /// Fetches schema and foreign key definitions for a table.
    pub async fn get_table_schema(&self, alias: &str, table: &str) -> Result<Value, String> {
        let endpoint = format!("/api/v1/db/{}/{}/columns", alias, table);
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    /// Fetches paginated and filtered rows from a database table.
    #[allow(clippy::too_many_arguments)]
    pub async fn fetch_table_rows(
        &self,
        alias: &str,
        table: &str,
        cursor: Option<&str>,
        limit: Option<usize>,
        sort: Option<&str>,
        order: Option<&str>,
        filter: Option<&str>,
    ) -> Result<Value, String> {
        let mut endpoint = format!("/api/v1/db/{}/{}/rows", alias, table);
        let mut params = Vec::new();
        if let Some(c) = cursor {
            params.push(format!("cursor={}", urlencode(c)));
        }
        if let Some(l) = limit {
            params.push(format!("limit={}", l));
        }
        if let Some(s) = sort {
            params.push(format!("sort={}", urlencode(s)));
        }
        if let Some(o) = order {
            params.push(format!("order={}", urlencode(o)));
        }
        if let Some(f) = filter {
            params.push(format!("filter={}", urlencode(f)));
        }
        if !params.is_empty() {
            endpoint = format!("{}?{}", endpoint, params.join("&"));
        }
        self.request(reqwest::Method::GET, &endpoint, None).await
    }

    /// Inserts row(s) into a database table.
    pub async fn insert_table_row(
        &self,
        alias: &str,
        table: &str,
        row: Option<Value>,
        rows: Option<Value>,
    ) -> Result<Value, String> {
        let endpoint = format!("/api/v1/db/{}/{}/rows", alias, table);
        let mut body_map = serde_json::Map::new();
        if let Some(r) = row {
            body_map.insert("row".to_string(), r);
        }
        if let Some(rs) = rows {
            body_map.insert("rows".to_string(), rs);
        }
        self.request(
            reqwest::Method::POST,
            &endpoint,
            Some(Value::Object(body_map)),
        )
        .await
    }

    /// Updates rows matching filter condition in a database table.
    pub async fn update_table_row(
        &self,
        alias: &str,
        table: &str,
        filter: Value,
        update: Value,
    ) -> Result<Value, String> {
        let endpoint = format!("/api/v1/db/{}/{}/rows", alias, table);
        let body = json!({
            "filter": filter,
            "update": update,
        });
        self.request(reqwest::Method::PATCH, &endpoint, Some(body))
            .await
    }

    /// Deletes rows matching filter condition in a database table.
    pub async fn delete_table_row(
        &self,
        alias: &str,
        table: &str,
        filter: Value,
    ) -> Result<Value, String> {
        let endpoint = format!("/api/v1/db/{}/{}/rows", alias, table);
        let body = json!({
            "filter": filter,
        });
        self.request(reqwest::Method::DELETE, &endpoint, Some(body))
            .await
    }

    /// Adds a new column to a database table.
    pub async fn add_table_column(
        &self,
        alias: &str,
        table: &str,
        name: &str,
        data_type: &str,
        nullable: bool,
        default_val: Option<&str>,
    ) -> Result<Value, String> {
        let endpoint = format!("/api/v1/db/{}/{}/columns", alias, table);
        let body = json!({
            "name": name,
            "data_type": data_type,
            "nullable": nullable,
            "default_value": default_val,
        });
        self.request(reqwest::Method::POST, &endpoint, Some(body))
            .await
    }
}
