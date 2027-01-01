/*
 * Admin API HTTP client module wiring and session helpers.
 * Owned by: crates/cli
 */

mod admin;
mod blob;
mod cluster;
mod db;
mod http;
mod mcp;
pub mod models;

pub use models::AdminClient;

pub fn session_file_path() -> std::path::PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        std::path::PathBuf::from(profile).join(".axiom_session")
    } else if let Ok(home) = std::env::var("HOME") {
        std::path::PathBuf::from(home).join(".axiom_session")
    } else {
        std::path::PathBuf::from(".axiom_session")
    }
}

pub fn get_saved_session() -> Option<String> {
    let path = session_file_path();
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn save_session(token: &str) -> Result<(), String> {
    let path = session_file_path();
    std::fs::write(&path, token.trim())
        .map_err(|e| format!("Failed to save session token to '{:?}': {}", path, e))
}

pub fn clear_saved_session() {
    let path = session_file_path();
    let _ = std::fs::remove_file(path);
}
