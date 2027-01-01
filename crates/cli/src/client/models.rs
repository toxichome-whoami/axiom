/*
 * Admin API client data model.
 * Owned by: crates/cli
 */

use reqwest::Client;

pub struct AdminClient {
    pub(super) base_url: String,
    pub(super) auth_key: Option<String>,
    pub(super) client: Client,
}
