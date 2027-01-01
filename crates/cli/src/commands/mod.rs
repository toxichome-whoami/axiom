/*
 * Command handler modules grouped by domain.
 * Owned by: crates/cli
 */

pub mod version;

pub(crate) mod blob;
pub(crate) mod cache;
pub(crate) mod cluster;
pub(crate) mod config;
pub(crate) mod db;
pub(crate) mod key;
pub(crate) mod mcp;
pub(crate) mod reload;
pub(crate) mod role;
pub(crate) mod server;
pub(crate) mod user;
