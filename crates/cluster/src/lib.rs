/*
 * Peer-to-peer cluster mesh coordination module for multi-node deployments without external database dependencies.
 * Owned by: crates/cluster
 * Key deps: axum, reqwest, axiom-metadata, axiom-security
 * Invariants: Operates over embedded SQLite; enforces cryptographic mutual handshakes and packet signing.
 * Last structural change: Split signing, peers, and events into feature folders.
 */

pub mod events;
pub mod handshake;
pub mod handlers;
pub mod peers;
pub mod router;
pub mod signing;

pub use events::broadcaster::ClusterBroadcaster;
pub use router::cluster_router;

use std::sync::Arc;

/// Registers the security ban-event bridge so local ban changes fan out to cluster peers.
pub fn register_ban_event_bridge() {
    axiom_security::set_ban_event_sink(Arc::new(|event| match event {
        axiom_security::BanEvent::BanIp {
            ip,
            reason,
            ttl_secs,
        } => ClusterBroadcaster::broadcast_ban_ip(&ip, &reason, ttl_secs),
        axiom_security::BanEvent::UnbanIp { ip } => {
            ClusterBroadcaster::broadcast_unban_ip(&ip)
        }
        axiom_security::BanEvent::BanKey {
            key_name,
            reason,
            ttl_secs,
        } => ClusterBroadcaster::broadcast_ban_key(&key_name, &reason, ttl_secs),
        axiom_security::BanEvent::UnbanKey { key_name } => {
            ClusterBroadcaster::broadcast_unban_key(&key_name)
        }
    }));
}
