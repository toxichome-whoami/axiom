/*
 * Cluster peer handlers and heartbeat probing.
 * Owned by: crates/cluster (peers)
 * Key deps: axum, reqwest, tokio
 * Invariants: All peer endpoints verify packet signatures.
 */

pub mod handlers;
pub mod heartbeat;
